//! The bucket commands against the fake control server: request fields, the
//! `--yes` rules, outcomes and exit codes, and that no credential reaches any
//! output.

mod common;

use common::{attached, status_body, Env};
use lunix_iface::ctl::unsupported;
use lunix_iface::ctl::{
    Attach, AttachCase, BackendAdd, BackendAdded, BackendRole, BackendRow, BackendRowState,
    BackendStatus, Credential, Detach, DetachBody, ErrorCode, EvictionStatus, GcRequest,
    ImportIndex, IndexState, LeaseStatus, ModeApplied, ModeKind, ModeRequest, NameParam,
    PublishStatus, RemoteGcStatus, RepairStatus, Request, RequestCounts, Response, ScanSummary,
    VolumeImport, VolumeImported, VolumeMode, VolumeTier, WarmStatus,
};
use lunix_iface::gc::GcPassSummary;

fn plain_status(env: &Env, mode: VolumeMode) {
    env.ok(
        "VolumeStatus",
        Response::VolumeStatus(Box::new(status_body("vol1", mode))),
    );
}

fn added(env: &Env) {
    env.ok(
        "BackendAdd",
        Response::BackendAdded(BackendAdded {
            id: "main".into(),
            tier: VolumeTier::Cache,
            epoch: 3,
            evicting: true,
        }),
    );
}

fn add_req(name: &str) -> BackendAdd {
    BackendAdd {
        name: name.into(),
        url: "s3://bkt/pre".into(),
        id: "main".into(),
        role: BackendRole::Authority,
        keep_store: false,
        ack_plain: false,
        accept_warnings: false,
    }
}

// ---- attach -------------------------------------------------------------

fn attach_requests(env: &Env) -> Vec<Attach> {
    env.server
        .requests()
        .into_iter()
        .filter_map(|r| match r {
            Request::Attach(a) => Some(a),
            _ => None,
        })
        .collect()
}

#[test]
fn attach_wait_steal_reclaim_reach_the_request() {
    // `--wait` alone asks for the daemon's own default (`wait_default`), it
    // does not carry a duration the CLI made up.
    for (args, wait, wait_default, steal, reclaim) in [
        (vec!["attach", "vol1"], None, false, false, false),
        (vec!["attach", "vol1", "--wait"], None, true, false, false),
        (
            vec!["attach", "vol1", "--wait=default"],
            None,
            true,
            false,
            false,
        ),
        (
            vec!["attach", "vol1", "--wait=5m"],
            Some(300_000),
            false,
            false,
            false,
        ),
        (
            vec!["attach", "vol1", "--reclaim"],
            None,
            false,
            false,
            true,
        ),
        (
            vec!["attach", "vol1", "--steal", "--yes"],
            None,
            false,
            true,
            false,
        ),
    ] {
        let env = Env::new();
        env.ok("Attach", Response::Attached(attached()));
        let o = env.run(&args);
        assert_eq!(o.code, 0, "{args:?}: {}", o.stderr);
        let reqs = attach_requests(&env);
        assert_eq!(reqs.len(), 1, "{args:?}");
        let a = &reqs[0];
        assert_eq!(
            (
                a.wait_ms,
                a.wait_default,
                a.steal,
                a.reclaim,
                a.floor_override
            ),
            (wait, wait_default, steal, reclaim, false),
            "{args:?}"
        );
    }
}

#[test]
fn attach_wait_needs_an_equals_for_its_value() {
    // `--wait 5m` would read 5m as the volume name's neighbour: it is an error.
    let env = Env::new();
    env.ok("Attach", Response::Attached(attached()));
    assert_eq!(env.run(&["attach", "vol1", "--wait", "5m"]).code, 2);
    assert_eq!(env.run(&["attach", "vol1", "--wait=0s"]).code, 2);
    assert!(env.server.requests().is_empty());
}

#[test]
fn attach_steal_prints_its_consequence_and_needs_yes() {
    let env = Env::new();
    env.ok("Attach", Response::Attached(attached()));
    let o = env.run(&["attach", "vol1", "--steal"]);
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(
        o.stderr.contains("voids the delete fence of that host"),
        "{}",
        o.stderr
    );
    assert!(o.stderr.contains("--steal needs --yes"), "{}", o.stderr);
    assert_eq!(o.stdout, "");
    assert!(env.server.requests().is_empty(), "nothing is sent");
    // With --yes the consequence is still printed, then the call goes.
    let o = env.run(&["attach", "vol1", "--steal", "--yes"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert!(o.stderr.contains("voids the delete fence"), "{}", o.stderr);
    common::assert_snapshot("steal-consequence.txt", &o.stderr);
    assert_eq!(attach_requests(&env).len(), 1);
}

#[test]
fn attach_steal_is_not_satisfied_by_a_terminal_answer() {
    // A "y" on stdin does not stand in for --yes.
    let env = Env::new();
    env.ok("Attach", Response::Attached(attached()));
    let o = env.run_stdin(&["attach", "vol1", "--steal"], b"y\n");
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(env.server.requests().is_empty());
}

#[test]
fn attach_steal_and_reclaim_exclude_each_other() {
    let env = Env::new();
    let o = env.run(&["attach", "vol1", "--steal", "--reclaim", "--yes"]);
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(env.server.requests().is_empty());
}

#[test]
fn attach_reclaim_needs_no_yes() {
    let env = Env::new();
    env.ok("Attach", Response::Attached(attached()));
    let o = env.run(&["attach", "vol1", "--reclaim"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(o.stderr, "");
}

#[test]
fn attach_renders_the_reconcile_result() {
    let env = Env::new();
    let mut a = attached();
    a.lease_epoch = Some(7);
    a.case = Some(AttachCase::Diverged);
    a.set_aside_bytes = 3 << 20;
    a.rounds = 2;
    env.ok("Attach", Response::Attached(a));
    let o = env.run(&["attach", "vol1"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    common::assert_snapshot("attach-backend.txt", &o.stdout);
}

#[test]
fn bucket_errors_of_attach_map_to_exit_codes_and_hints() {
    for (code, exit, hint) in [
        (ErrorCode::LeaseHeld, 9, Some("--steal")),
        (ErrorCode::BucketUnreachable, 8, Some("--wait")),
        (ErrorCode::LeaseStale, 6, None),
        (ErrorCode::EpochBelowPin, 6, None),
        (ErrorCode::ClockSkew, 2, None),
        (ErrorCode::BackendNotConfigured, 2, None),
    ] {
        let env = Env::new();
        env.err("Attach", code, "the daemon says no");
        let o = env.run(&["attach", "vol1"]);
        assert_eq!(o.code, exit, "{code:?}");
        assert!(o.stderr.contains("the daemon says no"), "{}", o.stderr);
        match hint {
            Some(h) => assert!(
                o.stderr.contains("hint:") && o.stderr.contains(h),
                "{code:?}: {}",
                o.stderr
            ),
            None => assert!(!o.stderr.contains("hint:"), "{code:?}: {}", o.stderr),
        }
    }
}

#[test]
fn floor_override_is_unsupported_and_has_no_flag() {
    let env = Env::new();
    let o = env.run(&["attach", "vol1", "--floor-override"]);
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(env.server.requests().is_empty());
    // The daemon's own answer to the reserved wire field is shown verbatim.
    env.err(
        "Attach",
        ErrorCode::Unsupported,
        unsupported::FLOOR_OVERRIDE,
    );
    let o = env.run(&["attach", "vol1"]);
    assert_eq!(o.code, 2);
    assert!(
        o.stderr.contains(unsupported::FLOOR_OVERRIDE),
        "{}",
        o.stderr
    );
}

// ---- detach -------------------------------------------------------------

fn detach_reply(env: &Env, outcome: Option<DetachBody>) {
    env.ok("Detach", Response::Detached { outcome });
}

#[test]
fn detach_flags_reach_the_request() {
    for (args, release, no_wait) in [
        (vec!["detach", "vol1"], true, false),
        (vec!["detach", "vol1", "--release"], true, false),
        (vec!["detach", "vol1", "--no-wait"], false, true),
    ] {
        let env = Env::new();
        detach_reply(&env, None);
        let o = env.run(&args);
        assert_eq!(o.code, 0, "{args:?}: {}", o.stderr);
        assert_eq!(
            env.server.requests(),
            vec![Request::Detach(Detach {
                name: "vol1".into(),
                release,
                no_wait
            })],
            "{args:?}"
        );
    }
    let env = Env::new();
    assert_eq!(
        env.run(&["detach", "vol1", "--release", "--no-wait"]).code,
        2
    );
    assert!(env.server.requests().is_empty());
}

#[test]
fn detach_release_exits_10_unless_the_lease_was_released() {
    let left = DetachBody::LeftToExpire {
        reason: "the bucket stopped answering".into(),
        unpublished_bytes: 5 << 20,
    };
    let cases: Vec<(&str, Option<DetachBody>)> = vec![
        ("released", Some(DetachBody::Released { final_seq: 42 })),
        ("left", Some(left)),
        ("fenced", Some(DetachBody::Fenced)),
        ("held", Some(DetachBody::Held)),
    ];
    for (name, outcome) in cases {
        let released = matches!(outcome, Some(DetachBody::Released { .. }));
        let env = Env::new();
        detach_reply(&env, outcome.clone());
        let o = env.run(&["detach", "vol1"]);
        assert_eq!(o.code, 0, "{name} without --release: {}", o.stderr);
        common::assert_snapshot(&format!("detach-{name}.txt"), &o.stdout);
        let o = env.run(&["detach", "vol1", "--release"]);
        assert_eq!(
            o.code,
            if released { 0 } else { 10 },
            "{name}: {}",
            o.stderr
        );
        // The result is printed either way.
        assert!(
            o.stdout.starts_with("detached vol1"),
            "{name}: {}",
            o.stdout
        );
        if !released {
            assert!(o.stderr.contains("not released"), "{name}: {}", o.stderr);
        }
    }
    // A local volume has no lease: --release is satisfied.
    let env = Env::new();
    detach_reply(&env, None);
    assert_eq!(env.run(&["detach", "vol1", "--release"]).code, 0);
}

#[test]
fn a_not_durable_detach_exits_12_with_or_without_release() {
    let body = DetachBody::NotDurable {
        repairs_pending: 2,
        list_lost: false,
    };
    for args in [vec!["detach", "vol1"], vec!["detach", "vol1", "--release"]] {
        let env = Env::new();
        detach_reply(&env, Some(body.clone()));
        let o = env.run(&args);
        assert_eq!(o.code, 12, "{args:?}: {}", o.stderr);
        assert!(
            o.stdout.starts_with("detached vol1; not durable"),
            "{}",
            o.stdout
        );
        assert!(
            o.stdout
                .contains("2 repairs of referenced bucket objects pending"),
            "{}",
            o.stdout
        );
        assert!(o.stdout.contains("keep the local copy"), "{}", o.stdout);
        assert!(o.stderr.contains("not durable"), "{}", o.stderr);
    }
    let env = Env::new();
    detach_reply(
        &env,
        Some(DetachBody::NotDurable {
            repairs_pending: 0,
            list_lost: true,
        }),
    );
    let o = env.run(&["detach", "vol1"]);
    assert_eq!(o.code, 12, "{}", o.stderr);
    assert!(
        o.stdout.contains("the condemned list was lost"),
        "{}",
        o.stdout
    );
}

/// Every not-durable line is pinned whole: the operator follows these steps.
#[test]
fn the_not_durable_line_gives_followable_steps_for_each_cause() {
    let head =
        "attach again; the collector repairs on its own passes (`lunix gc vol1` starts one); ";
    let cases = [
        (
            2,
            false,
            "2 repairs of referenced bucket objects pending",
            "detach once `lunix status vol1` shows nothing queued under gc repair",
        ),
        (
            0,
            true,
            "the condemned list was lost",
            "detach once `lunix gc vol1 --bucket-compare` shows the marker cleared (its next-step line says why it stands)",
        ),
        (
            3,
            true,
            "3 repairs of referenced bucket objects pending, the condemned list was lost",
            "detach once `lunix gc vol1 --bucket-compare` shows the marker cleared and `lunix status vol1` shows nothing queued under gc repair",
        ),
        (
            0,
            false,
            "not proven durable",
            "detach again; if it repeats, `lunix gc vol1 --bucket-compare` shows what the bucket lacks",
        ),
    ];
    for (repairs_pending, list_lost, why, tail) in cases {
        let env = Env::new();
        detach_reply(
            &env,
            Some(DetachBody::NotDurable {
                repairs_pending,
                list_lost,
            }),
        );
        let o = env.run(&["detach", "vol1"]);
        let tail = format!("{head}{tail}");
        assert_eq!(
            o.stdout,
            format!(
                "detached vol1; not durable, the lease was not released ({why}); keep the local copy; {tail}\n"
            ),
            "{repairs_pending} {list_lost}"
        );
        assert_eq!(o.code, 12, "{}", o.stderr);
    }
}

/// The compare names what a standing marker waits for, one cause at a time
/// (the first that holds): lost (and a deterministic repair error, which
/// stops publication the same way), the not-before time, a queued repair, a
/// listed object, an index run, an unfinished LIST.
#[test]
fn the_bucket_compare_says_what_the_marker_waits_for() {
    use lunix_iface::ctl::BucketCompare;
    let base = BucketCompare {
        complete: true,
        local: 10,
        list_lost: true,
        ..BucketCompare::default()
    };
    let step = |c: BucketCompare| -> Option<String> {
        let env = Env::new();
        env.ok("GcBucketCompare", Response::GcBucketCompare(c));
        let o = env.run(&["gc", "vol1", "--bucket-compare"]);
        assert_eq!(o.code, 0, "{}", o.stderr);
        o.stdout
            .lines()
            .find_map(|l| l.strip_prefix("next step        "))
            .map(str::to_owned)
    };
    let incomplete = BucketCompare {
        complete: false,
        lost: 1,
        ..base.clone()
    };
    assert_eq!(
        step(incomplete).as_deref(),
        Some("the LIST did not finish: run the compare again")
    );
    let lost = BucketCompare {
        lost: 1,
        repairing: 1,
        not_before_ms: Some(5),
        ..base.clone()
    };
    assert_eq!(
        step(lost).as_deref(),
        Some("lost objects have no local copy that verifies (or the bucket holds another size under the same id) and publication has stopped: keep the local copy; waiting does not clear this")
    );
    let early = BucketCompare {
        repairing: 1,
        not_before_ms: Some(5),
        ..base.clone()
    };
    assert_eq!(
        step(early).as_deref(),
        Some("wait until the not-before time, then run the compare again")
    );
    let repairing = BucketCompare {
        repairing: 2,
        listed: 1,
        unaccounted: 3,
        ..base.clone()
    };
    assert_eq!(
        step(repairing).as_deref(),
        Some("repairs are queued: the publisher puts the objects back; run the compare again once they are confirmed")
    );
    let listed = BucketCompare {
        listed: 1,
        unaccounted: 1,
        ..base.clone()
    };
    assert_eq!(
        step(listed).as_deref(),
        Some("the collector owns the listed objects: attach and `lunix gc vol1` to run a pass, then compare again")
    );
    let run = BucketCompare {
        unaccounted: 1,
        ..base.clone()
    };
    assert_eq!(
        step(run).as_deref(),
        Some("an index run the bucket lacks waits for the next FULL commit that names it: keep the volume attached until one is published, then compare again")
    );
    assert_eq!(
        step(base.clone()).as_deref(),
        Some("every object is accounted for: run the compare once more to clear the marker")
    );
    // No marker, or a marker this compare cleared: no step.
    let none = BucketCompare {
        list_lost: false,
        lost: 1,
        ..base.clone()
    };
    assert_eq!(step(none), None);
    let cleared = BucketCompare {
        cleared: true,
        ..base
    };
    assert_eq!(step(cleared), None);
}

#[test]
fn status_shows_the_repair_queue_the_unproven_count_and_the_lost_list() {
    let mut b = backend_status_full();
    b.remote_gc.repair = RepairStatus {
        queued: 3,
        done: 4,
        lost: 1,
    };
    b.remote_gc.unproven = 7;
    b.remote_gc.list_lost = true;
    let env = Env::new();
    env.ok("VolumeStatus", status_with(b));
    let o = env.run(&["status", "vol1"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    for want in [
        "3 queued, 4 done, 1 lost",
        "7 segments absent from the bucket",
        "the condemned list was lost",
    ] {
        assert!(o.stdout.contains(want), "{want}: {}", o.stdout);
    }
    // Nothing to say prints nothing.
    let env = Env::new();
    env.ok("VolumeStatus", status_with(backend_status_full()));
    let o = env.run(&["status", "vol1"]);
    for absent in ["gc repair", "evict unproven", "gc list lost"] {
        assert!(!o.stdout.contains(absent), "{absent}: {}", o.stdout);
    }
}

#[test]
fn gc_bucket_compare_sends_its_own_request_and_prints_the_typed_answer() {
    use lunix_iface::ctl::BucketCompare;
    let answer = BucketCompare {
        complete: true,
        local: 12,
        on_bucket: 7,
        this_tenure: 1,
        listed: 1,
        repairing: 0,
        lost: 0,
        unaccounted: 1,
        not_before_ms: Some(1500),
        marked: false,
        cleared: false,
        list_lost: true,
    };
    let env = Env::new();
    env.ok("GcBucketCompare", Response::GcBucketCompare(answer.clone()));
    let o = env.run(&["gc", "vol1", "--bucket-compare"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    common::assert_snapshot("gc-bucket-compare.txt", &o.stdout);
    assert_eq!(
        env.server.requests(),
        vec![Request::GcBucketCompare(NameParam {
            name: "vol1".into()
        })]
    );
    // JSON is the wire body.
    let env = Env::new();
    env.ok("GcBucketCompare", Response::GcBucketCompare(answer.clone()));
    let o = env.run(&["gc", "vol1", "--bucket-compare", "--json"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    let back: BucketCompare = serde_json::from_str(&o.stdout).expect("the wire body");
    assert_eq!(back, answer);
    // A refusal of the daemon shows as its own error.
    let env = Env::new();
    env.err("GcBucketCompare", ErrorCode::Invalid, "needs a backend");
    let o = env.run(&["gc", "vol1", "--bucket-compare"]);
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(o.stderr.contains("needs a backend"), "{}", o.stderr);
    // It stands alone: no pass, no dry run, no scan, no status with it.
    for other in ["--dry-run", "--remote-scan", "--status"] {
        let env = Env::new();
        assert_eq!(
            env.run(&["gc", "vol1", "--bucket-compare", other]).code,
            2,
            "{other}"
        );
        assert!(env.server.requests().is_empty(), "{other}");
    }
}

// ---- backend ------------------------------------------------------------

#[test]
fn backend_add_sends_the_fields_and_prints_the_notice() {
    let env = Env::new();
    plain_status(&env, VolumeMode::Integrity);
    added(&env);
    let o = env.run(&["backend", "add", "vol1", "s3://bkt/pre"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    assert_eq!(
        env.server.requests(),
        vec![
            Request::VolumeStatus(NameParam {
                name: "vol1".into()
            }),
            Request::BackendAdd(add_req("vol1")),
        ]
    );
    common::assert_snapshot("backend-added.txt", &o.stdout);
    assert!(o.stderr.contains("integrity.key"), "{}", o.stderr);
    common::assert_snapshot("key-material-note.txt", &o.stderr);

    let env = Env::new();
    plain_status(&env, VolumeMode::Encrypted);
    added(&env);
    let o = env.run(&[
        "backend",
        "add",
        "vol1",
        "s3://bkt/pre",
        "--id",
        "second",
        "--keep-store",
        "--accept-warnings",
        "--role",
        "mirror",
    ]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    let want = BackendAdd {
        id: "second".into(),
        keep_store: true,
        accept_warnings: true,
        role: BackendRole::Mirror,
        ..add_req("vol1")
    };
    assert_eq!(env.server.requests()[1], Request::BackendAdd(want));
}

#[test]
fn backend_add_plain_needs_yes_without_a_terminal() {
    let env = Env::new();
    plain_status(&env, VolumeMode::Plain);
    added(&env);
    // No terminal (stdin is /dev/null) and no --yes: a refusal, nothing added.
    let o = env.run(&["backend", "add", "vol1", "s3://bkt/pre"]);
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(o.stderr.contains("needs --yes"), "{}", o.stderr);
    assert!(
        o.stderr.contains("corruption only"),
        "the warning is printed"
    );
    assert!(
        !env.server
            .requests()
            .iter()
            .any(|r| matches!(r, Request::BackendAdd(_))),
        "no add was sent"
    );
    // A piped "y" is not an answer either.
    let o = env.run_stdin(&["backend", "add", "vol1", "s3://bkt/pre"], b"y\n");
    assert_eq!(o.code, 2, "{}", o.stderr);
}

#[test]
fn backend_add_plain_with_yes_acknowledges_the_warning() {
    let env = Env::new();
    plain_status(&env, VolumeMode::Plain);
    added(&env);
    let o = env.run(&["backend", "add", "vol1", "s3://bkt/pre", "--yes"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    common::assert_snapshot("plain-backend-warning.txt", o.stderr.trim_end_matches('\n'));
    let want = BackendAdd {
        ack_plain: true,
        ..add_req("vol1")
    };
    assert_eq!(env.server.requests()[1], Request::BackendAdd(want));
    assert!(
        !o.stderr.contains("integrity.key"),
        "a plain volume has no key to keep: {}",
        o.stderr
    );
}

#[test]
fn backend_add_keyed_volumes_need_no_yes() {
    for mode in [VolumeMode::Integrity, VolumeMode::Encrypted] {
        let env = Env::new();
        plain_status(&env, mode);
        added(&env);
        let o = env.run(&["backend", "add", "vol1", "s3://bkt/pre"]);
        assert_eq!(o.code, 0, "{mode:?}: {}", o.stderr);
        assert!(!o.stderr.contains("corruption only"), "{}", o.stderr);
        assert_eq!(
            env.server.requests()[1],
            Request::BackendAdd(add_req("vol1")),
            "ack_plain stays false"
        );
    }
}

#[test]
fn backend_add_mirror_answer_is_shown_verbatim() {
    let env = Env::new();
    plain_status(&env, VolumeMode::Integrity);
    env.err(
        "BackendAdd",
        ErrorCode::Unsupported,
        unsupported::BACKEND_ROLE_MIRROR,
    );
    let o = env.run(&["backend", "add", "vol1", "s3://bkt/pre", "--role", "mirror"]);
    assert_eq!(o.code, 2);
    assert!(
        o.stderr.contains(unsupported::BACKEND_ROLE_MIRROR),
        "{}",
        o.stderr
    );
}

#[test]
fn urls_with_credentials_are_refused_and_never_echoed() {
    const CANARY: &str = "canary-9c1e47ab-Qx";
    for args in [
        vec![
            "backend",
            "add",
            "vol1",
            "s3://AKIA:canary-9c1e47ab-Qx@bkt/p",
        ],
        vec!["backend", "add", "vol1", "s3://canary-9c1e47ab-Qx@bkt/p"],
        vec![
            "volume",
            "import",
            "vol2",
            "s3://AKIA:canary-9c1e47ab-Qx@bkt/p",
            "--dir",
            "/d",
        ],
    ] {
        let env = Env::new();
        plain_status(&env, VolumeMode::Integrity);
        added(&env);
        let o = env.run(&args);
        assert_eq!(o.code, 2, "{args:?}: {}", o.stderr);
        assert!(o.stderr.contains("credentials"), "{}", o.stderr);
        assert!(!o.stdout.contains(CANARY) && !o.stderr.contains(CANARY));
        assert!(env.server.requests().is_empty(), "{args:?}: nothing sent");
    }
    // An @ in the path is not userinfo.
    let env = Env::new();
    plain_status(&env, VolumeMode::Integrity);
    added(&env);
    let o = env.run(&["backend", "add", "vol1", "s3://bkt/a@b"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
}

#[test]
fn backend_ls_prints_a_table_and_json() {
    let env = Env::new();
    env.ok(
        "BackendList",
        Response::BackendList {
            backends: vec![
                BackendRow {
                    id: "main".into(),
                    url: "s3://bkt/pre".into(),
                    role: BackendRole::Authority,
                    state: BackendRowState::InSync,
                    authority: true,
                },
                BackendRow {
                    id: "second".into(),
                    url: "s3://other/x".into(),
                    role: BackendRole::Mirror,
                    state: BackendRowState::CatchingUp,
                    authority: false,
                },
            ],
        },
    );
    let o = env.run(&["backend", "ls", "vol1"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    common::assert_snapshot("backend-ls.txt", &o.stdout);
    let j = env.run(&["backend", "ls", "vol1", "--json"]);
    let v: serde_json::Value = serde_json::from_str(&j.stdout).expect("json");
    assert_eq!(v.as_array().map(Vec::len), Some(2), "{}", j.stdout);
    assert_eq!(
        env.server.requests()[0],
        Request::BackendList(NameParam {
            name: "vol1".into()
        })
    );
    env.ok("BackendList", Response::BackendList { backends: vec![] });
    assert_eq!(env.run(&["backend", "ls", "vol1"]).stdout, "no backends\n");
}

// ---- volume import ------------------------------------------------------

fn imported(env: &Env) {
    env.ok(
        "VolumeImport",
        Response::VolumeImported(VolumeImported {
            uuid: "11111111-2222-3333-4444-555555555555".into(),
            tip_seq: 42,
            mode: VolumeMode::Integrity,
            tier: VolumeTier::Cache,
            index: ImportIndex::Lazy,
        }),
    );
}

fn import_requests(env: &Env) -> Vec<VolumeImport> {
    env.server
        .requests()
        .into_iter()
        .filter_map(|r| match r {
            Request::VolumeImport(i) => Some(i),
            _ => None,
        })
        .collect()
}

#[test]
fn import_sends_the_fields() {
    let env = Env::new();
    imported(&env);
    let o = env.run(&["volume", "import", "vol2", "s3://bkt/pre", "--dir", "rel/d"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    common::assert_snapshot("volume-imported.txt", &o.stdout);
    let d = env.dir.path().display();
    assert_eq!(
        import_requests(&env),
        vec![VolumeImport {
            name: "vol2".into(),
            url: "s3://bkt/pre".into(),
            dir: format!("{d}/rel/d"),
            backend: None,
            credential: None,
            force: false,
        }]
    );

    let env = Env::new();
    imported(&env);
    let fp = "ab".repeat(16);
    let o = env.run(&[
        "volume",
        "import",
        "vol2",
        "s3://bkt/pre",
        "--dir",
        "/d",
        "--backend",
        "second",
        "--key-file",
        "k.key",
        "--fingerprint",
        &fp,
    ]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    let d = env.dir.path().display();
    let reqs = import_requests(&env);
    assert_eq!(reqs[0].backend.as_deref(), Some("second"));
    assert_eq!(
        reqs[0].credential,
        Some(Credential {
            passphrase: None,
            key_file: Some(format!("{d}/k.key")),
            fingerprint: Some(fp),
            mode: None,
        })
    );
}

#[test]
fn import_force_prints_its_consequence_and_needs_yes() {
    let env = Env::new();
    imported(&env);
    let args = [
        "volume",
        "import",
        "vol2",
        "s3://bkt/pre",
        "--dir",
        "/d",
        "--force",
    ];
    let o = env.run(&args);
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert!(
        o.stderr.contains("CONFIG says it is detached from its"),
        "{}",
        o.stderr
    );
    assert!(o.stderr.contains("--force needs --yes"), "{}", o.stderr);
    assert!(env.server.requests().is_empty());
    let o = env.run_stdin(&args, b"y\n");
    assert_eq!(
        o.code, 2,
        "a terminal-style answer is not --yes: {}",
        o.stderr
    );
    let mut with_yes = args.to_vec();
    with_yes.push("--yes");
    let o = env.run(&with_yes);
    assert_eq!(o.code, 0, "{}", o.stderr);
    common::assert_snapshot("force-consequence.txt", &o.stderr);
    assert!(import_requests(&env)[0].force);
}

#[test]
fn import_passphrase_reaches_the_daemon_and_no_output() {
    const CANARY: &str = "canary-3d58f0aa-Lm";
    let env = Env::new();
    imported(&env);
    let o = env.run_stdin(
        &[
            "volume",
            "import",
            "vol2",
            "s3://bkt/pre",
            "--dir",
            "/d",
            "--passphrase-fd",
            "0",
        ],
        CANARY.as_bytes(),
    );
    assert_eq!(o.code, 0, "{}", o.stderr);
    let reqs = import_requests(&env);
    let secret = reqs[0]
        .credential
        .as_ref()
        .and_then(|c| c.passphrase.as_ref())
        .expect("passphrase on the wire");
    assert_eq!(secret.expose(), CANARY.as_bytes());
    assert!(!o.stdout.contains(CANARY) && !o.stderr.contains(CANARY));
    assert!(
        !format!("{:?}", env.server.requests()).contains(CANARY),
        "Debug redacts"
    );
}

// ---- mode ---------------------------------------------------------------

#[test]
fn mode_words_and_flags_reach_the_request() {
    for (args, want) in [
        (
            vec![
                "mode",
                "vol1",
                "async",
                "--interval",
                "30s",
                "--max-unsynced",
                "1G",
            ],
            ModeRequest {
                name: "vol1".into(),
                mode: ModeKind::Async,
                interval_ms: Some(30_000),
                max_unsynced: Some(1 << 30),
            },
        ),
        (
            vec!["mode", "vol1", "async"],
            ModeRequest {
                name: "vol1".into(),
                mode: ModeKind::Async,
                interval_ms: None,
                max_unsynced: None,
            },
        ),
        (
            vec!["mode", "vol1", "local"],
            ModeRequest {
                name: "vol1".into(),
                mode: ModeKind::Local,
                interval_ms: None,
                max_unsynced: None,
            },
        ),
        (
            vec!["mode", "vol1", "write-through"],
            ModeRequest {
                name: "vol1".into(),
                mode: ModeKind::WriteThrough,
                interval_ms: None,
                max_unsynced: None,
            },
        ),
    ] {
        let env = Env::new();
        env.ok(
            "Mode",
            Response::Mode {
                mode: want.mode,
                applied: ModeApplied::NextAttach,
            },
        );
        let o = env.run(&args);
        assert_eq!(o.code, 0, "{args:?}: {}", o.stderr);
        assert_eq!(env.server.requests(), vec![Request::Mode(want)], "{args:?}");
        assert!(o.stdout.contains("at the next attach"), "{}", o.stdout);
    }
}

#[test]
fn mode_unsupported_answers_are_shown_verbatim() {
    for (word, text) in [
        ("sync", unsupported::MODE_SYNC),
        ("write-through", unsupported::MODE_WRITE_THROUGH),
        ("local", unsupported::MODE_LOCAL_WITH_BACKEND),
    ] {
        let env = Env::new();
        env.err("Mode", ErrorCode::Unsupported, text);
        let o = env.run(&["mode", "vol1", word]);
        assert_eq!(o.code, 2, "{word}");
        assert!(o.stderr.contains(text), "{word}: {}", o.stderr);
        assert!(o.stderr.contains("unsupported"), "{}", o.stderr);
    }
}

#[test]
fn mode_flags_apply_to_async_only() {
    let env = Env::new();
    for args in [
        ["mode", "vol1", "local", "--interval", "5s"],
        ["mode", "vol1", "sync", "--max-unsynced", "1G"],
    ] {
        let o = env.run(&args);
        assert_eq!(o.code, 2, "{args:?}: {}", o.stderr);
    }
    assert_eq!(env.run(&["mode", "vol1", "bogus"]).code, 2);
    assert!(env.server.requests().is_empty());
}

// ---- gc --remote-scan ---------------------------------------------------

#[test]
fn gc_remote_scan_is_sent_and_reported() {
    let env = Env::new();
    let pass = GcPassSummary {
        pass: 3,
        scan: Some(ScanSummary {
            packs: 4,
            runs: 5,
            commits: Some(6),
            evidence: 7,
            unknown: 1,
            complete: true,
        }),
        ..GcPassSummary::default()
    };
    env.ok("Gc", Response::Gc(pass));
    let o = env.run(&["gc", "vol1", "--remote-scan"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    common::assert_snapshot("gc-remote-scan.txt", &o.stdout);
    assert_eq!(
        env.server.requests(),
        vec![Request::Gc(GcRequest {
            name: "vol1".into(),
            dry_run: false,
            remote_scan: true,
        })]
    );
    let j = env.run(&["gc", "vol1", "--remote-scan", "--json"]);
    assert!(j.stdout.contains("\"scan\""), "{}", j.stdout);
    // An unfinished listing says so.
    let pass = GcPassSummary {
        scan: Some(ScanSummary {
            commits: None,
            complete: false,
            ..ScanSummary::default()
        }),
        ..GcPassSummary::default()
    };
    env.ok("Gc", Response::Gc(pass));
    let o = env.run(&["gc", "vol1", "--remote-scan"]);
    assert!(o.stdout.contains("not finished"), "{}", o.stdout);
    assert!(o.stdout.contains("did not reach its end"), "{}", o.stdout);
    // Without the flag no scan is asked for and none is printed.
    let env = Env::new();
    env.ok("Gc", Response::Gc(GcPassSummary::default()));
    let o = env.run(&["gc", "vol1"]);
    assert!(!o.stdout.contains("remote scan"), "{}", o.stdout);
    assert!(matches!(&env.server.requests()[0], Request::Gc(g) if !g.remote_scan));
    assert_eq!(
        env.run(&["gc", "vol1", "--remote-scan", "--status"]).code,
        2
    );
}

#[test]
fn gc_dry_run_with_a_backend_shows_the_daemons_refusal() {
    let env = Env::new();
    env.err(
        "Gc",
        ErrorCode::Unsupported,
        unsupported::GC_DRY_RUN_WITH_BACKEND,
    );
    let o = env.run(&["gc", "vol1", "--dry-run"]);
    assert_eq!(o.code, 2);
    assert!(
        o.stderr.contains(unsupported::GC_DRY_RUN_WITH_BACKEND),
        "{}",
        o.stderr
    );
}

// ---- doctor -------------------------------------------------------------

#[test]
fn doctor_exits_2_for_a_bad_target_and_a_refused_one() {
    let env = Env::new();
    // Parse failure: nothing is reported, nothing is sent to the daemon.
    let o = env.run(&["doctor", "http://bucket/x"]);
    assert_eq!(o.code, 2, "{}", o.stderr);
    assert_eq!(o.stdout, "");
    assert!(o.stderr.contains("must start with s3://"), "{}", o.stderr);
    // A refused connection: the run cannot finish.
    let o = env.run_env(
        &[
            "doctor",
            "s3://bkt/p?region=r&endpoint=http://127.0.0.1:9&allow_http=1",
        ],
        &[
            ("LUNIX_S3_DOCTOR_ACCESS_KEY_ID", "AKIDSENTINEL000"),
            ("LUNIX_S3_DOCTOR_SECRET_ACCESS_KEY", "SECRETSENTINEL000"),
        ],
    );
    assert_eq!(o.code, 2, "{}{}", o.stdout, o.stderr);
    assert!(env.server.requests().is_empty(), "doctor needs no daemon");
}

// ---- fsck --bucket -------------------------------------------------------

const BUCKET_URL: &str = "s3://bkt/p?region=r&endpoint=http://127.0.0.1:9&allow_http=1";
const FSCK_UUID: &str = "41414141-4141-4141-4141-414141414141";

/// A volume directory `<root>/<uuid>/volume.json` for `lunix fsck v1 --dir`.
fn fsck_root(env: &Env) -> std::path::PathBuf {
    let root = env.dir.path().join("vols");
    let dir = root.join(FSCK_UUID);
    std::fs::create_dir_all(&dir).unwrap();
    let json = lunix_format::local::VolumeJson::new("v1", &dir.to_string_lossy());
    std::fs::write(dir.join("volume.json"), json.to_json_pretty().unwrap()).unwrap();
    root
}

#[test]
fn fsck_bucket_flag_rules_are_usage_errors_exit_64() {
    let env = Env::new();
    let root = fsck_root(&env);
    let dir = root.to_string_lossy().into_owned();
    let cases: Vec<Vec<&str>> = vec![
        vec![
            "fsck", "v1", "--dir", &dir, "--bucket", BUCKET_URL, "--repair",
        ],
        vec![
            "fsck",
            "v1",
            "--dir",
            &dir,
            "--bucket",
            BUCKET_URL,
            "--rebuild-index",
        ],
        vec![
            "fsck", "v1", "--dir", &dir, "--bucket", BUCKET_URL, "--sample", "10",
        ],
        vec![
            "fsck", "v1", "--dir", &dir, "--bucket", BUCKET_URL, "--deep", "--sample", "0%",
        ],
        vec![
            "fsck", "v1", "--dir", &dir, "--bucket", BUCKET_URL, "--rate", "0",
        ],
        vec![
            "fsck",
            "v1",
            "--dir",
            &dir,
            "--bucket",
            BUCKET_URL,
            "--retain-last",
            "0",
        ],
        vec![
            "fsck", "v1", "--dir", &dir, "--bucket", BUCKET_URL, "--volume", "x",
        ],
        vec!["fsck", "v1", "--dir", &dir, "--volume", FSCK_UUID],
        vec!["fsck", "v1", "--dir", &dir, "--rate", "5"],
    ];
    for args in cases {
        let o = env.run(&args);
        assert_eq!(o.code, 64, "{args:?}: {}{}", o.stdout, o.stderr);
    }
    assert!(
        env.server.requests().is_empty(),
        "no daemon call was needed"
    );
}

#[test]
fn fsck_bucket_refuses_a_url_with_credentials_without_echoing_it() {
    let env = Env::new();
    let root = fsck_root(&env);
    let o = env.run(&[
        "fsck",
        "v1",
        "--dir",
        &root.to_string_lossy(),
        "--bucket",
        "s3://AKIDSENTINEL:SECRETSENTINEL@bkt/p",
    ]);
    assert_eq!(o.code, 64, "{}", o.stderr);
    for text in [&o.stdout, &o.stderr] {
        assert!(!text.contains("SENTINEL"), "{text}");
    }
}

#[test]
fn fsck_bucket_with_an_unreachable_bucket_exits_2_and_leaks_no_key() {
    // One run (the client retries a refused connection for a while): the
    // JSON document carries the process exit code.
    let env = Env::new();
    let root = fsck_root(&env);
    let o = env.run_env(
        &[
            "fsck",
            "v1",
            "--dir",
            &root.to_string_lossy(),
            "--bucket",
            BUCKET_URL,
            "--json",
        ],
        &[
            ("LUNIX_S3_FSCK_ACCESS_KEY_ID", "AKIDSENTINEL000"),
            ("LUNIX_S3_FSCK_SECRET_ACCESS_KEY", "SECRETSENTINEL000"),
        ],
    );
    assert_eq!(o.code, 2, "{}{}", o.stdout, o.stderr);
    let doc: serde_json::Value = serde_json::from_str(&o.stdout).expect("json");
    assert_eq!(doc["exit"], 2, "{}", o.stdout);
    for text in [&o.stdout, &o.stderr] {
        assert!(!text.contains("SENTINEL"), "{text}");
    }
    assert!(
        env.server.requests().is_empty(),
        "the bucket check needs no daemon"
    );
}

// ---- status.backend and the add notices -----------------------------------

fn backend_status_full() -> BackendStatus {
    BackendStatus {
        authority_epoch: 7,
        lease: LeaseStatus {
            state: "held".into(),
            valid_for_ms: Some(25_000),
            holder: Some("host-a".into()),
        },
        fence: "armed".into(),
        unsynced_bytes: 3 << 20,
        unsynced_max: 64 << 20,
        rpo_age_ms: Some(1_500),
        authority_tip: 41,
        published_cut_seq: 39,
        index_state: IndexState::Lazy {
            runs_left: Some(12),
        },
        requests: RequestCounts {
            get: 101,
            put: 102,
            list: 103,
            head: 104,
            delete: 105,
            errors: Some(6),
        },
        hedges: 8,
        cache_hit_ratio: Some(0.875),
        slab_bytes: 5 << 30,
        evicted_segments: 9,
        remote_read_timeouts: 10,
        cold_rmw: 11,
        remote_trusted: true,
        outage_exposure: Some(2 << 20),
        set_aside_bytes: 4096,
        publish: PublishStatus {
            state: "publishing".into(),
            fatal: None,
        },
        remote_gc: RemoteGcStatus {
            armed: true,
            closed: false,
            compaction_off_until_reattach: false,
            kinds_closed: false,
            heads_closed: false,
            commit_reads_closed: false,
            scan_age_ms: Some(90_000),
            ambiguous: 2,
            sent: 31,
            uncondemned_after_send: 3,
            uncondemned_marked: 4,
            runs_without_local_file: Some(5),
            starts_at_next_attach: false,
            kind_read_backoffs: 6,
            repair: RepairStatus::default(),
            unproven: 0,
            list_lost: false,
        },
        warm: WarmStatus {
            phase: "runs".into(),
            left: 13,
        },
        eviction: EvictionStatus::Running,
        attach_note: None,
    }
}

fn status_with(b: BackendStatus) -> Response {
    let mut body = status_body("vol1", VolumeMode::Integrity);
    body.backend = Some(b);
    Response::VolumeStatus(Box::new(body))
}

#[test]
fn status_prints_every_backend_field() {
    let env = Env::new();
    env.ok("VolumeStatus", status_with(backend_status_full()));
    let o = env.run(&["status", "vol1"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    common::assert_snapshot("status-backend.txt", &o.stdout);
    // Each figure appears once under its own words.
    for want in [
        "authority epoch 7",
        "valid for 25 s",
        "holder host-a",
        "armed",
        "3 MiB of at most 64 MiB",
        "published cut seq 39",
        "authority tip seq 41",
        "lazy, 12 runs left",
        "runs, 13 left",
        "101 get, 102 put, 103 list, 104 head, 105 delete, 6 failed, 8 hedged",
        "hit ratio 0.88",
        "slab 5 GiB",
        "9 segments evicted",
        "10 remote read timeouts",
        "11 cold read-modify-writes",
        "bucket eviction  running",
        "trusted for deletes",
        "outage exposure 2 MiB",
        "4 KiB (4096 bytes) of unpublished commits",
        "last scan 90 s ago",
        "31 deletes sent, 2 ambiguous",
        "3 after a delete was sent, 4 still marked",
        "5 index runs in the bucket have no local file",
        "6 passes put off",
    ] {
        assert!(o.stdout.contains(want), "missing {want:?} in\n{}", o.stdout);
    }
    // No backend, no backend lines.
    let env = Env::new();
    plain_status(&env, VolumeMode::Integrity);
    let o = env.run(&["status", "vol1"]);
    assert!(!o.stdout.contains("bucket"), "{}", o.stdout);
    assert!(!o.stdout.contains("remote gc"), "{}", o.stdout);
}

#[test]
fn status_says_why_a_backend_volume_is_not_attached_or_not_collecting() {
    let mut b = backend_status_full();
    b.attach_note = Some("attach needed: bucket unreachable".into());
    b.lease.state = "none".into();
    b.lease.valid_for_ms = None;
    b.lease.holder = None;
    b.cache_hit_ratio = None;
    b.eviction = EvictionStatus::NoEvictorCondemnedList;
    b.remote_gc = RemoteGcStatus {
        armed: false,
        closed: true,
        compaction_off_until_reattach: true,
        kinds_closed: true,
        heads_closed: true,
        commit_reads_closed: true,
        scan_age_ms: None,
        starts_at_next_attach: true,
        ..RemoteGcStatus::default()
    };
    b.publish.fatal = Some("lease lost".into());
    // The figures the daemon has no source for are absent, and print as such
    // (review m16i M2), not as a zero that reads healthy.
    b.index_state = IndexState::Lazy { runs_left: None };
    b.rpo_age_ms = None;
    b.outage_exposure = None;
    b.requests.errors = None;
    b.set_aside_bytes = 0;
    b.remote_trusted = false;
    let env = Env::new();
    env.ok("VolumeStatus", status_with(b.clone()));
    let o = env.run(&["status", "vol1"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    common::assert_snapshot("status-backend-detached.txt", &o.stdout);
    for want in [
        "bucket           attach needed: bucket unreachable",
        "no evictor: condemned list",
        "remote gc starts at next attach",
        "off until the next attach",
        "kind evidence, head evidence, commit reads",
        "stopped by: lease lost",
        "hit ratio n/a",
        "not trusted for deletes",
        "no scan yet",
        "oldest n/a",
        "n/a failed",
        "outage exposure n/a",
        "lazy, runs left not counted yet",
    ] {
        assert!(o.stdout.contains(want), "missing {want:?} in\n{}", o.stdout);
    }
    assert!(!o.stdout.contains("set aside"), "{}", o.stdout);
    // The other eviction words and the closed state without the restart note.
    for (e, text) in [
        (EvictionStatus::NotStarted, "not started"),
        (
            EvictionStatus::StartsAtNextAttach,
            "eviction starts at next attach",
        ),
    ] {
        let mut b2 = b.clone();
        b2.eviction = e;
        b2.remote_gc.starts_at_next_attach = false;
        let env = Env::new();
        env.ok("VolumeStatus", status_with(b2));
        let o = env.run(&["status", "vol1"]);
        assert!(o.stdout.contains(text), "{text}: {}", o.stdout);
        assert!(
            !o.stdout.contains("starts at next attach, "),
            "{}",
            o.stdout
        );
        assert!(o.stdout.contains("closed, no scan yet"), "{}", o.stdout);
    }
}

#[test]
fn backend_add_notices_follow_what_the_daemon_started() {
    let env = Env::new();
    plain_status(&env, VolumeMode::Integrity);
    added(&env);
    let o = env.run(&["backend", "add", "vol1", "s3://bkt/pre"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    common::assert_snapshot("backend-added.txt", &o.stdout);
    assert!(!o.stdout.contains("eviction starts"), "{}", o.stdout);

    let env = Env::new();
    plain_status(&env, VolumeMode::Integrity);
    env.ok(
        "BackendAdd",
        Response::BackendAdded(BackendAdded {
            id: "main".into(),
            tier: VolumeTier::Cache,
            epoch: 3,
            evicting: false,
        }),
    );
    let o = env.run(&["backend", "add", "vol1", "s3://bkt/pre"]);
    assert_eq!(o.code, 0, "{}", o.stderr);
    common::assert_snapshot("backend-added-no-evictor.txt", &o.stdout);
}

// ---- no credential in any output ---------------------------------------

#[test]
fn sentinel_credentials_in_the_environment_reach_no_output() {
    const SENTINELS: [&str; 3] = ["AKIDSENTINEL111", "SECRETSENTINEL111", "TOKENSENTINEL111"];
    let envs = [
        ("LUNIX_S3_MAIN_ACCESS_KEY_ID", SENTINELS[0]),
        ("LUNIX_S3_MAIN_SECRET_ACCESS_KEY", SENTINELS[1]),
        ("LUNIX_S3_MAIN_SESSION_TOKEN", SENTINELS[2]),
        ("LUNIX_S3_DOCTOR_ACCESS_KEY_ID", SENTINELS[0]),
        ("LUNIX_S3_DOCTOR_SECRET_ACCESS_KEY", SENTINELS[1]),
        ("LUNIX_S3_DOCTOR_SESSION_TOKEN", SENTINELS[2]),
        ("AWS_ACCESS_KEY_ID", SENTINELS[0]),
        ("AWS_SECRET_ACCESS_KEY", SENTINELS[1]),
    ];
    let commands: Vec<Vec<&str>> = vec![
        vec!["backend", "add", "vol1", "s3://bkt/pre", "--yes"],
        vec!["backend", "ls", "vol1"],
        vec!["backend", "ls", "vol1", "--json"],
        vec!["volume", "import", "vol2", "s3://bkt/pre", "--dir", "/d"],
        vec!["attach", "vol1", "--wait", "--reclaim"],
        vec!["detach", "vol1", "--release"],
        vec!["mode", "vol1", "async"],
        vec!["gc", "vol1", "--remote-scan"],
        vec![
            "doctor",
            "s3://bkt/p?endpoint=http://127.0.0.1:9&allow_http=1&region=r",
        ],
        vec!["doctor", "http://bkt"],
        vec!["--help"],
        vec!["attach", "--help"],
        vec!["backend", "add", "--help"],
        vec!["doctor", "--help"],
    ];
    let mut ran = 0;
    for args in &commands {
        let env = Env::new();
        plain_status(&env, VolumeMode::Integrity);
        added(&env);
        env.ok("Attach", Response::Attached(attached()));
        detach_reply(&env, Some(DetachBody::Released { final_seq: 1 }));
        env.ok("BackendList", Response::BackendList { backends: vec![] });
        imported(&env);
        env.ok(
            "Mode",
            Response::Mode {
                mode: ModeKind::Async,
                applied: ModeApplied::Now,
            },
        );
        env.ok("Gc", Response::Gc(GcPassSummary::default()));
        let o = env.run_env(args, &envs);
        for s in SENTINELS {
            assert!(
                !o.stdout.contains(s) && !o.stderr.contains(s),
                "{args:?} printed a credential"
            );
        }
        // A daemon that fails does not make the CLI echo them either.
        ran += 1;
    }
    assert_eq!(ran, commands.len());
}
