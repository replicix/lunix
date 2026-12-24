//! M9 C8, step 4: the bulk copy on the real engine and the real collector's
//! mark. Objects go up in rounds on the bulk lane; what the bucket already has
//! is proved by content, never by size; the copy ends by the 64 MiB rule or
//! after eight rounds.

mod backendadd_common;
mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
#[path = "backendadd_common/flip.rs"]
mod flip;
mod lease_common;
#[path = "../../lunix-engine/tests/async_common/stack.rs"]
mod stack;

use std::sync::Arc;

use backendadd_common::*;
use bytes::Bytes;
use common::Running;
use flip::*;
use lease_common::floor;
use lunix_format::CryptoMode;
use lunix_iface::space::ThrottleState;
use lunix_iface::sync::{AuthorityState, FenceState};
use lunix_s3::{Backend, Lane};
use lunix_sync::backendadd::testsupport::{local_window, named_by_window, prove_existing};
use lunix_sync::backendadd::{AddError, IntentStore, MemIntentStore, Phase, Progress};
use lunix_sync::lease::{AcquireError, AcquireMode};
use lunix_sync::publish::{Local as LocalObj, LocalObjects, ObjRef};

fn bucket_bytes(backend: &Backend, rel: &str) -> Vec<u8> {
    let key = backend.volume_key(rel).expect("key");
    backend.get(&key, 1 << 30).expect("get").body.to_vec()
}

fn puts_of(l: &Local, rel: &str) -> usize {
    stack::BucketLog(&l.rig.env.bucket).applied(rel).len()
}

/// Every object the copy owes is on the bucket byte for byte, nothing else is
/// there, and each was PUT exactly once.
#[test]
fn add_copy_puts_the_live_set_and_the_named_objects_once_in_every_mode() {
    for mode in all_modes() {
        let (l, r) = Local::with_data(mode);
        let host = l.rig.host("a");
        let deps = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
        // A threshold no empty round reaches: round 1 uploads, round 2 finds nothing.
        let mut cfg = l.add_config();
        cfg.barrier_bytes = 1;
        let mut add = open_run(&l, cfg, deps.clone());
        let steps = run_copy(&mut add).expect("the copy");
        let Some(Progress::CopyDone {
            rounds, uploaded, ..
        }) = steps.last().copied()
        else {
            panic!("{mode:?}: {steps:?}");
        };
        assert!(
            rounds >= 2,
            "{mode:?}: a first round and a delta: {steps:?}"
        );
        assert_eq!(uploaded, 0, "{mode:?}: the last round found nothing new");
        let want = expected(&deps);
        assert!(
            want.len() >= 6,
            "{mode:?}: segments, packs and runs: {want:?}"
        );
        assert!(
            want.keys().any(|o| matches!(o, ObjRef::Segment(_)))
                && want.keys().any(|o| matches!(o, ObjRef::MapPack(_))),
            "{mode:?}"
        );
        let have = data_keys(&host.backend);
        assert_eq!(have, expected_keys(&deps), "{mode:?}: exactly the owed set");
        for (obj, len) in &want {
            let rel = obj.key().expect("key");
            let got = bucket_bytes(&host.backend, &rel);
            assert_eq!(got.len() as u64, *len, "{mode:?} {rel}");
            assert_eq!(
                got,
                local_bytes(&deps, *obj),
                "{mode:?} {rel}: byte for byte"
            );
            assert_eq!(puts_of(&l, &rel), 1, "{mode:?} {rel}: PUT once");
        }
        // The figures.
        let st = add.status();
        assert_eq!(st.copy_rounds, rounds);
        assert!(st.peak_held_bytes <= want.values().sum::<u64>());
        assert_eq!(l.points.count("copy.after_round"), rounds as u64);
        assert!(l.points.count("copy.after_object") >= want.len() as u64);
        let phase = add.intent().expect("intent").phase();
        assert!(matches!(phase, Phase::Copying { .. }), "{phase:?}");
        drop(add);
    }
}

/// D2 and S-8 meet the copy: the window starts at the chain floor of the tip
/// and the holds are what the first mark saw.
#[test]
fn add_copy_window_follows_the_chain_floor() {
    let (l, r) = Local::with_data(CryptoMode::Encrypted);
    let host = l.rig.host("a");
    let (mut add, intents) = session(&l, &r, &host);
    run_copy(&mut add).expect("the copy");
    let Some(Phase::Copying { window_lo }) = intents.load().expect("load").map(|i| i.phase())
    else {
        panic!("the intent is Copying");
    };
    let (_, floor) = lunix_sync::backendadd::testsupport::local_window(
        &*add_deps_commits(&l, &r, &host),
        &*l.codec(),
    )
    .expect("window");
    assert_eq!(window_lo, floor.0);
    assert_eq!(l.holds().window_lo(), floor.0);
    drop(add);
}

fn add_deps_commits(
    l: &Local,
    r: &Running,
    host: &lease_common::Host,
) -> Arc<dyn lunix_iface::store::CommitStore> {
    l.add_deps(r, Arc::new(MemIntentStore::new()), host, open_space())
        .ports
        .commits
}

/// Each round uploads only what the previous ones did not; with writes between
/// rounds the delta is new objects only.
#[test]
fn add_copy_second_round_uploads_only_the_delta() {
    let (l, mut r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    let mut cfg_bytes = 0u64;
    loop {
        match add.step().expect("step") {
            Progress::Copied { round: 1, uploaded } => {
                assert!(uploaded > 0, "the first round uploads the volume");
                cfg_bytes = uploaded;
                // The volume keeps writing between the rounds.
                write_and_cut(&mut r, 24, 8, 900);
            }
            Progress::Copied { round, uploaded } => {
                assert!(round >= 2);
                assert!(uploaded > 0 && uploaded < cfg_bytes * 2, "{uploaded}");
            }
            Progress::CopyDone { .. } => break,
            _ => {}
        }
    }
    // The new FULL's objects are on the bucket too, each PUT once.
    let deps = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
    assert_eq!(data_keys(&host.backend), expected_keys(&deps));
    for obj in expected(&deps).keys() {
        let rel = obj.key().expect("key");
        assert_eq!(puts_of(&l, &rel), 1, "{rel}");
    }
    drop(add);
}

/// The plan's number of rounds (the test does not read the constant it checks).
const PLAN_ROUNDS: u32 = 8;

/// The 8-round rule: with a threshold no round gets under and new data between
/// the rounds, the copy ends at the eighth, and says so.
#[test]
fn add_copy_ends_after_eight_rounds() {
    let (l, mut r) = Local::with_data(CryptoMode::Encrypted);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let deps = l.add_deps(&r, intents, &host, open_space());
    let mut cfg = l.add_config();
    cfg.barrier_bytes = 1;
    let mut add = open_run(&l, cfg, deps);
    let mut round = 0u32;
    let done = loop {
        match add.step().expect("step") {
            Progress::Copied { round: n, .. } => {
                round = n;
                assert!(n < PLAN_ROUNDS, "round {n} did not end the copy");
                write_and_cut(&mut r, (u64::from(n) % 6) * 8, 8, 5_000 + u64::from(n));
            }
            p @ Progress::CopyDone { .. } => break p,
            _ => {}
        }
    };
    assert_eq!(round, PLAN_ROUNDS - 1);
    assert_eq!(
        done,
        Progress::CopyDone {
            rounds: PLAN_ROUNDS,
            uploaded: add.status().last_round_bytes,
            at_limit: true,
        }
    );
    assert!(add.status().last_round_bytes >= 1);
    assert_eq!(add.status().copy_rounds, PLAN_ROUNDS);
    // It stays done: the next step is the barrier, not a ninth round.
    assert!(matches!(
        add.step_with(&l.eng(&r.engine)).expect("the barrier"),
        Progress::CommitsPut { .. }
    ));
    assert_eq!(add.status().copy_rounds, PLAN_ROUNDS);
    assert_eq!(l.points.count("copy.after_round"), u64::from(PLAN_ROUNDS));
    drop(add);
}

/// A restart finds every object on the bucket: HEAD, proof by content, no PUT.
#[test]
fn add_copy_resume_proves_what_is_there_and_puts_nothing() {
    let (mut l, r) = Local::with_data(CryptoMode::Encrypted);
    let host = l.rig.host("a");
    let (mut add, intents) = session(&l, &r, &host);
    l.points.kill_at("copy.after_round", 1);
    let err = run_copy(&mut add).expect_err("killed");
    assert!(matches!(err, AddError::Point(_)), "{err:?}");
    drop(add);
    let first = data_keys(&host.backend);
    assert!(!first.is_empty());
    let puts: Vec<usize> = first.keys().map(|k| puts_of(&l, k)).collect();
    assert!(puts.iter().all(|&n| n == 1));
    // The process is gone: the engine reopens from its images, the holds from
    // the intent's window.
    l.points.disarm();
    let Some(Phase::Copying { window_lo }) = intents.load().expect("load").map(|i| i.phase())
    else {
        panic!("the intent is Copying");
    };
    let pieces = r.stop();
    l.v.absorb(pieces, 1);
    l.rewire(false);
    l.window_lo = window_lo;
    let r = l.open();
    let deps = l.add_deps(&r, intents.clone(), &host, open_space());
    assert_eq!(deps.holds.window_lo(), window_lo);
    let mut add = open_run(&l, l.add_config(), deps);
    let steps = run_copy(&mut add).expect("the resumed copy");
    assert!(
        add.preflight_result().expect("step 0 ran").resumed,
        "the intent is adopted"
    );
    assert!(
        !add.found().expect("steps 1 and 2 ran").data.is_empty(),
        "the prefix rule returned what it found"
    );
    let Some(Progress::CopyDone { .. }) = steps.last() else {
        panic!("{steps:?}");
    };
    for (k, n) in first.keys().zip(puts) {
        assert_eq!(puts_of(&l, k), n, "{k}: found, proved, not PUT again");
    }
    drop(add);
}

/// M-4b: size alone proves nothing. A resume that finds an object of the local
/// size and other bytes refuses, and leaves it alone.
#[test]
fn add_refuses_prefix_with_same_size_foreign_object_on_resume() {
    for foreign_len_delta in [0i64, 1] {
        let (l, r) = Local::with_data(CryptoMode::Integrity);
        let host = l.rig.host("a");
        let (mut add, _intents) = session(&l, &r, &host);
        // A first process got as far as the Copying intent.
        while !matches!(add.step().expect("step"), Progress::Leased) {}
        add.slide_window(1).expect("the first round starts");
        drop(add);
        // An object of this volume's name and size, with another body.
        let deps = l.add_deps(&r, _intents.clone(), &host, open_space());
        let want = expected(&deps);
        let (obj, len) = want
            .iter()
            .find(|(o, _)| matches!(o, ObjRef::Segment(_)))
            .map(|(o, n)| (*o, *n))
            .expect("a segment");
        let rel = obj.key().expect("key");
        let n = usize::try_from(len as i64 + foreign_len_delta).expect("len");
        let key = host.backend.volume_key(&rel).expect("key");
        host.backend
            .put_create(&key, Bytes::from(vec![0xee; n]), Lane::Bulk)
            .expect("plant");
        // The restart.
        let mut add = open_run(&l, l.add_config(), deps);
        let err = run_copy(&mut add).expect_err("refused");
        match (foreign_len_delta, &err) {
            (0, AddError::ForeignObject { key }) => assert_eq!(key, &rel),
            (_, AddError::SizeMismatch { key, local, remote }) => {
                assert_eq!(key, &rel);
                assert_eq!((*local, *remote), (len, len + 1));
            }
            other => panic!("{other:?}"),
        }
        assert_eq!(
            bucket_bytes(&host.backend, &rel),
            vec![0xee; n],
            "the foreign object is untouched"
        );
        assert_eq!(puts_of(&l, &rel), 1, "only the planted PUT");
        drop(add);
    }
}

/// The proof of a large object reads its trailer and footer: a body that has
/// the local tail passes, one that differs in the tail is refused. (A synthetic
/// container: the real ones are 16 MiB.)
#[test]
fn prove_existing_compares_the_footer_and_trailer_of_a_large_object() {
    use lunix_format::segment::{ContainerKind, Trailer};
    use lunix_format::ObjId;
    let env = chain_common::Env::new();
    let id = ObjId::from_raw(7).expect("id");
    let footer_len = 300u32;
    let footer_off = (2u64 << 20) + 17;
    let mut body = vec![0x5a; (footer_off + u64::from(footer_len)) as usize];
    Trailer {
        footer_off,
        footer_len,
        extent_count: 4,
        object_id: id,
        container_kind: ContainerKind::Segment,
    }
    .encode(&mut body)
    .expect("trailer");
    let obj = ObjRef::Segment(id);
    let rel = obj.key().expect("key");
    let key = env.backend.volume_key(&rel).expect("key");
    env.backend
        .put_create(&key, Bytes::from(body.clone()), Lane::Bulk)
        .expect("put");
    let local = LocalObj::Bytes(Bytes::from(body.clone()));
    prove_existing(&env.backend, &key, obj, &local).expect("equal");
    // The same size, the footer differs.
    let mut other = body.clone();
    let at = (footer_off as usize) + 5;
    other[at] ^= 1;
    let local = LocalObj::Bytes(Bytes::from(other));
    let err = prove_existing(&env.backend, &key, obj, &local).expect_err("footer differs");
    assert!(matches!(err, AddError::ForeignObject { .. }), "{err:?}");
    // A local object whose trailer does not parse proves nothing.
    let mut broken = body.clone();
    let last = broken.len() - 1;
    broken[last] ^= 1;
    let err = prove_existing(
        &env.backend,
        &key,
        obj,
        &LocalObj::Bytes(Bytes::from(broken)),
    )
    .expect_err("a damaged local trailer");
    assert!(matches!(err, AddError::Local(_)), "{err:?}");
}

/// The local store with one run served as a file and one pack in memory, both
/// above the 32 MiB `Standard` upload bound.
struct Grown {
    inner: Arc<dyn LocalObjects>,
    run: ObjRef,
    run_file: std::path::PathBuf,
    pack: ObjRef,
    pack_body: Bytes,
}

const GROWN: u64 = 40 << 20;

impl LocalObjects for Grown {
    fn len(&self, obj: ObjRef) -> lunix_iface::Result<u64> {
        if obj == self.run || obj == self.pack {
            Ok(GROWN)
        } else {
            self.inner.len(obj)
        }
    }

    fn open(&self, obj: ObjRef) -> lunix_iface::Result<LocalObj> {
        if obj == self.run {
            Ok(LocalObj::File {
                path: self.run_file.clone(),
                len: GROWN,
            })
        } else if obj == self.pack {
            Ok(LocalObj::Bytes(self.pack_body.clone()))
        } else {
            self.inner.open(obj)
        }
    }
}

/// M17 c19: the offline copy of a volume with an index run (from a file) and a
/// map pack above 32 MiB.
#[test]
fn add_copy_puts_a_run_and_a_pack_above_32_mib() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let mut deps = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
    let want = expected(&deps);
    let run = *want
        .keys()
        .find(|o| matches!(o, ObjRef::IndexRun(_)))
        .expect("a live run");
    let pack = *want
        .keys()
        .find(|o| matches!(o, ObjRef::MapPack(_)))
        .expect("a live pack");
    let n = usize::try_from(GROWN).expect("fits");
    let body: Vec<u8> = (0..n)
        .map(|i| u8::try_from((i / 4093) % 251).expect("fits"))
        .collect();
    let dir = tempfile::tempdir().expect("tempdir");
    let run_file = dir.path().join("run.bin");
    std::fs::write(&run_file, &body).expect("write the run");
    deps.local = Arc::new(Grown {
        inner: deps.local.clone(),
        run,
        run_file,
        pack,
        pack_body: Bytes::from(body.clone()),
    });
    let mut cfg = l.add_config();
    cfg.barrier_bytes = 1;
    let mut add = open_run(&l, cfg, deps.clone());
    run_copy(&mut add).expect("the copy");
    for obj in [run, pack] {
        let got = bucket_bytes(&host.backend, &obj.key().expect("key"));
        assert!(got == body, "{obj:?}: byte for byte");
    }
    drop(add);
}

/// S-7: an object of the mark that is gone locally and that no window FULL
/// names is a re-mark: the round does not count as converged. One a window
/// FULL names is damage.
#[test]
fn add_copy_a_vanished_live_object_is_a_remark_and_a_vanished_named_one_is_damage() {
    use lunix_sync::backendadd::{LiveSet, LiveSetSource};
    struct WithGhost {
        inner: Arc<dyn LiveSetSource>,
        ghost: lunix_format::ObjId,
        on: std::sync::atomic::AtomicBool,
    }
    impl LiveSetSource for WithGhost {
        fn live_set(&self, with_pins: bool) -> lunix_iface::Result<LiveSet> {
            let mut s = self.inner.live_set(with_pins)?;
            if self.on.load(std::sync::atomic::Ordering::SeqCst) {
                s.segments.insert(self.ghost, 4096);
            }
            Ok(s)
        }
    }
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let mut deps = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
    let ghost = lunix_format::ObjId::from_raw(9_999).expect("id");
    let source = Arc::new(WithGhost {
        inner: deps.live.clone(),
        ghost,
        on: std::sync::atomic::AtomicBool::new(true),
    });
    deps.live = source.clone();
    let mut cfg = l.add_config();
    cfg.barrier_bytes = u64::MAX;
    let mut add = open_run(&l, cfg, deps);
    // Round 1 uploads everything and meets the ghost: not converged although
    // it is under the threshold.
    let p = loop {
        let p = add.step().expect("step");
        if !matches!(
            p,
            Progress::Preflighted { .. } | Progress::BucketReady | Progress::Leased
        ) {
            break p;
        }
    };
    assert!(matches!(p, Progress::Copied { round: 1, .. }), "{p:?}");
    // The mark is right again: the next round converges.
    source.on.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(matches!(
        add.step().expect("round 2"),
        Progress::CopyDone { rounds: 2, .. }
    ));
    drop(add);

    // A segment a retained FULL names, deleted from the store: damage.
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    let deps = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
    let (tip, floor) = local_window(&*deps.ports.commits, &*deps.ports.codec).expect("the window");
    let named =
        named_by_window(&*deps.ports.commits, &*deps.ports.codec, floor, tip).expect("named");
    let seg = named
        .iter()
        .find_map(|o| match o {
            ObjRef::Segment(s) => Some(*s),
            _ => None,
        })
        .expect("a named segment");
    lunix_iface::store::SegmentStore::delete(&r.store, seg).expect("delete the segment");
    let err = run_copy(&mut add).expect_err("damage");
    assert!(
        matches!(err, AddError::LocalObjectMissing { .. }),
        "{err:?}"
    );
    drop(add);
}

/// Review 28 M3: an object that no window FULL names and that vanishes between
/// the `len` and the `open` (a collector or a compaction took it) is a
/// re-mark, not local damage; one a window FULL names is damage even then.
#[test]
fn add_copy_an_object_that_vanishes_between_len_and_open_is_a_remark() {
    use lunix_sync::backendadd::{LiveSet, LiveSetSource};
    use lunix_sync::publish::LocalObjects;
    struct WithGhost(Arc<dyn LiveSetSource>, lunix_format::ObjId);
    impl LiveSetSource for WithGhost {
        fn live_set(&self, with_pins: bool) -> lunix_iface::Result<LiveSet> {
            let mut s = self.0.live_set(with_pins)?;
            s.segments.insert(self.1, 4096);
            Ok(s)
        }
    }
    /// `len` answers for `victim`, `open` says it is gone.
    struct Vanishing {
        inner: Arc<dyn LocalObjects>,
        victim: ObjRef,
        opens: std::sync::atomic::AtomicU32,
    }
    impl LocalObjects for Vanishing {
        fn len(&self, obj: ObjRef) -> lunix_iface::Result<u64> {
            if obj == self.victim {
                return Ok(4096);
            }
            self.inner.len(obj)
        }
        fn open(&self, obj: ObjRef) -> lunix_iface::Result<LocalObj> {
            if obj == self.victim {
                self.opens.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                return Err(lunix_iface::Error::NotFound { what: "segment" });
            }
            self.inner.open(obj)
        }
    }
    // Unnamed: a re-mark.
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let mut deps = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
    let ghost = lunix_format::ObjId::from_raw(9_999).expect("id");
    deps.live = Arc::new(WithGhost(deps.live.clone(), ghost));
    let vanishing = Arc::new(Vanishing {
        inner: deps.local.clone(),
        victim: ObjRef::Segment(ghost),
        opens: std::sync::atomic::AtomicU32::new(0),
    });
    deps.local = vanishing.clone();
    let mut cfg = l.add_config();
    cfg.barrier_bytes = u64::MAX;
    let mut add = open_run(&l, cfg, deps);
    let p = loop {
        let p = add.step().expect("a vanished unnamed object is no error");
        if !matches!(
            p,
            Progress::Preflighted { .. } | Progress::BucketReady | Progress::Leased
        ) {
            break p;
        }
    };
    assert!(matches!(p, Progress::Copied { round: 1, .. }), "{p:?}");
    assert!(
        vanishing.opens.load(std::sync::atomic::Ordering::SeqCst) >= 1,
        "the object passed `len` and met the missing `open`"
    );
    drop(add);

    // Named by a window FULL: damage.
    let (l, r) = Local::with_data(CryptoMode::Plain);
    let host = l.rig.host("a");
    let mut deps = l.add_deps(&r, Arc::new(MemIntentStore::new()), &host, open_space());
    let (tip, floor) = local_window(&*deps.ports.commits, &*deps.ports.codec).expect("the window");
    let named =
        named_by_window(&*deps.ports.commits, &*deps.ports.codec, floor, tip).expect("named");
    let victim = *named
        .iter()
        .find(|o| matches!(o, ObjRef::Segment(_)))
        .expect("a named segment");
    deps.local = Arc::new(Vanishing {
        inner: deps.local.clone(),
        victim,
        opens: std::sync::atomic::AtomicU32::new(0),
    });
    let mut add = open_run(&l, l.add_config(), deps);
    let err = run_copy(&mut add).expect_err("damage");
    assert!(
        matches!(err, AddError::LocalObjectMissing { .. }),
        "{err:?}"
    );
}

/// The lease is checked before anything is sent: a thief's lease stops the
/// round typed, with no object on the bucket.
#[test]
fn add_copy_stops_typed_when_the_lease_was_stolen() {
    let (l, r) = Local::with_data(CryptoMode::Encrypted);
    let host = l.rig.host("a");
    let (mut add, _) = session(&l, &r, &host);
    while !matches!(add.step().expect("step"), Progress::Leased) {}
    let a = add.authority().expect("lease").clone();
    l.pumped(|| a.stop_renewer());
    let thief = l.rig.host("b");
    let theirs = l
        .rig
        .acquirer(&thief)
        .acquire(
            floor(0, 0),
            AcquireMode::Steal,
            thief.own.clone(),
            &thief.audit,
        )
        .expect("steal");
    let _ = a.renew_once();
    assert_eq!(a.fence(), FenceState::Fenced);
    let err = add.step().expect_err("fenced");
    assert!(
        matches!(err, AddError::Lease(AcquireError::LeaseHeld { .. })),
        "{err:?}"
    );
    assert!(data_keys(&host.backend).is_empty(), "nothing was sent");
    l.pumped(|| theirs.stop_renewer());
}

/// S-10 in the round: a gate that left `Open` ends the add before a byte moves.
#[test]
fn add_copy_aborts_a_round_when_space_leaves_open() {
    let (l, r) = Local::with_data(CryptoMode::Integrity);
    let host = l.rig.host("a");
    let intents = Arc::new(MemIntentStore::new());
    let space = open_space();
    let deps = l.add_deps(&r, intents.clone(), &host, space.clone());
    let mut add = open_run(&l, l.add_config(), deps);
    while !matches!(add.step().expect("step"), Progress::Leased) {}
    space.set_throttle_state(ThrottleState::Stop);
    let a = add.authority().expect("lease").clone();
    let err = l.pumped(|| add.step()).expect_err("not open");
    assert!(matches!(err, AddError::SpaceNotOpen { .. }), "{err:?}");
    assert_eq!(
        intents.load().expect("load").expect("intent").phase(),
        Phase::Aborted
    );
    assert_eq!(a.fence(), FenceState::Fenced, "the lease was released");
    assert!(data_keys(&host.backend).is_empty());
}
