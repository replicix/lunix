//! The watermarks (M12 run D2, design section 6, Q6 and D7): pure arithmetic.

use lunix_cache::evict::marks::Marks;
use lunix_iface::space::{SpaceSnapshot, ThrottleFigures};

#[test]
fn the_marks_are_fractions_of_the_ceiling_not_of_the_limit() {
    // limit 1000, soft 100: the gate refuses cache inserts below 100 bytes of
    // headroom, so the ceiling is 900 and the marks are 95 % and 90 % of it.
    let m = Marks::new(1000, 100);
    assert_eq!(m.ceiling(), 900);
    assert_eq!(m.high(), 855);
    assert_eq!(m.low(), 810);
}

#[test]
fn with_the_band_off_the_marks_are_the_plan_s() {
    let m = Marks::new(1000, 0);
    assert_eq!((m.ceiling(), m.high(), m.low()), (1000, 950, 900));
}

#[test]
fn a_snapshot_gives_limit_and_soft() {
    let snap = SpaceSnapshot {
        limit: 2000,
        throttle: ThrottleFigures {
            soft: 200,
            ..ThrottleFigures::default()
        },
        ..SpaceSnapshot::default()
    };
    assert_eq!(Marks::of(&snap), Marks::new(1800, 0));
    assert_eq!(Marks::of(&snap), Marks::new(2000, 200));
}

#[test]
fn the_trickle_starts_strictly_above_high_and_stops_at_low() {
    let m = Marks::new(1000, 0);
    assert!(!m.trickle_due(950), "at HIGH: not due");
    assert!(m.trickle_due(951));
    assert_eq!(m.to_low(951), 51);
    assert_eq!(m.to_low(900), 0, "at LOW: done");
    assert_eq!(m.to_low(10), 0, "below LOW: no underflow");
}

#[test]
fn no_overflow_at_the_top_of_the_range() {
    let m = Marks::new(u64::MAX, 0);
    let want = |p: u128| u64::try_from(u128::from(u64::MAX) * p / 100).expect("fits");
    assert_eq!(m.high(), want(95));
    assert_eq!(m.low(), want(90));
}

#[test]
fn a_soft_mark_beyond_the_limit_leaves_no_ceiling() {
    let m = Marks::new(100, 500);
    assert_eq!((m.ceiling(), m.high(), m.low()), (0, 0, 0));
    assert!(m.trickle_due(1), "anything used is above an empty ceiling");
}

#[test]
fn low_is_at_most_high_is_at_most_the_ceiling() {
    let limits = [0u64, 1, 2, 99, 100, 101, 1 << 20, (1 << 40) + 7, u64::MAX];
    let softs = [0u64, 1, 15, 1 << 30, u64::MAX];
    let mut seen = 0;
    for l in limits {
        for s in softs {
            let m = Marks::new(l, s);
            assert!(m.low() <= m.high(), "{l} {s}");
            assert!(m.high() <= m.ceiling(), "{l} {s}");
            assert_eq!(m.ceiling(), l.saturating_sub(s));
            seen += 1;
        }
    }
    assert_eq!(seen, limits.len() * softs.len(), "the sweep ran");
}
