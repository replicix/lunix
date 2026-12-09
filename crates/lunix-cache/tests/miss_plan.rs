//! The miss planner: the merge gap, the split at `merge_max`, the whole-object
//! rule, and the invariants every plan keeps.

mod miss_common;

use std::collections::BTreeSet;

use lunix_cache::slab::entry::{Key, Kind};
use lunix_cache::tier::plan::{plan, Fetch, PlanConfig, PlanError, Request, Want, GAP, MERGE_MAX};
use lunix_s3::ReadClass;
use miss_common::{Rng, OVH};

const CFG: PlanConfig = PlanConfig {
    ovh: OVH,
    range_max: 64 << 20,
};
const MIB: u64 = 1 << 20;

fn want(kind: Kind, seg: u64, off: u64, len: u64) -> Want {
    let clen = match kind {
        Kind::Data => u32::try_from(len - u64::from(OVH)).expect("clen"),
        Kind::Node => u32::try_from(len).expect("len"),
    };
    Want {
        key: Key {
            kind,
            seg,
            off: u32::try_from(off).expect("off"),
            clen,
        },
        class: ReadClass::Demand,
    }
}

fn data(seg: u64, off: u64, len: u64) -> Want {
    want(Kind::Data, seg, off, len)
}

fn unknown(_: Kind, _: u64) -> Option<u64> {
    None
}

fn ranges(reqs: &[Request]) -> Vec<(u64, u64)> {
    reqs.iter()
        .map(|r| match &r.fetch {
            Fetch::Range(x) => (x.start, x.end),
            Fetch::Whole { size } => (0, *size),
        })
        .collect()
}

/// The cases below use `GAP` and `MERGE_MAX` as their boundaries, so a changed
/// constant would move the oracle with the code: the design's literals are
/// pinned here (review 31 N2). The 900 KiB case below is a literal as well.
#[test]
fn the_planner_constants_are_the_designs() {
    assert_eq!(GAP, 1 << 20, "the merge gap is 1 MiB");
    assert_eq!(MERGE_MAX, 8 << 20, "a merged request is at most 8 MiB");
}

#[test]
fn merge_gap_boundary() {
    // Two 16 KiB extents; the gap between them is the variable.
    let len = 16 << 10;
    for (gap, requests) in [
        (0, 1),
        (900 * 1024, 1),
        (GAP - 1, 1),
        (GAP, 2),
        (MIB + MIB / 5, 2),
    ] {
        let wants = [data(1, 0, len), data(1, len + gap, len)];
        let plan = plan(&CFG, &wants, &unknown).expect("plan");
        assert_eq!(plan.len(), requests, "gap {gap}: {plan:?}");
        if requests == 1 {
            assert_eq!(ranges(&plan), [(0, 2 * len + gap)], "gap {gap}");
            let at: Vec<u64> = plan[0].placed.iter().map(|p| p.at).collect();
            assert_eq!(at, [0, len + gap], "gap {gap}");
        } else {
            assert_eq!(
                ranges(&plan),
                [(0, len), (len + gap, 2 * len + gap)],
                "gap {gap}"
            );
        }
    }
}

#[test]
fn overlapping_wants_are_one_run() {
    let wants = [data(1, 0, 4096 + 68), data(1, 100, 4096 + 68)];
    let p = plan(&CFG, &wants, &unknown).expect("plan");
    assert_eq!(p.len(), 1);
    assert_eq!(ranges(&p), [(0, 100 + 4096 + 68)]);
}

#[test]
fn merge_max_splits() {
    // A contiguous run of 20 MiB in 64 KiB extents.
    let ext = 64 << 10;
    let count = 20 * MIB / ext;
    let wants: Vec<Want> = (0..count).map(|i| data(1, i * ext, ext)).collect();
    let p = plan(&CFG, &wants, &unknown).expect("plan");
    assert_eq!(p.len(), 3, "{:?}", ranges(&p));
    for (s, e) in ranges(&p) {
        assert!(e - s <= MERGE_MAX, "{s}..{e} is above merge_max");
    }
    assert_eq!(
        ranges(&p),
        [(0, 8 * MIB), (8 * MIB, 16 * MIB), (16 * MIB, 20 * MIB)]
    );
    // The same run spread by gaps that merge: still cut, and the gap bytes
    // count towards the span.
    let spread: Vec<Want> = (0..40)
        .map(|i| data(1, i * (ext + 700 * 1024), ext))
        .collect();
    let p = plan(&CFG, &spread, &unknown).expect("plan");
    assert!(p.len() >= 3, "{:?}", ranges(&p));
    for (s, e) in ranges(&p) {
        assert!(e - s <= MERGE_MAX);
    }
    let placed: usize = p.iter().map(|r| r.placed.len()).sum();
    assert_eq!(placed, 40, "every want is in exactly one request");
}

#[test]
fn an_extent_larger_than_merge_max_is_a_request_of_its_own() {
    let wants = [data(1, 0, 9 * MIB), data(1, 9 * MIB, 4096)];
    let p = plan(&CFG, &wants, &unknown).expect("plan");
    assert_eq!(ranges(&p), [(0, 9 * MIB), (9 * MIB, 9 * MIB + 4096)]);
}

#[test]
fn whole_segment_over_half() {
    let size = 10 * MIB;
    let known = |k: Kind, s: u64| (k == Kind::Data && s == 1).then_some(size);
    // Exactly half is whole (`*2 >= size`); one byte less is not.
    let half = size / 2;
    let at_half = [data(1, 0, half)];
    let p = plan(&CFG, &at_half, &known).expect("plan");
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].fetch, Fetch::Whole { size });
    assert_eq!(p[0].placed[0].at, 0);
    let below = [data(1, 0, half - 1)];
    let p = plan(&CFG, &below, &known).expect("plan");
    assert!(matches!(p[0].fetch, Fetch::Range(_)), "{p:?}");
    // Two far apart extents that together reach half: whole, and each is
    // placed at its offset in the object.
    let split = [data(1, 0, half / 2), data(1, 8 * MIB, half / 2)];
    let p = plan(&CFG, &split, &known).expect("plan");
    assert_eq!(p.len(), 1);
    assert_eq!(p[0].fetch, Fetch::Whole { size });
    let at: Vec<u64> = p[0].placed.iter().map(|x| x.at).collect();
    assert_eq!(at, [0, 8 * MIB]);
    // An odd size rounds the right way: 2 * wanted >= size.
    let odd = |_: Kind, _: u64| Some(2001);
    let p = plan(&CFG, &[data(1, 0, 1001)], &odd).expect("plan");
    assert!(matches!(p[0].fetch, Fetch::Whole { .. }));
    let p = plan(&CFG, &[data(1, 0, 1000)], &odd).expect("plan");
    assert!(matches!(p[0].fetch, Fetch::Range(_)));
    // No known size: never whole, whatever is wanted.
    let p = plan(&CFG, &[data(2, 0, size)], &known).expect("plan");
    assert!(matches!(p[0].fetch, Fetch::Range(_)));
    // A size above range_max: ranged even when everything is wanted.
    let small = PlanConfig {
        range_max: size - 1,
        ..CFG
    };
    let p = plan(&small, &[data(1, 0, size)], &known).expect("plan");
    assert!(matches!(p[0].fetch, Fetch::Range(_)));
    let p = plan(
        &PlanConfig {
            range_max: size,
            ..CFG
        },
        &[data(1, 0, size)],
        &known,
    )
    .expect("plan");
    assert!(matches!(p[0].fetch, Fetch::Whole { .. }));
    // The same extent asked twice counts once.
    let twice = [data(1, 0, half - 1), data(1, 0, half - 1)];
    let p = plan(&CFG, &twice, &known).expect("plan");
    assert!(
        matches!(p[0].fetch, Fetch::Range(_)),
        "duplicates are not extra bytes"
    );
    assert_eq!(p[0].placed.len(), 2);
}

#[test]
fn a_node_whole_extent_length_is_the_range() {
    let wants = [
        want(Kind::Node, 5, 100, 700),
        want(Kind::Node, 5, 5000, 300),
    ];
    let p = plan(&CFG, &wants, &unknown).expect("plan");
    assert_eq!(p.len(), 1);
    assert_eq!(ranges(&p), [(100, 5300)]);
    assert_eq!(p[0].kind, Kind::Node);
    let lens: Vec<u64> = p[0].placed.iter().map(|x| x.len).collect();
    assert_eq!(lens, [700, 300]);
}

#[test]
fn containers_are_independent_and_a_merged_request_takes_the_highest_class() {
    let mut a = data(1, 0, 4096);
    a.class = ReadClass::Prefetch;
    let mut b = data(1, 8192, 4096);
    b.class = ReadClass::Demand;
    let mut c = data(2, 0, 4096);
    c.class = ReadClass::Gc;
    let mut d = want(Kind::Node, 1, 0, 700);
    d.class = ReadClass::Prefetch;
    let p = plan(&CFG, &[a, b, c, d], &unknown).expect("plan");
    assert_eq!(p.len(), 3);
    let by = |kind, seg| {
        p.iter()
            .find(|r| r.kind == kind && r.seg == seg)
            .expect("request")
    };
    assert_eq!(by(Kind::Data, 1).class, ReadClass::Demand);
    assert_eq!(by(Kind::Data, 1).placed.len(), 2);
    assert_eq!(by(Kind::Data, 2).class, ReadClass::Gc);
    assert_eq!(by(Kind::Node, 1).class, ReadClass::Prefetch);
}

#[test]
fn a_hint_that_does_not_fit_is_refused() {
    let lying = Want {
        key: Key {
            kind: Kind::Data,
            seg: 1,
            off: u32::MAX,
            clen: u32::MAX,
        },
        class: ReadClass::Demand,
    };
    assert_eq!(plan(&CFG, &[lying], &unknown), Err(PlanError::Overflow));
    assert_eq!(plan(&CFG, &[], &unknown), Ok(Vec::new()));
}

/// Any set of wants: every want is in exactly one request, inside its range,
/// the ranges of one container do not overlap, two requests of one container
/// that could have merged were cut for a reason, and no request is above
/// `merge_max` unless it is one extent.
#[test]
fn plans_keep_their_invariants() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    let mut checked = 0;
    for round in 0..300 {
        let n = 1 + usize::try_from(rng.below(60)).expect("n");
        let wants: Vec<Want> = (0..n)
            .map(|_| {
                let seg = 1 + rng.below(3);
                let kind = if rng.below(4) == 0 {
                    Kind::Node
                } else {
                    Kind::Data
                };
                let off = rng.below(48) * 512 * 1024 + rng.below(4) * 4096;
                let len = 1 + OVH as u64 + rng.below(300_000);
                want(kind, seg, off, len)
            })
            .collect();
        let sized = round % 3 == 0;
        let size_of = move |_: Kind, seg: u64| sized.then_some(20 * MIB + seg);
        let p = plan(&CFG, &wants, &size_of).expect("plan");
        let mut seen = BTreeSet::new();
        for r in &p {
            assert!(!r.placed.is_empty());
            for pl in &r.placed {
                assert!(seen.insert(pl.want), "want {} twice", pl.want);
                let w = &wants[pl.want];
                assert_eq!((w.key.kind, w.key.seg), (r.kind, r.seg));
                let (start, end) = match &r.fetch {
                    Fetch::Range(x) => (x.start, x.end),
                    Fetch::Whole { size } => (0, *size),
                };
                let abs = match &r.fetch {
                    Fetch::Range(x) => x.start + pl.at,
                    Fetch::Whole { .. } => pl.at,
                };
                assert_eq!(abs, u64::from(w.key.off));
                assert!(abs >= start && abs + pl.len <= end, "{r:?} {pl:?}");
                checked += 1;
            }
            if let Fetch::Range(x) = &r.fetch {
                if r.placed.len() > 1 {
                    assert!(x.end - x.start <= MERGE_MAX, "{r:?}");
                }
            }
        }
        assert_eq!(seen.len(), wants.len());
        let ranged: Vec<(&Request, &std::ops::Range<u64>)> = p
            .iter()
            .filter_map(|r| match &r.fetch {
                Fetch::Range(x) => Some((r, x)),
                Fetch::Whole { .. } => None,
            })
            .collect();
        for pair in ranged.windows(2) {
            let ((a, ar), (b, br)) = (pair[0], pair[1]);
            if (a.kind, a.seg) == (b.kind, b.seg) {
                let gap = br.start.saturating_sub(ar.end);
                let span = br.end.max(ar.end) - ar.start;
                assert!(
                    gap >= GAP || span > MERGE_MAX,
                    "needlessly cut: {ar:?} {br:?}"
                );
            }
        }
    }
    assert!(checked > 1000, "{checked} wants checked");
}
