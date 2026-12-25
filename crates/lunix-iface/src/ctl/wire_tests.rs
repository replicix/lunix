//! Tests of the M16 additions to the control protocol.

use super::*;
use crate::stats::EngineStats;

const NEW_CODES: [(ErrorCode, &str, u8); 9] = [
    (ErrorCode::Unsupported, "unsupported", 2),
    (ErrorCode::BucketUnreachable, "bucket_unreachable", 8),
    (ErrorCode::LeaseHeld, "lease_held", 9),
    (ErrorCode::LeaseUnreleased, "lease_unreleased", 13),
    (ErrorCode::LeaseStale, "lease_stale", 6),
    (ErrorCode::EpochBelowPin, "epoch_below_pin", 6),
    (ErrorCode::BackendNotConfigured, "backend_not_configured", 2),
    (ErrorCode::ClockSkew, "clock_skew", 2),
    (ErrorCode::IndexLazy, "index_lazy", 3),
];

#[test]
fn new_error_codes_round_trip_and_map_to_exit_codes() {
    for (code, name, exit) in NEW_CODES {
        let v = serde_json::to_value(code).expect("serialise code");
        assert_eq!(v, serde_json::json!(name));
        let back: ErrorCode = serde_json::from_value(v).expect("parse code");
        assert_eq!(back, code);
        assert_eq!(code.exit_code(), exit, "{name}");
        let frame = ResponseFrame::err(7, CtlError::new(code, "m"));
        let bytes = to_payload(&frame).expect("encode frame");
        let again: ResponseFrame = from_payload(&bytes).expect("decode frame");
        assert_eq!(again, frame);
    }
}

/// What an old client sees: its `ErrorCode` has `#[serde(other)] Unknown`, so a
/// code it lacks decodes as `Unknown` (exit 1).
#[test]
fn an_old_decoder_reads_a_new_code_as_unknown() {
    #[derive(Debug, PartialEq, serde::Deserialize)]
    #[serde(rename_all = "snake_case")]
    enum OldCode {
        Busy,
        #[serde(other)]
        Unknown,
    }
    for (_, name, _) in NEW_CODES {
        let old: OldCode = serde_json::from_value(serde_json::json!(name)).expect("old decode");
        assert_eq!(old, OldCode::Unknown, "{name}");
    }
    let known: OldCode = serde_json::from_value(serde_json::json!("busy")).expect("old decode");
    assert_eq!(known, OldCode::Busy);
    // And this crate's own `Unknown` stays the last, catching variant.
    let f: ErrorCode = serde_json::from_value(serde_json::json!("from_the_future")).expect("parse");
    assert_eq!(f, ErrorCode::Unknown);
}

fn requests() -> Vec<Request> {
    vec![
        Request::BackendAdd(BackendAdd {
            name: "v".into(),
            url: "s3://bucket/prefix".into(),
            id: "main".into(),
            role: BackendRole::Authority,
            keep_store: true,
            ack_plain: true,
            accept_warnings: true,
        }),
        Request::BackendList(NameParam { name: "v".into() }),
        Request::GcBucketCompare(NameParam { name: "v".into() }),
        Request::VolumeImport(VolumeImport {
            name: "v".into(),
            url: "s3://bucket/prefix".into(),
            dir: "/srv/v".into(),
            backend: Some("main".into()),
            credential: Some(Credential {
                passphrase: Some(Secret::new(vec![1, 2, 3])),
                key_file: Some("/k".into()),
                fingerprint: Some("0".repeat(32)),
                mode: Some(VolumeMode::Encrypted),
            }),
            force: true,
        }),
        Request::Mode(ModeRequest {
            name: "v".into(),
            mode: ModeKind::Async,
            interval_ms: Some(30_000),
            max_unsynced: Some(1 << 30),
        }),
    ]
}

fn responses() -> Vec<Response> {
    vec![
        Response::BackendAdded(BackendAdded {
            id: "main".into(),
            tier: VolumeTier::Cache,
            epoch: 3,
            evicting: true,
        }),
        Response::BackendList {
            backends: vec![BackendRow {
                id: "main".into(),
                url: "s3://bucket/prefix".into(),
                role: BackendRole::Authority,
                state: BackendRowState::InSync,
                authority: true,
            }],
        },
        Response::VolumeImported(VolumeImported {
            uuid: "u".into(),
            tip_seq: 9,
            mode: VolumeMode::Integrity,
            tier: VolumeTier::Cache,
            index: ImportIndex::Lazy,
        }),
        Response::Mode {
            mode: ModeKind::WriteThrough,
            applied: ModeApplied::NextAttach,
        },
        Response::GcBucketCompare(BucketCompare {
            complete: true,
            local: 9,
            on_bucket: 5,
            this_tenure: 1,
            listed: 1,
            repairing: 0,
            lost: 0,
            unaccounted: 1,
            not_before_ms: Some(1500),
            marked: false,
            cleared: false,
            list_lost: true,
        }),
    ]
}

fn backend_status() -> BackendStatus {
    BackendStatus {
        authority_epoch: 4,
        lease: LeaseStatus {
            state: "held".into(),
            valid_for_ms: Some(1000),
            holder: Some("h".into()),
        },
        fence: "none".into(),
        unsynced_bytes: 1,
        unsynced_max: 2,
        rpo_age_ms: Some(3),
        authority_tip: 4,
        published_cut_seq: 5,
        index_state: IndexState::Lazy { runs_left: Some(6) },
        requests: RequestCounts {
            get: 1,
            put: 2,
            list: 3,
            head: 4,
            delete: 5,
            errors: Some(6),
        },
        hedges: 7,
        cache_hit_ratio: Some(0.5),
        slab_bytes: 8,
        evicted_segments: 9,
        remote_read_timeouts: 10,
        cold_rmw: 11,
        remote_trusted: true,
        set_aside_bytes: 13,
        publish: PublishStatus {
            state: "idle".into(),
            fatal: Some("x".into()),
        },
        remote_gc: RemoteGcStatus {
            armed: true,
            closed: false,
            compaction_off_until_reattach: true,
            kinds_closed: false,
            heads_closed: true,
            commit_reads_closed: false,
            scan_age_ms: Some(14),
            ambiguous: 15,
            sent: 16,
            uncondemned_after_send: 17,
            uncondemned_marked: 19,
            runs_without_local_file: Some(20),
            starts_at_next_attach: true,
            kind_read_backoffs: 21,
            repair: RepairStatus {
                queued: 22,
                done: 23,
                lost: 24,
            },
            unproven: 25,
            list_lost: true,
        },
        warm: WarmStatus {
            phase: "runs".into(),
            left: 18,
        },
        eviction: EvictionStatus::NoEvictorCondemnedList,
        attach_note: Some("attach needed: x".into()),
    }
}

#[test]
fn every_new_request_and_answer_round_trips() {
    let reqs = requests();
    assert!(!reqs.is_empty());
    for (i, call) in reqs.into_iter().enumerate() {
        call.validate().expect("sample request is valid");
        let frame = RequestFrame::new(i as u64 + 1, call);
        let bytes = to_payload(&frame).expect("encode request");
        let back: RequestFrame = from_payload(&bytes).expect("decode request");
        assert_eq!(back, frame);
    }
    let resps = responses();
    assert!(!resps.is_empty());
    for (i, body) in resps.into_iter().enumerate() {
        let frame = ResponseFrame::ok(i as u64 + 1, body);
        let bytes = to_payload(&frame).expect("encode response");
        let back: ResponseFrame = from_payload(&bytes).expect("decode response");
        assert_eq!(back, frame);
    }
}

#[test]
fn status_sub_structures_and_new_states_round_trip() {
    let s = backend_status();
    let v = serde_json::to_value(&s).expect("serialise status");
    let back: BackendStatus = serde_json::from_value(v).expect("parse status");
    assert_eq!(back, s);
    assert_eq!(
        serde_json::to_value(IndexState::Complete).expect("serialise"),
        serde_json::json!("complete")
    );
    for state in [
        VolumeState::Detached,
        VolumeState::Attaching {
            step: "lease".into(),
            waited_ms: 5,
        },
        VolumeState::Detaching,
        VolumeState::Adding { step: "put".into() },
        VolumeState::Importing {
            step: "lazy".into(),
        },
    ] {
        let v = serde_json::to_value(&state).expect("serialise state");
        let back: VolumeState = serde_json::from_value(v).expect("parse state");
        assert_eq!(back, state);
    }
    for d in [
        DetachBody::Released { final_seq: 7 },
        DetachBody::LeftToExpire {
            reason: "bound".into(),
            unpublished_bytes: 9,
        },
        DetachBody::NotDurable {
            repairs_pending: 3,
            list_lost: true,
        },
        DetachBody::Fenced,
        DetachBody::Held,
    ] {
        let v = serde_json::to_value(&d).expect("serialise detach body");
        let back: DetachBody = serde_json::from_value(v).expect("parse detach body");
        assert_eq!(back, d);
    }
    let scan = ScanSummary {
        packs: 1,
        runs: 2,
        commits: None,
        evidence: 3,
        unknown: 4,
        complete: false,
    };
    let v = serde_json::to_value(scan).expect("serialise scan");
    assert_eq!(
        serde_json::from_value::<ScanSummary>(v).expect("parse scan"),
        scan
    );
}

/// An unsourced figure is absent, never a zero (review m16i M2): the fields
/// default to `None` when an older daemon omits them, and a `None` survives a
/// round trip as absent.
#[test]
fn unsourced_status_figures_are_absent_not_zero() {
    let bare: BackendStatus = serde_json::from_value(serde_json::json!({
        "authority_epoch": 1, "lease": {"state": "held"}, "fence": "live",
        "unsynced_bytes": 0, "unsynced_max": 0, "authority_tip": 0,
        "published_cut_seq": 0, "index_state": {"lazy": {}},
        "requests": {"get": 0, "put": 0, "list": 0, "head": 0, "delete": 0},
        "hedges": 0, "slab_bytes": 0, "evicted_segments": 0,
        "remote_read_timeouts": 0, "cold_rmw": 0, "remote_trusted": false,
        "set_aside_bytes": 0, "publish": {"state": "idle"},
        "remote_gc": {"armed": false, "closed": false,
            "compaction_off_until_reattach": false, "kinds_closed": false,
            "heads_closed": false, "commit_reads_closed": false,
            "ambiguous": 0, "sent": 0, "uncondemned_after_send": 0},
        "warm": {"phase": "", "left": 0}
    }))
    .expect("an answer without the unsourced figures parses");
    assert_eq!(bare.rpo_age_ms, None);
    assert_eq!(bare.requests.errors, None);
    assert_eq!(bare.remote_gc.runs_without_local_file, None);
    assert_eq!(bare.index_state, IndexState::Lazy { runs_left: None });
    let v = serde_json::to_value(&bare).expect("serialise");
    // M17 c: the figure with no source was removed, not left absent.
    assert!(
        v.get("outage_exposure").is_none(),
        "the status carries no outage figure: {v}"
    );
    let back: BackendStatus = serde_json::from_value(v).expect("parse");
    assert_eq!(back, bare);
}

#[test]
fn new_requests_default_their_optional_fields_and_deny_unknown_ones() {
    let a: BackendAdd =
        serde_json::from_value(serde_json::json!({"name": "v", "url": "s3://b"})).expect("parse");
    assert_eq!(a.id, "main");
    assert_eq!(a.role, BackendRole::Authority);
    assert!(!a.keep_store && !a.ack_plain && !a.accept_warnings);
    let bad = serde_json::from_value::<BackendAdd>(
        serde_json::json!({"name": "v", "url": "s3://b", "access_key": "x"}),
    );
    assert!(bad.is_err());
    let i: VolumeImport =
        serde_json::from_value(serde_json::json!({"name": "v", "url": "s3://b", "dir": "/d"}))
            .expect("parse");
    assert_eq!((i.backend, i.credential, i.force), (None, None, false));
}

#[test]
fn new_requests_are_validated() {
    let ok = requests();
    for r in &ok {
        r.validate().expect("valid sample");
    }
    let mut a = BackendAdd {
        name: "v".into(),
        url: "s3://b".into(),
        id: "main".into(),
        role: BackendRole::Authority,
        keep_store: false,
        ack_plain: false,
        accept_warnings: false,
    };
    a.id = "Bad Id".into();
    assert!(Request::BackendAdd(a.clone()).validate().is_err());
    a.id = "main".into();
    a.url = "s3://b\n".into();
    assert!(Request::BackendAdd(a).validate().is_err());
    let m = ModeRequest {
        name: "v".into(),
        mode: ModeKind::Async,
        interval_ms: Some(0),
        max_unsynced: None,
    };
    assert!(Request::Mode(m).validate().is_err());
    // `volume.json` refuses a zero bound: it is refused before it persists.
    let m = ModeRequest {
        name: "v".into(),
        mode: ModeKind::Async,
        interval_ms: None,
        max_unsynced: Some(0),
    };
    assert!(Request::Mode(m.clone()).validate().is_err());
    let m = ModeRequest {
        max_unsynced: Some(1),
        ..m
    };
    Request::Mode(m).validate().expect("a positive bound");
    // A release that does not wait for its publish contradicts itself.
    let d = |release, no_wait| {
        Request::Detach(Detach {
            name: "v".into(),
            release,
            no_wait,
        })
    };
    assert!(d(true, true).validate().is_err());
    for (release, no_wait) in [(true, false), (false, true), (false, false)] {
        d(release, no_wait).validate().expect("a consistent detach");
    }
    let i = VolumeImport {
        name: "v".into(),
        url: "s3://b".into(),
        dir: "relative".into(),
        backend: None,
        credential: None,
        force: false,
    };
    assert!(Request::VolumeImport(i).validate().is_err());
}

/// The control protocol never carries a credential of the bucket (G14b): a
/// request's fields are walked, and a name like a secret may appear only
/// inside the existing `Credential` (volume key material). `VolumeCreate`
/// predates the bucket and carries volume key material by design; it is not
/// walked.
fn secret_like(name: &str) -> bool {
    let n = name.to_ascii_lowercase();
    ["key", "secret", "token", "password", "passphrase"]
        .iter()
        .any(|p| n.contains(p))
}

fn offenders(v: &serde_json::Value, path: &str, seen: &mut usize, out: &mut Vec<String>) {
    match v {
        serde_json::Value::Object(m) => {
            for (k, child) in m {
                *seen += 1;
                let here = format!("{path}.{k}");
                if k == "credential" {
                    continue;
                }
                if secret_like(k) {
                    out.push(here.clone());
                }
                offenders(child, &here, seen, out);
            }
        }
        serde_json::Value::Array(a) => {
            for child in a {
                offenders(child, path, seen, out);
            }
        }
        _ => {}
    }
}

#[test]
fn ctl_schema_has_no_secret_field() {
    let mut calls = requests();
    calls.push(Request::Attach(Attach {
        name: "v".into(),
        queues: Some(1),
        depth: Some(1),
        cpus: Some("0".into()),
        max_io_buf_bytes: Some(MAX_IO_BUF),
        credential: Some(Credential::default()),
        on_journal_damage: Some(JournalDamagePolicy::Wipe),
        allow_unverifiable_fork: true,
        wait_ms: Some(1),
        wait_default: true,
        steal: true,
        reclaim: true,
        floor_override: true,
    }));
    calls.push(Request::Gc(GcRequest {
        name: "v".into(),
        dry_run: true,
        remote_scan: true,
    }));
    calls.push(Request::Detach(Detach {
        name: "v".into(),
        release: false,
        no_wait: true,
    }));
    let mut seen = 0;
    let mut out = Vec::new();
    for call in &calls {
        let v = serde_json::to_value(RequestFrame::new(1, call.clone())).expect("serialise");
        offenders(&v, "", &mut seen, &mut out);
    }
    assert!(seen > 20, "the walk saw only {seen} keys");
    assert!(out.is_empty(), "secret-like request fields: {out:?}");
    // The walker finds what it must: a bucket key field would be caught.
    let mut caught = Vec::new();
    offenders(
        &serde_json::json!({"params": {"secret_access_key": "x"}}),
        "",
        &mut seen,
        &mut caught,
    );
    assert_eq!(caught.len(), 1);
    // The answers carry no secret either.
    let mut bad = Vec::new();
    for r in responses() {
        let v = serde_json::to_value(&r).expect("serialise");
        offenders(&v, "", &mut seen, &mut bad);
    }
    let v = serde_json::to_value(backend_status()).expect("serialise");
    offenders(&v, "", &mut seen, &mut bad);
    assert!(bad.is_empty(), "secret-like answer fields: {bad:?}");
}

#[test]
fn unsupported_texts_are_verbatim() {
    use super::unsupported as u;
    assert_eq!(u::FLOOR_OVERRIDE, "attach --floor-override: not supported yet; to attach a restored bucket, delete the stale lease object by hand (docs: reference/attach-matrix.md, restored bucket), then attach again");
    assert_eq!(
        u::MODE_SYNC,
        "mode sync: not supported yet; it arrives in phase 3"
    );
    assert_eq!(
        u::MODE_WRITE_THROUGH,
        "mode write-through: not supported yet; it arrives in phase 3"
    );
    assert_eq!(
        u::LOCAL_NONE,
        "local none: not supported yet; it arrives in phase 3"
    );
    assert_eq!(u::MODE_LOCAL_WITH_BACKEND, "mode local on a volume with a backend means removing its last backend; it arrives in phase 5");
    assert_eq!(
        u::BACKEND_ROLE_MIRROR,
        "backend role mirror: not supported yet; it arrives in phase 5"
    );
    assert_eq!(u::KEEP_STORE_STALE, "attach of a keep-store volume that is behind the bucket needs hydration; it arrives in phase 5; re-import it as a cache volume");
    assert_eq!(u::GC_DRY_RUN_WITH_BACKEND, "gc --dry-run on a volume with a backend judges commits by the local rule only; use fsck --bucket");
    assert_eq!(
        u::IMPORT_AT_COMMIT,
        "import --at-commit: arrives in phase 4"
    );
}

#[test]
fn unsupported_texts_name_what_they_refuse_and_fit_an_error() {
    use super::unsupported as u;
    assert_eq!(u::ALL.len(), 9);
    for (lead, text) in u::ALL {
        assert!(!text.is_empty());
        assert!(text.starts_with(lead), "{text:?} must start with {lead:?}");
        assert!(text.chars().count() <= CtlError::MAX_MESSAGE, "{lead}");
        // Not cut by `CtlError::new`.
        assert_eq!(CtlError::new(ErrorCode::Unsupported, text).message, text);
    }
    let distinct: std::collections::BTreeSet<_> = u::ALL.iter().map(|(_, t)| *t).collect();
    assert_eq!(distinct.len(), u::ALL.len());
}

fn status_body(backend: Option<BackendStatus>) -> VolumeStatusBody {
    VolumeStatusBody {
        name: "v".into(),
        uuid: "11111111-2222-3333-4444-555555555555".into(),
        state: VolumeState::Detached,
        size_bytes: 1 << 20,
        chunk_size: 65536,
        mode: VolumeMode::Integrity,
        device: None,
        stats: EngineStats::default(),
        space: SpaceFigures::default(),
        throttle: ThrottleStatus::default(),
        journal_used: 0,
        journal_capacity: 1,
        journal_marks_written: 0,
        journal_marks_skipped: 0,
        write_path: WritePathStatus::default(),
        locked_bytes: 0,
        last_commit_seq: 1,
        last_commit_ms: None,
        dedup_ratio: None,
        compression_ratio: None,
        rollback_floor: None,
        backend,
    }
}

/// A local volume's answer carries no `backend` key (an old client reads the
/// same bytes), an answer without the key still decodes, and a bucket status
/// round-trips.
#[test]
fn volume_status_backend_is_omitted_when_none_and_old_answers_decode() {
    let none = serde_json::to_value(status_body(None)).expect("serialise status");
    assert!(
        none.get("backend").is_none(),
        "a local volume's answer has no backend key: {none}"
    );
    let back: VolumeStatusBody = serde_json::from_value(none).expect("an old answer decodes");
    assert_eq!(back.backend, None);

    let some = status_body(Some(backend_status()));
    let v = serde_json::to_value(&some).expect("serialise status");
    assert!(v.get("backend").is_some(), "the bucket side is on the wire");
    let again: VolumeStatusBody = serde_json::from_value(v).expect("parse status");
    assert_eq!(again, some);
}
