//! Every client method against every fault of the matrix (plan M3 tests).

mod common;

use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use common::*;
use lunix_iface::clock::{Clock, ManualClock};
use lunix_iface::gc::DeleteFence;
use lunix_iface::{Error, Result};
use lunix_s3::{
    is_transient, BackendConfig, CasOutcome, Created, DeleteOutcome, Expect, Lane, LargeBody,
    ReadClass, ReqKind,
};
use lunix_s3fault::{Calls, Fault, OpKind, Select};
use object_store::ObjectStoreExt;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Method {
    Get,
    GetRange,
    Head,
    List,
    Delete,
    PutCreate,
    PutCasAbsent,
    PutCasVersion,
    PutPlain,
    PutLarge,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scenario {
    Plain,
    S404,
    S412,
    S409Then,
    S409x6,
    S500Then,
    TimeoutThen,
    AppliedTimeout,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Out {
    Ok,
    NotFound,
    ExistsErr,
    Permanent,
    Transient,
    Created,
    Exists,
    Won,
    Lost,
    Missing,
    Deleted,
    Gone,
}

fn classify_err(e: &Error) -> Out {
    match e {
        Error::NotFound { .. } => Out::NotFound,
        Error::AlreadyExists { .. } => Out::ExistsErr,
        e if is_transient(e) => Out::Transient,
        _ => Out::Permanent,
    }
}

fn fold<T>(r: Result<T>, ok: impl FnOnce(T) -> Out) -> Out {
    match r {
        Ok(v) => ok(v),
        Err(e) => classify_err(&e),
    }
}

fn expected(m: Method, s: Scenario) -> Out {
    use Method::*;
    use Scenario::*;
    let reads = matches!(m, Get | GetRange | Head | List);
    match (m, s) {
        (_, Plain) if reads => Out::Ok,
        (_, S404) if reads => Out::NotFound,
        (_, S412) if reads => Out::Permanent,
        (_, S409Then | S409x6) if reads => Out::ExistsErr,
        (_, S500Then | TimeoutThen | AppliedTimeout) if reads => Out::Ok,

        (Delete, Plain | S500Then | TimeoutThen | AppliedTimeout) => Out::Deleted,
        (Delete, S404) => Out::Gone,
        (Delete, S412) => Out::Permanent,
        (Delete, S409Then | S409x6) => Out::ExistsErr,

        (PutCreate, Plain | S409Then | S500Then | TimeoutThen) => Out::Created,
        (PutCreate, S404) => Out::NotFound,
        (PutCreate, S412 | AppliedTimeout) => Out::Exists,
        (PutCreate, S409x6) => Out::Transient,

        (PutCasAbsent, Plain | S409Then | S500Then | TimeoutThen | AppliedTimeout) => Out::Won,
        (PutCasAbsent, S404) => Out::NotFound,
        (PutCasAbsent, S412) => Out::Lost,
        (PutCasAbsent, S409x6) => Out::Transient,

        (PutCasVersion, Plain | S409Then | S500Then | TimeoutThen | AppliedTimeout) => Out::Won,
        (PutCasVersion, S404) => Out::Missing,
        (PutCasVersion, S412) => Out::Lost,
        (PutCasVersion, S409x6) => Out::Transient,

        (PutPlain, Plain | S500Then | TimeoutThen | AppliedTimeout) => Out::Ok,
        (PutPlain, S404) => Out::NotFound,
        (PutPlain, S412) => Out::Permanent,
        (PutPlain, S409Then | S409x6) => Out::ExistsErr,

        (PutLarge, Plain | S409Then | S409x6 | S500Then | TimeoutThen) => Out::Created,
        (PutLarge, S404) => Out::NotFound,
        (PutLarge, S412 | AppliedTimeout) => Out::Exists,

        (Get | GetRange | Head | List, _) => unreachable!("covered by the reads arms"),
    }
}

const LARGE: usize = 11 << 20;

fn cfg() -> BackendConfig {
    BackendConfig {
        multipart_threshold: 6 << 20,
        part_size: 5 << 20,
        conditional_complete: true,
        multipart_hook: Some(Arc::new(|opts| {
            opts.extensions
                .insert(lunix_s3fault::CompleteMode::IfNoneMatch);
        })),
        ..BackendConfig::default()
    }
}

async fn cell(m: Method, s: Scenario) -> Out {
    let f = fx(cfg());
    let rel = commit_rel(1);
    let key = f.key(&rel);
    let existing = b"foreign body that is not ours".to_vec();
    let preexisting = matches!(
        m,
        Method::Get
            | Method::GetRange
            | Method::Head
            | Method::List
            | Method::Delete
            | Method::PutCasVersion
    ) || (s == Scenario::S412
        && matches!(
            m,
            Method::PutCreate | Method::PutCasAbsent | Method::PutLarge
        ));
    if preexisting {
        f.seed(&rel, &existing).await;
    }
    let version = if m == Method::PutCasVersion {
        Some(
            f.be.head(&key)
                .await
                .expect("head of the seeded object")
                .version,
        )
    } else {
        None
    };
    let sel = match m {
        Method::Get => Select::Kind(OpKind::Get),
        Method::GetRange => Select::Kind(OpKind::GetRange),
        Method::Head => Select::Kind(OpKind::Head),
        Method::List => Select::Kind(OpKind::List),
        Method::Delete => Select::Kind(OpKind::Delete),
        Method::PutLarge => Select::Kind(OpKind::MultipartComplete),
        _ => Select::Kind(OpKind::Put),
    };
    let fault = match s {
        Scenario::Plain => None,
        Scenario::S404 => Some((Calls::Every, Fault::Status(404))),
        Scenario::S412 => Some((Calls::Every, Fault::Status(412))),
        Scenario::S409Then => Some((Calls::First(2), Fault::Status(409))),
        Scenario::S409x6 => Some((Calls::First(6), Fault::Status(409))),
        Scenario::S500Then => Some((Calls::First(2), Fault::Status(500))),
        Scenario::TimeoutThen => Some((Calls::Nth(1), Fault::Timeout)),
        Scenario::AppliedTimeout => Some((Calls::Nth(1), Fault::AppliedThenTimeout)),
    };
    // The seeding head above ran before the rule exists; the rule counts from here.
    if let Some((calls, fault)) = fault {
        f.store.script(sel, "", calls, fault);
    }
    let body = Bytes::from(b"our own body, unique to this attempt".to_vec());
    let out = match m {
        Method::Get => fold(f.be.get(&key, 1 << 20).await, |_| Out::Ok),
        Method::GetRange => fold(f.be.get_range(&key, 2..10, ReadClass::Demand).await, |b| {
            assert_eq!(&b[..], &existing[2..10]);
            Out::Ok
        }),
        Method::Head => fold(f.be.head(&key).await, |i| {
            assert_eq!(i.size, u64::try_from(existing.len()).unwrap());
            Out::Ok
        }),
        Method::List => fold(f.be.list("commits/", None, 10).await, |p| {
            assert_eq!(p.entries.len(), 1);
            assert_eq!(p.entries[0].key, rel);
            Out::Ok
        }),
        Method::Delete => {
            let fence = DeleteFence {
                epoch: lunix_format::ids::Epoch(1),
                valid_until: Duration::from_secs(3600),
            };
            fold(f.be.delete(&key, &fence).await, |o| match o {
                DeleteOutcome::Deleted => Out::Deleted,
                DeleteOutcome::AlreadyGone => Out::Gone,
                other => panic!("unexpected {other:?}"),
            })
        }
        Method::PutCreate => fold(
            f.be.put_create(&key, body.clone(), Lane::Flush).await,
            |c| match c {
                Created::Created => Out::Created,
                Created::Exists { size } => {
                    if s == Scenario::AppliedTimeout {
                        assert_eq!(size, u64::try_from(body.len()).unwrap(), "own landed write");
                    }
                    Out::Exists
                }
            },
        ),
        Method::PutCasAbsent => fold(
            f.be.put_cas(&key, body.clone(), Expect::Absent).await,
            |o| match o {
                CasOutcome::Won(_) => Out::Won,
                CasOutcome::Lost => Out::Lost,
                CasOutcome::Missing => Out::Missing,
            },
        ),
        Method::PutCasVersion => fold(
            f.be.put_cas(
                &key,
                body.clone(),
                Expect::Version(version.expect("version")),
            )
            .await,
            |o| match o {
                CasOutcome::Won(_) => Out::Won,
                CasOutcome::Lost => Out::Lost,
                CasOutcome::Missing => Out::Missing,
            },
        ),
        Method::PutPlain => fold(
            f.be.put_plain(&key, body.clone(), Lane::Flush).await,
            |_| Out::Ok,
        ),
        Method::PutLarge => {
            let big = Bytes::from(pattern(LARGE));
            fold(
                f.be.put_large(&key, LargeBody::Bytes(big), u64::try_from(LARGE).unwrap())
                    .await,
                |c| match c {
                    Created::Created => Out::Created,
                    Created::Exists { .. } => Out::Exists,
                },
            )
        }
    };
    f.bucket.settle().await;
    out
}

#[tokio::test(start_paused = true)]
async fn every_method_against_every_fault() {
    use Method::*;
    use Scenario::*;
    let methods = [
        Get,
        GetRange,
        Head,
        List,
        Delete,
        PutCreate,
        PutCasAbsent,
        PutCasVersion,
        PutPlain,
        PutLarge,
    ];
    let scenarios = [
        Plain,
        S404,
        S412,
        S409Then,
        S409x6,
        S500Then,
        TimeoutThen,
        AppliedTimeout,
    ];
    let mut bad = Vec::new();
    for m in methods {
        for s in scenarios {
            let got = cell(m, s).await;
            let want = expected(m, s);
            if got != want {
                bad.push(format!("{m:?} x {s:?}: got {got:?}, want {want:?}"));
            }
        }
    }
    assert!(bad.is_empty(), "\n{}", bad.join("\n"));
}

#[tokio::test(start_paused = true)]
async fn create_only_applied_then_timeout_reads_back_own_body() {
    let f = fx(cfg());
    let key = f.key(&commit_rel(5));
    f.store.script(
        Select::Kind(OpKind::Put),
        "",
        Calls::Nth(1),
        Fault::AppliedThenTimeout,
    );
    let body = Bytes::from_static(b"commit five, written by us");
    let out =
        f.be.put_cas(&key, body.clone(), Expect::Absent)
            .await
            .expect("the retry settles it");
    assert!(matches!(out, CasOutcome::Won(_)), "{out:?}");
    assert_eq!(f.stored(&commit_rel(5)).await.as_deref(), Some(&body[..]));
    let st = f.be.stats();
    assert_eq!(
        st.requests_of(ReqKind::Put),
        2,
        "first attempt and its retry"
    );
    assert_eq!(st.requests_of(ReqKind::Get), 1, "one read-back");
    assert_eq!(st.precondition_412(), 1);
}

#[tokio::test(start_paused = true)]
async fn foreign_body_after_ambiguous_create_is_lost() {
    let f = fx(cfg());
    let key = f.key(&commit_rel(6));
    f.seed(&commit_rel(6), b"somebody else's commit").await;
    let out =
        f.be.put_cas(&key, Bytes::from_static(b"mine"), Expect::Absent)
            .await
            .expect("answered");
    assert_eq!(out, CasOutcome::Lost);
}

fn fence_clock() -> (Arc<ManualClock>, BackendConfig) {
    let clock = Arc::new(ManualClock::new(lunix_format::TimeMs(0)));
    let c = BackendConfig {
        clock: clock.clone(),
        ..BackendConfig::default()
    };
    (clock, c)
}

#[tokio::test(start_paused = true)]
async fn delete_fenced_before_request() {
    let (clock, cfg) = fence_clock();
    clock.advance(Duration::from_secs(10));
    let f = fx(cfg);
    f.seed(&segment_rel(1), b"x").await;
    let key = f.key(&segment_rel(1));
    let fence = DeleteFence {
        epoch: lunix_format::ids::Epoch(1),
        valid_until: Duration::from_secs(5),
    };
    assert_eq!(
        f.be.delete(&key, &fence).await.expect("outcome"),
        DeleteOutcome::Fenced
    );
    assert_eq!(
        f.store.counters().count(OpKind::Delete),
        0,
        "no request left"
    );
    assert!(f.stored(&segment_rel(1)).await.is_some());
}

#[tokio::test(start_paused = true)]
async fn delete_fenced_before_retry() {
    let (clock, cfg) = fence_clock();
    let f = fx(cfg);
    f.seed(&segment_rel(2), b"x").await;
    let key = f.key(&segment_rel(2));
    // The first request is slow and then fails; the fence runs out meanwhile.
    f.store.script(
        Select::Kind(OpKind::Delete),
        "",
        Calls::Nth(1),
        Fault::Latency(lunix_s3fault::Latency::Fixed(Duration::from_secs(3))),
    );
    f.store.script(
        Select::Kind(OpKind::Delete),
        "",
        Calls::Nth(1),
        Fault::Status(500),
    );
    let fence = DeleteFence {
        epoch: lunix_format::ids::Epoch(1),
        valid_until: Duration::from_secs(2),
    };
    let c2 = clock.clone();
    let mover = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_secs(1)).await;
        c2.advance(Duration::from_secs(5));
    });
    let out = f.be.delete(&key, &fence).await.expect("outcome");
    mover.await.expect("clock mover");
    assert_eq!(
        out,
        DeleteOutcome::Ambiguous,
        "sent once, never resent after the fence"
    );
    assert_eq!(f.store.counters().count(OpKind::Delete), 1);
    assert!(
        f.stored(&segment_rel(2)).await.is_some(),
        "the failed delete did nothing"
    );
    assert!(clock.monotonic() > Duration::from_secs(2));
}

#[tokio::test(start_paused = true)]
async fn range_get_exact_bytes_and_cap() {
    let f = fx(cfg());
    let data = pattern(100);
    f.seed(&segment_rel(3), &data).await;
    let key = f.key(&segment_rel(3));
    let r = |a: u64, b: u64| {
        let (be, key) = (f.be.clone(), key.clone());
        async move { be.get_range(&key, a..b, ReadClass::Demand).await }
    };
    assert_eq!(&r(0, 100).await.expect("whole")[..], &data[..]);
    assert_eq!(&r(10, 20).await.expect("middle")[..], &data[10..20]);
    assert_eq!(&r(99, 100).await.expect("last byte")[..], &data[99..100]);
    assert_eq!(&r(0, 1).await.expect("first byte")[..], &data[0..1]);
    assert!(r(5, 5).await.expect("empty").is_empty());
    for (a, b) in [(90, 110), (100, 101), (200, 210)] {
        let e = r(a, b).await.expect_err("outside the object");
        assert!(matches!(e, Error::Corrupt { .. }), "{a}..{b}: {e:?}");
        assert!(!is_transient(&e));
    }
    let before = f.be.stats().requests_of(ReqKind::GetRange);
    let e =
        f.be.get_range(&key, 0..(f.be.config().range_max + 1), ReadClass::Demand)
            .await
            .expect_err("above range_max");
    assert!(matches!(e, Error::Invalid { .. }));
    assert_eq!(
        f.be.stats().requests_of(ReqKind::GetRange),
        before,
        "refused before any request"
    );
}

#[tokio::test(start_paused = true)]
async fn response_longer_than_asked_is_refused() {
    let bucket = lunix_s3fault::Bucket::new();
    let mut tw = Tweak::new(bucket.inner());
    tw.on_get = Some(Box::new(|mut r| {
        // A server that sends the whole object for a ranged request.
        let extra = Bytes::from(vec![7u8; 4096]);
        r.payload =
            object_store::GetResultPayload::Stream(Box::pin(futures::stream::once(async move {
                Ok(extra)
            })));
        r
    }));
    let be = lunix_s3::AsyncBackend::from_store(
        "liar",
        PREFIX,
        Arc::new(tw),
        tokio::runtime::Handle::current(),
        BackendConfig::default(),
    )
    .expect("backend")
    .for_volume(&volume());
    let key = be.volume_key(&segment_rel(4)).expect("key");
    bucket
        .inner()
        .put(
            &object_store::path::Path::from(key.full()),
            object_store::PutPayload::from(Bytes::from(pattern(8192))),
        )
        .await
        .expect("seed");
    let e = be
        .get_range(&key, 0..16, ReadClass::Demand)
        .await
        .expect_err("capped");
    assert!(matches!(e, Error::Corrupt { .. }), "{e:?}");
}

#[tokio::test(start_paused = true)]
async fn whole_get_is_bounded_by_max_len() {
    let f = fx(cfg());
    f.seed(&commit_rel(9), &pattern(1000)).await;
    let key = f.key(&commit_rel(9));
    assert_eq!(f.be.get(&key, 1000).await.expect("fits").body.len(), 1000);
    let e = f.be.get(&key, 999).await.expect_err("too large");
    assert!(matches!(e, Error::Corrupt { .. }));
}

#[tokio::test(start_paused = true)]
async fn held_request_times_out_and_gives_up_transient() {
    let mut c = cfg();
    c.call_cap = Duration::from_secs(45);
    let f = fx(c);
    f.seed(&commit_rel(2), b"x").await;
    f.store.hold_all_not_sent(true);
    let e =
        f.be.head(&f.key(&commit_rel(2)))
            .await
            .expect_err("never answers");
    assert!(is_transient(&e), "{e:?}");
    assert!(f.be.stats().retries() >= 1);
}

#[tokio::test(start_paused = true)]
async fn list_pages_and_cursor() {
    let f = fx(cfg());
    for n in 1..=5 {
        f.seed(&commit_rel(n), b"c").await;
    }
    let mut seen = Vec::new();
    let mut after: Option<String> = None;
    let mut pages = 0;
    loop {
        let p =
            f.be.list("commits/", after.as_deref(), 2)
                .await
                .expect("page");
        pages += 1;
        seen.extend(p.entries.iter().map(|e| e.key.clone()));
        match p.next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    assert_eq!(pages, 3);
    assert_eq!(seen, (1..=5).map(commit_rel).collect::<Vec<_>>());
    assert!(f.be.list("commits/", None, 0).await.is_err());
}

/// AWS and OVH answer 409 to the loser of overlapping conditional writes; the
/// client retries the same attempt, and the race still ends with one winner
/// per round and no error (MinIO never sends this 409: its cell is "not
/// applicable", this is the cell that exercises the path).
#[tokio::test(start_paused = true)]
async fn awslike_409_races_settle_to_one_winner_100_rounds() {
    use futures::future::join_all;
    use lunix_s3::AsyncBackend;
    use lunix_s3fault::{Bucket, Preset};
    let bucket = Bucket::builder().preset(Preset::AwsLike).seed(5).build();
    let backends: Vec<AsyncBackend> = (0..8)
        .map(|i| {
            AsyncBackend::from_store(
                "aws-like",
                PREFIX,
                bucket.handle(&format!("w{i}")),
                tokio::runtime::Handle::current(),
                BackendConfig::default(),
            )
            .expect("backend")
            .for_volume(&volume())
        })
        .collect();
    let (mut losers_seen, mut rounds_with_409) = (0u64, 0u64);
    let mut before = 0u64;
    for round in 0..100u64 {
        let k = backends[0].volume_key(&commit_rel(round + 1)).expect("key");
        let outs = join_all(backends.iter().enumerate().map(|(w, be)| {
            let k = k.clone();
            async move {
                be.put_cas(
                    &k,
                    Bytes::from(format!("create-{round}-{w}").into_bytes()),
                    Expect::Absent,
                )
                .await
                .expect("create race call")
            }
        }))
        .await;
        let winners: Vec<_> = outs
            .iter()
            .filter(|o| matches!(o, CasOutcome::Won(_)))
            .collect();
        assert_eq!(winners.len(), 1, "round {round}: {outs:?}");
        losers_seen +=
            u64::try_from(outs.iter().filter(|o| **o == CasOutcome::Lost).count()).unwrap();
        let CasOutcome::Won(v) = winners[0].clone() else {
            unreachable!()
        };
        let outs = join_all(backends.iter().enumerate().map(|(w, be)| {
            let (k, v) = (k.clone(), v.clone());
            async move {
                be.put_cas(
                    &k,
                    Bytes::from(format!("swap-{round}-{w}").into_bytes()),
                    Expect::Version(v),
                )
                .await
                .expect("swap race call")
            }
        }))
        .await;
        assert_eq!(
            outs.iter()
                .filter(|o| matches!(o, CasOutcome::Won(_)))
                .count(),
            1,
            "round {round}: {outs:?}"
        );
        losers_seen +=
            u64::try_from(outs.iter().filter(|o| **o == CasOutcome::Lost).count()).unwrap();
        let stored = backends[0].get(&k, 100).await.expect("get").body;
        assert!(
            stored.starts_with(format!("swap-{round}-").as_bytes()),
            "{stored:?}"
        );
        let total: u64 = backends.iter().map(|b| b.stats().conflicts_409()).sum();
        if total > before {
            rounds_with_409 += 1;
        }
        before = total;
    }
    let c409: u64 = backends.iter().map(|b| b.stats().conflicts_409()).sum();
    let c412: u64 = backends.iter().map(|b| b.stats().precondition_412()).sum();
    let req: u64 = backends.iter().map(|b| b.stats().total_requests()).sum();
    println!(
        "awslike: 100 rounds of 8-way create and swap, one winner each; losers={losers_seen}; 409 seen={c409} (in {rounds_with_409} rounds), 412 seen={c412}, requests={req}"
    );
    assert!(
        c409 > 0,
        "the preset must produce 409s for this test to mean anything"
    );
}

/// The first attempt's caller times out at once but the request is still in
/// flight; the retry wins the slot; the late write then lands on a slot that
/// is taken and does nothing.
#[tokio::test(start_paused = true)]
async fn lands_later_then_retry_wins_and_the_late_write_is_harmless() {
    let f = fx(cfg());
    let key = f.key(&commit_rel(8));
    f.store.script(
        Select::Kind(OpKind::Put),
        "",
        Calls::Nth(1),
        Fault::LandsLater,
    );
    let body = Bytes::from_static(b"commit eight");
    let out =
        f.be.put_cas(&key, body.clone(), Expect::Absent)
            .await
            .expect("settled");
    assert!(matches!(out, CasOutcome::Won(_)), "{out:?}");
    f.bucket.release_all();
    f.bucket.settle().await;
    assert_eq!(f.stored(&commit_rel(8)).await.as_deref(), Some(&body[..]));
}
