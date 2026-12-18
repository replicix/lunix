//! The workload of an X1-A iteration and its oracle. The plan is a pure
//! function of the seed and the chunk size, so the parent rebuilds the
//! expected device after any prefix of it from the child's progress file
//! alone: a killed child cannot hand over a model.
//!
//! The device is `SIZE` bytes. Its last `LOG_BYTES` are the prefix-writer's
//! region: record `k` (a checksummed counter, one block) is appended at block
//! `k`, in order, so what survives a crash must be records `0..m` and nothing
//! after (contiguity, X1 check 4). The rest takes writes of 4 KiB to 1 MiB,
//! discards, write-zeroes and flushes.

use lunixd::testsupport::{payload, TestRng};

pub const SIZE: u64 = 8 << 20;
pub const BLOCK: u64 = 4096;
pub const LOG_BYTES: u64 = 1 << 20;
pub const LOG_START: u64 = SIZE - LOG_BYTES;
pub const LOG_RECORDS: u64 = LOG_BYTES / BLOCK;
/// Operations in a plan: more than any iteration runs.
pub const PLAN_OPS: usize = 400;

const MAGIC: u64 = 0x5831_4c4f_4752_4543; // "X1LOGREC"

/// One request of the workload.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// A write of `len` bytes of `payload(n, len)`.
    Write { off: u64, len: u64, n: u64 },
    /// Record `k` of the prefix-writer, one block, appended in order.
    Append { k: u64, seed: u64 },
    /// A discard of one chunk.
    Discard { off: u64, len: u64 },
    /// A write-zeroes.
    Zero { off: u64, len: u64 },
    /// A flush: every op before it is durable once it completes.
    Flush,
}

/// The plan of `seed` over chunks of `cs` bytes.
pub fn plan(seed: u64, cs: u32) -> Vec<Op> {
    let cs = u64::from(cs);
    let mut rng = TestRng::new(seed ^ 0x58_31_70_6c);
    let mut out = Vec::with_capacity(PLAN_OPS);
    let mut appended = 0u64;
    for i in 0..PLAN_OPS {
        let r = rng.below(100);
        let unique = seed
            .wrapping_mul(1_000_003)
            .wrapping_add(u64::try_from(i).expect("index") + 1);
        let op = if r < 55 {
            let len = [4096u64, 8192, 16384, 65536, 262_144, 1 << 20][pick(&mut rng, 6)];
            let slots = (LOG_START - len) / BLOCK + 1;
            Op::Write {
                off: rng.below(slots) * BLOCK,
                len,
                n: unique,
            }
        } else if r < 70 {
            if appended < LOG_RECORDS {
                appended += 1;
                Op::Append {
                    k: appended - 1,
                    seed,
                }
            } else {
                Op::Flush
            }
        } else if r < 80 {
            Op::Discard {
                off: rng.below(LOG_START / cs) * cs,
                len: cs,
            }
        } else if r < 90 {
            let len = [4096u64, 16384, 65536][pick(&mut rng, 3)];
            let slots = (LOG_START - len) / BLOCK + 1;
            Op::Zero {
                off: rng.below(slots) * BLOCK,
                len,
            }
        } else {
            Op::Flush
        };
        out.push(op);
    }
    out
}

/// The first op of the record-only tail of [`lost_plan`]: past what the first
/// tenures of an iteration run (their plain phases end below it).
pub const LOST_TAIL: usize = 96;

/// The plan of a lost-list iteration: the mixed plan up to [`LOST_TAIL`], then
/// only prefix-writer records (and flushes once they are all written). The
/// tenure that waits for the marker to clear runs these: each lands on a block
/// no earlier write touched, so no wait-loop op overwrites an extent an
/// object the compare is looking at holds (a loss could not become moot by
/// being overwritten).
pub fn lost_plan(seed: u64, cs: u32) -> Vec<Op> {
    let mut out = plan(seed, cs);
    let mut appended = appended_after(&out, LOST_TAIL.min(out.len()));
    for op in out.iter_mut().skip(LOST_TAIL) {
        *op = if appended < LOG_RECORDS {
            appended += 1;
            Op::Append {
                k: appended - 1,
                seed,
            }
        } else {
            Op::Flush
        };
    }
    out
}

/// The overwrite-heavy plan of a collector-provoking iteration (S8 style):
/// chunk-sized writes cycling over four chunks, a flush every sixteenth op,
/// no prefix-writer records. A cut every sixteen ops (and the tenure's own
/// cuts) rewrites all four chunks, so the segments of earlier cuts hold
/// nothing the map still names and the engine's table finds them dead.
pub fn churn_plan(seed: u64, cs: u32) -> Vec<Op> {
    let cs = u64::from(cs);
    (0..PLAN_OPS)
        .map(|i| {
            let i64_ = u64::try_from(i).expect("index");
            if i % 16 == 15 {
                Op::Flush
            } else {
                Op::Write {
                    off: (i64_ % 4) * cs,
                    len: cs,
                    n: seed
                        .wrapping_mul(1_000_003)
                        .wrapping_add(i64_ + 1)
                        .wrapping_add(0xc4_0a),
                }
            }
        })
        .collect()
}

fn pick(rng: &mut TestRng, n: u64) -> usize {
    usize::try_from(rng.below(n)).expect("index")
}

fn fnv(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x0100_0000_01b3)
    })
}

/// The block of record `k`.
pub fn record(k: u64, seed: u64) -> Vec<u8> {
    let mut b = payload(
        seed ^ (k << 20) ^ 0xa55a,
        usize::try_from(BLOCK).expect("block"),
    );
    b[0..8].copy_from_slice(&MAGIC.to_le_bytes());
    b[8..16].copy_from_slice(&k.to_le_bytes());
    b[16..24].copy_from_slice(&seed.to_le_bytes());
    let end = b.len() - 8;
    let sum = fnv(&b[..end]);
    b[end..].copy_from_slice(&sum.to_le_bytes());
    b
}

/// The bytes a write of `op` carries.
pub fn data(op: &Op) -> Vec<u8> {
    match op {
        Op::Write { len, n, .. } => payload(*n, usize::try_from(*len).expect("len")),
        Op::Append { k, seed } => record(*k, *seed),
        _ => Vec::new(),
    }
}

fn range(off: u64, len: u64) -> std::ops::Range<usize> {
    let a = usize::try_from(off).expect("offset");
    a..a + usize::try_from(len).expect("len")
}

/// The device after the first `k` ops of `plan`.
pub fn state_after(plan: &[Op], k: usize) -> Vec<u8> {
    let mut dev = vec![0u8; usize::try_from(SIZE).expect("size")];
    for op in &plan[..k] {
        match op {
            Op::Write { off, len, .. } => dev[range(*off, *len)].copy_from_slice(&data(op)),
            Op::Append { k, .. } => {
                dev[range(LOG_START + k * BLOCK, BLOCK)].copy_from_slice(&data(op))
            }
            Op::Discard { off, len } | Op::Zero { off, len } => dev[range(*off, *len)].fill(0),
            Op::Flush => {}
        }
    }
    dev
}

/// How many records the first `k` ops of `plan` appended.
pub fn appended_after(plan: &[Op], k: usize) -> u64 {
    plan[..k]
        .iter()
        .filter(|o| matches!(o, Op::Append { .. }))
        .count()
        .try_into()
        .expect("count")
}

/// The prefix-writer's region of `device`: the violations of "records
/// `0..m` valid in order, every block after them zero", and `m`.
pub fn log_prefix(device: &[u8], seed: u64) -> (u64, Vec<String>) {
    let region = &device[range(LOG_START, LOG_BYTES)];
    let mut m = 0u64;
    while m < LOG_RECORDS {
        let at = usize::try_from(m * BLOCK).expect("at");
        if region[at..at + 4096] != record(m, seed)[..] {
            break;
        }
        m += 1;
    }
    let mut bad = Vec::new();
    for j in m..LOG_RECORDS {
        let at = usize::try_from(j * BLOCK).expect("at");
        if region[at..at + 4096].iter().any(|b| *b != 0) {
            bad.push(format!(
                "log block {j} is not empty but the contiguous records end at {m}"
            ));
            break;
        }
    }
    (m, bad)
}
