//! M9 steps 1 and 2: `volume` and the keyring, the prefix rule (M-4a), the
//! conflicts, and the crash points `backendadd.after_volume` and
//! `backendadd.after_keyring`.

mod backendadd_common;
mod chain_common;

use backendadd_common::*;
use bytes::Bytes;
use chain_common::{shared_rt, Env};
use lunix_format::{paths, CommitSeq, CryptoMode, FamilyId};
use lunix_iface::store::CommitStore;
use lunix_s3::doctor::Verdict;
use lunix_s3::Lane;
use lunix_s3fault::{Calls, CrashPoint, Fault, OpKind};
use lunix_sync::backendadd::bucket::run_steps_1_2;
use lunix_sync::backendadd::preflight::run;
use lunix_sync::backendadd::{AddError, Preflight, PreflightDeps};

fn begin(rig: &Rig) -> Preflight {
    let ports = rig.ports();
    let probe = FixedProbe(Ok(Verdict::Authority));
    let space = open_space();
    run(
        &rig.config(),
        &PreflightDeps {
            ports: &ports,
            probe: &probe,
            space: &*space,
        },
    )
    .expect("preflight")
}

fn steps(
    rig: &Rig,
    env: &Env,
    pf: &Preflight,
) -> Result<lunix_sync::backendadd::bucket::Found, AddError> {
    run_steps_1_2(&env.backend, &rig.ports(), pf)
}

fn keys(env: &Env) -> Vec<String> {
    let image = shared_rt().block_on(env.bucket.image()).expect("image");
    image.objects().map(|(k, _)| k.to_owned()).collect()
}

fn has(env: &Env, suffix: &str) -> bool {
    keys(env).iter().any(|k| k.ends_with(suffix))
}

fn plant(env: &Env, rel: &str, body: &[u8]) {
    let key = env.backend.volume_key(rel).expect("key");
    env.backend
        .put_create(&key, Bytes::copy_from_slice(body), Lane::Bulk)
        .expect("plant");
}

fn stored(env: &Env, rel: &str) -> Option<Vec<u8>> {
    let key = env.backend.volume_key(rel).expect("key");
    env.backend.get(&key, 1 << 20).ok().map(|g| g.body.to_vec())
}

fn stored_keyring(env: &Env) -> Option<Vec<u8>> {
    let key = env
        .backend
        .keyring_key(&FamilyId([FAMILY_SEED; 16]))
        .expect("key");
    env.backend.get(&key, 1 << 20).ok().map(|g| g.body.to_vec())
}

#[test]
fn volume_and_keyring_land_byte_for_byte_in_every_mode() {
    for mode in all_modes() {
        let rig = Rig::new(mode, 3);
        let env = Env::new();
        let pf = begin(&rig);
        let found = steps(&rig, &env, &pf).expect("steps 1 and 2");
        assert!(found.data.is_empty() && found.commits.is_empty());
        assert_eq!(
            stored(&env, "volume").as_deref(),
            Some(rig.descriptor.as_slice()),
            "{mode:?}"
        );
        if mode == CryptoMode::Plain {
            assert_eq!(stored_keyring(&env), None, "a plain volume has no keyring");
        } else {
            assert_eq!(
                stored_keyring(&env).as_deref(),
                Some(rig.keyring.as_slice()),
                "{mode:?}"
            );
        }
        assert_eq!(rig.points.count("backendadd.after_volume"), 1);
        assert_eq!(rig.points.count("backendadd.after_keyring"), 1);
        // Nothing else was written: no lease, no commit, no data object.
        let ks = keys(&env);
        let want = if mode == CryptoMode::Plain { 1 } else { 2 };
        assert_eq!(ks.len(), want, "{mode:?}: {ks:?}");
        // The whole sequence is idempotent: a second run changes nothing.
        steps(&rig, &env, &pf).expect("a second run");
        assert_eq!(keys(&env), ks);
    }
}

/// M-4a: a fresh start refuses anything but `volume`, the keyring and `lease`,
/// each kind of key in its own cell, and writes nothing.
#[test]
fn add_refuses_nonempty_prefix() {
    let rig = Rig::new(CryptoMode::Encrypted, 3);
    let local_commit_bytes = rig.dir.inner.get(CommitSeq(1)).expect("commit 1");
    let cells: Vec<(&str, String, Vec<u8>)> = vec![
        (
            "a segment",
            "segments/0000000000000007".into(),
            b"abc".to_vec(),
        ),
        ("a map pack", "map/0000000000000007".into(), b"abc".to_vec()),
        (
            "an index run",
            "index/0000000000000007".into(),
            b"abc".to_vec(),
        ),
        ("a gc pass", "gc/0000000000000001".into(), b"{}".to_vec()),
        ("a head", "head".into(), b"x".to_vec()),
        (
            "a nested junk key",
            "commits/tmp/0000000000000001".into(),
            b"x".to_vec(),
        ),
        // At or below the local tip, and byte-equal to the local commit: the
        // old "an earlier attempt wrote it" rule would have let this through.
        (
            "a byte-equal commit below the local tip",
            paths::commit(CommitSeq(1)),
            local_commit_bytes,
        ),
        (
            "a commit above the local tip",
            paths::commit(CommitSeq(40)),
            b"x".to_vec(),
        ),
    ];
    for (what, rel, body) in cells {
        let env = Env::new();
        plant(&env, &rel, &body);
        let before = keys(&env);
        let pf = begin(&rig);
        let err = steps(&rig, &env, &pf).expect_err(what);
        assert!(
            matches!(err, AddError::BucketNotEmpty { .. }),
            "{what}: {err:?}"
        );
        assert_eq!(keys(&env), before, "{what}: nothing was written");
        assert_eq!(rig.points.count("backendadd.after_volume"), 0);
        rig.intents.set_raw(None);
    }
}

/// M-4a: the refusal does not look at sizes. A foreign object whose size
/// equals a local object's is refused like any other.
#[test]
fn add_refuses_prefix_with_same_size_foreign_object() {
    let rig = Rig::new(CryptoMode::Integrity, 3);
    let local_len = rig.dir.inner.get(CommitSeq(2)).expect("commit").len();
    for rel in [
        "segments/0000000000000009",
        "map/0000000000000009",
        "index/0000000000000009",
    ] {
        let env = Env::new();
        plant(&env, rel, &vec![0xee; local_len]);
        let pf = begin(&rig);
        let err = steps(&rig, &env, &pf).expect_err(rel);
        assert!(
            matches!(err, AddError::BucketNotEmpty { .. }),
            "{rel}: {err:?}"
        );
        assert!(!has(&env, "/volume"), "{rel}: no volume object was written");
        rig.intents.set_raw(None);
    }
}

#[test]
fn a_lease_in_the_prefix_is_allowed() {
    let rig = Rig::new(CryptoMode::Encrypted, 2);
    let env = Env::new();
    plant(&env, "lease", b"lease bytes of an earlier attempt");
    let pf = begin(&rig);
    steps(&rig, &env, &pf).expect("a lease is allowed");
}

#[test]
fn add_refuses_foreign_volume_object() {
    let rig = Rig::new(CryptoMode::Encrypted, 2);
    let env = Env::new();
    let mut other = rig.descriptor.clone();
    let last = other.len() - 1;
    other[last] ^= 1;
    plant(&env, "volume", &other);
    let pf = begin(&rig);
    let err = steps(&rig, &env, &pf).expect_err("another volume's object");
    assert!(matches!(err, AddError::BucketNotEmpty { .. }), "{err:?}");
    assert_eq!(
        stored(&env, "volume"),
        Some(other),
        "the foreign object is untouched"
    );
    assert!(!has(&env, "/keyring"));
    // A same-length prefix of the right bytes is also not equal.
    let env2 = Env::new();
    plant(&env2, "volume", &rig.descriptor[..rig.descriptor.len() - 1]);
    let err = steps(&rig, &env2, &pf).expect_err("a shorter object");
    assert!(matches!(err, AddError::BucketNotEmpty { .. }), "{err:?}");
}

#[test]
fn add_keyring_conflict_refuses() {
    for mode in [CryptoMode::Encrypted, CryptoMode::Integrity] {
        let rig = Rig::new(mode, 2);
        let env = Env::new();
        let other = keyring_bytes(mode, true, 77);
        assert_ne!(other, rig.keyring);
        let key = env
            .backend
            .keyring_key(&FamilyId([FAMILY_SEED; 16]))
            .expect("key");
        env.backend
            .put_create(&key, Bytes::from(other.clone()), Lane::Flush)
            .expect("plant keyring");
        let pf = begin(&rig);
        let err = steps(&rig, &env, &pf).expect_err("different keyring");
        assert!(
            matches!(err, AddError::KeyringConflict),
            "{mode:?}: {err:?}"
        );
        assert_eq!(stored_keyring(&env), Some(other.clone()), "untouched");
        assert_eq!(rig.points.count("backendadd.after_keyring"), 0);

        // The same bytes are a resume.
        let env = Env::new();
        let key = env
            .backend
            .keyring_key(&FamilyId([FAMILY_SEED; 16]))
            .expect("key");
        env.backend
            .put_create(&key, Bytes::from(rig.keyring.clone()), Lane::Flush)
            .expect("plant keyring");
        steps(&rig, &env, &pf).expect("an equal keyring is a resume");
    }
}

/// A resume (intent past `Begun`) tolerates data objects (the copy proves
/// them), commits up to the local tip, and refuses what it cannot own.
#[test]
fn a_resume_returns_the_data_objects_and_commits_it_found() {
    use lunix_sync::backendadd::{IntentStore, Phase};
    let rig = Rig::new(CryptoMode::Encrypted, 3);
    let env = Env::new();
    let pf = begin(&rig);
    let copying = pf
        .intent
        .with_phase(Phase::Copying { window_lo: 1 })
        .expect("phase");
    rig.intents.store(&copying).expect("store");
    let pf = begin(&rig);
    assert!(pf.resumed);
    plant(&env, "segments/0000000000000007", b"abc");
    plant(&env, &paths::commit(CommitSeq(2)), b"x");
    let found = steps(&rig, &env, &pf).expect("resume");
    assert_eq!(found.data.len(), 1);
    assert_eq!(found.commits, vec![CommitSeq(2)]);
    // Above the local tip, gc and head still refuse.
    for rel in [
        paths::commit(CommitSeq(9)),
        "gc/0000000000000001".to_owned(),
        "head".to_owned(),
    ] {
        let env = Env::new();
        plant(&env, &rel, b"x");
        let err = steps(&rig, &env, &pf).expect_err(&rel);
        assert!(
            matches!(err, AddError::BucketNotEmpty { .. }),
            "{rel}: {err:?}"
        );
    }
}

/// Crash points: killed after the PUT of `volume` and after the keyring, the
/// restart converges with the same objects.
#[test]
fn a_crash_after_volume_or_keyring_resumes_idempotently() {
    for mode in all_modes() {
        for point in ["backendadd.after_volume", "backendadd.after_keyring"] {
            let rig = Rig::new(mode, 3);
            let env = Env::new();
            let pf = begin(&rig);
            rig.points.kill_at(point, 1);
            let err = steps(&rig, &env, &pf).expect_err(point);
            assert!(
                matches!(err, AddError::Point(_)),
                "{mode:?} {point}: {err:?}"
            );
            assert!(rig.points.killed.load(std::sync::atomic::Ordering::SeqCst));
            assert!(has(&env, "/volume"), "volume is durable at {point}");
            let before = keys(&env);
            rig.points.disarm();
            // The restart: preflight finds the Begun intent, the steps run again.
            let pf = begin(&rig);
            assert!(pf.resumed);
            steps(&rig, &env, &pf).expect("restart");
            let want = if mode == CryptoMode::Plain { 1 } else { 2 };
            assert_eq!(keys(&env).len(), want, "{mode:?} {point}");
            assert!(before.iter().all(|k| keys(&env).contains(k)));
            assert_eq!(
                stored(&env, "volume").as_deref(),
                Some(rig.descriptor.as_slice())
            );
        }
    }
}

/// The ambiguous PUT of `volume` and of the keyring: the request landed and
/// the caller timed out; the retry meets its own object and compares bytes.
#[test]
fn an_ambiguous_put_of_volume_or_keyring_is_settled_by_bytes() {
    for pattern in ["volume", "keyring"] {
        let rig = Rig::new(CryptoMode::Encrypted, 2);
        let env = Env::new();
        env.handle.script(
            OpKind::Put,
            pattern,
            Calls::First(1),
            Fault::AppliedThenTimeout,
        );
        let pf = begin(&rig);
        steps(&rig, &env, &pf).expect(pattern);
        assert_eq!(
            stored(&env, "volume").as_deref(),
            Some(rig.descriptor.as_slice())
        );
        assert_eq!(
            stored_keyring(&env).as_deref(),
            Some(rig.keyring.as_slice())
        );
    }
}

/// The fault store's "applied, process dead" point for the PUT of `volume`.
#[test]
fn a_process_death_after_the_volume_put_applied_converges() {
    let rig = Rig::new(CryptoMode::Integrity, 2);
    let env = Env::new();
    let pf = begin(&rig);
    env.handle.crash_at(CrashPoint::PutAfterApply, 1);
    let err = steps(&rig, &env, &pf).expect_err("dead");
    assert!(matches!(err, AddError::Store(_)), "{err:?}");
    assert!(has(&env, "/volume"), "the PUT applied");
    // The restart is another process: a fresh handle on the same bucket.
    let (_handle, backend) = env.other_backend("restart");
    run_steps_1_2(&backend, &rig.ports(), &begin(&rig)).expect("restart");
    assert!(has(&env, "/keyring"));
}
