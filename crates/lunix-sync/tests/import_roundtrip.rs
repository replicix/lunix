//! M13 run G1: an imported volume over the real stack. A host writes with the
//! real engine (real codecs, real `LsmIndex`) and publishes to the fault
//! bucket; a second host imports it, attaches through the real driver, warms
//! its index and reads the whole device through the real engine over the tier.
//! Every read is compared with an oracle of what the guest wrote.
//!
//! 3 modes at 2 chunk sizes. See `import_common/real.rs` for what is real.

mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
mod lease_common;
mod publish_common;

#[path = "import_common/build.rs"]
mod build;
#[path = "import_common/reconcile.rs"]
mod fx;
#[path = "import_common/attach.rs"]
mod host;
#[path = "import_common/policy.rs"]
mod policy;
#[path = "import_common/real.rs"]
mod real;

use lunix_iface::index::IndexMode;
use lunix_sync::reconcile::{Case, NoReconcilePoints};

use real::*;

const CHUNKS: u64 = 24;

/// What a warm of these small volumes may take.
const WARM_LIMIT: std::time::Duration = std::time::Duration::from_secs(120);

fn seeds() -> u64 {
    std::env::var("LUNIX_IMPORT_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100)
}

/// One seed of one cell: write, publish, import, attach, warm, compare.
fn roundtrip(mode: lunix_format::CryptoMode, chunk: u32, seed: u64) {
    let label = format!("{mode:?}/{chunk}/seed {seed}");
    let mut o = Origin::new(mode, chunk, CHUNKS);
    for s in 0..=(seed % 3) {
        o.step(seed * 10 + s);
    }
    assert!(
        o.oracle.iter().any(|b| *b != 0),
        "{label}: the guest wrote data"
    );
    let dir = o.import();
    let before = o.w.ops_len();
    let mut h = host_for(&o, &dir, "b");
    let at =
        attach_real(&mut h, &NoReconcilePoints).unwrap_or_else(|e| panic!("{label}: attach: {e}"));
    assert_eq!(at.case, Case::Same, "{label}");
    assert_eq!(
        h.engine_index().mode(),
        IndexMode::Lazy,
        "{label}: lazy at the attach"
    );
    let first = h.read_all();
    assert_eq!(first, o.oracle, "{label}: oracle before the warm");
    let from_bucket =
        o.w.ops_since(before)
            .iter()
            .filter(|op| !op.kind.is_mutation() && op.key.contains("segments"))
            .count();
    assert!(from_bucket > 0, "{label}: the reads went to the bucket");
    let status = h.warm_to_end(&at.auth, WARM_LIMIT);
    assert!(done(&status), "{label}: warm ended {status:?}");
    assert_eq!(h.engine_index().mode(), IndexMode::Complete, "{label}");
    assert_eq!(h.read_all(), o.oracle, "{label}: oracle after the warm");
    // The warmed index knows what the guest wrote, as a hint to confirm.
    let ix = h.engine_index();
    let ext = o.w.crypto.extents().clone();
    let cs = chunk as usize;
    let mut known = 0;
    for c in o.oracle.chunks(cs).filter(|c| c.iter().any(|b| *b != 0)) {
        let id = ext.chunk_id(lunix_format::ExtentKind::Data, c);
        let hit = ix.get_for_dedup(&id).expect("dedup lookup");
        assert!(
            hit.is_some(),
            "{label}: a written chunk is in the warmed index"
        );
        assert_eq!(
            hit.expect("hit").confirm,
            lunix_iface::index::Confirm::Hinted,
            "{label}"
        );
        known += 1;
    }
    assert!(known > 0, "{label}");
    h.give_up_lease();
    h.close();
}

#[test]
fn import_roundtrip() {
    for (mode, chunk) in cells() {
        for seed in 0..seeds() {
            roundtrip(mode, chunk, seed);
        }
    }
}

// ---------------------------------------------------------------- the scenes

use std::path::PathBuf;
use std::sync::Arc;

use fx::{chain_from_bucket, put_local, window, Watch};
use lunix_format::CommitSeq;
use lunix_iface::store::CommitStore;
use lunix_sync::reconcile::{decide, LocalChain, ReconcileError, POINTS};

/// What the second host finds when it attaches an imported volume.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Stage {
    /// The bucket moved on past a FULL: offline (e), the window is put.
    Stale,
    /// Both sides have commits above the common one: offline (d).
    Diverged,
    /// Only control commits above the local tip: the engine opens `behind`
    /// and adopts them (c).
    Behind,
    /// As `Stale`, with the older map packs deleted from the bucket by
    /// another tenure's GC: the engine must not open the old state.
    GonePacks,
}

const STAGES: [Stage; 4] = [
    Stage::Stale,
    Stage::Diverged,
    Stage::Behind,
    Stage::GonePacks,
];

fn stage(o: &mut Origin, st: Stage) -> PathBuf {
    o.step(11);
    let dir = o.import();
    match st {
        Stage::Stale => o.step(12),
        Stage::Diverged => {
            let mut f = chain_from_bucket(&o.w);
            let n = f.items.len() as u64;
            f.epoch(9);
            f.epoch(9);
            put_local(&o.w, &dir, &f, [n, n + 1]);
            o.step(12);
        }
        Stage::Behind => o.tenure(12),
        Stage::GonePacks => {
            let old = o.keys("map/");
            assert!(!old.is_empty(), "the first session made map packs");
            o.rewrite_all(12);
            for k in &old {
                o.delete_object(k);
            }
        }
    }
    dir
}

#[test]
fn import_real_scenes_attach_and_equal_the_oracle() {
    for (mode, chunk) in cells() {
        for st in STAGES {
            let label = format!("{mode:?}/{chunk}/{st:?}");
            let mut o = Origin::new(mode, chunk, CHUNKS);
            let dir = stage(&mut o, st);
            let mut h = host_for(&o, &dir, "b");
            let at = attach_real(&mut h, &NoReconcilePoints)
                .unwrap_or_else(|e| panic!("{label}: attach: {e}"));
            match st {
                Stage::Behind => {
                    assert_eq!(at.case, Case::Adopt, "{label}");
                    assert!(at.audits.is_empty(), "{label}: nothing discarded");
                }
                _ => {
                    assert_eq!(at.case, Case::Same, "{label}: after the offline round");
                    assert_eq!(at.audits.len(), 1, "{label}: one offline run");
                }
            }
            assert_eq!(h.read_all(), o.oracle, "{label}: oracle");
            h.give_up_lease();
            h.close();
        }
    }
}

/// The first attach of an imported volume whose bucket moved on by control
/// commits: P1 raises the floor to the bucket's tip above the local tip, and
/// the engine opens in the `behind` state and adopts.
#[test]
fn import_first_attach_in_the_behind_state() {
    for (mode, chunk) in cells() {
        let label = format!("{mode:?}/{chunk}");
        let mut o = Origin::new(mode, chunk, CHUNKS);
        let dir = stage(&mut o, Stage::Behind);
        let local_tip = {
            let vol = build::open_volume(&o.w, &dir);
            assert!(
                lunix_iface::store::VolumeDir::rollback_floor(&vol)
                    .expect("floor")
                    .is_none(),
                "{label}: import records no floor"
            );
            CommitStore::tip(&vol).expect("tip").expect("a commit").0
        };
        let mut h = host_for(&o, &dir, "b");
        let at = attach_real(&mut h, &NoReconcilePoints)
            .unwrap_or_else(|e| panic!("{label}: attach: {e}"));
        assert_eq!(at.case, Case::Adopt, "{label}");
        let floor = lunix_iface::store::VolumeDir::rollback_floor(&build::open_volume(&o.w, &dir))
            .expect("floor")
            .expect("the first attach records the floor");
        assert!(
            floor.max_commit_seq.0 > local_tip,
            "{label}: the floor {} is above the local tip {local_tip}",
            floor.max_commit_seq.0
        );
        assert_eq!(h.read_all(), o.oracle, "{label}");
        h.give_up_lease();
        h.close();
    }
}

/// A kill at every hit of every reconcile point, on each scene that needs the
/// offline steps: the next attach converges and the engine reads the oracle.
/// The gap prefixes of the window put are the hits of `reconcile.after_window`.
#[test]
fn reconcile_crash_points_converge_over_the_engine() {
    let mut killed = 0;
    for (mode, chunk) in cells() {
        for st in [Stage::Stale, Stage::Diverged, Stage::GonePacks] {
            let probe = {
                let mut o = Origin::new(mode, chunk, CHUNKS);
                let dir = stage(&mut o, st);
                let watch = Watch::new(&dir, None);
                let mut h = host_for(&o, &dir, "b");
                attach_real(&mut h, &watch).expect("an unkilled attach");
                h.give_up_lease();
                h.close();
                POINTS
                    .iter()
                    .map(|p| (*p, watch.hits(p)))
                    .collect::<Vec<_>>()
            };
            assert!(
                probe
                    .iter()
                    .any(|(p, n)| *p == "reconcile.after_window" && *n >= 1),
                "{mode:?}/{chunk}/{st:?}: the offline run reached its last step: {probe:?}"
            );
            for (point, hits) in probe {
                for nth in 1..=hits {
                    let label = format!("{mode:?}/{chunk}/{st:?}: kill at {point} #{nth}");
                    let mut o = Origin::new(mode, chunk, CHUNKS);
                    let dir = stage(&mut o, st);
                    let watch = Watch::new(&dir, Some((point, nth)));
                    let mut h = host_for(&o, &dir, "b");
                    let err = attach_real(&mut h, &watch).expect_err(&label);
                    assert!(matches!(err, ReconcileError::Point(_)), "{label}: {err}");
                    h.close();
                    killed += 1;
                    let mut again = host_for(&o, &dir, "c");
                    attach_real(&mut again, &NoReconcilePoints)
                        .unwrap_or_else(|e| panic!("{label}: the next attach: {e}"));
                    assert_eq!(again.read_all(), o.oracle, "{label}");
                    again.give_up_lease();
                    again.close();
                }
            }
        }
    }
    assert!(killed > 100, "the sweep ran: {killed} kills");
}

/// The reconcile plan's reading of the local chain and the engine's recovery
/// agree: a chain the plan calls sound opens, a chain with holes or no FULL
/// does not.
#[test]
fn local_chain_and_recover_agree() {
    for (mode, chunk) in cells() {
        for damage in ["none", "hole", "no full"] {
            let label = format!("{mode:?}/{chunk}/{damage}");
            let mut o = Origin::new(mode, chunk, CHUNKS);
            o.step(21);
            o.step(22);
            let dir = o.import();
            let codec = o.w.crypto.meta().clone();
            let commits_dir = dir.join("state/commits");
            let mut seqs: Vec<(u64, bool, u64)> = {
                let vol = build::open_volume(&o.w, &dir);
                CommitStore::list(&vol)
                    .expect("list")
                    .iter()
                    .map(|c| {
                        let b = CommitStore::get(&vol, c.seq).expect("get");
                        match lunix_iface::crypto::CommitCodec::open_commit(&*codec, c.seq, &b)
                            .expect("opens")
                        {
                            lunix_format::commit::Commit::Full(f) => {
                                (c.seq.0, true, f.chain_floor.0)
                            }
                            _ => (c.seq.0, false, 0),
                        }
                    })
                    .collect()
            };
            seqs.sort_unstable();
            let tip = seqs.last().expect("commits").0;
            // The newest FULL and the floor of the chain its recovery walks.
            let (newest_full, floor) = seqs
                .iter()
                .rev()
                .find(|c| c.1)
                .map(|c| (c.0, c.2))
                .expect("a FULL");
            let victims: Vec<u64> = match damage {
                "none" => vec![],
                // A commit the walk from the tip to the floor needs.
                "hole" => seqs
                    .iter()
                    .filter(|(s, _, _)| *s >= floor && *s < tip && *s != newest_full)
                    .map(|(s, _, _)| *s)
                    .take(1)
                    .collect(),
                _ => seqs.iter().filter(|c| c.1).map(|c| c.0).collect(),
            };
            assert_eq!(
                victims.is_empty(),
                damage == "none",
                "{label}: something to damage ({seqs:?}, floor {floor})"
            );
            for v in &victims {
                std::fs::remove_file(commits_dir.join(format!("{v:016x}"))).expect("remove");
            }
            let plan = {
                let vol = build::open_volume(&o.w, &dir);
                decide(&vol, &window(&o.w), o.w.codec(), None, None).expect("decides")
            };
            let h = host_for(&o, &dir, "b");
            let opened = h.try_open();
            let sound = *plan.local_chain() == LocalChain::Sound;
            assert_eq!(
                opened.is_ok(),
                sound,
                "{label}: the plan says {:?}, recover says {opened:?}",
                plan.local_chain()
            );
            assert_eq!(
                sound,
                damage == "none",
                "{label}: the plan says {:?}",
                plan.local_chain()
            );
        }
    }
}

/// A crash in the middle of the window write leaves a prefix of the bucket's
/// chain. Every prefix attaches over the real engine: one that stops before
/// the newest FULL is decided offline again, one that holds it is online.
#[test]
fn reconcile_gap_prefixes_converge_over_the_engine() {
    let mut tried = 0;
    for (mode, chunk) in cells() {
        let mut o = Origin::new(mode, chunk, CHUNKS);
        let dir = stage(&mut o, Stage::Diverged);
        // Steps 1 to 5 done, the window not started.
        let hits = {
            let (_t, probe) = fx::clone_dir(&dir);
            let watch = Watch::new(&probe, None);
            let mut h = host_for(&o, &probe, "p");
            attach_real(&mut h, &watch).expect("an unkilled attach");
            h.give_up_lease();
            h.close();
            watch.hits("reconcile.after_aside")
        };
        assert!(hits > 0, "{mode:?}/{chunk}: something was set aside");
        let (_t, base) = fx::clone_dir(&dir);
        let kill = Watch::new(&base, Some(("reconcile.after_aside", hits)));
        let mut h = host_for(&o, &base, "k");
        assert!(attach_real(&mut h, &kill).is_err());
        h.close();
        let v = window(&o.w);
        let all: Vec<(u64, Vec<u8>)> = v.window.iter().map(|(k, b)| (k.0, b.clone())).collect();
        assert!(all.len() >= 2, "{mode:?}/{chunk}: a window to cut");
        for prefix in 0..=all.len() {
            let (_t2, d) = fx::clone_dir(&base);
            {
                let vol = build::open_volume(&o.w, &d);
                for (seq, bytes) in &all[..prefix] {
                    CommitStore::put(&vol, CommitSeq(*seq), bytes).expect("a prefix commit");
                }
            }
            let mut h = host_for(&o, &d, "g");
            attach_real(&mut h, &NoReconcilePoints)
                .unwrap_or_else(|e| panic!("{mode:?}/{chunk} prefix {prefix}: {e}"));
            assert_eq!(h.read_all(), o.oracle, "{mode:?}/{chunk} prefix {prefix}");
            h.give_up_lease();
            h.close();
            tried += 1;
        }
    }
    assert!(tried >= 18, "{tried}");
}

// ------------------------------------------------- writes while the index is lazy

use lunix_format::commit::Commit;
use lunix_format::RunId;
use lunix_testkit::MemStore;

/// The FULLs of `store` above commit `above`, as (seq, `index_packs`).
fn fulls_above(o: &Origin, store: &MemStore, above: u64) -> Vec<(u64, Vec<RunId>)> {
    let codec = o.w.crypto.meta().clone();
    let mut out = Vec::new();
    for info in CommitStore::list(store).expect("list commits") {
        if info.seq.0 <= above {
            continue;
        }
        let b = CommitStore::get(store, info.seq).expect("a commit");
        if let Commit::Full(f) =
            lunix_iface::crypto::CommitCodec::open_commit(&*codec, info.seq, &b).expect("opens")
        {
            out.push((info.seq.0, f.index_packs));
        }
    }
    out
}

const LAZY_CUTS: u64 = 12;

/// Host B attaches an imported volume and writes (new chunks, rewrites of
/// imported chunks, copies of imported data) while its index is lazy, cutting
/// a FULL after every few writes (enough for `persist` to merge); host C
/// imports what B published and warms. F1: every FULL B cut names the runs
/// B had not fetched, strictly ascending; C's index then holds the entries of
/// those runs, and C reads what the guest wrote. B's publication is the
/// harness's (`Origin::publish_from`), as the origin's is.
fn lazy_writes(mode: lunix_format::CryptoMode, chunk: u32, seed: u64) {
    let label = format!("{mode:?}/{chunk}/seed {seed}");
    let cs = chunk as usize;
    let mut o = Origin::new(mode, chunk, CHUNKS);
    for s in 0..3 {
        o.step(seed * 10 + s + 1);
    }
    let dir = o.import();
    let (exp, pending, fulls, local_runs, b_store) = {
        let mut h = host_for(&o, &dir, "b");
        let at = attach_real(&mut h, &NoReconcilePoints)
            .unwrap_or_else(|e| panic!("{label}: attach: {e}"));
        let ix = h.engine_index();
        assert_eq!(ix.mode(), IndexMode::Lazy, "{label}: lazy at the attach");
        let pending = ix.pending_runs().expect("pending runs");
        assert!(!pending.is_empty(), "{label}: runs to fetch at the attach");
        let b_store = real::lock(&h.store).clone().expect("the engine's store");
        let before = CommitStore::list(&b_store)
            .expect("list commits")
            .iter()
            .map(|c| c.seq.0)
            .max()
            .expect("commits");
        let mut exp = o.oracle.clone();
        let imported: Vec<u64> = (0..CHUNKS)
            .filter(|c| {
                let a = usize::try_from(*c).expect("chunk") * cs;
                exp[a..a + cs].iter().any(|b| *b != 0)
            })
            .collect();
        assert!(!imported.is_empty(), "{label}: imported data");
        let mut rng = real::Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        let n_imported = u64::try_from(imported.len()).expect("count");
        let idx = |n: u64| usize::try_from(n).expect("index");
        {
            let mut g = real::lock(&h.run);
            let r = g.as_mut().expect("an engine is open");
            for i in 0..LAZY_CUTS {
                for k in 0..3u64 {
                    let (target, data) = match (i + k) % 3 {
                        // New data.
                        0 => (
                            rng.below(CHUNKS),
                            common::pattern(seed * 1000 + i * 10 + k + 500, cs),
                        ),
                        // A rewrite of an imported chunk.
                        1 => (
                            imported[idx(rng.below(n_imported))],
                            common::pattern(seed * 1000 + i * 10 + k + 700, cs),
                        ),
                        // A copy of imported data elsewhere.
                        _ => {
                            let from = idx(imported[idx(rng.below(n_imported))]);
                            (rng.below(CHUNKS), exp[from * cs..(from + 1) * cs].to_vec())
                        }
                    };
                    let off = target * u64::from(chunk);
                    let q = usize::from(k % 2 == 1);
                    assert!(
                        r.write(q, off, &data, false).is_ok(),
                        "{label}: write {i}/{k}"
                    );
                    let a = idx(target) * cs;
                    exp[a..a + cs].copy_from_slice(&data);
                }
                r.engine.commit_now(false).expect("a cut while lazy");
            }
            assert_eq!(
                r.read_all(),
                exp,
                "{label}: B reads what it wrote while lazy"
            );
        }
        assert_eq!(ix.mode(), IndexMode::Lazy, "{label}: still lazy");
        assert_eq!(
            ix.pending_runs().expect("pending runs"),
            pending,
            "{label}: nothing was fetched"
        );
        let local_runs = ix.runs().expect("runs").len() - pending.len();
        let fulls = fulls_above(&o, &b_store, before);
        h.give_up_lease();
        let lunix_sync::reconcile::Attached { publisher, .. } = at;
        publisher.shutdown();
        h.close();
        (exp, pending, fulls, local_runs, b_store)
    };
    assert!(fulls.len() >= 6, "{label}: B cut FULLs: {}", fulls.len());
    assert!(
        local_runs < LAZY_CUTS as usize,
        "{label}: persist merged B's runs: {local_runs} local runs after {LAZY_CUTS} cuts"
    );
    for (seq, packs) in &fulls {
        assert!(
            packs.windows(2).all(|w| w[0] < w[1]),
            "{label}: FULL {seq}: index_packs ascend strictly: {packs:?}"
        );
        for id in &pending {
            assert!(
                packs.contains(id),
                "{label}: FULL {seq} names the pending run {id:?}: {packs:?}"
            );
        }
    }
    o.publish_from(&b_store, &dir.join("index"));

    // Host C imports what B published, attaches, reads, warms.
    let at_dir = tempfile::tempdir().expect("tmp");
    let dir_c = fx::import_into(&o.w, at_dir.path());
    let mut c = host_for(&o, &dir_c, "c");
    let at = attach_real(&mut c, &NoReconcilePoints).unwrap_or_else(|e| panic!("{label}: C: {e}"));
    assert_eq!(
        c.engine_index().mode(),
        IndexMode::Lazy,
        "{label}: C is lazy"
    );
    assert_eq!(c.read_all(), exp, "{label}: C before the warm");
    let status = c.warm_to_end(&at.auth, WARM_LIMIT);
    assert!(done(&status), "{label}: C's warm ended {status:?}");
    let ix = c.engine_index();
    assert_eq!(ix.mode(), IndexMode::Complete, "{label}");
    assert_eq!(c.read_all(), exp, "{label}: C after the warm");
    let ext = o.w.crypto.extents().clone();
    let mut known = 0;
    for ch in exp.chunks(cs).filter(|c| c.iter().any(|b| *b != 0)) {
        let id = ext.chunk_id(lunix_format::ExtentKind::Data, ch);
        let hit = ix
            .get_for_dedup(&id)
            .expect("dedup lookup")
            .unwrap_or_else(|| panic!("{label}: a written chunk is in C's warmed index"));
        assert_eq!(hit.confirm, lunix_iface::index::Confirm::Hinted, "{label}");
        known += 1;
    }
    assert!(known > 0, "{label}");
    c.give_up_lease();
    c.close();
}

#[test]
fn import_lazy_writes_roundtrip() {
    for (mode, chunk) in cells() {
        for seed in 0..3 {
            lazy_writes(mode, chunk, seed);
        }
    }
}

// ------------------------------------------- a failure after the EPOCH landed

use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_sync::chain::ClaimError;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Next {
    /// The same directory, a new process.
    SameHost,
    /// A host whose directory was imported before the failed attach.
    SecondHost,
}

/// An attach that fails after its EPOCH is in the bucket and in the local
/// store (`epoch.after_local_write`, `epoch.after_floor`, or a refused
/// confirmation of the lease): the host gives the lease up, and the next
/// attach, from the same directory or from another host, converges: one EPOCH
/// per epoch in the bucket, a higher epoch, the next slot, the oracle, the
/// floor and `max_epoch` at the new EPOCH.
///
/// This harness approximates the engine's local store (a `MemStore` seeded
/// from the directory at each open): the EPOCH the claim installs, and the
/// floor and pins it raises, live in that store and do not reach the
/// directory. So the next attach finds the failed EPOCH only in the bucket and
/// adopts it (case (c)) from either directory; `chain_crash.rs` covers the
/// local-write points at the claim level, where the local copy is kept.
fn failed_attach_converges(point: &'static str, next: Next) {
    for (mode, chunk) in cells() {
        let label = format!("{mode:?}/{chunk}/{point}/{next:?}");
        let mut o = Origin::new(mode, chunk, CHUNKS);
        o.step(31);
        o.step(32);
        let dir = o.import();
        let other = tempfile::tempdir().expect("tmp");
        let dir_c = fx::import_into(&o.w, other.path());
        let top =
            |o: &Origin| u64::try_from(chain_from_bucket(&o.w).items.len()).expect("small") - 1;
        let t = top(&o);

        let mut h = host_for(&o, &dir, "b");
        let slot = h.auth_slot.clone();
        let hook = host::FnClaim(|name| {
            if point == "confirm" {
                if name == "epoch.after_local_write" {
                    let a = real::lock(&slot).clone().expect("the lease is taken");
                    a.note_commit_lost(AuthorityState::epoch(&a));
                }
                return Ok(());
            }
            if name == point {
                return Err(lunix_iface::Error::Refused { why: "injected" });
            }
            Ok(())
        });
        let err = attach_real_with(&mut h, &NoReconcilePoints, &hook).expect_err(&label);
        if point == "confirm" {
            assert!(
                matches!(err, ReconcileError::Fenced(FenceState::Fenced)),
                "{label}: {err:?}"
            );
        } else {
            assert!(
                matches!(err, ReconcileError::Claim(ClaimError::Injected(_))),
                "{label}: {err:?}"
            );
        }
        let failed = real::lock(&slot).clone().expect("the lease was taken");
        assert_eq!(
            AuthorityState::fence(&failed),
            FenceState::Fenced,
            "{label}: the lease was given up"
        );
        assert_eq!(top(&o), t + 1, "{label}: the EPOCH landed in the bucket");
        h.close();

        let mut r = match next {
            Next::SameHost => host_for(&o, &dir, "b2"),
            Next::SecondHost => host_for(&o, &dir_c, "c"),
        };
        if point == "confirm" {
            // A latched fence says a successor holds the lease, so the host
            // does not release it: the next attach waits for the deadline.
            r.inner.clock.advance(std::time::Duration::from_secs(300));
        }
        let at = attach_real(&mut r, &NoReconcilePoints)
            .unwrap_or_else(|e| panic!("{label}: the next attach: {e:?}"));
        assert_eq!(at.case, Case::Adopt, "{label}");
        assert_eq!(at.claimed.seq().0, t + 2, "{label}: the next slot");
        let epoch = AuthorityState::epoch(&at.auth).0;
        assert!(
            epoch > AuthorityState::epoch(&failed).0,
            "{label}: a higher epoch"
        );
        assert_eq!(r.read_all(), o.oracle, "{label}: the oracle");
        let codec = o.w.crypto.meta().clone();
        let mut per_epoch = std::collections::BTreeMap::new();
        for (i, it) in chain_from_bucket(&o.w).items.iter().enumerate() {
            let c = lunix_iface::crypto::CommitCodec::open_commit(
                &*codec,
                CommitSeq(u64::try_from(i).expect("small")),
                &it.bytes,
            )
            .expect("authentic");
            if c.common().kind == lunix_format::commit::CommitKind::Epoch {
                *per_epoch.entry(c.common().epoch.0).or_insert(0u32) += 1;
            }
        }
        assert!(per_epoch.contains_key(&epoch), "{label}: {per_epoch:?}");
        assert!(
            per_epoch.values().all(|n| *n == 1),
            "{label}: one EPOCH per epoch: {per_epoch:?}"
        );
        r.give_up_lease();
        r.close();
        drop(at);
        let store = real::lock(&r.store).clone().expect("the engine's store");
        let pins = lunix_iface::store::VolumeDir::local_pins(&store)
            .expect("pins")
            .expect("pins were stored");
        assert_eq!(pins.max_epoch, epoch, "{label}: max_epoch");
        assert_eq!(
            lunix_iface::store::VolumeDir::rollback_floor(&store)
                .expect("floor")
                .expect("a floor")
                .max_commit_seq,
            CommitSeq(t + 2),
            "{label}: the floor is at the new EPOCH"
        );
    }
}

#[test]
fn attach_after_a_failed_confirm_converges() {
    for point in ["epoch.after_local_write", "epoch.after_floor", "confirm"] {
        for next in [Next::SameHost, Next::SecondHost] {
            failed_attach_converges(point, next);
        }
    }
}

// ------------------------------------------------------------------ S2

use lunix_iface::clock::ManualClock;
use lunix_sync::lease::{AcquireMode, Acquirer, AttachFloor, LeaseConfig, MemLeaseOwn, Owner};

fn next_host_acquires(h: &real::Guarded<'_>, w: &fx::Bucket) {
    h.inner.clock.advance(std::time::Duration::from_secs(300));
    let a = Acquirer::new(
        h.inner.backend.clone(),
        w.crypto.meta().clone(),
        h.inner.clock.clone(),
        w.uuid(),
        Owner {
            host: "next".into(),
            cluster: String::new(),
        },
        LeaseConfig::default(),
    )
    .acquire(
        AttachFloor {
            chain_epoch: window(w).tip_epoch(),
            pins_max_epoch: 0,
        },
        AcquireMode::Normal,
        Arc::new(MemLeaseOwn::new()),
        &lease_common::TestAudit::default(),
    )
    .expect("a second host acquires without a steal once the deadline passed");
    a.stop_renewer();
    let _ = a.release();
}

/// S2 of the run E review: after `NotConverging`, `KeepStoreStale` and
/// `Fenced` the host has stopped the renewer and released the lease, and a
/// second host acquires without a steal once the deadline passes.
#[test]
fn attach_errors_give_up_the_lease() {
    use lunix_format::local::Tier;
    use lunix_iface::store::VolumeDir;
    for which in ["not converging", "keep store stale", "fenced"] {
        let w = fx::Bucket::new(lunix_format::CryptoMode::Plain, fx::CHUNK);
        let dir = match which {
            "fenced" => {
                fx::standard(&w);
                fx::import_into(&w, w.dir.path())
            }
            _ => fx::setup(&w, w.dir.path(), fx::Scene::StaleFull).dir,
        };
        if which == "keep store stale" {
            fx::seed_state(&w, &dir);
            let vol = build::open_volume(&w, &dir);
            let mut json = VolumeDir::volume_json(&vol).expect("volume.json");
            json.tier = Tier::Store;
            VolumeDir::store_volume_json(&vol, &json).expect("tier store");
        }
        let clock: Arc<ManualClock> = host::new_clock();
        let rival: Arc<std::sync::Mutex<Option<lunix_sync::lease::Authority>>> =
            Arc::new(std::sync::Mutex::new(None));
        let mut h = real::Guarded::new(host::DiskHost::new(&w, &dir, "first", clock));
        let wref = &w;
        match which {
            "not converging" => {
                h.inner.on_quiesce = Some(Box::new(move || {
                    let mut c = chain_from_bucket(wref);
                    c.epoch(2);
                    let at = c.items.len() as u64 - 1;
                    wref.put_commits(&c, [at]);
                    c.full(2, 0);
                    let at = c.items.len() as u64 - 1;
                    wref.put_commits(&c, [at]);
                }));
            }
            "fenced" => {
                // A rival steals the lease and writes its EPOCH in the slot
                // this host is about to claim.
                let (backend, clock) = (h.inner.backend.clone(), h.inner.clock.clone());
                let rival = rival.clone();
                h.inner.on_open = Some(Box::new(move || {
                    let a = Acquirer::new(
                        backend.clone(),
                        wref.crypto.meta().clone(),
                        clock.clone(),
                        wref.uuid(),
                        Owner {
                            host: "rival".into(),
                            cluster: String::new(),
                        },
                        LeaseConfig::default(),
                    )
                    .acquire(
                        AttachFloor {
                            chain_epoch: window(wref).tip_epoch(),
                            pins_max_epoch: 0,
                        },
                        AcquireMode::Steal,
                        Arc::new(MemLeaseOwn::new()),
                        &lease_common::TestAudit::default(),
                    )
                    .expect("the rival steals the lease");
                    let mut c = chain_from_bucket(wref);
                    c.epoch(lunix_iface::sync::AuthorityState::epoch(&a).0);
                    let at = c.items.len() as u64 - 1;
                    wref.put_commits(&c, [at]);
                    *real::lock(&rival) = Some(a);
                }));
            }
            _ => {}
        }
        let err = real::attach_guarded(&mut h, &NoReconcilePoints, false).expect_err(which);
        let ok = match which {
            "not converging" => matches!(err, ReconcileError::NotConverging { .. }),
            "keep store stale" => matches!(err, ReconcileError::KeepStoreStale),
            _ => matches!(err, ReconcileError::Fenced(_)),
        };
        assert!(ok, "{which}: {err}");
        let held = h.auth.clone().expect("the lease was taken at P2");
        if which != "fenced" {
            // A fenced claim latched the lease by itself; the other two leave
            // it running: giving it up is the host's duty.
            assert_ne!(
                lunix_iface::sync::AuthorityState::fence(&held),
                lunix_iface::sync::FenceState::Fenced,
                "{which}: the driver leaves the lease running (the host's duty)"
            );
        }
        h.give_up_lease();
        assert_eq!(
            lunix_iface::sync::AuthorityState::fence(&held),
            lunix_iface::sync::FenceState::Fenced,
            "{which}: given up"
        );
        if let Some(r) = real::lock(&rival).take() {
            r.stop_renewer();
        }
        next_host_acquires(&h, &w);
    }
    let _ = CommitSeq(0);
}

// ------------------------------------------------- destage over the real index

#[path = "../../lunix-destage/tests/common/mod.rs"]
mod dcommon;

use lunix_destage::{destage_cut, DestageDeps};
use lunix_format::{ChunkId, SegId};
use lunix_iface::index::{ChunkIndex, Confirm};
use lunix_iface::map::entry_hint;
use lunix_iface::store::SegmentFooters;
use lunix_index::LsmIndex;

/// The `LsmIndex` of a freshly imported volume after the warmer absorbed the
/// footer of `seg`: lazy, the entry a hint.
fn absorbed_lsm(r: &dcommon::Rig, seg: SegId, dir: &std::path::Path) -> LsmIndex {
    let ix = LsmIndex::open(dir, r.store.mem_ids(), lunix_format::IdLen::ThirtyTwo)
        .expect("open the index");
    ix.replace_pending(&[], &[seg]).expect("lazy");
    let fb = r.store.segment_footer(seg).expect("footer");
    assert!(
        ix.absorb(&[(seg, fb)]).expect("absorb") > 0,
        "entries written"
    );
    assert_eq!(ix.mode(), IndexMode::Lazy);
    ix
}

fn destage_over(
    r: &dcommon::Rig,
    cut: &lunix_iface::overlay::OverlayCut,
    index: &dyn ChunkIndex,
    store: &dyn lunix_iface::store::SegmentStore,
) -> Result<lunix_destage::DestageOutcome, lunix_destage::DestageError> {
    destage_cut(
        cut,
        &DestageDeps {
            journal: &r.journal,
            map: &r.map,
            index,
            segments: store,
            codec: &*r.codec,
            space: &*r.space,
            params: r.params,
            config: r.config,
        },
    )
}

/// Fable's run F review (NIT): the existing destage test uses the testkit
/// `MemIndex`. Here the index is the real `LsmIndex` and the destage path is
/// the real one: an absorbed (`Hinted`) entry naming a damaged extent must
/// never make destage drop a good new write in favour of the damaged copy,
/// and one naming a good extent is confirmed by a read and adopted.
#[test]
fn an_absorbed_hit_over_the_real_index_never_drops_a_good_write() {
    use dcommon::*;
    const CS: u32 = 16 << 10;
    let modes = codecs(CS);
    assert!(
        modes.len() >= 3,
        "the three real modes and more: {}",
        modes.len()
    );
    for (name, codec) in modes {
        for damaged in [true, false] {
            let label = format!("{name}, damaged extent: {damaged}");
            let mut c = RigConfig::new(CS, 16);
            c.codec = codec.clone();
            let r = Rig::new(c);
            let x = text_bytes(42, CS as usize);
            r.write_chunk(0, &x);
            let seg = r.run_cut(r.last_seq()).segments[0].seg;
            let hint = entry_hint(&r.snapshot()[&0]);
            let tmp = tempfile::tempdir().expect("tmp");
            let ix = absorbed_lsm(&r, seg, tmp.path());
            let id: ChunkId = r.id_of(&x);
            assert_eq!(
                ix.get_for_dedup(&id)
                    .expect("dedup")
                    .expect("a hit")
                    .confirm,
                Confirm::Hinted,
                "{label}: an absorbed entry is a hint, never Verified"
            );
            let t = TamperStore::new(r.store.clone());
            if damaged {
                let extent_len = r.codec.mode().extent_ovh() as usize + hint.clen as usize;
                *t.flip.lock().expect("flip") = Some((seg, extent_len - 1));
            }
            let extents = r.extent_count();
            r.write_chunk(5, &x);
            let cut = r.cut(r.last_seq());
            let out = destage_over(&r, &cut, &ix, &t).expect("destage");
            assert_eq!(
                t.reads(),
                1,
                "{label}: the hint was confirmed at the extent"
            );
            if damaged {
                assert_eq!(
                    out.stats.dedup_hits, 0,
                    "{label}: the damaged copy is not adopted"
                );
                assert_eq!(out.stats.dedup_rejected, 1, "{label}");
                assert_eq!(
                    out.stats.unique_stored, 1,
                    "{label}: the new write is stored"
                );
            } else {
                assert_eq!(out.stats.dedup_confirmed, 1, "{label}");
                assert_eq!(out.stats.dedup_hits, 1, "{label}");
            }
            r.finish(&cut, out);
            if damaged {
                assert_ne!(r.snapshot()[&5].seg, seg, "{label}: not the damaged copy");
            } else {
                assert_eq!(r.extent_count(), extents, "{label}: nothing stored twice");
            }
            assert_eq!(
                r.read_chunk(5),
                x,
                "{label}: a later read returns the write"
            );
            r.assert_equals(&r.model_at(r.last_seq()));
        }
    }
}
