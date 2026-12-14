//! M16 L0b/A over the control socket: the options of the bucket backend that
//! a volume without a backend refuses, and `floor_override` answered before
//! any lookup or I/O.

mod common;

use common::{scratch, Daemon};
use lunix_iface::ctl::unsupported;
use lunix_iface::ctl::{
    Attach, Compress, Detach, ErrorCode, GcRequest, Outcome, Request, Response, VolumeCreate,
    VolumeMode,
};

#[track_caller]
fn err(o: Outcome) -> (ErrorCode, String) {
    match o {
        Outcome::Err(e) => (e.code, e.message),
        Outcome::Ok(r) => panic!("expected an error, got {r:?}"),
    }
}

fn attach(name: &str, f: impl FnOnce(&mut Attach)) -> Request {
    let mut a = Attach {
        name: name.into(),
        ..Attach::default()
    };
    f(&mut a);
    Request::Attach(a)
}

#[test]
fn floor_override_is_unsupported_before_any_lookup() {
    let Some(t) = scratch("floor") else { return };
    let mut d = Daemon::start(t.path(), "");
    // The volume does not exist: the answer is still `unsupported`, so the
    // check ran before the registry lookup (and before any I/O).
    let (code, msg) = err(d.call(attach("nope", |a| a.floor_override = true)));
    assert_eq!(code, ErrorCode::Unsupported);
    assert_eq!(msg, unsupported::FLOOR_OVERRIDE);
}

#[test]
fn lease_options_need_a_backend() {
    let Some(t) = scratch("leaseopts") else {
        return;
    };
    let mut d = Daemon::start(t.path(), "");
    // A volume with no backend: `--steal` and `--reclaim` have nothing to
    // take (the check needs the volume's CONFIG, so the volume must exist).
    let vols = t.path().join("vols");
    assert!(matches!(
        d.call(Request::VolumeCreate(VolumeCreate {
            name: "plain".into(),
            dir: vols.to_string_lossy().into_owned(),
            size_bytes: 64 << 20,
            chunk_size: 64 << 10,
            mode: VolumeMode::Plain,
            compress: Compress::Auto,
            id_len: 16,
            map_fanout: None,
            key_file: None,
            passphrase: None,
            store_max_percent: None,
        })),
        Outcome::Ok(Response::VolumeCreated(_))
    ));
    for f in [(|a: &mut Attach| a.steal = true) as fn(&mut Attach), |a| {
        a.reclaim = true
    }] {
        let (code, msg) = err(d.call(attach("plain", f)));
        assert_eq!(code, ErrorCode::Invalid);
        assert!(msg.contains("need a volume with a backend"), "{msg}");
    }
    // An unknown volume is `not_found` (the volume is looked up first).
    let (code, _) = err(d.call(Request::Gc(GcRequest {
        name: "nope".into(),
        dry_run: false,
        remote_scan: true,
    })));
    assert_eq!(code, ErrorCode::NotFound);
    // A remote scan of an attached volume with no backend is invalid.
    assert!(matches!(
        d.call(attach("plain", |_| {})),
        Outcome::Ok(Response::Attached(_))
    ));
    let (code, msg) = err(d.call(Request::Gc(GcRequest {
        name: "plain".into(),
        dry_run: false,
        remote_scan: true,
    })));
    assert_eq!(code, ErrorCode::Invalid);
    assert!(msg.contains("needs a volume with a backend"), "{msg}");
}

#[test]
fn the_new_detach_struct_reaches_the_handler() {
    let Some(t) = scratch("detachstruct") else {
        return;
    };
    let mut d = Daemon::start(t.path(), "");
    // No such volume: the handler ran (a typed `not_found`, not a decode
    // error).
    let (code, _) = err(d.call(Request::Detach(Detach {
        name: "nope".into(),
        release: false,
        no_wait: true,
    })));
    assert_eq!(code, ErrorCode::NotFound);
    assert!(matches!(
        d.call(Request::Ping),
        Outcome::Ok(Response::Pong { .. })
    ));
}

#[test]
fn the_bucket_keys_are_accepted_by_the_daemon() {
    let Some(t) = scratch("bucketkeys") else {
        return;
    };
    let mut d = Daemon::start(
        t.path(),
        "s3_threads = 2\nbackend.main.region = \"eu-west-1\"\nbackend.main.profile = \"lunix\"\n",
    );
    assert!(matches!(
        d.call(Request::Ping),
        Outcome::Ok(Response::Pong { .. })
    ));
}
