//! Replaying a layout against the policies (model items 5 to 8) and the CSV
//! rows the run writes.
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use crate::layout::Layout;
use crate::policies::{make, Cache, POLICIES};
use crate::{SimError, SEG_BYTES};

/// Cache sizes of the rule, per mille of the working set (1, 5, 10 %).
pub const RULE_PM: [u32; 3] = [10, 50, 100];
/// Cache sizes of the scan test, as the spike's (0.5, 1, 2, 5, 10, 25 %).
pub const SCAN_PM: [u32; 6] = [5, 10, 20, 50, 100, 250];
/// A volume with fewer distinct read segments is dropped.
pub const MIN_SEGS: usize = 100;
/// Keys of the scan test's never reused segments (above every event key).
pub const SCAN_BASE: u64 = 1 << 40;

pub const H_ROWS: &str =
    "vol,chunk,test,policy,per_mille,cap_segs,distinct_read_segs,read_bytes,miss_bytes,miss_segs";
pub const H_INFO: &str = "vol,chunk,lines,bad_lines,out_of_order,read_bytes,local_hit_bytes,written_bytes,sealed_segs,distinct_read_segs,events,dropped";

/// Capacity in segments: a share of the working set, at least one.
pub fn capacity(distinct: usize, per_mille: u32) -> usize {
    let n = u64::try_from(distinct).unwrap_or(u64::MAX);
    let c = n.saturating_mul(u64::from(per_mille)).div_ceil(1000).max(1);
    usize::try_from(c).unwrap_or(usize::MAX)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Outcome {
    pub miss_bytes: u64,
    pub miss_segs: u64,
}

/// Replay the events. `scan` is `Some(n)`: before the middle event, n reads of
/// never reused segments (not counted in the outcome).
pub fn replay(
    events: &[crate::layout::Event],
    cache: &mut dyn Cache,
    scan: Option<usize>,
) -> Outcome {
    let mut out = Outcome {
        miss_bytes: 0,
        miss_segs: 0,
    };
    let mid = events.len() / 2;
    for (i, e) in events.iter().enumerate() {
        if i == mid {
            for j in 0..scan.unwrap_or(0) {
                // usize is at most 64 bits here, and a scan is far below 2^40.
                cache.access(SCAN_BASE + j as u64);
            }
        }
        let hit = cache.access(u64::from(e.seg));
        if !e.is_seal() && !hit {
            out.miss_bytes += u64::from(e.bytes);
            out.miss_segs += 1;
        }
    }
    out
}

/// One result row.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Row {
    pub vol: String,
    pub chunk: u64,
    /// "plain" or "scan".
    pub test: String,
    pub policy: String,
    pub per_mille: u32,
    pub cap_segs: usize,
    pub distinct_read_segs: usize,
    pub read_bytes: u64,
    pub miss_bytes: u64,
    pub miss_segs: u64,
}

impl Row {
    pub fn csv(&self) -> String {
        format!(
            "{},{},{},{},{},{},{},{},{},{}",
            self.vol,
            self.chunk,
            self.test,
            self.policy,
            self.per_mille,
            self.cap_segs,
            self.distinct_read_segs,
            self.read_bytes,
            self.miss_bytes,
            self.miss_segs
        )
    }

    pub fn parse(line: &str) -> Option<Row> {
        let f: Vec<&str> = line.split(',').collect();
        if f.len() != 10 {
            return None;
        }
        Some(Row {
            vol: f[0].to_string(),
            chunk: f[1].parse().ok()?,
            test: f[2].to_string(),
            policy: f[3].to_string(),
            per_mille: f[4].parse().ok()?,
            cap_segs: f[5].parse().ok()?,
            distinct_read_segs: f[6].parse().ok()?,
            read_bytes: f[7].parse().ok()?,
            miss_bytes: f[8].parse().ok()?,
            miss_segs: f[9].parse().ok()?,
        })
    }

    pub fn miss_ratio(&self) -> f64 {
        self.miss_bytes as f64 / self.read_bytes.max(1) as f64
    }

    /// Fetch bytes (misses x 16 MiB) over request bytes read.
    pub fn fetch_ratio(&self) -> f64 {
        (self.miss_segs as f64 * SEG_BYTES as f64) / self.read_bytes.max(1) as f64
    }
}

/// What a run says about one volume at one chunk size.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    pub vol: String,
    pub chunk: u64,
    pub lines: u64,
    pub bad_lines: u64,
    pub out_of_order: u64,
    pub read_bytes: u64,
    pub local_hit_bytes: u64,
    pub written_bytes: u64,
    pub sealed_segs: u64,
    pub distinct_read_segs: usize,
    pub events: usize,
    pub dropped: bool,
}

impl Info {
    pub fn csv(&self) -> String {
        format!(
            "{},{},{},{},{},{},{},{},{},{},{},{}",
            self.vol,
            self.chunk,
            self.lines,
            self.bad_lines,
            self.out_of_order,
            self.read_bytes,
            self.local_hit_bytes,
            self.written_bytes,
            self.sealed_segs,
            self.distinct_read_segs,
            self.events,
            u8::from(self.dropped)
        )
    }

    pub fn parse(line: &str) -> Option<Info> {
        let f: Vec<&str> = line.split(',').collect();
        if f.len() != 12 {
            return None;
        }
        Some(Info {
            vol: f[0].to_string(),
            chunk: f[1].parse().ok()?,
            lines: f[2].parse().ok()?,
            bad_lines: f[3].parse().ok()?,
            out_of_order: f[4].parse().ok()?,
            read_bytes: f[5].parse().ok()?,
            local_hit_bytes: f[6].parse().ok()?,
            written_bytes: f[7].parse().ok()?,
            sealed_segs: f[8].parse().ok()?,
            distinct_read_segs: f[9].parse().ok()?,
            events: f[10].parse().ok()?,
            dropped: f[11] == "1",
        })
    }
}

/// Replay one layout under every policy at the rule's sizes and, if `scan`,
/// at the scan sizes with the scan injected. A volume under [`MIN_SEGS`] gets
/// no rows. The jobs run on up to `threads` threads; the rows come back in a
/// fixed order.
pub fn run_volume(
    vol: &str,
    chunk: u64,
    layout: &Layout,
    lines: (u64, u64),
    scan: bool,
    threads: usize,
) -> Result<(Info, Vec<Row>), SimError> {
    let distinct = layout.distinct_read_segs();
    let dropped = distinct < MIN_SEGS;
    let info = Info {
        vol: vol.to_string(),
        chunk,
        lines: lines.0,
        bad_lines: lines.1,
        out_of_order: layout.out_of_order,
        read_bytes: layout.read_bytes,
        local_hit_bytes: layout.local_hit_bytes,
        written_bytes: layout.written_bytes,
        sealed_segs: layout.sealed,
        distinct_read_segs: distinct,
        events: layout.events.len(),
        dropped,
    };
    if dropped {
        return Ok((info, Vec::new()));
    }
    let mut jobs: Vec<(&'static str, u32, &'static str)> = Vec::new();
    for pm in RULE_PM {
        for p in POLICIES {
            jobs.push(("plain", pm, p));
        }
    }
    if scan {
        for pm in SCAN_PM {
            for p in POLICIES {
                jobs.push(("scan", pm, p));
            }
        }
    }
    let next = AtomicUsize::new(0);
    let done: Mutex<Vec<(usize, Result<Row, SimError>)>> = Mutex::new(Vec::new());
    let work = || loop {
        let i = next.fetch_add(1, Ordering::Relaxed);
        let Some(&(test, pm, policy)) = jobs.get(i) else {
            return;
        };
        let cap = capacity(distinct, pm);
        let res = match make(policy, cap) {
            Some(mut cache) => {
                let scan_n = (test == "scan").then_some(2 * cap);
                let o = replay(&layout.events, cache.as_mut(), scan_n);
                Ok(Row {
                    vol: vol.to_string(),
                    chunk,
                    test: test.to_string(),
                    policy: policy.to_string(),
                    per_mille: pm,
                    cap_segs: cap,
                    distinct_read_segs: distinct,
                    read_bytes: layout.read_bytes,
                    miss_bytes: o.miss_bytes,
                    miss_segs: o.miss_segs,
                })
            }
            None => Err(SimError::Value(format!("unknown policy {policy}"))),
        };
        match done.lock() {
            Ok(mut d) => d.push((i, res)),
            Err(p) => p.into_inner().push((i, res)),
        }
    };
    std::thread::scope(|s| {
        for _ in 1..threads.max(1) {
            s.spawn(work);
        }
        work();
    });
    let mut done = match done.into_inner() {
        Ok(d) => d,
        Err(p) => p.into_inner(),
    };
    done.sort_by_key(|(i, _)| *i);
    let rows = done
        .into_iter()
        .map(|(_, r)| r)
        .collect::<Result<Vec<_>, _>>()?;
    Ok((info, rows))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{Event, BASE_BIT};
    use crate::policies::Lru;

    fn read(seg: u32, bytes: u32) -> Event {
        Event { seg, bytes }
    }

    #[test]
    fn capacity_is_a_share_rounded_up_and_at_least_one() {
        assert_eq!(capacity(1000, 10), 10);
        assert_eq!(capacity(1001, 10), 11);
        assert_eq!(capacity(100, 5), 1);
        assert_eq!(capacity(0, 10), 1);
    }

    #[test]
    fn replay_counts_miss_bytes_and_inserts_on_seal() {
        let ev = [
            Event { seg: 1, bytes: 0 }, // sealed: resident, not an access to count
            read(1, 100),               // hit
            read(2, 300),               // miss
            read(2, 50),                // hit
            read(3, 7),                 // miss, evicts 1 (cap 2)
            read(1, 11),                // miss
        ];
        let o = replay(&ev, &mut Lru::new(2), None);
        assert_eq!(
            o,
            Outcome {
                miss_bytes: 318,
                miss_segs: 3
            }
        );
    }

    #[test]
    fn scan_pushes_the_working_set_out_of_an_lru() {
        let mut ev = Vec::new();
        for _ in 0..4 {
            for s in 0..5 {
                ev.push(read(s, 1));
            }
        }
        let base = replay(&ev, &mut Lru::new(5), None);
        let scanned = replay(&ev, &mut Lru::new(5), Some(10));
        assert_eq!(base.miss_segs, 5);
        assert!(scanned.miss_segs > base.miss_segs, "{scanned:?}");
    }

    #[test]
    fn rows_and_info_round_trip() {
        let r = Row {
            vol: "hm_0".into(),
            chunk: 16384,
            test: "plain".into(),
            policy: "s3fifo0".into(),
            per_mille: 10,
            cap_segs: 12,
            distinct_read_segs: 1200,
            read_bytes: 1 << 40,
            miss_bytes: 12345,
            miss_segs: 6,
        };
        assert_eq!(Row::parse(&r.csv()), Some(r));
        assert_eq!(Row::parse("a,b"), None);
        let i = Info {
            vol: "hm_0".into(),
            chunk: 65536,
            lines: 5,
            bad_lines: 1,
            out_of_order: 2,
            read_bytes: 3,
            local_hit_bytes: 1,
            written_bytes: 4,
            sealed_segs: 6,
            distinct_read_segs: 7,
            events: 8,
            dropped: true,
        };
        assert_eq!(Info::parse(&i.csv()), Some(i));
    }

    fn layout_of(events: Vec<Event>) -> Layout {
        Layout {
            read_bytes: events.iter().map(|e| u64::from(e.bytes)).sum(),
            events,
            ..Layout::default()
        }
    }

    #[test]
    fn a_small_volume_is_dropped_and_a_big_one_gets_every_row() {
        let few = layout_of((0..99).map(|s| read(BASE_BIT | s, 10)).collect());
        let (info, rows) = run_volume("v", 16384, &few, (0, 0), true, 2).expect("runs");
        assert!(info.dropped && rows.is_empty());

        let ev: Vec<Event> = (0..3000u32)
            .map(|i| read(BASE_BIT | (i % 300), 10))
            .collect();
        let (info, rows) = run_volume("v", 16384, &layout_of(ev), (0, 0), true, 3).expect("runs");
        assert!(!info.dropped);
        assert_eq!(info.distinct_read_segs, 300);
        assert_eq!(
            rows.len(),
            POLICIES.len() * (RULE_PM.len() + SCAN_PM.len()),
            "every policy at every size, plain and scan"
        );
        let one = rows
            .iter()
            .find(|r| r.test == "plain" && r.policy == "lru" && r.per_mille == 100)
            .expect("an lru row at 10 %");
        assert_eq!(one.cap_segs, 30);
        // A cyclic scan over 300 segments with 30 slots: LRU always misses.
        assert_eq!(one.miss_segs, 3000);
        // The rows come back in the job order, whatever the thread count.
        let ev: Vec<Event> = (0..3000u32)
            .map(|i| read(BASE_BIT | (i % 300), 10))
            .collect();
        let (_, again) = run_volume("v", 16384, &layout_of(ev), (0, 0), true, 1).expect("runs");
        assert_eq!(rows, again);
    }
}
