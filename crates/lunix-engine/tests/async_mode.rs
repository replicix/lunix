//! Plan 02 M8 item 8, the mode switch: `EngineConfig::mode` against the
//! authority at open, and `Engine::switch_mode` / `Engine::mode` live. Only
//! `local` and `async` exist in phase 2; `sync` and `write-through` are
//! phase 3, `async` to `local` with a backend is phase 5, and `local` to
//! `async` happens inside M9's backend add, by the authority gaining an
//! epoch, which the engine follows without a call.

mod common;

use std::sync::Arc;

use common::*;
use lunix_engine::{OpenError, SyncMode};
use lunix_iface::sync::FenceState;
use lunix_iface::ErrorKind;
use lunix_testkit::{FakeAuthority, JournalMode};

const CS: u32 = 16 << 10;

fn vol(epoch: u64) -> (Vol, Arc<FakeAuthority>) {
    let mut v = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    let a = Arc::new(FakeAuthority::new(epoch));
    v.authority = a.clone();
    (v, a)
}

fn refused(v: &Vol, mode: SyncMode) -> OpenError {
    // `Vol::config` derives the mode from the authority; the mode tests set it
    // to what they want after the derivation.
    fn sync_mode(c: &mut lunix_engine::EngineConfig) {
        c.mode = SyncMode::Sync;
    }
    fn wt_mode(c: &mut lunix_engine::EngineConfig) {
        c.mode = SyncMode::WriteThrough;
    }
    fn local_mode(c: &mut lunix_engine::EngineConfig) {
        c.mode = SyncMode::Local;
    }
    fn async_mode(c: &mut lunix_engine::EngineConfig) {
        c.mode = SyncMode::Async;
    }
    let mut v2 = Vol::create(CS, 16, 2, JournalMode::Mixed(7));
    v2.store = v.store.clone();
    v2.authority = v.authority.clone();
    v2.tweak = match mode {
        SyncMode::Sync => sync_mode,
        SyncMode::WriteThrough => wt_mode,
        SyncMode::Local => local_mode,
        SyncMode::Async => async_mode,
    };
    v2.open().map_err(|e| e.0).err().expect("must not open")
}

#[test]
fn sync_and_write_through_are_unsupported_at_open() {
    for epoch in [0, 1] {
        let (v, _a) = vol(epoch);
        for mode in [SyncMode::Sync, SyncMode::WriteThrough] {
            let err = refused(&v, mode);
            assert!(
                matches!(err, OpenError::Unsupported(w) if w.contains("phase 3")),
                "epoch {epoch}, {mode:?}: {err:?}"
            );
        }
    }
}

#[test]
fn local_mode_with_a_lease_is_async_to_local_and_refused() {
    let (v, _a) = vol(1);
    let err = refused(&v, SyncMode::Local);
    assert!(
        matches!(err, OpenError::Unsupported(w) if w.contains("phase 5")),
        "{err:?}"
    );
}

#[test]
fn async_mode_without_a_lease_is_refused() {
    let (v, _a) = vol(0);
    let err = refused(&v, SyncMode::Async);
    assert!(
        matches!(err, OpenError::Unsupported(w) if w.contains("backend add")),
        "{err:?}"
    );
}

#[test]
fn matching_modes_open_and_report_themselves() {
    for (epoch, want) in [(0, SyncMode::Local), (1, SyncMode::Async)] {
        let (v, _a) = vol(epoch);
        let r = v.open().map_err(|e| e.0).expect("open");
        assert_eq!(r.engine.mode(), want);
        assert_eq!(v.config().mode, want);
    }
}

/// `switch_mode` to the mode the engine is in holds; to any other it says why
/// not, and nothing changes.
#[test]
fn switch_mode_answers_for_both_modes() {
    let (v, _a) = vol(0);
    let r = v.open().map_err(|e| e.0).expect("open");
    r.engine
        .switch_mode(SyncMode::Local)
        .expect("already local");
    for (to, why) in [
        (SyncMode::Async, "backend add"),
        (SyncMode::Sync, "phase 3"),
        (SyncMode::WriteThrough, "phase 3"),
    ] {
        let e = r.engine.switch_mode(to).expect_err("not by this call");
        assert_eq!(e.kind(), ErrorKind::Unsupported, "{to:?}");
        assert!(e.to_string().contains(why), "{to:?}: {e}");
    }
    assert_eq!(r.engine.mode(), SyncMode::Local);

    let (v, _a) = vol(1);
    let r = v.open().map_err(|e| e.0).expect("open");
    r.engine
        .switch_mode(SyncMode::Async)
        .expect("already async");
    for (to, why) in [
        (SyncMode::Local, "phase 5"),
        (SyncMode::Sync, "phase 3"),
        (SyncMode::WriteThrough, "phase 3"),
    ] {
        let e = r.engine.switch_mode(to).expect_err("unsupported");
        assert_eq!(e.kind(), ErrorKind::Unsupported, "{to:?}");
        assert!(e.to_string().contains(why), "{to:?}: {e}");
    }
    assert_eq!(r.engine.mode(), SyncMode::Async);
}

/// The live flip: M9 gives the authority its epoch and the engine's mode
/// follows, with no call on the engine; from then on `async -> local` is
/// refused. The same switchable authority (a wrapper in the stack; the fake
/// here) is what makes a local volume flippable.
#[test]
fn the_mode_follows_the_authority_live() {
    let (v, a) = vol(0);
    let mut r = v.open().map_err(|e| e.0).expect("open as a local volume");
    assert_eq!(r.engine.mode(), SyncMode::Local);
    let st = r.engine.async_status();
    assert_eq!(st.fence, FenceState::Live);
    a.set_epoch(1);
    assert_eq!(r.engine.mode(), SyncMode::Async, "the lease flips the mode");
    let e = r
        .engine
        .switch_mode(SyncMode::Local)
        .expect_err("a backend exists now");
    assert_eq!(e.kind(), ErrorKind::Unsupported);
    // And the volume still works.
    assert!(r.write(0, 0, &pattern(1, CS as usize), true).is_ok());
}
