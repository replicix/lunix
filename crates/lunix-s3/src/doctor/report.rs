//! What a doctor run found: the checks, the measurements, the hand-off
//! verdict, the table and the exit code.

use std::fmt::Write as _;

use serde::Serialize;

/// The result of one check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// As required.
    Pass,
    /// Reported for the reader; no effect on the verdict.
    Info,
    /// Capable, but something deserves a look.
    Warn,
    /// A requirement of an authority is not met.
    Fail,
    /// Not run, with the reason in the detail.
    Skipped,
}

impl Status {
    fn label(self) -> &'static str {
        match self {
            Status::Pass => "pass",
            Status::Info => "info",
            Status::Warn => "WARN",
            Status::Fail => "FAIL",
            Status::Skipped => "skip",
        }
    }
}

/// One line of the table.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Check {
    /// What was probed.
    pub name: String,
    /// How it came out.
    pub status: Status,
    /// What was observed.
    pub detail: String,
}

/// Latency and throughput of one object size (concurrency 1).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct SizeRow {
    /// The object size.
    pub bytes: u64,
    /// Samples of each direction.
    pub samples: u32,
    /// Median PUT time in milliseconds.
    pub put_p50_ms: f64,
    /// Median GET time in milliseconds.
    pub get_p50_ms: f64,
    /// PUT throughput at the median, MiB/s (`None` when the clock did not move).
    pub put_mib_s: Option<f64>,
    /// GET throughput at the median, MiB/s.
    pub get_mib_s: Option<f64>,
}

/// The parallel transfer: `n` objects at once in each direction.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct ParallelRow {
    /// Objects in flight.
    pub n: u32,
    /// Size of each.
    pub bytes: u64,
    /// Aggregate PUT throughput, MiB/s.
    pub put_mib_s: Option<f64>,
    /// Aggregate GET throughput, MiB/s.
    pub get_mib_s: Option<f64>,
}

/// Clock skew against the bucket's `Date` header.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Skew {
    /// Median of the samples: bucket clock minus local clock, milliseconds.
    pub median_ms: i64,
    /// Samples taken.
    pub samples: u32,
}

/// The hand-off verdict.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// May be an authority.
    Authority,
    /// May be an authority; read the warnings first.
    AuthorityWithWarnings,
    /// Plain reads and writes work, conditional writes do not: a mirror at best.
    MirrorOnly,
    /// A requirement of an authority is not met.
    NotCapable,
    /// The run could not finish (credentials, network, budget): no answer.
    CannotRun,
}

impl Verdict {
    /// 0 authority-capable, 1 capable with warnings, 2 not capable or cannot run.
    pub fn exit_code(self) -> u8 {
        match self {
            Verdict::Authority => 0,
            Verdict::AuthorityWithWarnings => 1,
            Verdict::MirrorOnly | Verdict::NotCapable | Verdict::CannotRun => 2,
        }
    }

    fn text(self) -> &'static str {
        match self {
            Verdict::Authority => "authority-capable",
            Verdict::AuthorityWithWarnings => "authority-capable with warnings",
            Verdict::MirrorOnly => "mirror-only (no conditional writes): not an authority",
            Verdict::NotCapable => "not capable of being an authority",
            Verdict::CannotRun => "cannot run: no verdict",
        }
    }
}

/// The result of one run.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Report {
    /// The run id (the directory under `lunix-doctor/`).
    pub run_id: String,
    /// The bucket and prefix probed.
    pub target: String,
    /// Whether the budget was the `--thorough` one.
    pub thorough: bool,
    /// Every check, in the order they ran.
    pub checks: Vec<Check>,
    /// Clock skew, when measured.
    pub skew: Option<Skew>,
    /// Latency and throughput per size.
    pub sizes: Vec<SizeRow>,
    /// The parallel transfer, when run.
    pub parallel: Option<ParallelRow>,
    /// Bucket versioning as the probe PUT showed it.
    pub versioning: String,
    /// Requests this run sent.
    pub requests: u64,
    /// Bytes this run moved, both directions.
    pub bytes: u64,
    /// The request budget.
    pub request_budget: u64,
    /// The byte budget.
    pub byte_budget: u64,
    /// The verdict.
    pub verdict: Verdict,
    /// The exit code of `verdict`.
    pub exit_code: u8,
}

fn mib(v: Option<f64>) -> String {
    v.map_or_else(|| "-".to_string(), |v| format!("{v:.1}"))
}

fn size_text(bytes: u64) -> String {
    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * 1024;
    if bytes >= MIB && bytes.is_multiple_of(MIB) {
        format!("{} MiB", bytes / MIB)
    } else if bytes >= KIB && bytes.is_multiple_of(KIB) {
        format!("{} KiB", bytes / KIB)
    } else {
        format!("{bytes} B")
    }
}

impl Report {
    /// The table `lunix doctor` prints.
    pub fn table(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(out, "lunix doctor {} (run {})", self.target, self.run_id);
        let width = self.checks.iter().map(|c| c.name.len()).max().unwrap_or(0);
        for c in &self.checks {
            let _ = writeln!(
                out,
                "  {:<5} {:<width$}  {}",
                c.status.label(),
                c.name,
                c.detail
            );
        }
        if !self.sizes.is_empty() {
            let _ = writeln!(out, "latency and throughput (concurrency 1, medians):");
            let _ = writeln!(
                out,
                "  {:>8} {:>3}  {:>10} {:>10}  {:>9} {:>9}",
                "size", "n", "PUT ms", "GET ms", "PUT MiB/s", "GET MiB/s"
            );
            for r in &self.sizes {
                let _ = writeln!(
                    out,
                    "  {:>8} {:>3}  {:>10.1} {:>10.1}  {:>9} {:>9}",
                    size_text(r.bytes),
                    r.samples,
                    r.put_p50_ms,
                    r.get_p50_ms,
                    mib(r.put_mib_s),
                    mib(r.get_mib_s)
                );
            }
        }
        if let Some(p) = &self.parallel {
            let _ = writeln!(
                out,
                "parallel {} x {}: PUT {} MiB/s, GET {} MiB/s",
                p.n,
                size_text(p.bytes),
                mib(p.put_mib_s),
                mib(p.get_mib_s)
            );
        }
        let _ = writeln!(out, "versioning: {}", self.versioning);
        let _ = writeln!(
            out,
            "requests {} of {}, bytes {} of {}",
            self.requests, self.request_budget, self.bytes, self.byte_budget
        );
        let _ = writeln!(
            out,
            "verdict: {} (exit {})",
            self.verdict.text(),
            self.exit_code
        );
        out
    }

    /// The report as JSON.
    pub fn json(&self) -> Result<String, serde_json::Error> {
        serde_json::to_string_pretty(self)
    }

    /// The checks with `status`.
    pub fn with_status(&self, status: Status) -> impl Iterator<Item = &Check> {
        self.checks.iter().filter(move |c| c.status == status)
    }
}
