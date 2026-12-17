//! M17 bfix S7: the unit's stop timeout is checked again as volumes are added,
//! so a daemon that starts with none still warns when the volumes it gets
//! need more than the unit allows.
//!
//! ```text
//! cargo test --release -p lunixd --features testsupport --test exit2_unit_watch
//! ```

#![cfg(feature = "testsupport")]

use std::time::Duration;

use lunix_iface::ctl::{Compress, Request, Response, VolumeCreate, VolumeMode};
use lunixd::audit::Peer;
use lunixd::config::{DaemonConfig, DeviceKind};
use lunixd::daemon::Daemon;
use lunixd::registry::Registry;
use lunixd::testsupport::Scratch;

fn create(d: &Daemon, dir: &std::path::Path, name: &str) {
    let r = d
        .handle(
            Peer::default(),
            Request::VolumeCreate(VolumeCreate {
                name: name.into(),
                dir: dir.join(name).to_string_lossy().into_owned(),
                size_bytes: 4 << 20,
                chunk_size: 16 << 10,
                mode: VolumeMode::Plain,
                compress: Compress::Auto,
                id_len: 16,
                map_fanout: None,
                key_file: None,
                passphrase: None,
                store_max_percent: None,
            }),
        )
        .0
        .expect("create");
    assert!(matches!(r, Response::VolumeCreated(_)), "{r:?}");
}

/// The unit allows 60 s and a stop needs 45 s per volume: one volume is
/// covered, the second is not. The daemon started with no volume, so only the
/// recheck at each growth can see it.
#[test]
fn a_volume_added_after_the_start_is_checked_against_the_unit() {
    let scratch = Scratch::new("exit2-unit-watch");
    let cfg = DaemonConfig {
        state_dir: scratch.path().join("state"),
        socket: scratch.path().join("ctl.sock"),
        dev_dir: scratch.path().join("dev"),
        device: DeviceKind::None,
        harden: false,
        quiesce_timeout: Duration::from_secs(45),
        ..DaemonConfig::default()
    };
    Registry::load(&cfg.registry()).expect("registry");
    let d = Daemon::new(cfg).expect("daemon");
    assert_eq!(d.volume_count(), 0, "state exists: no volume at the start");
    d.watch_unit_stop(Some(Some(Duration::from_secs(60))));
    assert_eq!(d.unit_stop_warnings(), 0, "nothing to cover yet");
    create(&d, scratch.path(), "one");
    assert_eq!(d.volume_count(), 1);
    assert_eq!(d.unit_stop_warnings(), 0, "45 s needed, 60 s given");
    create(&d, scratch.path(), "two");
    assert_eq!(d.volume_count(), 2);
    assert_eq!(d.unit_stop_warnings(), 1, "90 s needed, 60 s given");
    create(&d, scratch.path(), "three");
    assert_eq!(d.unit_stop_warnings(), 2, "each growth is looked at once");
}

/// A limit that cannot be read never warns, whatever the count.
#[test]
fn an_unknown_unit_limit_never_warns() {
    let scratch = Scratch::new("exit2-unit-unknown");
    let cfg = DaemonConfig {
        state_dir: scratch.path().join("state"),
        socket: scratch.path().join("ctl.sock"),
        dev_dir: scratch.path().join("dev"),
        device: DeviceKind::None,
        harden: false,
        ..DaemonConfig::default()
    };
    let d = Daemon::new(cfg).expect("daemon");
    d.watch_unit_stop(None);
    create(&d, scratch.path(), "one");
    create(&d, scratch.path(), "two");
    assert_eq!(d.unit_stop_warnings(), 0);
}
