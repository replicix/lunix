//! Orphans above the mark (M14 run E2, R10, plan rule 5, G9): the pure
//! `OrphanRule`, the sweep helpers and `gate::decide` together.

use lunix_format::{Epoch, ObjId};
use lunix_gc::remote::epoch::{AboveMark, HighWaterMark, OpenFloor, OrphanRule, Protect};
use lunix_gc::remote::gate::{
    decide, Authority, Condition, Decision, GraceState, Hints, Inputs, Listing, Recheck, Subject,
};
use lunix_gc::remote::orphan::{above_mark, orphans};
use lunix_gc::remote::runs::{judge, InFlight, Installed, Keep, NamedByFull, RunVerdict};
use lunix_iface::index::IndexMode;

fn id(epoch: u64, counter: u64) -> ObjId {
    ObjId::new(epoch, counter).expect("test id in range")
}

/// Token epoch 2, mark at (0, 10), engine opened at (0, 100).
fn rule() -> OrphanRule {
    OrphanRule::new(
        Epoch(2),
        OpenFloor::new(id(0, 100)),
        HighWaterMark::from(id(0, 10).raw()),
    )
}

fn mark() -> HighWaterMark {
    HighWaterMark::from(id(0, 10).raw())
}

fn subjects(above: AboveMark) -> [Subject; 3] {
    [
        Subject::Segment {
            above,
            hints: Hints::Free,
        },
        Subject::Pack { above },
        Subject::Run { above },
    ]
}

/// Every condition but the one under test holds.
fn inputs(subject: Subject, grace: GraceState) -> Inputs {
    Inputs {
        authority: Authority::Confirmed,
        listing: Listing::Condemned,
        grace,
        recheck: Recheck::BeganAfterGraceEnd,
        index: IndexMode::Complete,
        subject,
    }
}

#[test]
fn orphan_of_earlier_epoch_collected_after_grace() {
    let r = rule();
    // Earlier-epoch ids above the mark and below the open floor.
    let restarted = OrphanRule::new(Epoch(2), OpenFloor::new(id(2, 1)), mark());
    for rule in [&r, &restarted] {
        for o in [id(0, 11), id(0, 99), id(1, 5)] {
            // (1, 5) is above the floor (0, 100) of `r` by raw value, so it
            // is an orphan only after a restart (floor (2, 1)).
            let class = above_mark(Some(rule), mark(), o);
            if o == id(1, 5) && std::ptr::eq(rule, &r) {
                assert_eq!(class, AboveMark::Protected(Protect::OwnOpen), "{o:?}");
                continue;
            }
            assert_eq!(class, AboveMark::Orphan, "{o:?}");
            for s in subjects(class) {
                // Inside the grace: waits.
                assert_eq!(
                    decide(&inputs(s, GraceState::Pending)),
                    Decision::Defer(Condition::RemoteGrace),
                    "{s:?}"
                );
                // After it, rechecked by a mark that began after: collected.
                assert_eq!(
                    decide(&inputs(s, GraceState::Done)),
                    Decision::Delete,
                    "{s:?}"
                );
            }
        }
    }
    // The sweep picks exactly the orphans out of a listing.
    let listed = [
        id(0, 5),
        id(0, 11),
        id(0, 99),
        id(0, 100),
        id(2, 1),
        id(0, 11),
    ];
    assert_eq!(
        orphans(Some(&r), mark(), listed),
        vec![id(0, 11), id(0, 99)]
    );
}

#[test]
fn orphan_class_needs_the_token_and_stops_at_the_open_floor() {
    // NoToken: no rule, nothing above the mark is released, whatever the
    // epoch; the decision keeps it even when every other condition holds.
    for o in [id(0, 11), id(0, 99), id(1, 5)] {
        let class = above_mark(None, mark(), o);
        assert_eq!(class, AboveMark::Protected(Protect::NoToken), "{o:?}");
        for s in subjects(class) {
            assert_eq!(
                decide(&inputs(s, GraceState::Done)),
                Decision::Defer(Condition::AboveMark),
                "{s:?}"
            );
        }
    }
    assert!(orphans(None, mark(), [id(0, 11), id(0, 99)]).is_empty());
    // The state the NoToken rule is compared with: at or below the mark is
    // judged by the other rules even without a token.
    assert_eq!(above_mark(None, mark(), id(0, 10)), AboveMark::NotAbove);

    // The open floor: the id before it is an orphan, the floor id itself and
    // those above it are this engine's own output (a live backend add).
    let r = rule();
    assert_eq!(r.classify(id(0, 99)), AboveMark::Orphan);
    for own in [id(0, 100), id(0, 101)] {
        let class = above_mark(Some(&r), mark(), own);
        assert_eq!(class, AboveMark::Protected(Protect::OwnOpen), "{own:?}");
        assert_eq!(
            decide(&inputs(Subject::Pack { above: class }, GraceState::Done)),
            Decision::Defer(Condition::AboveMark)
        );
    }
}

#[test]
fn orphan_of_current_epoch_never_collected() {
    let r = rule();
    // Current epoch and later, above the mark: protected for every kind, even
    // when the grace is done and a recheck passed.
    for (o, why) in [
        (id(2, 1), Protect::CurrentEpoch),
        (id(2, 1 << 30), Protect::CurrentEpoch),
        (id(3, 1), Protect::LaterEpoch),
        (id(9, 9), Protect::LaterEpoch),
    ] {
        let class = above_mark(Some(&r), mark(), o);
        assert_eq!(class, AboveMark::Protected(why), "{o:?}");
        assert!(class.keeps());
        for s in subjects(class) {
            assert_eq!(
                decide(&inputs(s, GraceState::Done)),
                Decision::Defer(Condition::AboveMark),
                "{o:?} {s:?}"
            );
        }
    }
    let listed = [id(2, 1), id(2, 7), id(3, 1), id(0, 99)];
    assert_eq!(orphans(Some(&r), mark(), listed), vec![id(0, 99)]);
    // A live flip: an engine opened at epoch 0 with the token now at epoch 1
    // keeps its own pre-flip ids until the next open.
    let live = OrphanRule::new(Epoch(1), OpenFloor::new(id(0, 7)), HighWaterMark::from(3));
    assert_eq!(
        live.classify(id(0, 9)),
        AboveMark::Protected(Protect::OwnOpen)
    );
    assert_eq!(
        live.classify(id(1, 1)),
        AboveMark::Protected(Protect::CurrentEpoch)
    );
}

#[test]
fn bucket_only_run_is_a_candidate_only_when_unreferenced() {
    let r = rule();
    let below = above_mark(Some(&r), mark(), id(0, 5));
    let orphan = above_mark(Some(&r), mark(), id(0, 50));
    let current = above_mark(Some(&r), mark(), id(2, 3));
    assert_eq!(
        judge(Installed::No, NamedByFull::No, InFlight::No, below),
        RunVerdict::Candidate(Subject::Run { above: below })
    );
    assert_eq!(
        judge(Installed::No, NamedByFull::No, InFlight::No, orphan),
        RunVerdict::Candidate(Subject::Run { above: orphan })
    );
    // Each reason to keep alone.
    assert_eq!(
        judge(Installed::Yes, NamedByFull::No, InFlight::No, below),
        RunVerdict::Keep(Keep::Installed)
    );
    assert_eq!(
        judge(Installed::No, NamedByFull::Yes, InFlight::No, below),
        RunVerdict::Keep(Keep::Named)
    );
    assert_eq!(
        judge(Installed::No, NamedByFull::No, InFlight::No, current),
        RunVerdict::Keep(Keep::AboveMark)
    );
    // This engine's own output, not installed yet: kept whatever the mark
    // says, also at or below it (a commit raised the mark past its id).
    for class in [below, orphan, current] {
        assert_eq!(
            judge(Installed::No, NamedByFull::No, InFlight::Yes, class),
            RunVerdict::Keep(Keep::InFlight)
        );
    }
    // The state exists: without the in-flight fact it is a candidate.
    assert!(matches!(
        judge(Installed::No, NamedByFull::No, InFlight::No, below),
        RunVerdict::Candidate(_)
    ));
    // A FULL that did not read: no verdict, for every class.
    for class in [below, orphan, current] {
        assert_eq!(
            judge(Installed::No, NamedByFull::Unread, InFlight::No, class),
            RunVerdict::Wait
        );
    }
    // An installed run is kept even when the FULLs did not read.
    assert_eq!(
        judge(Installed::Yes, NamedByFull::Unread, InFlight::No, below),
        RunVerdict::Keep(Keep::Installed)
    );
    // A candidate still has to pass the grace and recheck.
    let RunVerdict::Candidate(s) = judge(Installed::No, NamedByFull::No, InFlight::No, orphan)
    else {
        panic!("a candidate");
    };
    assert_eq!(
        decide(&inputs(s, GraceState::Pending)),
        Decision::Defer(Condition::RemoteGrace)
    );
    assert_eq!(decide(&inputs(s, GraceState::Done)), Decision::Delete);
}
