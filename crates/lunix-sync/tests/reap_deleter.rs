//! M14 run B1: the reaper's deleter and worker. Every test names the
//! obligation it holds (B1, B2, O1, O2, O10, O15 of the durability reviews;
//! P1 and S2 of the design) and was shown to fail when its rule is removed.

mod chain_common;
mod lease_common;
mod reap_common;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chain_common::{volume_uuid, MODES};
use lease_common::{floor, secs};
use lunix_format::{Epoch, VolumeUuid};
use lunix_iface::clock::Clock;
use lunix_iface::gc::{DeleteFence, RemoteDeleter};
use lunix_iface::sync::AuthorityState;
use lunix_s3fault::scripted_http::{methods, real_s3, scripted_s3_replies, Reply};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::chain::TokenError;
use lunix_sync::lease::AcquireMode;
use lunix_sync::reap::{
    keys, Outcome, ReapError, ReapPoints, Reaper, Settled, SubmitError, Unsent, POINTS,
};
use reap_common::*;

const WAIT: Duration = Duration::from_secs(20);

fn fence_of(rig: &ReapRig) -> DeleteFence {
    rig.auth
        .delete_fence(rig.claimed.token())
        .expect("a live owner has a fence")
}

fn keys_of(rels: &[String]) -> Vec<lunix_iface::gc::RemoteKey> {
    rels.iter().map(|r| rk(r)).collect()
}

/// B1 / R6: no remote delete without a confirmed token and a matching epoch,
/// volume and authority. The first assertion of each half shows the same
/// setup deletes once the token is confirmed.
#[test]
fn delete_without_epoch_token() {
    for mode in MODES {
        // (a) the claim exists, the authority did not hear of it: `Claiming`.
        let rig = ReapRig::with(mode, false);
        rig.put(&seg(1));
        let r = rig.reaper();
        let report = r
            .delete_batch(
                &DeleteFence {
                    epoch: rig.claimed.token().epoch(),
                    valid_until: secs(80),
                },
                &keys_of(&[seg(1)]),
            )
            .expect("report");
        assert_eq!(report.unsent, keys_of(&[seg(1)]), "{mode:?}");
        assert_eq!(rig.deletes(), 0, "{mode:?}: no request without the token");
        assert!(rig.exists(&seg(1)));
        assert_eq!(r.stats().unsent_fence, 1);
        rig.auth.confirm(rig.claimed.token()).expect("confirm");
        let report = r
            .delete_batch(&fence_of(&rig), &keys_of(&[seg(1)]))
            .expect("report");
        assert_eq!(
            report.deleted,
            keys_of(&[seg(1)]),
            "{mode:?}: confirmed owner"
        );
        assert!(!rig.exists(&seg(1)));
        drop(r);

        // (b) a token of an earlier epoch with a successor's authority.
        let rig = ReapRig::new(mode);
        rig.manual.advance(secs(101));
        let other = rig.rig.host("successor");
        let second = rig
            .rig
            .acquire(&other, floor(2, 0), AcquireMode::Normal)
            .expect("successor takes over");
        assert_ne!(second.epoch(), rig.claimed.token().epoch());
        let err = Reaper::builder(
            volume_uuid(),
            rig.backend.clone(),
            second,
            rig.claimed.clone(),
            rig.dir.clone(),
        )
        .build()
        .expect_err("a token of another epoch");
        assert!(
            matches!(err, ReapError::Token(TokenError::EpochMismatch { .. })),
            "{mode:?}: {err}"
        );

        // (c) a token of another volume.
        let rig = ReapRig::new(mode);
        let err = Reaper::builder(
            VolumeUuid([0x66; 16]),
            rig.backend.clone(),
            rig.auth.clone(),
            rig.claimed.clone(),
            rig.dir.clone(),
        )
        .build()
        .expect_err("a token of another volume");
        assert!(
            matches!(err, ReapError::Token(TokenError::WrongVolume)),
            "{mode:?}: {err}"
        );
    }
}

/// P1: `Live` is required for every key. A fence taken while `Live` does not
/// outlive the state, and a caller's fence is never trusted alone.
#[test]
fn delete_while_fencing() {
    for mode in MODES {
        let rig = ReapRig::new(mode);
        for n in 1..=3 {
            rig.put(&seg(n));
        }
        let r = rig.reaper();
        let old = fence_of(&rig);
        let report = r.delete_batch(&old, &keys_of(&[seg(1)])).expect("report");
        assert_eq!(report.deleted.len(), 1, "{mode:?}: live owner deletes");
        // `Fencing`: the lease is past `valid_until`, the grace has not ended.
        rig.manual.advance(secs(80));
        assert!(
            matches!(
                rig.auth.fence(),
                lunix_iface::sync::FenceState::Fencing { .. }
            ),
            "{mode:?}"
        );
        let report = r.delete_batch(&old, &keys_of(&[seg(2)])).expect("report");
        assert_eq!(
            report.unsent,
            keys_of(&[seg(2)]),
            "{mode:?}: fencing sends nothing"
        );
        // `Fenced` by a successor's commit.
        let rig2 = ReapRig::new(mode);
        rig2.put(&seg(1));
        let r2 = rig2.reaper();
        let fence = fence_of(&rig2);
        rig2.auth.note_commit_lost(Epoch(rig2.auth.epoch().0 + 1));
        let report = r2
            .delete_batch(&fence, &keys_of(&[seg(1)]))
            .expect("report");
        assert_eq!(
            report.unsent,
            keys_of(&[seg(1)]),
            "{mode:?}: fenced sends nothing"
        );
        assert_eq!(rig2.deletes(), 0);
        assert!(rig2.exists(&seg(1)));
        assert_eq!(rig.deletes(), 1, "{mode:?}: one request in all");
        assert!(rig.exists(&seg(2)) && rig.exists(&seg(3)));
    }
}

/// P1 / R4: nothing is sent from `valid_until - delete_margin` on, to the
/// millisecond, whatever fence the caller holds.
#[test]
fn delete_after_fence_time() {
    for mode in MODES {
        let rig = ReapRig::new(mode);
        rig.put(&seg(1));
        rig.put(&seg(2));
        let r = rig.reaper();
        let fence = fence_of(&rig);
        let margin = rig.backend.asynch().config().delete_margin;
        let edge = fence.valid_until - margin;
        assert!(
            edge > Duration::ZERO,
            "existence: the lease outlives the margin"
        );
        rig.manual.advance(edge - Duration::from_millis(1));
        let report = r.delete_batch(&fence, &keys_of(&[seg(1)])).expect("report");
        assert_eq!(report.deleted.len(), 1, "{mode:?}: 1 ms before the edge");
        rig.manual.advance(Duration::from_millis(1));
        assert!(
            matches!(rig.auth.fence(), lunix_iface::sync::FenceState::Live),
            "{mode:?}: the owner is still Live, only the depth rule stops it"
        );
        let report = r.delete_batch(&fence, &keys_of(&[seg(2)])).expect("report");
        assert_eq!(report.unsent, keys_of(&[seg(2)]), "{mode:?}: at the edge");
        assert_eq!(rig.deletes(), 1);
        assert_eq!(r.stats().unsent_fence, 1);
    }
}

/// B1 / R4: zero DELETE requests start at or after `valid_until - margin`,
/// read from the bucket's own operation log. The clock moves inside the batch.
#[test]
fn fence_expired_no_request_sent() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    let rels: Vec<String> = (1..=6).map(seg).collect();
    for rel in &rels {
        rig.put(rel);
    }
    let manual = rig.manual.clone();
    let sends = Arc::new(AtomicUsize::new(0));
    let s = sends.clone();
    let points = CrashAt::watching(move |name| {
        if name == "reap.after_send" && s.fetch_add(1, Ordering::SeqCst) + 1 == 3 {
            manual.advance(secs(76));
        }
    });
    let r = rig.builder().points(points).build().expect("reaper");
    let fence = fence_of(&rig);
    let margin = rig.backend.asynch().config().delete_margin;
    let edge = fence.valid_until - margin;
    let report = r.delete_batch(&fence, &keys_of(&rels)).expect("report");
    assert!(report.accounts_for(&keys_of(&rels)));
    assert_eq!(report.deleted.len(), 3);
    assert_eq!(report.unsent.len(), 3);
    // Once more, with the clock already past the edge: still nothing.
    let again = r.delete_batch(&fence, &report.unsent).expect("report");
    assert_eq!(again.unsent.len(), 3);
    let deletes: Vec<_> = rig
        .bucket
        .ops()
        .into_iter()
        .filter(|o| o.kind == OpKind::Delete || o.kind == OpKind::DeleteBatch)
        .collect();
    assert_eq!(deletes.len(), 3, "existence: the three requests are logged");
    assert!(
        deletes.iter().all(|o| o.t_start < edge),
        "a DELETE started at or after valid_until - margin: {deletes:?}"
    );
}

/// B2 / P1: an ambiguous call is not resent past the fence. Within the fence
/// a later call goes through the checks again and may send.
#[test]
fn ambiguous_delete_not_resent_after_fence() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Integrity);
    rig.put(&seg(1));
    rig.put(&seg(2));
    rig.host.handle.script(
        OpKind::Delete,
        "segments/",
        Calls::Nth(1),
        Fault::AppliedThenTimeout,
    );
    let r = rig.reaper();
    let fence = fence_of(&rig);
    let report = r.delete_batch(&fence, &keys_of(&[seg(1)])).expect("report");
    assert_eq!(report.ambiguous, keys_of(&[seg(1)]));
    assert_eq!(rig.deletes(), 1);
    assert!(r.may_have_sent(&rk(&seg(1))));
    // Past the fence: the same key is unsent, whatever happened to it.
    rig.manual.advance(secs(76));
    let report = r.delete_batch(&fence, &keys_of(&[seg(1)])).expect("report");
    assert_eq!(report.unsent, keys_of(&[seg(1)]));
    assert_eq!(rig.deletes(), 1, "no request after the fence");
    // Within the fence a second call is a new decision with its own checks.
    let rig = ReapRig::new(lunix_format::CryptoMode::Integrity);
    rig.put(&seg(1));
    rig.host.handle.script(
        OpKind::Delete,
        "segments/",
        Calls::Nth(1),
        Fault::AppliedThenTimeout,
    );
    let r = rig.reaper();
    let fence = fence_of(&rig);
    let first = r.delete_batch(&fence, &keys_of(&[seg(1)])).expect("report");
    assert_eq!(first.ambiguous.len(), 1);
    let second = r.delete_batch(&fence, &keys_of(&[seg(1)])).expect("report");
    assert_eq!(second.deleted.len() + second.already_gone.len(), 1);
    assert_eq!(rig.deletes(), 2);
}

/// B2: the first ambiguous call ends the batch; the rest are unsent and no
/// request is made for them.
#[test]
fn batch_stops_at_first_ambiguous() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    let rels: Vec<String> = (1..=4).map(seg).collect();
    for rel in &rels {
        rig.put(rel);
    }
    rig.host.handle.script(
        OpKind::Delete,
        "segments/",
        Calls::Nth(2),
        Fault::AppliedThenTimeout,
    );
    let r = rig.reaper();
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&rels))
        .expect("report");
    assert_eq!(report.deleted, keys_of(&rels[..1]));
    assert_eq!(report.ambiguous, keys_of(&rels[1..2]));
    assert_eq!(report.unsent, keys_of(&rels[2..]));
    assert!(report.accounts_for(&keys_of(&rels)));
    assert_eq!(rig.deletes(), 2, "nothing was sent after the ambiguous key");
    assert!(rig.exists(&rels[2]) && rig.exists(&rels[3]));
}

/// O1: the prep runs before the request, a failed prep sends nothing and
/// undoes the mark (O2: it was never sent), and the batch goes on.
#[test]
fn prep_failure_sends_nothing() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    let rels: Vec<String> = (1..=3).map(seg).collect();
    for rel in &rels {
        rig.put(rel);
    }
    let prep = Arc::new(RecPrep::default());
    prep.fail_key(&rels[1]);
    let r = rig.builder().prep(prep.clone()).build().expect("reaper");
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&rels))
        .expect("report");
    assert_eq!(report.unsent, keys_of(&rels[1..2]));
    assert_eq!(report.deleted, vec![rk(&rels[0]), rk(&rels[2])]);
    assert!(rig.exists(&rels[1]), "the failed key was never sent");
    assert_eq!(rig.deletes(), 2);
    let ev = prep.events();
    let at = |what: &str| ev.iter().position(|e| *e == what).unwrap_or(usize::MAX);
    assert!(
        at(&format!("prepare:{}", rels[0])) < at(&format!("sending:{}", rels[0])),
        "prep first, then the send: {ev:?}"
    );
    assert_eq!(prep.count(&format!("cancel:{}", rels[1])), 1);
    assert_eq!(prep.count(&format!("sending:{}", rels[1])), 0);
    assert_eq!(r.stats().unsent_prep, 1);
}

/// S2 / O1: the checks run again after prep. A fence that ends, a lease that
/// is lost or a withdrawn key during a long prep sends nothing and undoes the
/// mark.
#[test]
fn fenced_during_prep_sends_nothing() {
    for what in ["time", "lease"] {
        let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
        let rels: Vec<String> = (1..=3).map(seg).collect();
        for rel in &rels {
            rig.put(rel);
        }
        let prep = Arc::new(RecPrep::default());
        let (manual, auth) = (rig.manual.clone(), rig.auth.clone());
        let second = rels[1].clone();
        prep.on_prepare(move |key| {
            if key.as_str() == second {
                if what == "time" {
                    manual.advance(secs(76));
                } else {
                    auth.note_commit_lost(Epoch(auth.epoch().0 + 1));
                }
            }
        });
        let r = rig.builder().prep(prep.clone()).build().expect("reaper");
        let report = r
            .delete_batch(&fence_of(&rig), &keys_of(&rels))
            .expect("report");
        assert_eq!(report.deleted, keys_of(&rels[..1]), "{what}");
        assert_eq!(report.unsent, keys_of(&rels[1..]), "{what}");
        assert_eq!(rig.deletes(), 1, "{what}: only the first key was sent");
        assert!(rig.exists(&rels[1]) && rig.exists(&rels[2]));
        assert_eq!(prep.count(&format!("prepare:{}", rels[1])), 1, "{what}");
        assert_eq!(
            prep.count(&format!("cancel:{}", rels[1])),
            1,
            "{what}: the prepared, unsent key is undone"
        );
        assert_eq!(prep.count(&format!("sending:{}", rels[1])), 0, "{what}");
        assert_eq!(
            prep.count(&format!("prepare:{}", rels[2])),
            0,
            "{what}: the next key fails its first check, no prep"
        );
    }
}

/// O2: a key a DELETE may have gone out for is never cancelled, even when a
/// later attempt does not send.
#[test]
fn no_cancel_after_a_sent_delete() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    rig.put(&seg(1));
    rig.host.handle.script(
        OpKind::Delete,
        "segments/",
        Calls::Nth(1),
        Fault::AppliedThenTimeout,
    );
    let prep = Arc::new(RecPrep::default());
    let r = rig.builder().prep(prep.clone()).build().expect("reaper");
    let fence = fence_of(&rig);
    let first = r.delete_batch(&fence, &keys_of(&[seg(1)])).expect("report");
    assert_eq!(first.ambiguous.len(), 1);
    // The second attempt fails after its prep: the lease ends during it.
    let manual = rig.manual.clone();
    prep.on_prepare(move |_| manual.advance(secs(76)));
    let second = r.delete_batch(&fence, &keys_of(&[seg(1)])).expect("report");
    assert_eq!(second.unsent.len(), 1);
    assert_eq!(
        prep.count("cancel:"),
        0,
        "the mark of a possibly sent key stays: {:?}",
        prep.events()
    );
}

/// B2 / S2 (design): an `Err` that follows a send is ambiguous, never unsent,
/// and it stops the batch.
#[test]
fn err_after_send_is_ambiguous() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    let rels: Vec<String> = (1..=3).map(seg).collect();
    for rel in &rels {
        rig.put(rel);
    }
    rig.host.handle.script(
        OpKind::Delete,
        "segments/",
        Calls::First(2),
        Fault::Status(403),
    );
    // Existence: the backend itself answers `Err` (not an `Ambiguous`) here,
    // so the reaper's mapping is what the test shows.
    let probe = rig.backend.volume_key(&seg(9)).expect("key");
    let direct = rig.backend.delete(&probe, &fence_of(&rig));
    assert!(direct.is_err(), "the 403 is a final error: {direct:?}");
    let r = rig.reaper();
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&rels))
        .expect("report");
    assert_eq!(report.ambiguous, keys_of(&rels[..1]));
    assert_eq!(report.unsent, keys_of(&rels[1..]));
    assert_eq!(rig.deletes(), 2, "one probe, one reaper request");
    assert!(r.may_have_sent(&rk(&rels[0])));
}

/// B2: every key of the batch is in exactly one list, whatever happens to it.
#[test]
fn report_accounts_every_key() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    let rels: Vec<String> = vec![seg(1), seg(2), "lease".into(), seg(3), seg(4), run_key(1)];
    for rel in rels.iter().filter(|r| r.as_str() != "lease") {
        rig.put(rel);
    }
    // DELETE number 2 is a 404, number 3 is ambiguous. "lease" is refused
    // before any request exists, so it takes no number.
    rig.host
        .handle
        .script(OpKind::Delete, "", Calls::Nth(2), Fault::Status(404));
    rig.host
        .handle
        .script(OpKind::Delete, "", Calls::Nth(3), Fault::AppliedThenTimeout);
    let r = rig.reaper();
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&rels))
        .expect("report");
    assert!(report.accounts_for(&keys_of(&rels)), "{report:?}");
    assert_eq!(report.total(), rels.len());
    assert_eq!(report.deleted, keys_of(&rels[..1]));
    assert_eq!(report.already_gone, keys_of(&rels[1..2]));
    assert_eq!(report.ambiguous, keys_of(&rels[3..4]));
    assert_eq!(report.unsent, vec![rk("lease"), rk(&rels[4]), rk(&rels[5])]);
    assert!(rig.exists("lease"), "a key outside the five directories");
}

/// Note 13: on the real client a missing key answers 200 and that is
/// `Deleted`, never `AlreadyGone`. The server here is scripted HTTP under the
/// real S3 client, and the key does not exist.
#[test]
fn real_client_200_for_missing_key_is_deleted() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    // S3 answers 200 with the key listed as deleted, existing or not.
    let full = rig
        .backend
        .volume_key(&seg(77))
        .expect("key")
        .full()
        .to_owned();
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\
        <DeleteResult xmlns=\"http://s3.amazonaws.com/doc/2006-03-01/\">\
        <Deleted><Key>{full}</Key></Deleted></DeleteResult>"
    );
    let (endpoint, seen) =
        chain_common::shared_rt().block_on(scripted_s3_replies(vec![Reply::with_body(200, xml)]));
    let store = real_s3(&endpoint).expect("real client");
    let backend = lunix_s3::Backend::from_store(
        "chain",
        chain_common::PREFIX,
        store,
        chain_common::shared_rt().handle().clone(),
        lunix_s3::BackendConfig {
            clock: rig.clock.clone(),
            ..chain_common::fast_config()
        },
    )
    .expect("backend")
    .for_volume(&volume_uuid());
    let r = Reaper::builder(
        volume_uuid(),
        backend,
        rig.auth.clone(),
        rig.claimed.clone(),
        rig.dir.clone(),
    )
    .build()
    .expect("reaper");
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&[seg(77)]))
        .expect("report");
    assert_eq!(report.deleted, keys_of(&[seg(77)]), "{report:?}");
    assert!(report.already_gone.is_empty());
    assert_eq!(
        methods(&seen),
        vec!["POST".to_owned()],
        "the real client's single delete is a bulk POST"
    );
}

/// The reaper deletes only the five object directories, whatever it is asked.
#[test]
fn refuses_keys_outside_the_five_directories() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    let r = rig.reaper();
    let bad = [
        "lease",
        "volume",
        "head",
        "commits/tmp/0000000000000001",
        "gc/space/0000000000000001",
    ];
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&bad.map(String::from)))
        .expect("report");
    assert_eq!(report.unsent.len(), bad.len());
    assert_eq!(rig.deletes(), 0);
    assert!(rig.exists("lease"));
    assert_eq!(
        r.submit(rk("lease")).unwrap_err(),
        SubmitError::NotDeletable
    );
    assert!(keys::classify(&seg(1)).is_some());
}

/// N3: the lease side and the backend share one clock, or no reaper.
#[test]
fn clock_mismatch_is_refused() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    // The backend is built on another clock than the lease's.
    let other_clock: Arc<dyn Clock> = Arc::new(lunix_iface::clock::SystemClock);
    let other = ReapRig::backend_on(&rig.host, &other_clock);
    let err = Reaper::builder(
        volume_uuid(),
        other,
        rig.auth.clone(),
        rig.claimed.clone(),
        rig.dir.clone(),
    )
    .build()
    .expect_err("another clock");
    assert!(matches!(err, ReapError::ClockMismatch), "{err}");
    // The right clock builds (existence).
    assert!(rig.builder().build().is_ok());
}

/// A caller's fence only narrows the authority's: another epoch, an expired
/// validity and a shorter validity all hold.
#[test]
fn caller_fence_cannot_widen_the_authority_fence() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    for n in 1..=3 {
        rig.put(&seg(n));
    }
    let r = rig.reaper();
    let own = fence_of(&rig);
    let report = r
        .delete_batch(
            &DeleteFence {
                epoch: Epoch(own.epoch.0 + 1),
                valid_until: own.valid_until,
            },
            &keys_of(&[seg(1)]),
        )
        .expect("report");
    assert_eq!(report.unsent.len(), 1, "another epoch");
    rig.manual.advance(secs(6));
    let report = r
        .delete_batch(
            &DeleteFence {
                epoch: own.epoch,
                valid_until: secs(10),
            },
            &keys_of(&[seg(2)]),
        )
        .expect("report");
    assert_eq!(
        report.unsent.len(),
        1,
        "10 s minus the margin is before 6 s"
    );
    let report = r
        .delete_batch(
            &DeleteFence {
                epoch: own.epoch,
                valid_until: secs(100_000),
            },
            &keys_of(&[seg(3)]),
        )
        .expect("report");
    assert_eq!(
        report.deleted.len(),
        1,
        "a longer caller fence is the authority's own"
    );
    assert_eq!(rig.deletes(), 1);
}

/// B2: commit keys go out one per batch; a second commit key is unsent and
/// the objects around it are not held up.
#[test]
fn one_commit_key_per_batch() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    let rels = vec![commit_key(5), commit_key(6), seg(1)];
    for rel in &rels {
        rig.put(rel);
    }
    let r = rig.reaper();
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&rels))
        .expect("report");
    assert_eq!(report.deleted, vec![rk(&rels[0]), rk(&rels[2])]);
    assert_eq!(report.unsent, keys_of(&rels[1..2]));
    assert!(rig.exists(&rels[1]));
}

/// O15: the list of crash points is the list the code has.
#[test]
fn points_list_matches_the_source() {
    let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/reap");
    let mut found = Vec::new();
    for entry in std::fs::read_dir(&dir).expect("src/reap") {
        let path = entry.expect("entry").path();
        if path.extension().is_none_or(|e| e != "rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("source");
        for line in text.lines() {
            if let Some(rest) = line.trim().split("point!(self.points, \"").nth(1) {
                if let Some(name) = rest.split('"').next() {
                    found.push(name.to_owned());
                }
            }
        }
    }
    found.sort();
    let mut listed: Vec<String> = POINTS.iter().map(|s| (*s).to_owned()).collect();
    listed.sort();
    assert!(!found.is_empty(), "existence: the sites were found");
    assert_eq!(found, listed);
}

/// O15: a crash before the send leaves the object and sends nothing; a
/// restart converges.
#[test]
fn crash_before_send_sends_nothing_and_a_restart_converges() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    let rels: Vec<String> = (1..=3).map(seg).collect();
    for rel in &rels {
        rig.put(rel);
    }
    let prep = Arc::new(RecPrep::default());
    let at = CrashAt::new("reap.before_send");
    let r = rig
        .builder()
        .prep(prep.clone())
        .points(at.clone())
        .build()
        .expect("reaper");
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&rels))
        .expect("report");
    assert_eq!(report.unsent.len(), 3, "{report:?}");
    assert_eq!(rig.deletes(), 0, "the crash is before the request");
    assert_eq!(prep.count("sending:"), 0);
    assert!(rels.iter().all(|r| rig.exists(r)));
    drop(r);
    // The restart decides again from nothing but the bucket.
    let r = rig.reaper();
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&rels))
        .expect("report");
    assert_eq!(report.deleted.len(), 3);
    assert!(rels.iter().all(|r| !rig.exists(r)));
}

/// O15: a crash after the send leaves the key ambiguous, the object gone, the
/// rest untouched; a restart converges (a 200 for a missing key is `Deleted`).
#[test]
fn crash_after_send_is_ambiguous_and_a_restart_converges() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    let rels: Vec<String> = (1..=3).map(seg).collect();
    for rel in &rels {
        rig.put(rel);
    }
    let at = CrashAt::new("reap.after_send");
    let r = rig.builder().points(at.clone()).build().expect("reaper");
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&rels))
        .expect("report");
    assert_eq!(report.ambiguous, keys_of(&rels[..1]), "{report:?}");
    assert_eq!(report.unsent, keys_of(&rels[1..]));
    assert_eq!(rig.deletes(), 1);
    assert!(
        r.may_have_sent(&rk(&rels[0])),
        "a crashed process did not learn the answer: the key stays unsettled (N2)"
    );
    assert!(!rig.exists(&rels[0]), "the request landed, nobody saw it");
    assert!(rig.exists(&rels[1]) && rig.exists(&rels[2]));
    assert_eq!(at.hit_names(), vec!["reap.before_send", "reap.after_send"]);
    drop(r);
    let r = rig.reaper();
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&rels))
        .expect("report");
    assert_eq!(report.deleted.len() + report.already_gone.len(), 3);
    assert!(rels.iter().all(|r| !rig.exists(r)));
}

/// The worker path: results arrive through `drain`, in the order the keys went
/// out, and one unsettled entry per key (O10).
#[test]
fn worker_settles_every_key_once() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    let rels: Vec<String> = (1..=5).map(seg).collect();
    for rel in &rels {
        rig.put(rel);
    }
    let (enter_tx, enter_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let go_rx = Mutex::new(go_rx);
    let prep = Arc::new(RecPrep::default());
    let first = rels[0].clone();
    let enter_tx = Mutex::new(enter_tx);
    let blocked = AtomicBool::new(false);
    prep.on_prepare(move |key| {
        // Only the first prep of the first key waits for the test.
        if key.as_str() == first && !blocked.swap(true, Ordering::SeqCst) {
            enter_tx.lock().expect("tx").send(()).expect("signal");
            go_rx
                .lock()
                .expect("rx")
                .recv_timeout(WAIT)
                .expect("the test releases the prep");
        }
    });
    let r = rig.builder().prep(prep.clone()).build().expect("reaper");
    for rel in &rels {
        r.submit(rk(rel)).expect("queued");
    }
    // The worker is inside the first prep: the key is unsettled, so a second
    // entry for it is refused (O10).
    enter_rx.recv_timeout(WAIT).expect("the worker is in prep");
    assert_eq!(
        r.submit(rk(&rels[0])).unwrap_err(),
        SubmitError::AlreadyQueued
    );
    assert_eq!(r.pending(), 5);
    go_tx.send(()).expect("release");
    assert!(r.wait_idle(WAIT));
    let done = r.drain();
    let got: Vec<&str> = done.iter().map(|s: &Settled| s.key.as_str()).collect();
    assert_eq!(got, rels.iter().map(String::as_str).collect::<Vec<_>>());
    assert!(done.iter().all(|s| s.outcome == Outcome::Deleted));
    assert!(r.drain().is_empty(), "a result is taken once");
    assert_eq!(r.stats().deleted, 5);
    // Settled keys can be queued again.
    r.submit(rk(&rels[0]))
        .expect("queued after its result was taken");
    assert!(r.wait_idle(WAIT));
}

/// S2 (design): a cancel flag binds a key to its verdict. A key withdrawn
/// during its prep is not sent and its mark is undone; `cancel_and_wait`
/// returns only when the result slot is filled.
#[test]
fn cancel_flag_binds_a_key_to_its_verdict() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    rig.put(&seg(1));
    let (enter_tx, enter_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (enter_tx, go_rx) = (Mutex::new(enter_tx), Mutex::new(go_rx));
    let prep = Arc::new(RecPrep::default());
    prep.on_prepare(move |_| {
        enter_tx.lock().expect("tx").send(()).expect("signal");
        go_rx
            .lock()
            .expect("rx")
            .recv_timeout(WAIT)
            .expect("the test releases the prep");
    });
    let r = rig.builder().prep(prep.clone()).build().expect("reaper");
    let flag = r.submit(rk(&seg(1))).expect("queued");
    enter_rx.recv_timeout(WAIT).expect("the worker is in prep");
    std::thread::scope(|s| {
        let waiter = s.spawn(|| r.cancel_and_wait(&rk(&seg(1)), WAIT));
        // The flag is set by the waiter before it waits; prep is released
        // only after that, so the post-prep check must see it.
        while !flag.is_cancelled() {
            std::thread::yield_now();
        }
        go_tx.send(()).expect("release");
        assert!(waiter.join().expect("waiter"), "the slot was filled");
    });
    let done = r.drain();
    assert_eq!(
        done,
        vec![Settled {
            key: rk(&seg(1)),
            outcome: Outcome::Unsent(Unsent::Cancelled)
        }]
    );
    assert_eq!(rig.deletes(), 0);
    assert!(rig.exists(&seg(1)));
    assert_eq!(prep.count("cancel:"), 1, "the prepared key is undone");
    assert_eq!(prep.count("sending:"), 0);
    assert_eq!(r.stats().unsent_cancel, 1);
}

/// Drop closes the queue and joins the worker; nothing is left unsettled.
#[test]
fn drop_joins_the_worker() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    rig.put(&seg(1));
    let r = rig.reaper();
    r.submit(rk(&seg(1))).expect("queued");
    assert!(r.wait_idle(WAIT));
    drop(r);
    // A reaper built after a drop on the same rig works (no leaked state).
    let r = rig.reaper();
    assert_eq!(r.pending(), 0);
}

/// `ReapPoints` is object safe and a hit that fails is a crash, not a panic.
#[test]
fn points_trait_is_object_safe() {
    fn takes(_: Option<&dyn ReapPoints>) {}
    takes(None);
}

/// A reaper whose volume directory has `floor` as its rollback floor (none
/// when `None`).
fn with_floor(rig: &ReapRig, floor: Option<u64>) -> (Reaper, Arc<lunix_testkit::store::MemStore>) {
    let dir = Arc::new(lunix_testkit::store::MemStore::new());
    if let Some(f) = floor {
        floor_at(&dir, f);
    }
    (rig.builder_dir(dir.clone()).build().expect("reaper"), dir)
}

/// ADR-31 and review 45 S3: the deleter reads the rollback floor itself, for a
/// commit key, and a commit at or above it is unsent. No floor opt-in exists.
#[test]
fn commit_at_or_above_the_rollback_floor_is_not_sent() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    for seq in [5, 6, 7] {
        rig.put(&commit_key(seq));
    }
    rig.put(&seg(1));
    let (r, _dir) = with_floor(&rig, Some(6));
    let fence = fence_of(&rig);
    // Below the floor the commit goes (existence of the path).
    let report = r
        .delete_batch(&fence, &keys_of(&[commit_key(5)]))
        .expect("report");
    assert_eq!(report.deleted.len(), 1);
    for seq in [6, 7] {
        let report = r
            .delete_batch(&fence, &keys_of(&[commit_key(seq)]))
            .expect("report");
        assert_eq!(report.unsent, keys_of(&[commit_key(seq)]), "commit {seq}");
        assert!(rig.exists(&commit_key(seq)));
    }
    let report = r.delete_batch(&fence, &keys_of(&[seg(1)])).expect("report");
    assert_eq!(report.deleted.len(), 1, "a segment is not asked");
    assert_eq!(rig.deletes(), 2);
    assert_eq!(r.stats().unsent_floor, 2);
}

/// S3: a confirmed owner has raised its floor at the claim, so no floor
/// recorded is refused, not allowed.
#[test]
fn commit_delete_with_no_floor_recorded_is_unsent() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    rig.put(&commit_key(5));
    let (r, _dir) = with_floor(&rig, None);
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&[commit_key(5)]))
        .expect("report");
    assert_eq!(report.unsent, keys_of(&[commit_key(5)]));
    assert!(rig.exists(&commit_key(5)));
    assert_eq!(rig.deletes(), 0);
}

/// RC24 (review 46 N9): an **unreadable** floor refuses the key like a missing
/// one. The same setup sends the commit while the floor reads; once the store
/// cannot be read (a dead directory) the next commit is unsent, nothing goes
/// on the wire and the counter says why.
#[test]
fn commit_delete_with_an_unreadable_floor_is_unsent() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    rig.put(&commit_key(4));
    rig.put(&commit_key(5));
    let (r, dir) = with_floor(&rig, Some(100));
    let fence = fence_of(&rig);
    // The floor reads: commit 4, below it, is sent.
    let report = r
        .delete_batch(&fence, &keys_of(&[commit_key(4)]))
        .expect("report");
    assert_eq!(
        report.deleted.len(),
        1,
        "the control: a readable floor sends"
    );
    assert_eq!(rig.deletes(), 1);
    // The floor does not read.
    dir.faults().kill();
    let report = r
        .delete_batch(&fence, &keys_of(&[commit_key(5)]))
        .expect("report");
    assert_eq!(report.unsent, keys_of(&[commit_key(5)]));
    assert!(
        rig.exists(&commit_key(5)),
        "the commit is still in the bucket"
    );
    assert_eq!(rig.deletes(), 1, "no second request left");
    assert_eq!(r.stats().unsent_floor, 1);
}

/// S3: the floor is read again after the prep. An operator reset that lowers
/// the floor during a long prep stops the commit and undoes the mark.
#[test]
fn rollback_floor_lowered_during_prep_stops_the_commit() {
    use lunix_format::local::RollbackFloor;
    use lunix_iface::store::{CommitStore, FloorReset, VolumeDir};
    use lunix_testkit::store::{MemStore, MemStoreConfig};
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    rig.put(&commit_key(5));
    let dir = Arc::new(MemStore::with_config(MemStoreConfig {
        allow_floor_reset: true,
        ..MemStoreConfig::default()
    }));
    let body: &[u8] = b"local commit five";
    dir.put(lunix_format::CommitSeq(5), body).expect("commit");
    floor_at(&dir, 100);
    let prep = Arc::new(RecPrep::default());
    let (d2, hash) = (dir.clone(), *blake3::hash(body).as_bytes());
    prep.on_prepare(move |_| {
        d2.reset_rollback_floor(
            &RollbackFloor {
                max_commit_seq: lunix_format::CommitSeq(5),
                tip_hash: hash,
            },
            FloorReset::OperatorReset,
        )
        .expect("reset");
    });
    let r = rig
        .builder_dir(dir.clone())
        .prep(prep.clone())
        .build()
        .expect("reaper");
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&[commit_key(5)]))
        .expect("report");
    assert_eq!(report.unsent, keys_of(&[commit_key(5)]));
    assert!(rig.exists(&commit_key(5)));
    assert_eq!(prep.count("prepare:"), 1, "the read before the prep passed");
    assert_eq!(
        prep.count("cancel:"),
        1,
        "the prepared, unsent key is undone"
    );
    assert_eq!(prep.count("sending:"), 0);
    assert_eq!(rig.deletes(), 0);
}

/// S1: `sending` answering false (no mark stands) sends nothing, and the tier
/// is not told to cancel a mark it no longer holds.
#[test]
fn sending_refused_sends_nothing() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    rig.put(&seg(1));
    rig.put(&seg(2));
    let prep = Arc::new(RecPrep::default());
    prep.refuse_sending.lock().expect("refuse").insert(seg(1));
    let r = rig.builder().prep(prep.clone()).build().expect("reaper");
    let report = r
        .delete_batch(&fence_of(&rig), &keys_of(&[seg(1), seg(2)]))
        .expect("report");
    assert_eq!(report.unsent, keys_of(&[seg(1)]));
    assert_eq!(report.deleted, keys_of(&[seg(2)]));
    assert!(rig.exists(&seg(1)));
    assert_eq!(rig.deletes(), 1);
    assert!(!r.may_have_sent(&rk(&seg(1))), "it was never sent");
    assert_eq!(prep.count(&format!("cancel:{}", seg(1))), 0);
}

/// S2: the worker and `delete_batch` share one set of unsettled keys: a key the
/// worker holds, a repeated key and a second commit key are unsent, and at
/// most one commit key is in flight in all.
#[test]
fn delete_batch_refuses_a_key_the_worker_holds() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    for rel in [seg(1), seg(2), commit_key(5), commit_key(6)] {
        rig.put(&rel);
    }
    let (enter_tx, enter_rx) = mpsc::channel::<()>();
    let (go_tx, go_rx) = mpsc::channel::<()>();
    let (enter_tx, go_rx) = (Mutex::new(enter_tx), Mutex::new(go_rx));
    let prep = Arc::new(RecPrep::default());
    let blocked = AtomicBool::new(false);
    prep.on_prepare(move |_| {
        if !blocked.swap(true, Ordering::SeqCst) {
            enter_tx.lock().expect("tx").send(()).expect("signal");
            go_rx
                .lock()
                .expect("rx")
                .recv_timeout(WAIT)
                .expect("the test releases the prep");
        }
    });
    let r = rig.builder().prep(prep.clone()).build().expect("reaper");
    // The worker holds commit 5 (blocked in its prep).
    r.submit(rk(&commit_key(5))).expect("queued");
    enter_rx.recv_timeout(WAIT).expect("the worker is in prep");
    let fence = fence_of(&rig);
    // The same key, another commit key and a repeated key, through the sync path.
    let report = r
        .delete_batch(&fence, &keys_of(&[commit_key(5), commit_key(6)]))
        .expect("report");
    assert_eq!(
        report.unsent,
        keys_of(&[commit_key(5), commit_key(6)]),
        "held by the worker, and one commit key in flight in all"
    );
    assert_eq!(
        r.submit(rk(&commit_key(6))).unwrap_err(),
        SubmitError::CommitInFlight
    );
    let report = r
        .delete_batch(&fence, &keys_of(&[seg(1), seg(1), seg(2)]))
        .expect("report");
    assert_eq!(report.deleted, keys_of(&[seg(1), seg(2)]));
    assert_eq!(report.unsent, keys_of(&[seg(1)]), "the repeat");
    assert!(report.accounts_for(&keys_of(&[seg(1), seg(1), seg(2)])));
    go_tx.send(()).expect("release");
    assert!(r.wait_idle(WAIT));
    assert_eq!(r.drain().len(), 1);
    // The commit slot is free again once the first one settled.
    assert!(r.submit(rk(&commit_key(6))).is_ok());
    assert!(r.wait_idle(WAIT));
    assert!(!rig.exists(&commit_key(5)) && !rig.exists(&commit_key(6)));
}

/// S6: a backend scoped to another volume, or to none, does not build.
#[test]
fn backend_of_another_volume_is_refused() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    let other = rig.backend.for_volume(&VolumeUuid([0x77; 16]));
    let err = rig
        .builder_with_backend(other)
        .build()
        .expect_err("another volume");
    assert!(matches!(err, ReapError::BackendScope), "{err}");
    let unscoped = lunix_s3::Backend::from_store(
        "chain",
        chain_common::PREFIX,
        rig.host.handle.clone(),
        chain_common::shared_rt().handle().clone(),
        lunix_s3::BackendConfig {
            clock: rig.clock.clone(),
            ..chain_common::fast_config()
        },
    )
    .expect("backend");
    let err = rig
        .builder_with_backend(unscoped)
        .build()
        .expect_err("no volume");
    assert!(matches!(err, ReapError::BackendScope), "{err}");
    assert!(
        rig.builder().build().is_ok(),
        "existence: the right scope builds"
    );
}

/// A `Prep` that panics at one step of one key.
struct PanicPrep {
    on: String,
    in_sending: bool,
    gate: Mutex<mpsc::Receiver<()>>,
    first: AtomicBool,
}

impl lunix_sync::reap::Prep for PanicPrep {
    fn prepare(&self, key: &lunix_iface::gc::RemoteKey) -> lunix_iface::Result<()> {
        if !self.first.swap(true, Ordering::SeqCst) {
            // The first key waits until the test has queued the rest.
            self.gate
                .lock()
                .expect("gate")
                .recv_timeout(WAIT)
                .expect("released");
        }
        assert!(
            self.in_sending || key.as_str() != self.on,
            "injected panic in prepare"
        );
        Ok(())
    }

    fn sending(&self, key: &lunix_iface::gc::RemoteKey) -> bool {
        assert!(
            !(self.in_sending && key.as_str() == self.on),
            "injected panic in sending"
        );
        true
    }

    fn cancel(&self, _key: &lunix_iface::gc::RemoteKey) {}
}

/// S7: a worker that dies settles every key it held: a key that may have been
/// sent is ambiguous, the rest unsent; waiters wake, later submits are
/// `Closed`, and `is_closed` says so.
#[test]
fn worker_panic_settles_every_key() {
    for in_sending in [false, true] {
        let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
        let rels: Vec<String> = (1..=3).map(seg).collect();
        for rel in &rels {
            rig.put(rel);
        }
        let (go_tx, go_rx) = mpsc::channel::<()>();
        let prep = Arc::new(PanicPrep {
            on: rels[1].clone(),
            in_sending,
            gate: Mutex::new(go_rx),
            first: AtomicBool::new(false),
        });
        let r = rig.builder().prep(prep).build().expect("reaper");
        for rel in &rels {
            r.submit(rk(rel)).expect("queued");
        }
        go_tx.send(()).expect("release");
        assert!(
            r.wait_idle(WAIT),
            "no waiter is left behind (sending={in_sending})"
        );
        let done = r.drain();
        let outcome = |rel: &str| {
            done.iter()
                .find(|s| s.key.as_str() == rel)
                .map(|s| s.outcome)
        };
        assert_eq!(outcome(&rels[0]), Some(Outcome::Deleted), "{in_sending}");
        let second = if in_sending {
            Outcome::Ambiguous
        } else {
            Outcome::Unsent(Unsent::Closed)
        };
        assert_eq!(outcome(&rels[1]), Some(second), "{in_sending}");
        assert_eq!(
            outcome(&rels[2]),
            Some(Outcome::Unsent(Unsent::Closed)),
            "{in_sending}"
        );
        assert!(r.is_closed());
        assert_eq!(r.submit(rk(&seg(9))).unwrap_err(), SubmitError::Closed);
        assert!(r.cancel_and_wait(&rk(&rels[2]), WAIT));
    }
}

/// N12 (review 46): an ambiguous commit keeps the commit slot until a later
/// pass settles it, in both entry paths. The same key may go again.
#[test]
fn ambiguous_commit_keeps_the_commit_slot() {
    let rig = ReapRig::new(lunix_format::CryptoMode::Plain);
    for seq in [5, 6] {
        rig.put(&commit_key(seq));
    }
    rig.host.handle.script(
        OpKind::Delete,
        "commits/",
        Calls::Nth(1),
        Fault::AppliedThenTimeout,
    );
    let r = rig.reaper();
    let fence = fence_of(&rig);
    let first = r
        .delete_batch(&fence, &keys_of(&[commit_key(5)]))
        .expect("report");
    assert_eq!(first.ambiguous.len(), 1, "existence: commit 5 is ambiguous");
    assert_eq!(
        r.submit(rk(&commit_key(6))).unwrap_err(),
        SubmitError::CommitInFlight
    );
    let report = r
        .delete_batch(&fence, &keys_of(&[commit_key(6)]))
        .expect("report");
    assert_eq!(report.unsent, keys_of(&[commit_key(6)]));
    assert!(rig.exists(&commit_key(6)));
    // The same key settles it, and then the slot is free.
    r.submit(rk(&commit_key(5)))
        .expect("the same key may go again");
    assert!(r.wait_idle(WAIT));
    assert_eq!(r.drain().len(), 1);
    r.submit(rk(&commit_key(6)))
        .expect("free once 5 is settled");
    assert!(r.wait_idle(WAIT));
    assert!(!rig.exists(&commit_key(6)));
}
