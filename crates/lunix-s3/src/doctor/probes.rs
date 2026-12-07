//! The probes of one run, in order: the preflight checks, the concurrent-CAS
//! probes of `objcas`, the race rounds, reads and listings, multipart, clock
//! skew, latency and throughput, and the cleanup. A probe that cannot run
//! leaves the verdict open (`CannotRun`); one that finds a requirement unmet
//! fails it. Everything is written under `lunix-doctor/<run-id>/`.

use std::collections::BTreeSet;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use futures::future::join_all;
use futures::TryStreamExt;
use lunix_iface::clock::Clock;
use object_store::path::Path;
use object_store::prefix::PrefixStore;
use object_store::{
    ObjectStore, ObjectStoreExt, PutMode, PutMultipartOptions, PutOptions, PutPayload,
    UpdateVersion,
};
use replicix_objcas::cas::{classify, CasCode};
use replicix_objcas::preflight::preflight;
use replicix_objcas::probe::{probe_cas_semantics, Versioning};
use tokio::time::Instant;

use super::meter::{Budget, Meter, Metered};
use super::raw::RawProbe;
use super::report::{Check, ParallelRow, Report, SizeRow, Skew, Status, Verdict};
use super::{Options, Target};

/// Racers of one concurrent round (P0.10).
const RACERS: u8 = 8;
/// Size of a race body: one byte value repeated, so a torn read shows.
const BODY: usize = 4096;
/// A racer that is answered 409 sends the same attempt again this often, as the
/// client does (P0.10).
const BUSY_RETRIES: u32 = 6;
/// Clock skew above this warns (plan G19).
const SKEW_WARN_MS: i64 = 5_000;
/// Clock skew above the allowance fails the authority verdict (plan G19).
const SKEW_FAIL_MS: i64 = 10_000;
/// Samples of the clock skew; the median decides.
const SKEW_SAMPLES: u32 = 5;
const MIB: u64 = 1024 * 1024;

/// What a run does and what it may spend.
struct Plan {
    budget: Budget,
    /// Requests held back for the cleanup.
    reserve: u64,
    create_rounds: u32,
    swap_rounds: u32,
    /// `(object size, samples)`.
    sizes: Vec<(u64, u32)>,
    parallel_n: u32,
    parallel_bytes: u64,
    phase_timeout: Duration,
}

impl Plan {
    fn new(opts: &Options) -> Self {
        let mut plan = if opts.thorough {
            // The P0.10 caps and sweeps.
            Plan {
                budget: Budget {
                    requests: 10_000,
                    bytes: 3_000_000_000,
                },
                reserve: 200,
                create_rounds: 20,
                swap_rounds: 100,
                sizes: vec![
                    (4096, 5),
                    (64 * 1024, 5),
                    (MIB, 5),
                    (4 * MIB, 5),
                    (16 * MIB, 5),
                ],
                parallel_n: 8,
                parallel_bytes: 16 * MIB,
                phase_timeout: Duration::from_secs(1800),
            }
        } else {
            // Plan G19: at most 400 requests and 64 MiB. The rounds, the 4 MiB
            // samples and the parallel object are cut to fit; no 16 MiB.
            Plan {
                budget: Budget {
                    requests: 400,
                    bytes: 64 * MIB,
                },
                reserve: 40,
                create_rounds: 5,
                swap_rounds: 8,
                sizes: vec![(4096, 5), (64 * 1024, 5), (MIB, 5), (4 * MIB, 3)],
                parallel_n: 8,
                parallel_bytes: MIB,
                phase_timeout: Duration::from_secs(300),
            }
        };
        if let Some(b) = opts.budget {
            plan.budget = b;
        }
        plan
    }
}

#[derive(Default)]
struct Findings {
    checks: Vec<Check>,
    mirror_only: bool,
    cannot_run: Option<String>,
    versioning: String,
    skew: Option<Skew>,
    sizes: Vec<SizeRow>,
    parallel: Option<ParallelRow>,
}

impl Findings {
    fn add(&mut self, name: impl Into<String>, status: Status, detail: impl Into<String>) {
        self.checks.push(Check {
            name: name.into(),
            status,
            detail: detail.into(),
        });
    }

    fn any_fail(&self) -> bool {
        self.checks.iter().any(|c| c.status == Status::Fail)
    }

    fn stop(&mut self, why: impl Into<String>) {
        if self.cannot_run.is_none() {
            self.cannot_run = Some(why.into());
        }
    }
}

/// First line of an error text, bounded.
fn clip(s: &str) -> String {
    s.lines().next().unwrap_or("").chars().take(160).collect()
}

fn variant(e: &object_store::Error) -> &'static str {
    match e {
        object_store::Error::AlreadyExists { .. } => "AlreadyExists",
        object_store::Error::Precondition { .. } => "Precondition",
        object_store::Error::NotFound { .. } => "NotFound",
        object_store::Error::NotImplemented { .. } => "NotImplemented",
        object_store::Error::PermissionDenied { .. } => "PermissionDenied",
        object_store::Error::Unauthenticated { .. } => "Unauthenticated",
        _ => "other",
    }
}

fn describe(e: &object_store::Error) -> String {
    let status = replicix_objcas::cas::http_status(e).map_or_else(String::new, |s| format!("{s} "));
    format!("{status}{}: {}", variant(e), clip(&e.to_string()))
}

fn says_501(why: &str) -> bool {
    why.contains("501") || why.contains("Not Implemented") || why.contains("NotImplemented")
}

fn run_id(clock: &dyn Clock) -> String {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let n = NEXT.fetch_add(1, Ordering::SeqCst);
    format!("{:x}-{:x}-{n}", clock.now().0, std::process::id())
}

fn join_key(prefix: &str, rest: &str) -> String {
    if prefix.is_empty() {
        rest.to_string()
    } else {
        format!("{prefix}/{rest}")
    }
}

fn median<T: Ord + Copy>(v: &mut [T]) -> Option<T> {
    v.sort_unstable();
    v.get(v.len() / 2).copied()
}

fn millis(d: Duration) -> f64 {
    d.as_secs_f64() * 1000.0
}

/// MiB/s of `bytes` in `d`; `None` when the clock did not move.
fn rate(bytes: u64, d: Duration) -> Option<f64> {
    let b = u32::try_from(bytes).ok()?;
    let secs = d.as_secs_f64();
    (secs > 0.0).then(|| f64::from(b) / 1_048_576.0 / secs)
}

fn pattern(len: usize) -> Bytes {
    Bytes::from(
        (0..len)
            .map(|i| u8::try_from(i % 251).expect("a remainder below 251 fits a byte"))
            .collect::<Vec<u8>>(),
    )
}

async fn read_all(store: &Arc<dyn ObjectStore>, key: &Path) -> object_store::Result<Bytes> {
    store.get(key).await?.bytes().await
}

async fn put_over(
    store: &Arc<dyn ObjectStore>,
    key: &Path,
    body: Bytes,
) -> object_store::Result<()> {
    store
        .put_opts(
            key,
            PutPayload::from(body),
            PutOptions::from(PutMode::Overwrite),
        )
        .await
        .map(|_| ())
}

/// How one racer fared.
enum Answer {
    Won,
    Lost,
    Other(String),
}

struct Racer {
    index: u8,
    answer: Answer,
    busy: u32,
}

/// One conditional PUT of a race; a 409 is answered by sending the same attempt
/// again.
async fn racer(store: &Arc<dyn ObjectStore>, key: &Path, index: u8, mode: PutMode) -> Racer {
    let body = Bytes::from(vec![index; BODY]);
    let mut busy = 0;
    for _ in 0..=BUSY_RETRIES {
        let sent = store
            .put_opts(
                key,
                PutPayload::from(body.clone()),
                PutOptions::from(mode.clone()),
            )
            .await;
        let err = match sent {
            Ok(_) => {
                return Racer {
                    index,
                    answer: Answer::Won,
                    busy,
                }
            }
            Err(e) => e,
        };
        match classify(&err, &mode) {
            Some(CasCode::Lost) => {
                return Racer {
                    index,
                    answer: Answer::Lost,
                    busy,
                }
            }
            Some(CasCode::Busy) => busy += 1,
            Some(CasCode::Missing) | None => {
                return Racer {
                    index,
                    answer: Answer::Other(describe(&err)),
                    busy,
                }
            }
        }
    }
    Racer {
        index,
        answer: Answer::Other("409 on every attempt".into()),
        busy,
    }
}

/// The tally of the rounds of one race.
#[derive(Default)]
struct Tally {
    rounds: u32,
    one_winner: u32,
    bad_rounds: Vec<String>,
    other: BTreeSet<String>,
    lost: u64,
    busy: u64,
    reads: u32,
    torn: Vec<String>,
}

impl Tally {
    /// Folds in one round; returns the winner's index when there was exactly one.
    fn round(&mut self, n: u32, racers: &[Racer]) -> Option<u8> {
        self.rounds += 1;
        let mut winners = Vec::new();
        for r in racers {
            self.busy += u64::from(r.busy);
            match &r.answer {
                Answer::Won => winners.push(r.index),
                Answer::Lost => self.lost += 1,
                Answer::Other(why) => {
                    self.other.insert(why.clone());
                }
            }
        }
        match winners.as_slice() {
            [one] => {
                self.one_winner += 1;
                Some(*one)
            }
            more => {
                self.bad_rounds
                    .push(format!("round {n} had {} winners", more.len()));
                None
            }
        }
    }

    fn status(&self) -> Status {
        if !self.bad_rounds.is_empty() {
            Status::Fail
        } else if !self.other.is_empty() {
            Status::Warn
        } else {
            Status::Pass
        }
    }

    fn detail(&self) -> String {
        let mut d = format!(
            "{}/{} rounds with exactly one winner; {} lost (412), {} answers of 409 retried",
            self.one_winner, self.rounds, self.lost, self.busy
        );
        if let Some(first) = self.bad_rounds.first() {
            d.push_str(&format!("; {first}"));
        }
        if !self.other.is_empty() {
            let other: Vec<&str> = self.other.iter().map(String::as_str).collect();
            d.push_str(&format!("; unexpected answers: {}", other.join(" | ")));
        }
        d
    }
}

/// A body made of one byte value, whole and at the size written.
fn whole(b: &Bytes) -> Option<u8> {
    let first = *b.first()?;
    (b.len() == BODY && b.iter().all(|x| *x == first)).then_some(first)
}

struct Ctx {
    store: Arc<dyn ObjectStore>,
    meter: Arc<Meter>,
    raw: Option<Arc<dyn RawProbe>>,
    clock: Arc<dyn Clock>,
    /// The run's directory as a full object key.
    root_key: String,
    plan: Plan,
    f: Findings,
}

macro_rules! phase {
    ($ctx:expr, $name:literal, $method:ident) => {
        if $ctx.go() {
            let limit = $ctx.plan.phase_timeout;
            if tokio::time::timeout(limit, $ctx.$method()).await.is_err() {
                $ctx.f.stop(concat!($name, " did not finish in time"));
            }
        }
    };
}

pub(crate) async fn run(target: &Target, opts: &Options) -> Report {
    let plan = Plan::new(opts);
    let meter = Meter::new(plan.budget, plan.reserve);
    let id = run_id(target.clock.as_ref());
    let root_key = join_key(&target.prefix, &format!("lunix-doctor/{id}"));
    let metered = Metered::wrap(target.store.clone(), meter.clone());
    let store: Arc<dyn ObjectStore> =
        Arc::new(PrefixStore::new(metered, Path::from(root_key.as_str())));
    let mut ctx = Ctx {
        store,
        meter,
        raw: target.raw.clone(),
        clock: target.clock.clone(),
        root_key,
        plan,
        f: Findings::default(),
    };
    phase!(ctx, "the preflight", basic);
    phase!(ctx, "the CAS probes", cas);
    phase!(ctx, "the race rounds", races);
    phase!(ctx, "the read and list probes", reads);
    phase!(ctx, "the multipart probes", multipart);
    phase!(ctx, "the clock skew probe", skew);
    phase!(ctx, "the latency probes", latency);
    phase!(ctx, "the parallel probe", parallel);
    if ctx.meter.refused() {
        ctx.f
            .stop("the request or byte budget was spent before the probes finished");
    }
    ctx.cleanup().await;
    ctx.finish(target, id, opts.thorough)
}

impl Ctx {
    fn go(&self) -> bool {
        self.f.cannot_run.is_none() && !self.meter.refused()
    }

    /// A phase needs `requests` and `bytes` it cannot take back.
    fn room(&mut self, what: &str, requests: u64, bytes: u64) -> bool {
        if self.meter.has_room(requests, bytes) {
            return true;
        }
        self.f
            .stop(format!("the budget cannot cover {what}: the run stops"));
        false
    }

    fn drop_quietly(&self, key: &Path, err: &object_store::Error) {
        tracing::warn!(key = %key, error = %clip(&err.to_string()), "doctor: delete failed, the cleanup sweep retries");
    }

    async fn delete(&self, key: &Path) {
        if let Err(e) = self.store.delete(key).await {
            self.drop_quietly(key, &e);
        }
    }

    async fn basic(&mut self) {
        let checks = preflight(self.store.as_ref()).await;
        for c in checks {
            match c.outcome {
                Ok(()) => self.f.add(c.name, Status::Pass, "ok"),
                Err(why) => {
                    let why = clip(&why);
                    if c.name.starts_with("write object") {
                        self.f.stop(format!("the bucket cannot be written: {why}"));
                    }
                    if c.name.starts_with("create-if-absent") && says_501(&why) {
                        self.f.mirror_only = true;
                    }
                    self.f.add(c.name, Status::Fail, why);
                }
            }
        }
    }

    async fn cas(&mut self) {
        if self.f.mirror_only {
            self.f.add(
                "concurrent-CAS probes",
                Status::Skipped,
                "create-if-absent is not implemented by this provider",
            );
            return;
        }
        match probe_cas_semantics(&self.store).await {
            Ok(report) => {
                for p in &report.probes {
                    let status = if p.violation {
                        Status::Fail
                    } else if p.known {
                        Status::Pass
                    } else {
                        Status::Warn
                    };
                    self.f
                        .add(format!("cas: {}", p.name), status, clip(&p.observed));
                }
                let note = match report.versioning {
                    Versioning::Enabled => {
                        "enabled (version ids returned): a delete leaves a noncurrent version; \
                         the verdict rests on the concurrent probes above, not on this status"
                    }
                    Versioning::Suspended => "suspended (version id `null` returned)",
                    Versioning::OffOrUnreported => "off, or not reported by this provider",
                };
                self.f.versioning = note.to_string();
            }
            Err(e) => self.f.add(
                "cas: probes could not run",
                Status::Fail,
                clip(&e.to_string()),
            ),
        }
    }

    async fn races(&mut self) {
        if self.f.any_fail() {
            self.f.add(
                "race rounds",
                Status::Skipped,
                "an earlier conditional-write check failed",
            );
            return;
        }
        let mut busy_seen = 0;
        let mut create = Tally::default();
        for n in 0..self.plan.create_rounds {
            if !self.room("a create round", u64::from(RACERS) + 2, 0) {
                break;
            }
            let key = Path::from(format!("races/create-{n}"));
            let results =
                join_all((0..RACERS).map(|i| racer(&self.store, &key, i, PutMode::Create))).await;
            create.round(n, &results);
            self.delete(&key).await;
        }
        busy_seen += create.busy;
        self.f.add(
            format!("{RACERS}-way concurrent create"),
            create.status(),
            create.detail(),
        );
        let mut swap = Tally::default();
        for n in 0..self.plan.swap_rounds {
            if !self.go() || !self.room("a swap round", u64::from(RACERS) + 5, 0) {
                break;
            }
            self.swap_round(n, &mut swap).await;
        }
        busy_seen += swap.busy;
        self.f.add(
            format!("{RACERS}-way concurrent If-Match swap"),
            swap.status(),
            swap.detail(),
        );
        let torn_status = if swap.reads == 0 {
            Status::Warn
        } else if swap.torn.is_empty() {
            Status::Pass
        } else {
            Status::Fail
        };
        let torn_detail = match swap.torn.first() {
            Some(first) => format!("{} torn of {} reads; {first}", swap.torn.len(), swap.reads),
            None => format!("0 torn of {} reads", swap.reads),
        };
        self.f
            .add("reads during swaps are whole", torn_status, torn_detail);
        if busy_seen > 0 {
            self.f.add(
                "409 ConditionalRequestConflict",
                Status::Info,
                format!("{busy_seen} answers of 409 observed and retried as the client does"),
            );
        } else {
            self.f.add(
                "409 ConditionalRequestConflict",
                Status::Info,
                "409 not observed on this bucket (not a failure: some providers never send it)",
            );
        }
    }

    async fn swap_round(&mut self, n: u32, tally: &mut Tally) {
        let key = Path::from(format!("races/swap-{n}"));
        let base = match self
            .store
            .put_opts(
                &key,
                PutPayload::from(Bytes::from(vec![0u8; BODY])),
                PutOptions::from(PutMode::Overwrite),
            )
            .await
        {
            Ok(r) => r,
            Err(e) => {
                tally.other.insert(describe(&e));
                tally.rounds += 1;
                tally
                    .bad_rounds
                    .push(format!("round {n}: the base write failed"));
                return;
            }
        };
        let mode = PutMode::Update(UpdateVersion {
            e_tag: base.e_tag,
            version: base.version,
        });
        let racers = join_all((1..=RACERS).map(|i| racer(&self.store, &key, i, mode.clone())));
        let reader = read_all(&self.store, &key);
        let (results, mid) = futures::join!(racers, reader);
        let winner = tally.round(n, &results);
        // A read during the race sees the base or one racer's whole body.
        tally.reads += 1;
        match mid {
            Ok(b) => match whole(&b) {
                Some(v) if v <= RACERS => {}
                _ => tally
                    .torn
                    .push(format!("round {n}: a read during the race was torn")),
            },
            Err(e) => tally
                .torn
                .push(format!("round {n}: the read failed: {}", describe(&e))),
        }
        // The read after it is the winner's body.
        tally.reads += 1;
        match read_all(&self.store, &key).await {
            Ok(b) => match (whole(&b), winner) {
                (Some(v), Some(w)) if v == w => {}
                (Some(_), None) => {}
                _ => tally
                    .torn
                    .push(format!("round {n}: the final body is not the winner's")),
            },
            Err(e) => tally
                .torn
                .push(format!("round {n}: the read failed: {}", describe(&e))),
        }
        self.delete(&key).await;
    }

    async fn reads(&mut self) {
        if !self.room("the read probes", 12, 64 * 1024) {
            return;
        }
        let body = pattern(8192);
        let key = Path::from("reads/object");
        if let Err(e) = put_over(&self.store, &key, body.clone()).await {
            self.f
                .add("read-your-write (GET)", Status::Fail, describe(&e));
            return;
        }
        match read_all(&self.store, &key).await {
            Ok(b) if b == body => self.f.add(
                "read-your-write (GET)",
                Status::Pass,
                "the body read back equals the body written",
            ),
            Ok(b) => self.f.add(
                "read-your-write (GET)",
                Status::Fail,
                format!(
                    "read back {} bytes that differ from the {} written",
                    b.len(),
                    body.len()
                ),
            ),
            Err(e) => self
                .f
                .add("read-your-write (GET)", Status::Fail, describe(&e)),
        }
        let mut bad = Vec::new();
        for (start, end) in [(0_u64, 1_u64), (100, 200), (8191, 8192)] {
            let want = usize::try_from(start)
                .ok()
                .zip(usize::try_from(end).ok())
                .and_then(|(s, e)| body.get(s..e));
            match self.store.get_range(&key, start..end).await {
                Ok(got) if Some(got.as_ref()) == want => {}
                Ok(_) => bad.push(format!("{start}..{end} returned other bytes")),
                Err(e) => bad.push(format!("{start}..{end}: {}", describe(&e))),
            }
        }
        if bad.is_empty() {
            self.f.add(
                "ranged GET",
                Status::Pass,
                "3 ranges returned exactly the bytes asked",
            );
        } else {
            self.f.add("ranged GET", Status::Fail, bad.join("; "));
        }
        let listed = Path::from("reads/listed");
        let list_check = match put_over(&self.store, &listed, body.clone()).await {
            Err(e) => (Status::Fail, describe(&e)),
            Ok(()) => {
                let found = self
                    .store
                    .list(Some(&Path::from("reads")))
                    .try_collect::<Vec<_>>()
                    .await;
                match found {
                    Ok(metas) => {
                        let want = u64::try_from(body.len()).unwrap_or(u64::MAX);
                        match metas.iter().find(|m| m.location == listed) {
                            Some(m) if m.size == want => (
                                Status::Pass,
                                "a key written is listed at once with its size".to_string(),
                            ),
                            Some(m) => (
                                Status::Fail,
                                format!("listed with size {}, written {want}", m.size),
                            ),
                            None => (
                                Status::Fail,
                                "a key written is missing from the LIST that follows".to_string(),
                            ),
                        }
                    }
                    Err(e) => (Status::Fail, describe(&e)),
                }
            }
        };
        self.f.add(
            "read-your-write (LIST), LIST after PUT",
            list_check.0,
            list_check.1,
        );
        self.delete(&key).await;
        self.delete(&listed).await;
    }

    async fn multipart(&mut self) {
        if !self.room("the multipart probes", 16, 64 * 1024) {
            return;
        }
        // Create, one part, abort: nothing may remain.
        let aborted = Path::from("multipart/aborted");
        let outcome = async {
            let mut up = self
                .store
                .put_multipart_opts(&aborted, PutMultipartOptions::default())
                .await?;
            let part = up
                .put_part(PutPayload::from(Bytes::from(vec![7u8; 1024])))
                .await;
            // The upload is closed whatever the part did.
            let closed = up.abort().await;
            part?;
            closed
        }
        .await;
        match outcome {
            Err(e) => self
                .f
                .add("multipart create and abort", Status::Fail, describe(&e)),
            Ok(()) => match self.store.head(&aborted).await {
                Err(object_store::Error::NotFound { .. }) => self.f.add(
                    "multipart create and abort",
                    Status::Pass,
                    "created, one part, aborted; no object appeared",
                ),
                Ok(_) => self.f.add(
                    "multipart create and abort",
                    Status::Fail,
                    "an aborted upload left an object",
                ),
                Err(e) => self
                    .f
                    .add("multipart create and abort", Status::Fail, describe(&e)),
            },
        }
        // Create, one part, complete: the object is the part.
        let done = Path::from("multipart/completed");
        let body = pattern(2048);
        let outcome = async {
            let mut up = self
                .store
                .put_multipart_opts(&done, PutMultipartOptions::default())
                .await?;
            if let Err(e) = up.put_part(PutPayload::from(body.clone())).await {
                if let Err(a) = up.abort().await {
                    tracing::warn!(error = %clip(&a.to_string()), "doctor: abort after a failed part also failed");
                }
                return Err(e);
            }
            up.complete().await?;
            read_all(&self.store, &done).await
        }
        .await;
        match outcome {
            Ok(b) if b == body => self.f.add(
                "multipart create and complete",
                Status::Pass,
                "the completed object is the part uploaded",
            ),
            Ok(_) => self.f.add(
                "multipart create and complete",
                Status::Fail,
                "the completed object differs from the part uploaded",
            ),
            Err(e) => self
                .f
                .add("multipart create and complete", Status::Fail, describe(&e)),
        }
        self.delete(&done).await;
        self.conditional_complete().await;
    }

    /// Probed and reported, never required: phase 2 sends no conditional complete.
    async fn conditional_complete(&mut self) {
        const NAME: &str = "conditional CompleteMultipartUpload";
        let Some(raw) = self.raw.clone() else {
            self.f.add(
                NAME,
                Status::Skipped,
                "needs a signed request: no static credentials (the AWS credential chain is in use)",
            );
            return;
        };
        let rel = "multipart/conditional";
        let key = format!("{}/{rel}", self.root_key);
        match raw.conditional_complete(&key).await {
            Ok(cc) => {
                self.meter.add_raw(cc.requests, 2048);
                let (status, detail) = match (cc.absent_status, cc.existing_status) {
                    (200, 412) => (
                        Status::Info,
                        "supported: If-None-Match: * completed onto an absent key (200) and was refused on an existing one (412)".to_string(),
                    ),
                    (200, 200) => (
                        Status::Info,
                        "accepted but not enforced: the second complete overwrote the key (200); a plain complete must be used".to_string(),
                    ),
                    (a, e) => (
                        Status::Info,
                        format!("not supported: absent key answered {a}, existing key answered {e}; a plain complete must be used"),
                    ),
                };
                self.f.add(NAME, status, detail);
            }
            Err(e) => self.f.add(
                NAME,
                Status::Info,
                format!("not probed: {}", clip(&e.to_string())),
            ),
        }
        self.delete(&Path::from(rel)).await;
    }

    async fn skew(&mut self) {
        const NAME: &str = "clock skew";
        let Some(raw) = self.raw.clone() else {
            self.f.add(
                NAME,
                Status::Warn,
                "not measured: the bucket's Date header needs a signed request and no static credentials were given",
            );
            return;
        };
        let mut samples: Vec<i64> = Vec::new();
        for _ in 0..SKEW_SAMPLES {
            if !self.room("a skew sample", 1, 0) {
                return;
            }
            let before = self.clock.now().0;
            let answer = raw.server_time_ms().await;
            let after = self.clock.now().0;
            self.meter.add_raw(1, 0);
            let server = match answer {
                Ok(ms) => ms,
                Err(e) => {
                    self.f.add(
                        NAME,
                        Status::Warn,
                        format!("not measured: {}", clip(&e.to_string())),
                    );
                    return;
                }
            };
            let mid = before.saturating_add(after) / 2;
            let Ok(mid) = i64::try_from(mid) else {
                self.f.add(
                    NAME,
                    Status::Warn,
                    "not measured: the local clock is out of range",
                );
                return;
            };
            samples.push(server.saturating_sub(mid));
        }
        let Some(median) = median(&mut samples) else {
            return;
        };
        self.f.skew = Some(Skew {
            median_ms: median,
            samples: SKEW_SAMPLES,
        });
        let abs = median.unsigned_abs();
        let detail = format!(
            "bucket clock minus local clock: {median} ms (median of {SKEW_SAMPLES}, Date header, 1 s resolution); warn above {SKEW_WARN_MS} ms, fail above {SKEW_FAIL_MS} ms"
        );
        let status = if abs > SKEW_FAIL_MS.unsigned_abs() {
            Status::Fail
        } else if abs > SKEW_WARN_MS.unsigned_abs() {
            Status::Warn
        } else {
            Status::Pass
        };
        self.f.add(NAME, status, detail);
    }

    async fn latency(&mut self) {
        let sizes = self.plan.sizes.clone();
        for (bytes, samples) in sizes {
            let n = u64::from(samples);
            if !self.room(
                "a size sweep",
                n * 2 + 2,
                n.saturating_mul(bytes).saturating_mul(2),
            ) {
                return;
            }
            let Ok(len) = usize::try_from(bytes) else {
                return;
            };
            let key = Path::from(format!("sizes/{bytes}"));
            let body = pattern(len);
            let mut puts = Vec::new();
            let mut gets = Vec::new();
            for _ in 0..samples {
                let t = Instant::now();
                if let Err(e) = put_over(&self.store, &key, body.clone()).await {
                    self.f
                        .add(format!("PUT of {bytes} bytes"), Status::Fail, describe(&e));
                    return;
                }
                puts.push(t.elapsed());
                let t = Instant::now();
                match read_all(&self.store, &key).await {
                    Ok(b) if b == body => gets.push(t.elapsed()),
                    Ok(_) => {
                        self.f.add(
                            format!("GET of {bytes} bytes"),
                            Status::Fail,
                            "the body read back differs from the body written",
                        );
                        return;
                    }
                    Err(e) => {
                        self.f
                            .add(format!("GET of {bytes} bytes"), Status::Fail, describe(&e));
                        return;
                    }
                }
            }
            self.delete(&key).await;
            let (Some(put), Some(get)) = (median(&mut puts), median(&mut gets)) else {
                return;
            };
            self.f.sizes.push(SizeRow {
                bytes,
                samples,
                put_p50_ms: millis(put),
                get_p50_ms: millis(get),
                put_mib_s: rate(bytes, put),
                get_mib_s: rate(bytes, get),
            });
        }
    }

    async fn parallel(&mut self) {
        let (n, bytes) = (self.plan.parallel_n, self.plan.parallel_bytes);
        let count = u64::from(n);
        if !self.room("the parallel transfer", count * 3 + 2, count * bytes * 2) {
            return;
        }
        let Ok(len) = usize::try_from(bytes) else {
            return;
        };
        let body = pattern(len);
        let keys: Vec<Path> = (0..n)
            .map(|i| Path::from(format!("parallel/{i}")))
            .collect();
        let t = Instant::now();
        let puts = join_all(keys.iter().map(|k| put_over(&self.store, k, body.clone()))).await;
        let put_time = t.elapsed();
        let t = Instant::now();
        let gets = join_all(keys.iter().map(|k| read_all(&self.store, k))).await;
        let get_time = t.elapsed();
        let mut bad = Vec::new();
        for r in puts {
            if let Err(e) = r {
                bad.push(describe(&e));
            }
        }
        for r in gets {
            match r {
                Ok(b) if b == body => {}
                Ok(_) => bad.push("a body read back differs".to_string()),
                Err(e) => bad.push(describe(&e)),
            }
        }
        for k in &keys {
            self.delete(k).await;
        }
        if let Some(first) = bad.first() {
            self.f.add(
                format!("parallel transfer of {n} objects"),
                Status::Fail,
                format!("{} of {} requests failed; {first}", bad.len(), count * 2),
            );
            return;
        }
        let total = bytes.saturating_mul(count);
        self.f.parallel = Some(ParallelRow {
            n,
            bytes,
            put_mib_s: rate(total, put_time),
            get_mib_s: rate(total, get_time),
        });
    }

    /// Aborts what is open and deletes everything under the run's directory;
    /// whatever is left is a warning.
    async fn cleanup(&mut self) {
        self.meter.begin_cleanup();
        if let Some(raw) = self.raw.clone() {
            let prefix = format!("{}/", self.root_key);
            self.meter.add_raw(1, 0);
            match raw.open_uploads(&prefix).await {
                Ok(open) => {
                    for u in &open {
                        self.meter.add_raw(1, 0);
                        if let Err(e) = raw.abort_upload(&u.key, &u.id).await {
                            self.f.add(
                                "cleanup: open multipart upload",
                                Status::Warn,
                                format!("could not abort one: {}", clip(&e.to_string())),
                            );
                        }
                    }
                    if !open.is_empty() {
                        self.f.add(
                            "cleanup: open multipart uploads",
                            Status::Warn,
                            format!("{} found and aborted", open.len()),
                        );
                    }
                }
                Err(e) => self.f.add(
                    "cleanup: open multipart uploads",
                    Status::Info,
                    format!("not checked: {}", clip(&e.to_string())),
                ),
            }
        }
        let left = match self.store.list(None).try_collect::<Vec<_>>().await {
            Ok(v) => v,
            Err(e) => {
                self.f.add(
                    "cleanup",
                    Status::Warn,
                    format!("the listing failed: {}", describe(&e)),
                );
                return;
            }
        };
        for m in &left {
            self.delete(&m.location).await;
        }
        match self.store.list(None).try_collect::<Vec<_>>().await {
            Ok(rest) if rest.is_empty() => {}
            Ok(rest) => self.f.add(
                "cleanup",
                Status::Warn,
                format!(
                    "{} objects remain under lunix-doctor/ of this run",
                    rest.len()
                ),
            ),
            Err(e) => self.f.add(
                "cleanup",
                Status::Warn,
                format!("the final listing failed: {}", describe(&e)),
            ),
        }
    }

    fn finish(mut self, target: &Target, run_id: String, thorough: bool) -> Report {
        let verdict = if let Some(why) = self.f.cannot_run.clone() {
            self.f.add("run", Status::Fail, why);
            Verdict::CannotRun
        } else if self.f.mirror_only {
            Verdict::MirrorOnly
        } else if self.f.any_fail() {
            Verdict::NotCapable
        } else if self.f.checks.iter().any(|c| c.status == Status::Warn) {
            Verdict::AuthorityWithWarnings
        } else {
            Verdict::Authority
        };
        let versioning = if self.f.versioning.is_empty() {
            "not probed".to_string()
        } else {
            self.f.versioning.clone()
        };
        Report {
            run_id,
            target: target.label.clone(),
            thorough,
            checks: self.f.checks,
            skew: self.f.skew,
            sizes: self.f.sizes,
            parallel: self.f.parallel,
            versioning,
            requests: self.meter.requests(),
            bytes: self.meter.bytes(),
            request_budget: self.plan.budget.requests,
            byte_budget: self.plan.budget.bytes,
            verdict,
            exit_code: verdict.exit_code(),
        }
    }
}
