//! The space ledger and the out-of-space ladder (DESIGN section 4.3, ADR-14).
//!
//! [`LunixSpace`] implements [`lunix_iface::space::SpaceGate`]. The
//! accounting walk-through in `lunix_iface::space` is the specification; this
//! crate adds the policy around it.
//!
//! # The ledger
//!
//! `used = JournalReserved + Segments + Cache + Map + Index + Commits`.
//! `Headroom` is a pseudo-kind holding bounds charged ahead of time; it is not
//! in `used`. All units are bytes. `JournalReserved` is charged and released
//! in **encoded record length** (`lunix_iface::journal::record_bytes`: 64 +
//! 4096 per block for a write, 64 for a hole); the engine releases at C6 the
//! charges of every record at or below the cut (ADR-32).
//!
//! One mutex guards the seven counters and the wait queue, so every method is
//! atomic for observers: `transfer` is seen entirely or not at all, and
//! [`snapshot`](lunix_iface::space::SpaceGate::snapshot) is one consistent
//! reading.
//!
//! # The limit
//!
//! The file system is read through an [`FsProbe`] (`statvfs`, `f_bavail`)
//! once per second by the background thread, on demand when a reservation
//! would bring `used` within 5 % of the limit, and from
//! [`LunixSpace::refresh`]. A reading is anchored to the ledger level at the
//! moment it was started:
//!
//! ```text
//! fs_ceiling = used_at_reading + fs_free - free_floor
//! reserve    = 2 * segment_size + settings.headroom
//! limit      = min(cache_max, fs_ceiling - reserve)       (writes)
//! ```
//!
//! Counting the room from `used_at_reading` means bytes the ledger holds but
//! that are not on disk yet are never counted as free space twice, and files
//! already on disk are not counted against the room twice. The `free_floor`
//! is bytes or a percentage of the file system's size. `reserve` is carved
//! out of the file system's room, never out of `cache_max`.
//!
//! * [`reserve`](lunix_iface::space::SpaceGate::reserve) charges when
//!   `used + bytes <= limit`; otherwise `on_full = error` returns `NoSpace`
//!   with no state change and `wait` parks the request FIFO behind a
//!   [`Waiter`](lunix_iface::space::Waiter). Parked requests are charged at
//!   grant time, strictly in order; a request behind a larger one waits.
//! * `reserve_headroom` and `transfer` never park and never consult the
//!   limit. `reserve_headroom` fails with `NoSpace` only when `used` plus the
//!   `Headroom` bounds held plus the request would exceed `limit + reserve`;
//!   the `Headroom` pseudo-kind itself is also capped at `reserve`, so the
//!   objects it pays for can never push `used` more than `reserve` past the
//!   limit.
//!   Writes therefore never take the reserve; commits, map packs and the
//!   checkpoint do.
//! * Reads never call the gate.
//!
//! # The ladder
//!
//! Steps register per [`LadderStepKind`](lunix_iface::space::LadderStepKind)
//! and run on the gate's ladder thread (`lunix-space-ladder`) in the order
//! evict cache, evict synced, compact, throttle destage, until the waiting
//! requests fit. Their `want` is every waiting reservation plus the resume
//! mark, less the headroom. A request that does not fit starts a run (also
//! with `on_full = error`, and on a full volume, for the next write); while
//! requests stay parked the timer thread asks for another run each second
//! (the compact step, GC's urgent pass, backs off by itself: ADR-32). A step
//! that returns an error is skipped and counted ([`LunixSpace::step_errors`]).
//! `lunixd` registers no-ops for three of the four in phase 1 and GC's urgent
//! pass as compact.
//!
//! # The paced band (ADR-32)
//!
//! With the headroom `H = limit - used` below the soft mark (15 % of the
//! limit, at least 1 GiB, at most 64 GiB, at most half the limit) a request
//! that fits is admitted by a token bucket at
//! `max(r_min, r_mid * x / (1 - x))`, `x = H / soft`, `r_mid = max(gc_rate,
//! 16 MiB/s)`, `r_min` 4 MiB/s ([`ThrottleConfig`]). A request that has to
//! wait parks FIFO behind the same queue as the requests waiting for space,
//! as [`ReserveOutcome::Paced`](lunix_iface::space::ReserveOutcome::Paced),
//! and the timer thread grants it when the bucket holds its bytes. One
//! request is delayed at most `throttle_max_delay_ms` from its arrival (or
//! its `full_timeout`, if shorter): then it is admitted if it fits and the
//! bucket goes into debt, at most one second of the rate. A
//! [`ReserveClass::Sync`](lunix_iface::space::ReserveClass::Sync) request (a
//! FUA write of at most 256 KiB) is admitted at once and charged to the
//! bucket; at the hard mark it waits like any write. Hole records
//! ([`ReserveClass::Hole`](lunix_iface::space::ReserveClass::Hole)) are
//! charged without a limit check and never paced. Pacing is not a refusal: it never
//! latches the volume, `on_full = error` keeps a paced request that fits,
//! and a quiesce admits it. The gate's state (`open`, `slowdown`, `stop`,
//! `full`), its counters and the 10 s ingest and reclaim averages are in
//! [`SpaceSnapshot::throttle`](lunix_iface::space::SpaceSnapshot::throttle).
//!
//! # The unsynced source (plan 02 M8, G2)
//!
//! A volume with a backend registers a
//! [`SpacePressure`](lunix_iface::space::SpacePressure) with
//! [`set_pressure`](lunix_iface::space::SpaceGate::set_pressure): the journal
//! bytes admitted and not yet confirmed on the authority, and the cap `B_max`.
//! The gate reads its level once per operation, under its lock, before it
//! grants or parks a `JournalReserved` reservation:
//!
//! * `Stalled` (at or above the cap): the request parks as `Paced`, **without
//!   a deadline**. It never fails (`ENOSPC` is for a full volume, a stall is a
//!   promise), the expiry latch does not fail it, and a FUA write waits too.
//!   A discard or write-zeroes record
//!   ([`ReserveClass::Hole`](lunix_iface::space::ReserveClass::Hole)) waits as
//!   well (review S-6), but is granted ahead of every other waiter when the
//!   stall ends.
//! * `Paced` (from 3/4 of the cap): a third input of the band, the slowest of
//!   the space curve, the ring pace and the source's drain rate (at least the
//!   band's minimum rate). It applies with the band switched off. A
//!   `Sync` request goes through at once and is charged to the bucket. Delays
//!   it causes are counted with the space throttle's.
//! * A stall ends at the next `release`, `tick`, `refresh` or `set_pressure`
//!   (the timer thread refreshes every second). The requests it held are then
//!   re-based: arrival, `full_timeout` and delay cap restart at that instant
//!   (review M-5), so a partition of minutes does not turn the first grant
//!   after the heal into `ENOSPC`. They are `Paced`-like, never `Parked`.
//! * A quiesce ([`begin_close`](LunixSpace::begin_close)) ends the stall:
//!   the queues must drain.
//!
//! Lock order: this gate's mutex, then the source's atomics (the whole order
//! of the engine and the gate is at the top of `lunix-engine/src/coord.rs`).
//! The source must not block and must not call the gate.
//!
//! # The bounded stop (ADR-32)
//!
//! Every parked request has a deadline: its arrival plus `full_timeout`
//! (`space.full_timeout_ms`, or [`SpaceConfig::full_timeout`], 60 s by
//! default, when that is null). The first expiry fails every other request
//! waiting for space and **latches the volume full**: reservations fail at
//! once (`NoSpace`) until the headroom `limit - used` reaches the resume
//! mark (the larger of 4 segments and 1 % of the limit, at most half the
//! limit). `on_full = error` refuses at once and does not latch.
//! [`reconfigure`](lunix_iface::space::SpaceGate::reconfigure) re-judges
//! every parked request under the new policy. [`LunixSpace::begin_close`]
//! (the quiesce rule) fails the space waiters and parks nothing after it.
//!
//! Grants and deadlines never wait for the ladder: with `background_timers`
//! a timer thread (`lunix-space-timer`) takes only the gate's lock and the
//! probe, sleeps until the nearest deadline or the next refresh, and
//! [`tick`](lunix_iface::space::SpaceGate::tick) does the same for tests on a
//! manual clock.
//!
//! # Read-only
//!
//! `fatal_io` (or an `EIO` from the probe) makes `reserve` fail with
//! `ReadOnly` and expires every parked request.

mod gate;
mod ledger;
mod policy;
mod probe;
mod throttle;

pub use gate::{LunixSpace, SpaceConfig, DEFAULT_FULL_TIMEOUT, REFRESH_INTERVAL};
pub use probe::{FsProbe, FsStat, ManualFs, SimFs, StatvfsProbe};
pub use throttle::{ThrottleConfig, MID_RATE_FLOOR};
