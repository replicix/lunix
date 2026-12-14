//! M17 A1 (design R4/Q10): the collector-to-publisher repair, on one object.
//!
//! A small exhaustive state space, apart from the large model (`model.rs` and
//! `Mutant::ALL` are untouched: repair and the lost marker are outside it).
//! One object stands on the bucket, its entry is listed, a DELETE may be
//! queued, sent and land late, a mark may reference the object, the collector
//! may crash and restart, and the collector may unlist the entry.
//!
//! **I-R1:** at no state is an object the tip names absent from the bucket
//! and absent from the list while a local copy exists.
//!
//! The rules the code keeps are switches here, and each switch that is turned
//! off must be found by the search (M-A1-4, M-A1-7 and M-A1-8):
//!
//! * `nb_wait` (M-A1-4): no HEAD before the not-before time, `settled_at + F`
//!   or the collector's start `+ F` for a key nobody remembers;
//! * `head_for_seeded` (M-A1-7): only an entry listed by this life and never
//!   admitted leaves the list without a HEAD that says 200;
//! * `skip_held` (M-A1-8): nothing is repaired or unlisted while the reaper
//!   holds the key (queued or unsettled).
//!
//! Time is a small integer. A request lands at most `CALL` after it was sent;
//! the not-before wait `F` is longer than that (the shared grace floor covers
//! the longest call and the clock-skew allowance).

use std::collections::{HashSet, VecDeque};

/// The longest a sent DELETE may take to land.
const CALL: u8 = 1;
/// The grace floor: more than a call.
const F: u8 = 2;
/// The clock stops here.
const MAX_CLOCK: u8 = 6;

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
enum Held {
    No,
    Queued,
    Sent,
}

#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
struct State {
    /// The object stands on the bucket.
    bucket: bool,
    /// The condemned list has the entry.
    listed: bool,
    /// A mark names the object (the tip's FULL).
    referenced: bool,
    clock: u8,
    held: Held,
    /// The reaper passed the cancel check of the key: it will send.
    checked: bool,
    cancelled: bool,
    sent_at: Option<u8>,
    landed: bool,
    settled_at: Option<u8>,
    /// Listed by this life of the collector and never admitted.
    fresh: bool,
    /// The collector's start (the anchor of a key nobody remembers).
    start: u8,
    crashed: bool,
    /// What the last HEAD said, and when.
    head: Option<(bool, u8)>,
    /// The publisher put the object back at least once.
    put_back: bool,
}

#[derive(Clone, Copy, Debug)]
struct Rules {
    nb_wait: bool,
    head_for_seeded: bool,
    skip_held: bool,
}

const SPEC: Rules = Rules {
    nb_wait: true,
    head_for_seeded: true,
    skip_held: true,
};

fn initial() -> State {
    State {
        bucket: true,
        listed: true,
        referenced: false,
        clock: 0,
        held: Held::No,
        checked: false,
        cancelled: false,
        sent_at: None,
        landed: false,
        settled_at: None,
        fresh: true,
        start: 0,
        crashed: false,
        head: None,
        put_back: false,
    }
}

impl State {
    /// A request sent and not landed, still inside its call.
    fn in_flight(&self) -> bool {
        self.sent_at
            .is_some_and(|t| !self.landed && self.clock <= t.saturating_add(CALL))
    }

    /// I-R1: the object is referenced, absent from the bucket and from the
    /// list; the local copy exists in every state of this model.
    fn violates(&self) -> bool {
        self.referenced && !self.bucket && !self.listed
    }
}

fn successors(s: &State, r: &Rules) -> Vec<(&'static str, State)> {
    let mut out: Vec<(&'static str, State)> = Vec::new();
    let mut go = |name: &'static str, f: &dyn Fn(&mut State)| {
        let mut n = *s;
        f(&mut n);
        out.push((name, n));
    };
    // The environment.
    if s.clock < MAX_CLOCK {
        go("tick", &|n| n.clock += 1);
    }
    if !s.referenced {
        go("reference", &|n| {
            n.referenced = true;
            if n.held == Held::Queued && !n.checked {
                n.cancelled = true;
            }
        });
    }
    if !s.crashed {
        // A restart: the memory goes (the queue, the settle time, the HEAD,
        // `fresh`); the list and the bucket stay; a sent request still lands.
        go("crash", &|n| {
            n.crashed = true;
            n.start = n.clock;
            n.fresh = false;
            n.settled_at = None;
            n.head = None;
            n.held = Held::No;
            n.checked = false;
            n.cancelled = false;
        });
    }
    // The reaper.
    if s.listed && s.held == Held::No && s.sent_at.is_none() && !s.crashed {
        go("admit", &|n| {
            n.held = Held::Queued;
            n.fresh = false;
        });
    }
    if s.held == Held::Queued && !s.checked && !s.cancelled {
        go("reaper_checks", &|n| n.checked = true);
    }
    if s.held == Held::Queued && s.cancelled {
        // The cancel won: nothing was sent, the entry is again a fresh one.
        go("unsent", &|n| {
            n.held = Held::No;
            n.cancelled = false;
            n.fresh = true;
        });
    }
    if s.held == Held::Queued && s.checked {
        go("send", &|n| {
            n.held = Held::Sent;
            n.sent_at = Some(n.clock);
        });
    }
    if s.in_flight() {
        go("land", &|n| {
            n.bucket = false;
            n.landed = true;
        });
    }
    if s.held == Held::Sent && s.sent_at.is_some_and(|t| s.clock >= t.saturating_add(CALL)) {
        go("settle", &|n| {
            n.held = Held::No;
            n.settled_at = Some(n.clock);
        });
    }
    // The collector, at a pass that finds the object referenced.
    let held_blocks = r.skip_held && s.held != Held::No;
    if s.listed && s.referenced && !held_blocks {
        // The allow-list: an entry of this life never admitted.
        if s.fresh || !r.head_for_seeded {
            go("unlist_fresh", &|n| n.listed = false);
        }
        // The repair path: wait, HEAD, PUT if absent, HEAD again, unlist.
        let anchor = s.settled_at.unwrap_or(s.start);
        let due = !r.nb_wait || s.clock >= anchor.saturating_add(F);
        if due && (!s.fresh || !r.head_for_seeded) {
            go("head", &|n| n.head = Some((n.bucket, n.clock)));
        }
        if let Some((false, at)) = s.head {
            if at == s.clock {
                go("put", &|n| {
                    n.bucket = true;
                    n.put_back = true;
                    n.head = None;
                });
            }
        }
        if let Some((true, at)) = s.head {
            if at == s.clock && s.bucket {
                go("unlist_after_head", &|n| n.listed = false);
            }
        }
    }
    out
}

/// Breadth-first over every reachable state; the first violation's trace, and
/// the reachable states.
fn explore(r: &Rules) -> (Option<Vec<&'static str>>, HashSet<State>) {
    let init = initial();
    let mut seen: HashSet<State> = HashSet::new();
    seen.insert(init);
    let mut queue: VecDeque<(State, Vec<&'static str>)> = VecDeque::new();
    queue.push_back((init, Vec::new()));
    while let Some((s, trace)) = queue.pop_front() {
        if s.violates() {
            return (Some(trace), seen);
        }
        for (name, n) in successors(&s, r) {
            if seen.insert(n) {
                let mut t = trace.clone();
                t.push(name);
                queue.push_back((n, t));
            }
        }
    }
    (None, seen)
}

#[test]
fn the_rules_the_code_keeps_hold_i_r1() {
    let (bad, seen) = explore(&SPEC);
    assert!(bad.is_none(), "I-R1 broken by the spec rules: {bad:?}");
    // The search is not vacuous: it reaches the states the rules are about.
    assert!(seen.len() > 100, "{} states", seen.len());
    let repaired = seen
        .iter()
        .any(|s| s.put_back && s.landed && !s.listed && s.referenced && s.bucket);
    assert!(
        repaired,
        "a state where a landed DELETE was repaired and unlisted is reachable"
    );
    let fresh_drop = seen
        .iter()
        .any(|s| !s.listed && s.referenced && s.bucket && s.sent_at.is_none() && !s.put_back);
    assert!(fresh_drop, "a never-sent entry drops without a repair");
}

#[test]
fn m_a1_4_without_the_not_before_wait_a_late_landing_loses_the_object() {
    let (bad, _) = explore(&Rules {
        nb_wait: false,
        ..SPEC
    });
    let trace = bad.expect("the search finds the violation");
    assert!(trace.contains(&"land"), "{trace:?}");
}

#[test]
fn m_a1_7_without_the_head_a_seeded_entry_is_dropped_blind() {
    let (bad, _) = explore(&Rules {
        head_for_seeded: false,
        ..SPEC
    });
    let trace = bad.expect("the search finds the violation");
    assert!(trace.contains(&"unlist_fresh"), "{trace:?}");
}

#[test]
fn m_a1_8_repairing_a_key_the_reaper_holds_loses_the_object() {
    let (bad, _) = explore(&Rules {
        skip_held: false,
        ..SPEC
    });
    let trace = bad.expect("the search finds the violation");
    assert!(trace.contains(&"send"), "{trace:?}");
}
