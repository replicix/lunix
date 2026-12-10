//! M13 run G2: what an import costs the first I/O, on MinIO and on the fault
//! store with a request latency.
//!
//! The real stack of `import_common/real.rs`: a host writes with the real
//! engine and publishes; a second host imports, attaches (lazy index), and
//! reads; after the warm it attaches a second time (index `Complete`).
//!
//! `import_minio` needs the `LUNIX_S3_TEST_*` variables of `tools/minio.sh
//! env`; without them it prints `SKIPPED import_minio` and returns.
//! `LUNIX_IMPORT_MINIO_SCALE` divides the amount of data written (a smoke run;
//! the gate runs at 1). The volumes are 8 and 32 GiB of address space; the
//! data written is 1/128 of that (the disk of the build host is the bound),
//! so what the cell shows is independence of the volume's size and of the
//! number of segments, not a 32 GiB upload. Nothing here prints a credential.

mod chain_common;
#[path = "../../lunix-engine/tests/common/mod.rs"]
mod common;
mod lease_common;
mod publish_common;

#[path = "import_common/build.rs"]
mod build;
#[path = "import_common/reconcile.rs"]
mod fx;
#[path = "import_common/attach.rs"]
mod host;
#[path = "import_common/policy.rs"]
mod policy;
#[path = "import_common/real.rs"]
mod real;

use std::time::{Duration, Instant};

use common::pattern;
use lunix_format::CryptoMode;
use lunix_iface::index::IndexMode;
use lunix_s3::{Backend, BackendSpec, S3Credentials};
use lunix_s3fault::{Calls, Fault, Latency, OpKind, Select};
use lunix_sync::reconcile::NoReconcilePoints;
use real::*;

const GIB: u64 = 1 << 30;
const MIB: u64 = 1 << 20;
const CHUNK: u32 = 16 << 10;
/// The gate: the first I/O after an attach (plan M13).
const FIRST_IO_MAX: Duration = Duration::from_secs(30);

struct MinioEnv {
    endpoint: String,
    bucket: String,
    region: String,
    creds: S3Credentials,
}

fn env() -> Option<MinioEnv> {
    let get = |k: &str| {
        std::env::var(format!("LUNIX_S3_TEST_{k}"))
            .ok()
            .filter(|v| !v.is_empty())
    };
    Some(MinioEnv {
        endpoint: get("ENDPOINT")?,
        bucket: get("BUCKET")?,
        region: get("REGION").unwrap_or_else(|| "us-east-1".into()),
        creds: S3Credentials {
            access_key_id: get("ACCESS_KEY_ID")?,
            secret_access_key: get("SECRET_ACCESS_KEY")?,
            session_token: None,
        },
    })
}

fn scale() -> u64 {
    std::env::var("LUNIX_IMPORT_MINIO_SCALE")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|d| *d >= 1)
        .unwrap_or(1)
}

fn median(mut v: Vec<Duration>) -> Duration {
    v.sort();
    v[v.len() / 2]
}

/// Writes `mib` MiB of incompressible data, spread over the device; returns
/// where each MiB went and with which seed.
fn fill(o: &mut Origin, size: u64, mib: u64) -> Vec<(u64, u64)> {
    let stride = (size / mib.max(1)) / MIB * MIB;
    let mut put = Vec::new();
    o.write_session(7, |r| {
        for i in 0..mib {
            let (off, seed) = (i * stride.max(MIB), 1_000 + i);
            let d = pattern(seed, usize::try_from(MIB).expect("MiB"));
            let q = usize::try_from(i % 2).expect("queue");
            assert!(r.write(q, off, &d, false).is_ok(), "write {i}");
            put.push((off, seed));
        }
    });
    put
}

/// What a read of the first, the middle and the last MiB written returns.
fn check(h: &RealHost<'_>, put: &[(u64, u64)]) {
    for (off, seed) in [put[0], put[put.len() / 2], put[put.len() - 1]] {
        let (st, data) = h.read(off, u32::try_from(MIB).expect("MiB"));
        assert!(st.is_ok(), "read at {off}");
        assert_eq!(
            data,
            pattern(seed, usize::try_from(MIB).expect("MiB")),
            "at {off}"
        );
    }
}

#[derive(Debug, Clone, Copy)]
struct Timing {
    /// Commits in the imported window.
    window: usize,
    attach: Duration,
    first_io: Duration,
    warm: Duration,
    second_attach: Duration,
    second_first_io: Duration,
}

impl Timing {
    fn first_total(&self) -> Duration {
        self.attach + self.first_io
    }
    fn second_total(&self) -> Duration {
        self.second_attach + self.second_first_io
    }
}

/// Imports `o` into a fresh directory, attaches, reads, warms, attaches again.
fn measure(o: &Origin, put: &[(u64, u64)]) -> Timing {
    let at_dir = tempfile::tempdir().expect("tmp");
    let dir = fx::import_into(&o.w, at_dir.path());
    let window = std::fs::read_dir(dir.join("state/commits"))
        .expect("commits")
        .count();
    let mut h = host_for(o, &dir, "b");
    let t0 = Instant::now();
    let at = attach_real(&mut h, &NoReconcilePoints).expect("first attach");
    let attach = t0.elapsed();
    assert_eq!(
        h.engine_index().mode(),
        IndexMode::Lazy,
        "the index is lazy at the first attach"
    );
    let t1 = Instant::now();
    let (st, _) = h.read(put[0].0, 4096);
    assert!(st.is_ok(), "the first read");
    let first_io = t1.elapsed();
    check(&h, put);
    let t2 = Instant::now();
    let status = h.warm_to_end(&at.auth, WARM_LIMIT);
    let warm = t2.elapsed();
    assert!(done(&status), "warm ended {status:?}");
    assert_eq!(h.engine_index().mode(), IndexMode::Complete);
    check(&h, put);
    h.give_up_lease();
    h.close();
    drop(at);

    let mut h2 = host_for(o, &dir, "c");
    let t3 = Instant::now();
    attach_real(&mut h2, &NoReconcilePoints).expect("second attach");
    let second_attach = t3.elapsed();
    assert_eq!(
        h2.engine_index().mode(),
        IndexMode::Complete,
        "no warm is needed again"
    );
    let t4 = Instant::now();
    let (st, _) = h2.read(put[0].0, 4096);
    assert!(st.is_ok(), "the first read after the second attach");
    let second_first_io = t4.elapsed();
    check(&h2, put);
    h2.give_up_lease();
    h2.close();
    Timing {
        window,
        attach,
        first_io,
        warm,
        second_attach,
        second_first_io,
    }
}

/// What a warm of one cell may take against MinIO.
const WARM_LIMIT: Duration = Duration::from_secs(900);

fn s(d: Duration) -> String {
    format!("{:.3}s", d.as_secs_f64())
}

#[test]
fn import_minio() {
    let Some(e) = env() else {
        eprintln!("SKIPPED import_minio: LUNIX_S3_TEST_* is not set");
        return;
    };
    let div = scale();
    // The gate pair: 8 and 32 GiB of address space with the same data. The
    // third cell holds four times the data at 32 GiB: it is reported, with
    // the number of commits in the window (the fixture keeps every commit; a
    // daemon's GC keeps `retain_last` FULLs).
    let cells = [
        (8 * GIB, 64u64, "8"),
        (32 * GIB, 64, "32"),
        (32 * GIB, 256, "32x4"),
    ];
    let mut meds = Vec::new();
    for (volume, mib, tag) in cells {
        let mib = (mib / div).max(2);
        let prefix = format!(
            "lunix-p2-import/{tag}-{:x}-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0),
            std::process::id()
        );
        let spec = BackendSpec {
            bucket: e.bucket.clone(),
            prefix: prefix.clone(),
            region: Some(e.region.clone()),
            endpoint: Some(e.endpoint.clone()),
            path_style: true,
            allow_http: true,
        };
        let root = Backend::open(
            "minio",
            &spec,
            Some(e.creds.clone()),
            chain_common::shared_rt().handle().clone(),
            chain_common::fast_config(),
        )
        .expect("open the MinIO backend");
        let url = format!("s3://{}/{prefix}", e.bucket);
        let w = policy::World::on_backend(CryptoMode::Encrypted, CHUNK, root, url);
        let mut o = Origin::on(w, volume / u64::from(CHUNK));
        let put = fill(&mut o, volume, mib);
        let mut runs = Vec::new();
        for _ in 0..3 {
            runs.push(measure(&o, &put));
        }
        for (i, t) in runs.iter().enumerate() {
            println!(
                "import_minio volume {} GiB, data {mib} MiB, window {} commits, run {i}: first attach {} + first read {} = {}; warm {}; second attach {} + first read {} = {}",
                volume / GIB, t.window, s(t.attach), s(t.first_io), s(t.first_total()), s(t.warm),
                s(t.second_attach), s(t.second_first_io), s(t.second_total())
            );
            assert!(
                t.first_total() <= FIRST_IO_MAX,
                "first I/O {:?}",
                t.first_total()
            );
            assert!(
                t.second_total() <= FIRST_IO_MAX,
                "second {:?}",
                t.second_total()
            );
        }
        meds.push((
            median(runs.iter().map(Timing::first_total).collect()),
            median(runs.iter().map(Timing::second_total).collect()),
        ));
    }
    // The real ratio, with no floor: a floor makes a pair of small times equal
    // by construction. Only the equal-data pair is asserted, and it measures
    // address-space independence on the bench map; the data-size gate is not
    // met here (see the report).
    let ratio = |a: Duration, b: Duration| b.as_secs_f64() / a.as_secs_f64();
    let (first, second) = (ratio(meds[0].0, meds[1].0), ratio(meds[0].1, meds[1].1));
    println!(
        "import_minio medians, same data: first attach+read 8 GiB {} 32 GiB {} ratio {first:.2}; second 8 GiB {} 32 GiB {} ratio {second:.2}",
        s(meds[0].0), s(meds[1].0), s(meds[0].1), s(meds[1].1)
    );
    println!(
        "import_minio medians, 4x the data at 32 GiB: first {} ratio {:.2}; second {} ratio {:.2}",
        s(meds[2].0),
        ratio(meds[1].0, meds[2].0),
        s(meds[2].1),
        ratio(meds[1].1, meds[2].1)
    );
    assert!(
        first <= 1.5,
        "the first I/O depends on the size: {first:.2}"
    );
    assert!(
        second <= 1.5,
        "the second attach depends on the size: {second:.2}"
    );
}

/// The bucket requests of an attach and a first read, by volume size and
/// request latency, on the fault store. The number of requests does not depend
/// on how much data the volume holds, and the time is that count times the
/// round trip.
#[test]
fn import_latency() {
    let mut cells = Vec::new();
    for mib in [8u64, 32] {
        for rtt_ms in [0u64, 20, 100] {
            let mut o = Origin::new(CryptoMode::Encrypted, CHUNK, GIB / u64::from(CHUNK));
            let put = fill(&mut o, GIB, mib);
            let at_dir = tempfile::tempdir().expect("tmp");
            let dir = fx::import_into(&o.w, at_dir.path());
            let mut h = host_for(&o, &dir, "b");
            let lat = Fault::Latency(Latency::Fixed(Duration::from_millis(rtt_ms)));
            o.w.handle.script(Select::Any, "", Calls::Every, lat);
            h.inner.handle.script(Select::Any, "", Calls::Every, lat);
            let before = o.w.ops_len();
            let t0 = Instant::now();
            attach_real(&mut h, &NoReconcilePoints).expect("attach");
            let (st, data) = h.read(put[0].0, u32::try_from(MIB).expect("MiB"));
            let took = t0.elapsed();
            assert!(st.is_ok());
            assert_eq!(data, pattern(put[0].1, usize::try_from(MIB).expect("MiB")));
            let ops = o.w.ops_since(before);
            let gets = ops
                .iter()
                .filter(|op| op.kind == OpKind::Get || op.kind == OpKind::GetRange)
                .count();
            let all = ops.len();
            let segments = ops.iter().filter(|op| op.key.contains("segments")).count();
            // The window's commits are fetched one by one; their number is
            // the retained window's, which grows with the cuts, not with the
            // size of the volume.
            let commits = ops.iter().filter(|op| op.key.contains("commits")).count();
            // The map nodes the first read faults in lie in as many packs as
            // there were cuts in between: that count follows the history of
            // the volume, so it is reported, not held equal.
            let map = ops.iter().filter(|op| op.key.contains("map/")).count();
            let others = all - commits - map;
            let mut by: std::collections::BTreeMap<String, usize> = Default::default();
            for op in &ops {
                let part = [
                    "commits", "segments", "map", "index", "lease", "volume", "keyring",
                ]
                .into_iter()
                .find(|p| op.key.split('/').any(|c| c == *p))
                .unwrap_or("other");
                *by.entry(format!("{:?} {part}", op.kind)).or_default() += 1;
            }
            println!("  by kind and part: {by:?}");
            assert!(!by.is_empty());
            println!(
                "import_latency data {mib} MiB, rtt {rtt_ms} ms: attach + first read {} ({all} requests, {gets} reads, {segments} on segments, {commits} on commits, {map} on map)",
                s(took)
            );
            assert!(took <= FIRST_IO_MAX, "{took:?}");
            cells.push((mib, rtt_ms, others, segments));
            h.give_up_lease();
            h.close();
        }
    }
    // Nothing but the window's commits and the map packs of the first read
    // grows with the data: the same other requests for 8 MiB and for 32 MiB
    // at each latency.
    for rtt_ms in [0u64, 20, 100] {
        let at = |mib: u64| {
            cells
                .iter()
                .find(|c| c.0 == mib && c.1 == rtt_ms)
                .expect("cell")
        };
        let (small, big) = (at(8), at(32));
        // One more request is a hedge or a retry at that latency.
        assert!(
            small.3.abs_diff(big.3) <= 1,
            "segment requests at {rtt_ms} ms: {} against {}",
            small.3,
            big.3
        );
        assert!(
            big.2.abs_diff(small.2) <= 2,
            "requests but commits and map at {rtt_ms} ms: {} against {}",
            small.2,
            big.2
        );
    }
}
