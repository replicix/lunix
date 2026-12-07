//! M7: no commit before its objects, commits in ascending slot order, under
//! seeded faults; and the checker's own falsifiers (S-6).

mod chain_common;
mod lease_common;
mod publish_common;

use std::collections::HashSet;
use std::sync::Arc;

use lunix_format::CryptoMode;
use lunix_s3fault::{OpKind, OpRecord, Outcome};
use publish_common::*;

fn seeds() -> u64 {
    std::env::var("LUNIX_PUBLISH_SEEDS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(200)
}

fn run_seed(mode: CryptoMode, chunk: u32, seed: u64) {
    let mut w = World::new(mode, chunk);
    let _ = w.attach_live();
    let pre = w.bucket_keys();
    script_faults(&w.host.handle, seed);
    let mut last = 0;
    for i in 0..12usize {
        last = w
            .feed(Feed {
                segs: 1 + i % 3,
                packs: 1,
                new_run: i % 2 == 0,
                admit: 1 << 16,
                ..Feed::default()
            })
            .0;
    }
    w.wait_published(last);
    w.check_order_n(&pre, 12);
    w.assert_chains_equal();
    assert!(
        w.publisher().status().pinned == 0,
        "{mode:?} seed {seed}: pins left: {:?}",
        w.publisher().pins().roots()
    );
}

fn order(mode: CryptoMode) {
    let n = seeds();
    for chunk in CHUNKS {
        for seed in 0..n {
            run_seed(mode, chunk, seed);
        }
    }
}

#[test]
fn order_no_commit_before_its_objects_encrypted() {
    order(CryptoMode::Encrypted);
}

#[test]
fn order_no_commit_before_its_objects_integrity() {
    order(CryptoMode::Integrity);
}

#[test]
fn order_no_commit_before_its_objects_plain() {
    order(CryptoMode::Plain);
}

// --- the checker's own falsifiers (S-6a): synthetic bad logs -------------

fn op(n: u64, kind: OpKind, rel: &str, applied: Option<u64>) -> OpRecord {
    OpRecord {
        n,
        handle: Arc::from("t"),
        kind,
        key: format!("p/lunix/v1/uuid/{rel}"),
        range: None,
        outcome: Outcome::Ok,
        applied: applied.is_some(),
        applied_seq: applied,
        t_applied: None,
        applied_keys: Vec::new(),
        t_start: std::time::Duration::ZERO,
        t_end: std::time::Duration::ZERO,
        bytes: 0,
    }
}

fn names(seq: u64) -> Vec<String> {
    if seq == 5 || seq == 6 {
        vec!["segments/00000000000000aa".to_owned()]
    } else {
        Vec::new()
    }
}

#[test]
fn checker_accepts_a_good_log() {
    let ops = vec![
        op(1, OpKind::Put, "segments/00000000000000aa", Some(1)),
        op(2, OpKind::Put, "commits/0000000000000005", Some(2)),
        op(3, OpKind::Put, "commits/0000000000000006", Some(3)),
    ];
    let (c, n) = check_order(&ops, &names, &HashSet::new()).expect("good");
    assert_eq!((c, n), (2, 2));
}

#[test]
fn checker_rejects_a_commit_before_its_object() {
    let ops = vec![
        op(1, OpKind::Put, "commits/0000000000000005", Some(1)),
        op(2, OpKind::Put, "segments/00000000000000aa", Some(2)),
    ];
    let e = check_order(&ops, &names, &HashSet::new()).expect_err("bad");
    assert!(e.contains("not applied before"), "{e}");
    // The same object standing before the run is fine.
    let pre: HashSet<String> = ["segments/00000000000000aa".to_owned()].into();
    check_order(&ops, &names, &pre).expect("pre-existing object");
}

#[test]
fn checker_rejects_descending_and_repeated_slots() {
    let desc = vec![
        op(1, OpKind::Put, "segments/00000000000000aa", Some(1)),
        op(2, OpKind::Put, "commits/0000000000000006", Some(2)),
        op(3, OpKind::Put, "commits/0000000000000005", Some(3)),
    ];
    assert!(check_order(&desc, &names, &HashSet::new()).is_err());
    let twice = vec![
        op(1, OpKind::Put, "segments/00000000000000aa", Some(1)),
        op(2, OpKind::Put, "commits/0000000000000005", Some(2)),
        op(3, OpKind::Put, "commits/0000000000000005", Some(3)),
    ];
    assert!(check_order(&twice, &names, &HashSet::new()).is_err());
}

#[test]
fn checker_ignores_unapplied_attempts() {
    let ops = vec![
        op(1, OpKind::Put, "commits/0000000000000005", None),
        op(2, OpKind::Put, "segments/00000000000000aa", Some(1)),
        op(3, OpKind::Put, "commits/0000000000000005", Some(2)),
    ];
    check_order(&ops, &names, &HashSet::new()).expect("a refused PUT is not an effect");
}
