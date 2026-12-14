//! The backend side of GC: remote delete eligibility and the delete path
//! behind the delete fence (plan 02, M14).
//!
//! This module holds the **pure rules**: no I/O, no clock, no locks. Each
//! rule takes its facts as typed inputs and answers with an enum, so the
//! collector hooks (K1-K6), the reaper and the tests all apply one
//! definition of "may this object be deleted from the bucket".
//!
//! * [`epoch`]: an id above the high-water mark is an orphan only when its
//!   epoch is below the token's **and** it is below the first id this engine
//!   instance could allocate (review 40 M3); absence confirmation is limited
//!   to a segment found dead, unnamed and of an earlier epoch (S8).
//! * [`commits`]: the commit kind rule (EPOCH, TRANSFER, the newest CONFIG
//!   and undecodable commits are kept for good, S7), the floors, and the
//!   ascending order over the deletable commits only (R9).
//! * [`vouch`]: the cross-epoch dedup gate vouches by the tip root's hints,
//!   never by the index's copy (M2, FZ-R1).
//! * [`orphan`] and [`runs`]: the sweep of ids above the mark that an earlier
//!   owner left (R10) and of index runs only the bucket holds.
//! * [`gate`]: rule 3 of plan M14 as one decision over named conditions, and
//!   the grace in force (R13).
//!
//! Safety rule for every match in these files: a kind, state or verdict that
//! is not known to be safe defaults to **keep**; there is no `_ =>` arm
//! where a new variant must keep an object.
//!
//! # Caller obligations (durability review of A1, 41)
//!
//! The rules are pure; they are only as safe as their inputs. Later runs
//! must keep these.
//!
//! Run C (collector hooks, half, admit, drain):
//!
//! * **C1.** Build [`gate::Inputs`] only from a complete recheck mark. A
//!   fact that is missing means no call, or a deferring value
//!   ([`gate::Hints::Unknown`], a [`commits::CommitVerdict::Wait`]), never a
//!   default that passes.
//! * **C2.** [`gate::Hints::Free`] only when `deps[seg]` is empty over every
//!   root of the mark: local retained, `Unpublished` and `AuthorityWindow`,
//!   from one `PublishRoots::roots()` call (R17).
//! * **C3.** [`epoch::AboveMark::Orphan`] only lifts the above-the-mark
//!   protection. `named` (with K3), liveness, `outputs` and the manifest
//!   still judge the id. Evaluate it only inside `with_collector` (map at
//!   the tip).
//! * **C4.** The open floor is read once, before the first allocation of the
//!   process. The token epoch comes from the `EpochConfirmed` only; no token
//!   means the phase 1 rule ([`ports::RemoteHalf::orphan_rule`] is `None`)
//!   and the class of an id is [`epoch::AboveMark::without_token`].
//! * **C5.** The commit verdict is an addition to `Judge::commit_kept`.
//!   `retained`, `pinned` and `seq >= tip` still keep. `keep_floor` comes
//!   from the same view. `f.floor == None` maps to
//!   [`commits::RollbackState::Unreadable`].
//! * **C6.** The window floor is `None` when there is no confirmed authority
//!   tip or any commit of the window did not read. It is never derived from
//!   the local tip.
//! * **C7.** The anchor: [`commits::ConfigAnchor::from_tip`] with
//!   `TipInfo::newest_config`, the confirmed authority tip, and the bucket
//!   probe of the `newest_config` seq (this is a GET even though that commit
//!   may lie at or above a floor, see C8). Any doubt is `Unknown`.
//! * **C8.** Kinds come from the bucket through [`ports::CommitKinds`] only,
//!   through [`commits::KindMemo`]. A read error is not memoized and the
//!   commit waits ([`commits::Wait::KindUnread`]). A 404 is "gone", not
//!   `Undecodable`. Call [`commits::CommitRule::needs_probe`] first; at or
//!   above a floor no GET is made for the commit's own judgement. The one
//!   exception is the anchor probe of C7, which is always read.
//! * **C9.** The kind rule and every `Wait` apply at condemn time. A kept or
//!   waiting commit never enters the condemned list.
//! * **C10.** Ascending ([`commits::next_delete`]): the `commits/` listing
//!   is complete (all pages, no error) before any commit delete of the pass.
//!   The map holds every listed deletable commit and keeps its `Deleted`
//!   rows for the tenure. Only the seq of `Next::Queue` is admitted; if
//!   `decide` defers that one, no higher commit is queued. `Ambiguous` goes
//!   back to `NotSent` only at a later pass. The local commit delete comes
//!   after the remote one.
//! * **C11.** [`gate::Recheck::BeganAfterGraceEnd`] only for a mark that
//!   began after the grace ended, after the token was confirmed, and that
//!   judged this object dead. On a tenure change every recheck is `None`.
//! * **C12.** Grace: with a half, every object kind uses
//!   [`gate::Tier::Remote`]. `pressure` is never applied to it.
//!   [`gate::GraceState`] comes from the monotonic clock and the condemn
//!   time on the list.
//! * **C13.** Vouch: `note_tip_hints` only after a complete mark.
//!   [`vouch::MarkStart::AfterEpochConfirmed`] only when the mark began after
//!   the token. [`vouch::TipHint`] only from the tip root's entries.
//!   `Confirmed` only from an authenticated footer that holds the id at the
//!   hinted offset; a footer read error is `NotConfirmed`.
//! * **C14.** [`gate::Decision::Delete`] queues; it deletes nothing. Stage C
//!   acts only on a reaper result.
//!
//! Run B (reaper, window, scan, absence):
//!
//! * **B1.** The fence check is here and only here: per key, before prep and
//!   again after prep, token epoch equals authority epoch, `Live`,
//!   `fence.permits(now, delete_margin)`, cancel flag. The
//!   [`gate::Authority`] inside `Inputs` is never trusted.
//! * **B2.** One attempt per key. An `Err` after the send is ambiguous. The
//!   first ambiguous stops the batch. Keys go out in the order given; commit
//!   keys one per batch step.
//! * **B3.** `window.rs`: pins first, then the tip, then the window.
//!   Two-level floor. A commit that does not read fails `roots()` and gives
//!   no window floor. The commit memo never holds an error.
//! * **B4.** [`ports::CommitKinds::probe`]: GET from the bucket plus
//!   `open_commit`. A transport or status error is `Err`. A codec or
//!   authentication failure on bytes that were read is `Undecodable`. A 404
//!   is `Ok(None)`.
//! * **B5.** `absence.rs`: [`epoch::Head::Absent`] only from an authenticated
//!   404 of a HEAD. An error makes no call to [`epoch::absence`].
//!   [`epoch::LiveCopy`] and [`epoch::Named`] come from the last complete
//!   mark of this tenure, and the segment was listed by that mark (else
//!   `LiveCopy::NotJudged`). Pass the id's [`epoch::AboveMark`] class so
//!   protected ids are skipped. `Integrity` is `error!` plus a counter,
//!   nothing retired.
//! * **B6.** Scan: unknown keys are counted and never candidates. A
//!   `commits/` scan that did not finish is marked incomplete for C10.
//! * **B7.** The evidence prune does not pass `decide`. It still needs the
//!   fence of B1.
//!
//! Run E (index gate):
//!
//! * **E1.** [`vouch::dedup_gate`] is the reference predicate; the contract
//!   test compares `get_for_dedup` with it. Scope 0 is legal only with
//!   `NoAuthority`.

/// The crash points of the remote half, in the order a delete reaches them
/// (design 12). `gc.remote.after_forget` is hit by the tier prep in
/// `lunix-sync` (`reap::half`); the others by the collector. A separate list
/// from [`crate::CRASH_POINTS`]: a collector without a half never reaches
/// them.
pub const CRASH_POINTS: &[&str] = &[
    "gc.remote.after_condemn",
    "gc.remote.before_delete_batch",
    "gc.remote.after_forget",
    "gc.remote.after_delete_batch",
    "gc.remote.commit_delete.after",
    "gc.remote.after_evidence_put",
];

/// The crash points of the collector's repair of a referenced object whose
/// DELETE may have landed (M17 A1): before the entry leaves the list, and
/// after the list is stored without it. A separate list from [`CRASH_POINTS`]:
/// the sweeps over that list run a plain delete, which never reaches these.
pub const REPAIR_POINTS: &[&str] = &[
    "gc.remote.repair.before_unlist",
    "gc.remote.repair.after_unlist",
];

pub mod commit_store;
pub mod commits;
pub mod config;
pub mod confirm;
pub mod epoch;
pub mod gate;
pub mod half;
pub mod orphan;
pub mod packs;
pub mod ports;
pub mod queue;
pub mod runs;
pub mod source;
pub mod vouch;
