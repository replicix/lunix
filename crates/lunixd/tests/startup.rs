//! M12a re-review R4: a signal while startup recovery runs ends the daemon.
//! In-process: `server::run` with a startup step that never finishes, then a
//! `SIGUSR2` to this test process (its own binary, so no other test sees it).
//! M12a final review F2: a crashpoints build warns at start.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunixd::config::{DaemonConfig, DeviceKind};
use lunixd::daemon::Daemon;

/// Tests that start a daemon child or signal this process run one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn a_signal_during_startup_recovery_exits() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(t) = common::scratch("startup") else {
        return;
    };
    let cfg = DaemonConfig {
        state_dir: t.path().join("state"),
        socket: t.path().join("ctl.sock"),
        dev_dir: t.path().join("dev"),
        device: DeviceKind::None,
        harden: false,
        ..DaemonConfig::default()
    };
    let daemon = Arc::new(Daemon::new(cfg).unwrap());
    let (listener, lock) =
        lunixd::server::bind(&daemon.config().socket, daemon.config().socket_group)
            .unwrap()
            .into_parts();
    let d = Arc::clone(&daemon);
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _lock = lock;
        let code = lunixd::server::run(d, listener, |_| loop {
            // A recovery that does not end (a slow device, a lock held).
            std::thread::sleep(Duration::from_secs(1));
        });
        let _ = tx.send(code.map_err(|e| e.to_string()));
    });
    // Let the runtime install its signal handlers.
    std::thread::sleep(Duration::from_millis(500));
    let start = Instant::now();
    let pid = std::process::id();
    assert!(std::process::Command::new("kill")
        .arg("-USR2")
        .arg(pid.to_string())
        .status()
        .unwrap()
        .success());
    let code = rx
        .recv_timeout(Duration::from_secs(30))
        .expect("run returned while startup was still running");
    assert_eq!(code, Ok(0));
    assert!(start.elapsed() < Duration::from_secs(30));
    assert!(daemon.is_exiting());
}

/// The binary under test is built with this test's features: a crashpoints
/// build warns at start, any other build does not.
#[test]
fn a_crashpoints_build_warns_at_start_and_a_normal_build_does_not() {
    let _serial = SERIAL
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let Some(t) = common::scratch("build-kind") else {
        return;
    };
    let mut d = common::Daemon::start(t.path(), "");
    let log = d.log_text();
    d.kill();
    assert_eq!(
        log.contains("test build: crash points and fault hooks are compiled in"),
        cfg!(feature = "crashpoints"),
        "{log}"
    );
}

fn umask_of_this_process() -> String {
    std::fs::read_to_string("/proc/self/status")
        .expect("read /proc/self/status")
        .lines()
        .find_map(|l| l.strip_prefix("Umask:"))
        .expect("Umask line")
        .trim()
        .to_owned()
}

/// Fable-kfix item 0: `bind` must not change the process-wide umask: a thread
/// creating a directory meanwhile got mode 0600 (no search bit).
#[test]
fn bind_leaves_the_process_umask_alone_and_the_socket_private() {
    use std::os::unix::fs::{FileTypeExt, PermissionsExt};
    use std::sync::atomic::{AtomicBool, Ordering};
    let Some(t) = common::scratch("bind-umask") else {
        return;
    };
    let before = umask_of_this_process();
    let stop = Arc::new(AtomicBool::new(false));
    let watcher = {
        let stop = Arc::clone(&stop);
        let want = before.clone();
        std::thread::spawn(move || {
            let mut seen = Vec::new();
            let mut polls = 0_u64;
            while !stop.load(Ordering::Relaxed) {
                let now = umask_of_this_process();
                if now != want {
                    seen.push(now);
                }
                polls += 1;
            }
            (polls, seen)
        })
    };
    let dirs = {
        let stop = Arc::clone(&stop);
        let base = t.path().join("dirs");
        std::fs::create_dir(&base).expect("dirs base");
        std::thread::spawn(move || {
            let mut bad = Vec::new();
            let mut made = 0_u64;
            while !stop.load(Ordering::Relaxed) {
                let d = base.join(made.to_string());
                std::fs::create_dir(&d).expect("create a directory");
                let mode = std::fs::metadata(&d).expect("stat").permissions().mode();
                if mode & 0o100 == 0 {
                    bad.push(mode);
                }
                made += 1;
            }
            (made, bad)
        })
    };
    for i in 0..300 {
        let sock = t.path().join(format!("s{i}")).join("ctl.sock");
        let l = lunixd::server::bind(&sock, None).expect("bind");
        let m = std::fs::symlink_metadata(&sock).expect("socket exists");
        assert!(m.file_type().is_socket());
        assert_eq!(m.permissions().mode() & 0o777, 0o600);
        let names: Vec<_> = std::fs::read_dir(sock.parent().expect("parent"))
            .expect("list the parent")
            .map(|e| e.expect("entry").file_name())
            .collect();
        assert_eq!(
            names.len(),
            2,
            "only the socket and the lock file are left: {names:?}"
        );
        drop(l);
    }
    stop.store(true, Ordering::Relaxed);
    let (polls, seen) = watcher.join().expect("umask watcher");
    let (made, bad) = dirs.join().expect("directory maker");
    assert!(polls > 0 && made > 0, "the threads ran: {polls} {made}");
    assert!(
        seen.is_empty(),
        "the umask changed {} times during bind, first {:?}",
        seen.len(),
        seen.first()
    );
    assert!(
        bad.is_empty(),
        "{} directories without a search bit, first {:?}",
        bad.len(),
        bad.first()
    );
    assert_eq!(umask_of_this_process(), before);
}
