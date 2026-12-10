//! The decision rule of the M12 study, applied exactly as written in the plan
//! (docs/plans/v1/wip/02-p2-s3-backend.md, "The ADR-14 revisit") and the
//! design note (section 11, item 9), to the CSV files a run wrote.
//!
//! - A candidate wins a size when its median byte miss ratio is at most
//!   0.95 x the median of S3-FIFO with promotion above 0 (the incumbent).
//! - Switch only if one candidate wins at two of the three sizes and the
//!   incumbent fails one of: it loses to LRU on 25 % or more of the volumes
//!   at 1 % (strict, per volume), or it is worse than LRU by more than 0.02
//!   absolute in a scan test.
//! - If S3-FIFO with promotion above 1 alone beats the incumbent by that
//!   margin, the outcome is "change the constant", not a policy switch.
use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;

use crate::replay::{Info, Row, RULE_PM, SCAN_PM};
use crate::SimError;

/// The incumbent: the crate's policy.
pub const INCUMBENT: &str = "s3fifo0";
/// Candidates for a policy switch.
pub const CANDIDATES: [&str; 3] = ["lru", "sieve", "wtinylfu"];
/// A candidate wins a size at this fraction of the incumbent's median.
pub const WIN_FACTOR: f64 = 0.95;
/// The incumbent fails when it loses to LRU on at least this share of volumes at 1 %.
pub const LOSE_SHARE: f64 = 0.25;
/// A loss to LRU smaller than this (absolute) is called immaterial in the
/// informational lines (the spike used the same 0.005).
pub const MATERIAL: f64 = 0.005;
/// A scan test fails when the incumbent is worse than LRU by more than this (absolute).
pub const SCAN_MARGIN: f64 = 0.02;

/// Median; the mean of the two middle values for an even count.
pub fn median(v: &[f64]) -> Option<f64> {
    if v.is_empty() {
        return None;
    }
    let mut s = v.to_vec();
    s.sort_by(f64::total_cmp);
    let n = s.len();
    Some(if n % 2 == 1 {
        s[n / 2]
    } else {
        (s[n / 2 - 1] + s[n / 2]) / 2.0
    })
}

/// What the rule says for one chunk size.
#[derive(Clone, Debug, PartialEq)]
pub struct Verdict {
    pub chunk: u64,
    pub volumes: usize,
    pub lose_count: usize,
    pub lose_fail: bool,
    pub scan_tests: usize,
    pub scan_fail_count: usize,
    pub scan_fail: bool,
    /// Candidate, and the sizes (per mille) at which it wins.
    pub wins: Vec<(String, Vec<u32>)>,
    pub constant_wins: Vec<u32>,
    pub outcome: Outcome,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// Keep S3-FIFO with promotion above 0.
    Keep,
    /// Switch to the named candidate.
    Switch(String),
    /// Promotion above 1 alone is better by the margin: report, no switch.
    ChangeConstant,
}

impl std::fmt::Display for Outcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Outcome::Keep => write!(f, "KEEP S3-FIFO (promotion above 0)"),
            Outcome::Switch(p) => write!(f, "SWITCH to {p}"),
            Outcome::ChangeConstant => {
                write!(
                    f,
                    "CHANGE THE CONSTANT (promotion above 1); no policy switch"
                )
            }
        }
    }
}

/// The incumbent's and LRU's row of one scan test.
type ScanPair<'a> = (Option<&'a Row>, Option<&'a Row>);

/// Plain rows by (policy, per mille) then volume.
type Plain<'a> = BTreeMap<(&'a str, u32), BTreeMap<&'a str, &'a Row>>;

fn plain_of<'a>(rows: &'a [Row], chunk: u64) -> Plain<'a> {
    let mut m: Plain<'a> = BTreeMap::new();
    for r in rows
        .iter()
        .filter(|r| r.chunk == chunk && r.test == "plain")
    {
        m.entry((r.policy.as_str(), r.per_mille))
            .or_default()
            .insert(r.vol.as_str(), r);
    }
    m
}

fn medians(plain: &Plain<'_>, policy: &str, pm: u32) -> Option<f64> {
    let v: Vec<f64> = plain
        .get(&(policy, pm))?
        .values()
        .map(|r| r.miss_ratio())
        .collect();
    median(&v)
}

/// The rule for one chunk size.
pub fn judge(rows: &[Row], chunk: u64) -> Result<Verdict, SimError> {
    let plain = plain_of(rows, chunk);
    let med = |p: &str, pm: u32| {
        medians(&plain, p, pm).ok_or_else(|| {
            SimError::Value(format!("no rows for {p} at {pm} per mille, chunk {chunk}"))
        })
    };
    let wins_of = |p: &str| -> Result<Vec<u32>, SimError> {
        let mut w = Vec::new();
        for pm in RULE_PM {
            if med(p, pm)? <= WIN_FACTOR * med(INCUMBENT, pm)? {
                w.push(pm);
            }
        }
        Ok(w)
    };
    let mut wins = Vec::new();
    for c in CANDIDATES {
        wins.push((c.to_string(), wins_of(c)?));
    }
    let constant_wins = wins_of("s3fifo1")?;

    // Volumes where the incumbent loses to LRU at 1 %, strictly, by miss bytes
    // (both have the same read bytes, so the integers compare exactly).
    let s3 = plain
        .get(&(INCUMBENT, 10))
        .ok_or_else(|| SimError::Value("no incumbent rows at 1 %".into()))?;
    let lru = plain
        .get(&("lru", 10))
        .ok_or_else(|| SimError::Value("no lru rows at 1 %".into()))?;
    let volumes = s3.len();
    let lose_count = s3
        .iter()
        .filter(|(v, r)| lru.get(*v).is_some_and(|l| r.miss_bytes > l.miss_bytes))
        .count();
    let lose_fail = lose_count as f64 >= LOSE_SHARE * volumes as f64;

    let (scan_tests, scan_fail_count) =
        scan_diffs(rows, chunk)?.iter().fold((0, 0), |(n, f), d| {
            (n + 1, f + usize::from(d.2 > SCAN_MARGIN))
        });
    let scan_fail = scan_fail_count > 0;

    let fails = lose_fail || scan_fail;
    let switch = wins
        .iter()
        .find(|(_, w)| w.len() >= 2)
        .map(|(c, _)| c.clone());
    let outcome = match switch {
        Some(c) if fails => Outcome::Switch(c),
        _ if constant_wins.len() >= 2 && wins.iter().all(|(_, w)| w.len() < 2) => {
            Outcome::ChangeConstant
        }
        _ => Outcome::Keep,
    };
    Ok(Verdict {
        chunk,
        volumes,
        lose_count,
        lose_fail,
        scan_tests,
        scan_fail_count,
        scan_fail,
        wins,
        constant_wins,
        outcome,
    })
}

/// (volume, per mille, incumbent miss ratio minus LRU's) for each scan test.
pub fn scan_diffs(rows: &[Row], chunk: u64) -> Result<Vec<(String, u32, f64)>, SimError> {
    let mut by: BTreeMap<(&str, u32), ScanPair<'_>> = BTreeMap::new();
    for r in rows.iter().filter(|r| r.chunk == chunk && r.test == "scan") {
        let e = by.entry((r.vol.as_str(), r.per_mille)).or_default();
        if r.policy == INCUMBENT {
            e.0 = Some(r);
        } else if r.policy == "lru" {
            e.1 = Some(r);
        }
    }
    by.into_iter()
        .map(|((v, pm), (s, l))| match (s, l) {
            (Some(s), Some(l)) => Ok((v.to_string(), pm, s.miss_ratio() - l.miss_ratio())),
            _ => Err(SimError::Value(format!(
                "scan test {v} at {pm}: a policy row is missing"
            ))),
        })
        .collect()
}

fn pct(x: f64) -> String {
    format!("{:.1} %", 100.0 * x)
}

fn size_label(pm: u32) -> String {
    format!("{} %", f64::from(pm) / 10.0)
}

fn chunk_label(c: u64) -> String {
    format!("{} KiB", c / 1024)
}

/// Read every `*.rows.csv` and `*.info.csv` of a results directory.
pub fn load(dir: &Path) -> Result<(Vec<Info>, Vec<Row>), SimError> {
    let io = |what, p: &Path| {
        let p = p.to_path_buf();
        move |source| SimError::Io {
            what,
            path: p.clone(),
            source,
        }
    };
    let mut names: Vec<_> = std::fs::read_dir(dir)
        .map_err(io("read directory", dir))?
        .filter_map(Result::ok)
        .map(|e| e.path())
        .collect();
    names.sort();
    let (mut infos, mut rows) = (Vec::new(), Vec::new());
    for p in names {
        let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let is_rows = name.ends_with(".rows.csv");
        let is_info = name.ends_with(".info.csv");
        if !is_rows && !is_info {
            continue;
        }
        let text = std::fs::read_to_string(&p).map_err(io("read", &p))?;
        for (n, line) in text.lines().enumerate().skip(1) {
            if is_rows {
                rows.push(Row::parse(line).ok_or_else(|| {
                    SimError::Value(format!("{}:{}: bad row", p.display(), n + 1))
                })?);
            } else {
                infos.push(Info::parse(line).ok_or_else(|| {
                    SimError::Value(format!("{}:{}: bad info line", p.display(), n + 1))
                })?);
            }
        }
    }
    Ok((infos, rows))
}

/// The full report (Markdown) for a results directory.
pub fn report(infos: &[Info], rows: &[Row]) -> Result<String, SimError> {
    let mut out = String::new();
    let mut chunks: Vec<u64> = infos.iter().map(|i| i.chunk).collect();
    chunks.sort_unstable();
    chunks.dedup();
    if chunks.is_empty() {
        return Err(SimError::Value("no results to judge".into()));
    }
    let mut verdicts = Vec::new();
    for &c in &chunks {
        let v = judge(rows, c)?;
        write_chunk(&mut out, infos, rows, c, &v)?;
        verdicts.push(v);
    }
    let _ = writeln!(out, "## Outcome by chunk size\n");
    for v in &verdicts {
        let _ = writeln!(out, "- {}: {}", chunk_label(v.chunk), v.outcome);
    }
    Ok(out)
}

fn write_chunk(
    out: &mut String,
    infos: &[Info],
    rows: &[Row],
    chunk: u64,
    v: &Verdict,
) -> Result<(), SimError> {
    let plain = plain_of(rows, chunk);
    let mine: Vec<&Info> = infos.iter().filter(|i| i.chunk == chunk).collect();
    let dropped: Vec<&str> = mine
        .iter()
        .filter(|i| i.dropped)
        .map(|i| i.vol.as_str())
        .collect();
    let _ = writeln!(out, "## Chunk size {}\n", chunk_label(chunk));
    let _ =
        writeln!(
        out,
        "Volumes: {} files, {} simulated, {} dropped (fewer than 100 distinct read segments){}.\n",
        mine.len(),
        v.volumes,
        dropped.len(),
        if dropped.is_empty() { String::new() } else { format!(": {}", dropped.join(", ")) }
    );
    let _ = writeln!(out, "### Median byte miss ratio over volumes\n");
    let _ = writeln!(
        out,
        "| size | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |"
    );
    let _ = writeln!(out, "|---|---|---|---|---|---|");
    for pm in RULE_PM {
        let m = |p| medians(&plain, p, pm).map_or("-".to_string(), |x| format!("{x:.4}"));
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} |",
            size_label(pm),
            m("lru"),
            m("s3fifo0"),
            m("s3fifo1"),
            m("sieve"),
            m("wtinylfu")
        );
    }
    let _ = writeln!(
        out,
        "\n### Median relative to S3-FIFO-0 (a candidate wins a size at 0.95 or less)\n"
    );
    let _ = writeln!(out, "| candidate | 1 % | 5 % | 10 % | wins |");
    let _ = writeln!(out, "|---|---|---|---|---|");
    let mut all: Vec<(&str, Vec<u32>)> = v
        .wins
        .iter()
        .map(|(c, w)| (c.as_str(), w.clone()))
        .collect();
    all.push(("s3fifo1", v.constant_wins.clone()));
    for (c, w) in all {
        let mut cells = Vec::new();
        for pm in RULE_PM {
            match (medians(&plain, c, pm), medians(&plain, INCUMBENT, pm)) {
                (Some(a), Some(b)) => cells.push(format!("{:.4}", a / b)),
                _ => cells.push("-".into()),
            }
        }
        let _ = writeln!(out, "| {c} | {} | {} |", cells.join(" | "), w.len());
    }
    let _ = writeln!(out, "\n### Failure conditions of S3-FIFO-0\n");
    let _ = writeln!(
        out,
        "- Loses to LRU (strictly) at 1 %: {} of {} volumes = {} (fails at {} or more): **{}**.",
        v.lose_count,
        v.volumes,
        pct(v.lose_count as f64 / v.volumes.max(1) as f64),
        pct(LOSE_SHARE),
        if v.lose_fail { "fails" } else { "holds" }
    );
    let _ = writeln!(
        out,
        "- Scan test (worse than LRU by more than {SCAN_MARGIN} absolute, any size): {} of {} tests fail: **{}**.",
        v.scan_fail_count,
        v.scan_tests,
        if v.scan_fail { "fails" } else { "holds" }
    );
    // Informational, not the rule: how many of those losses are material.
    let material = |pm: u32| -> (usize, usize) {
        let (Some(s3), Some(lru)) = (plain.get(&(INCUMBENT, pm)), plain.get(&("lru", pm))) else {
            return (0, 0);
        };
        let n = s3
            .iter()
            .filter(|(v, r)| {
                lru.get(*v)
                    .is_some_and(|l| r.miss_ratio() - l.miss_ratio() > MATERIAL)
            })
            .count();
        (n, s3.len())
    };
    let _ = writeln!(
        out,
        "- Informational, not the rule: S3-FIFO-0 worse than LRU by more than {MATERIAL} absolute on {} of {} volumes at 1 %, {} of {} at 5 %, {} of {} at 10 %.",
        material(10).0,
        material(10).1,
        material(50).0,
        material(50).1,
        material(100).0,
        material(100).1
    );
    let sd = scan_diffs(rows, chunk)?;
    let _ = writeln!(
        out,
        "\nScan tests, S3-FIFO-0 minus LRU, byte miss ratio (absolute):\n"
    );
    let mut head = "| volume |".to_string();
    let mut sep = "|---|".to_string();
    for pm in SCAN_PM {
        let _ = write!(head, " {} |", size_label(pm));
        sep.push_str("---|");
    }
    let _ = writeln!(out, "{head}\n{sep}");
    let mut vols: Vec<&str> = sd.iter().map(|d| d.0.as_str()).collect();
    vols.dedup();
    for vol in vols {
        let mut line = format!("| {vol} |");
        for pm in SCAN_PM {
            match sd.iter().find(|d| d.0 == vol && d.1 == pm) {
                Some(d) => {
                    let _ = write!(
                        line,
                        " {:+.4}{} |",
                        d.2,
                        if d.2 > SCAN_MARGIN { " (fail)" } else { "" }
                    );
                }
                None => line.push_str(" - |"),
            }
        }
        let _ = writeln!(out, "{line}");
    }
    let _ = writeln!(
        out,
        "\n### Rule outcome, chunk {}: **{}**\n",
        chunk_label(chunk),
        v.outcome
    );

    // Sensitivity, not the rule: the spike's 27 volumes (at least 1 GiB written).
    let big: Vec<&str> = mine
        .iter()
        .filter(|i| !i.dropped && i.written_bytes >= 1 << 30)
        .map(|i| i.vol.as_str())
        .collect();
    let _ = writeln!(out, "Informational, not the rule: medians over the {} simulated volumes with at least 1 GiB written:\n", big.len());
    let _ = writeln!(
        out,
        "| size | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |"
    );
    let _ = writeln!(out, "|---|---|---|---|---|---|");
    for pm in RULE_PM {
        let m = |p: &str| {
            let xs: Vec<f64> = plain
                .get(&(p, pm))
                .map(|vs| {
                    vs.iter()
                        .filter(|(v, _)| big.contains(*v))
                        .map(|(_, r)| r.miss_ratio())
                        .collect()
                })
                .unwrap_or_default();
            median(&xs).map_or("-".to_string(), |x| format!("{x:.4}"))
        };
        let _ = writeln!(
            out,
            "| {} | {} | {} | {} | {} | {} |",
            size_label(pm),
            m("lru"),
            m("s3fifo0"),
            m("s3fifo1"),
            m("sieve"),
            m("wtinylfu")
        );
    }

    let _ = writeln!(
        out,
        "\n### Per-volume byte miss ratio, chunk {}\n",
        chunk_label(chunk)
    );
    for pm in RULE_PM {
        let _ = writeln!(
            out,
            "Cache size {} of the distinct read segments:\n",
            size_label(pm)
        );
        let _ = writeln!(
            out,
            "| volume | read segs | cap | written GiB | LRU | S3-FIFO-0 | S3-FIFO-1 | SIEVE | W-TinyLFU |"
        );
        let _ = writeln!(out, "|---|---|---|---|---|---|---|---|---|");
        for i in mine.iter().filter(|i| !i.dropped) {
            let cell = |p: &str| {
                plain
                    .get(&(p, pm))
                    .and_then(|m| m.get(i.vol.as_str()))
                    .map_or("-".to_string(), |r| format!("{:.4}", r.miss_ratio()))
            };
            let cap = plain
                .get(&("lru", pm))
                .and_then(|m| m.get(i.vol.as_str()))
                .map_or(0, |r| r.cap_segs);
            let _ = writeln!(
                out,
                "| {} | {} | {} | {:.1} | {} | {} | {} | {} | {} |",
                i.vol,
                i.distinct_read_segs,
                cap,
                i.written_bytes as f64 / (1u64 << 30) as f64,
                cell("lru"),
                cell("s3fifo0"),
                cell("s3fifo1"),
                cell("sieve"),
                cell("wtinylfu")
            );
        }
        out.push('\n');
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A synthetic result set: per volume, the miss bytes of each policy at
    /// the three sizes, with 1000 read bytes each.
    fn rows(vols: &[(&str, [[u64; 3]; 5])], scan: &[(&str, u32, u64, u64)]) -> Vec<Row> {
        let pols = ["lru", "s3fifo0", "s3fifo1", "sieve", "wtinylfu"];
        let mut out = Vec::new();
        for (v, m) in vols {
            for (pi, p) in pols.iter().enumerate() {
                for (si, pm) in RULE_PM.iter().enumerate() {
                    out.push(Row {
                        vol: v.to_string(),
                        chunk: 16384,
                        test: "plain".into(),
                        policy: p.to_string(),
                        per_mille: *pm,
                        cap_segs: 1,
                        distinct_read_segs: 200,
                        read_bytes: 1000,
                        miss_bytes: m[pi][si],
                        miss_segs: 0,
                    });
                }
            }
        }
        for (v, pm, s3, lru) in scan {
            for (p, m) in [("s3fifo0", s3), ("lru", lru)] {
                out.push(Row {
                    vol: v.to_string(),
                    chunk: 16384,
                    test: "scan".into(),
                    policy: p.to_string(),
                    per_mille: *pm,
                    cap_segs: 1,
                    distinct_read_segs: 200,
                    read_bytes: 1000,
                    miss_bytes: *m,
                    miss_segs: 0,
                });
            }
        }
        out
    }

    // rows: lru, s3fifo0, s3fifo1, sieve, wtinylfu; columns 1 %, 5 %, 10 %.
    const BASE: [[u64; 3]; 5] = [
        [400, 300, 250],
        [380, 290, 240],
        [380, 290, 240],
        [380, 290, 240],
        [400, 300, 250],
    ];

    #[test]
    fn median_of_odd_and_even_counts() {
        assert_eq!(median(&[3.0, 1.0, 2.0]), Some(2.0));
        assert_eq!(median(&[4.0, 1.0, 2.0, 3.0]), Some(2.5));
        assert_eq!(median(&[]), None);
    }

    #[test]
    fn keep_when_nothing_wins() {
        let r = rows(&[("a", BASE), ("b", BASE), ("c", BASE)], &[]);
        let v = judge(&r, 16384).expect("judges");
        assert_eq!(v.outcome, Outcome::Keep);
        assert_eq!(v.lose_count, 0);
        assert!(!v.lose_fail && !v.scan_fail);
    }

    #[test]
    fn a_win_without_a_failure_does_not_switch() {
        // SIEVE is 10 % better at all sizes, the incumbent never loses to LRU.
        let mut m = BASE;
        m[3] = [342, 261, 216];
        let r = rows(&[("a", m), ("b", m)], &[]);
        let v = judge(&r, 16384).expect("judges");
        assert_eq!(v.wins[1].1.len(), 3);
        assert_eq!(v.outcome, Outcome::Keep);
    }

    #[test]
    fn a_win_with_the_incumbent_losing_to_lru_switches() {
        // The incumbent loses to LRU at 1 % on 1 of 4 volumes (25 %): fails.
        let mut m = BASE;
        m[3] = [342, 261, 216];
        let mut lose = m;
        lose[1][0] = 401; // incumbent 401 > lru 400
        let r = rows(&[("a", m), ("b", m), ("c", m), ("d", lose)], &[]);
        let v = judge(&r, 16384).expect("judges");
        assert_eq!((v.lose_count, v.volumes), (1, 4));
        assert!(v.lose_fail);
        assert_eq!(v.outcome, Outcome::Switch("sieve".into()));
        // Equal miss bytes is not a loss (strict).
        let mut tie = m;
        tie[1][0] = 400;
        let r = rows(&[("a", m), ("b", m), ("c", m), ("d", tie)], &[]);
        assert_eq!(judge(&r, 16384).expect("judges").lose_count, 0);
    }

    #[test]
    fn a_win_at_only_one_size_is_not_enough() {
        let mut m = BASE;
        m[3] = [342, 290, 240];
        let mut lose = m;
        lose[1][0] = 401;
        let r = rows(&[("a", lose), ("b", lose)], &[]);
        let v = judge(&r, 16384).expect("judges");
        assert!(v.lose_fail);
        assert_eq!(v.outcome, Outcome::Keep);
    }

    #[test]
    fn a_scan_test_failure_counts() {
        let mut m = BASE;
        m[3] = [342, 261, 216];
        // 0.021 worse than LRU fails, 0.019 does not.
        let r = rows(
            &[("a", m), ("b", m)],
            &[("a", 10, 521, 500), ("a", 50, 519, 500)],
        );
        let v = judge(&r, 16384).expect("judges");
        assert_eq!((v.scan_tests, v.scan_fail_count), (2, 1));
        assert_eq!(v.outcome, Outcome::Switch("sieve".into()));
    }

    #[test]
    fn promotion_above_one_alone_changes_the_constant() {
        let mut m = BASE;
        m[2] = [342, 261, 216];
        let r = rows(&[("a", m), ("b", m)], &[]);
        let v = judge(&r, 16384).expect("judges");
        assert_eq!(v.outcome, Outcome::ChangeConstant);
        // But if the incumbent also failed and a candidate won, that is a switch.
        let mut m2 = m;
        m2[3] = [342, 261, 216];
        let mut lose = m2;
        lose[1][0] = 401;
        let r = rows(&[("a", lose), ("b", lose)], &[]);
        let v = judge(&r, 16384).expect("judges");
        assert_eq!(v.outcome, Outcome::Switch("sieve".into()));
    }

    #[test]
    fn the_report_renders_for_a_small_result_set() {
        let r = rows(&[("a", BASE), ("b", BASE)], &[("a", 10, 500, 500)]);
        let info: Vec<Info> = ["a", "b", "tiny"]
            .iter()
            .map(|v| Info {
                vol: v.to_string(),
                chunk: 16384,
                lines: 1,
                bad_lines: 0,
                out_of_order: 0,
                read_bytes: 1000,
                local_hit_bytes: 0,
                written_bytes: 2 << 30,
                sealed_segs: 1,
                distinct_read_segs: if *v == "tiny" { 5 } else { 200 },
                events: 10,
                dropped: *v == "tiny",
            })
            .collect();
        let text = report(&info, &r).expect("renders");
        assert!(text.contains("1 dropped"), "{text}");
        assert!(text.contains("tiny"));
        assert!(text.contains("KEEP S3-FIFO"));
        assert!(text.contains("| a | 200 |"));
    }
}
