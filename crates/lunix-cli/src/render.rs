//! Human-readable output of the responses.

use std::io::{self, Write};

use lunix_format::local::FreeFloor;
use lunix_format::local::OnFull;
use lunix_iface::ctl::{
    AttachCase, Attached, BackendAdded, BackendRole, BackendRow, BackendRowState, BackendStatus,
    BucketCompare, DetachBody, GcPressure, ImportIndex, IndexState, ModeApplied, ModeKind,
    RemoteGcStatus, ScanSummary, SpaceBody, SpaceFigures, ThrottleStatus, VolumeCreated,
    VolumeImported, VolumeMode, VolumeState, VolumeStatusBody, VolumeSummary, VolumeTier,
};
use lunix_iface::gc::{GcPassSummary, GcState, GcStatusSnapshot, RefsState};
use lunix_iface::space::ThrottleState;

use crate::error::sanitize;
use crate::parse::{format_bytes, format_duration_ms, format_utc_ms};

/// The lowercase name of a mode.
pub fn mode_name(m: VolumeMode) -> &'static str {
    match m {
        VolumeMode::Encrypted => "encrypted",
        VolumeMode::Integrity => "integrity",
        VolumeMode::Plain => "plain",
    }
}

fn state_name(s: &VolumeState) -> &'static str {
    match s {
        VolumeState::Detached => "detached",
        VolumeState::Attached => "attached",
        VolumeState::Recovering => "recovering",
        VolumeState::ReadOnly => "read-only",
        VolumeState::Attaching { .. } => "attaching",
        VolumeState::Detaching => "detaching",
        VolumeState::Adding { .. } => "adding",
        VolumeState::Importing { .. } => "importing",
    }
}

fn gc_state_name(s: GcState) -> &'static str {
    match s {
        GcState::Idle => "idle",
        GcState::Marking => "marking",
        GcState::Condemning => "condemning",
        GcState::Grace => "grace",
        GcState::Rechecking => "rechecking",
        GcState::Deleting => "deleting",
        GcState::Compacting => "compacting",
    }
}

fn kv(out: &mut dyn Write, key: &str, value: &str) -> io::Result<()> {
    writeln!(out, "{key:<17}{}", sanitize(value))
}

fn size_with_bytes(n: u64) -> String {
    if n < 1024 {
        format_bytes(n)
    } else {
        format!("{} ({n} bytes)", format_bytes(n))
    }
}

/// An unpublished-bytes count; `u64::MAX` is the wire's "unknown".
fn unpublished_text(n: u64) -> String {
    if n == u64::MAX {
        "unknown".to_owned()
    } else {
        size_with_bytes(n)
    }
}

/// `volume create` result.
pub fn created(out: &mut dyn Write, v: &VolumeCreated) -> io::Result<()> {
    writeln!(
        out,
        "created volume {} ({}, uuid {})",
        sanitize(&v.name),
        mode_name(v.mode),
        sanitize(&v.uuid)
    )?;
    kv(out, "directory", &v.dir)?;
    if let Some(k) = &v.key_file {
        kv(out, "key file", k)?;
        writeln!(
            out,
            "Keep a copy of the key file somewhere safe: attach reads it, and the \
             volume cannot be attached without it."
        )?;
    }
    Ok(())
}

/// `volume list` result.
pub fn volume_list(out: &mut dyn Write, vols: &[VolumeSummary]) -> io::Result<()> {
    if vols.is_empty() {
        return writeln!(out, "no volumes");
    }
    let rows: Vec<[String; 5]> = vols
        .iter()
        .map(|v| {
            [
                sanitize(&v.name),
                mode_name(v.mode).to_owned(),
                if v.size_bytes == 0 {
                    "-".to_owned()
                } else {
                    format_bytes(v.size_bytes)
                },
                v.device.as_deref().map_or_else(|| "-".to_owned(), sanitize),
                sanitize(&v.dir),
            ]
        })
        .collect();
    let head = ["NAME", "MODE", "SIZE", "DEVICE", "DIRECTORY"];
    let mut w = head.map(str::len);
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let line = |out: &mut dyn Write, r: &[String; 5]| -> io::Result<()> {
        writeln!(
            out,
            "{:<w0$}  {:<w1$}  {:>w2$}  {:<w3$}  {}",
            r[0],
            r[1],
            r[2],
            r[3],
            r[4],
            w0 = w[0],
            w1 = w[1],
            w2 = w[2],
            w3 = w[3]
        )
    };
    line(out, &head.map(str::to_owned))?;
    for r in &rows {
        line(out, r)?;
    }
    Ok(())
}

/// `attach` result.
pub fn attached(out: &mut dyn Write, name: &str, a: &Attached) -> io::Result<()> {
    writeln!(
        out,
        "attached {} as {} ({} queues, depth {}{})",
        sanitize(name),
        sanitize(&a.device),
        a.queues,
        a.depth,
        if a.recovered {
            ", recovered an existing device"
        } else {
            ""
        }
    )?;
    if a.lease_epoch.is_none() && a.case.is_none() {
        return Ok(());
    }
    let mut line = String::from("backend:");
    if let Some(e) = a.lease_epoch {
        line.push_str(&format!(" lease epoch {e}"));
    }
    if let Some(c) = a.case {
        line.push_str(&format!(", reconcile {}", case_name(c)));
    }
    if a.rounds > 0 {
        line.push_str(&format!(" ({} rounds)", a.rounds));
    }
    writeln!(out, "{line}")?;
    if a.set_aside_bytes > 0 {
        writeln!(
            out,
            "backend: set aside {} of this host's unpublished commits",
            size_with_bytes(a.set_aside_bytes)
        )?;
    }
    Ok(())
}

fn case_name(c: AttachCase) -> &'static str {
    match c {
        AttachCase::Same => "same",
        AttachCase::Backlog => "backlog",
        AttachCase::Adopt => "adopt",
        AttachCase::Diverged => "diverged",
        AttachCase::Stale => "stale",
    }
}

/// `detach` result. The line starts `detached NAME` in every case.
pub fn detached(out: &mut dyn Write, name: &str, o: Option<&DetachBody>) -> io::Result<()> {
    let name = sanitize(name);
    match o {
        None => writeln!(out, "detached {name}"),
        Some(DetachBody::Released { final_seq }) => {
            writeln!(out, "detached {name}; lease released at commit {final_seq}")
        }
        Some(DetachBody::LeftToExpire {
            reason,
            unpublished_bytes,
        }) => writeln!(
            out,
            "detached {name}; the lease was left to expire ({}; {} not published)",
            sanitize(reason),
            unpublished_text(*unpublished_bytes)
        ),
        Some(DetachBody::NotDurable {
            repairs_pending,
            list_lost,
        }) => writeln!(
            out,
            "detached {name}; not durable, the lease was not released ({}); keep the local copy; {}",
            not_durable_why(*repairs_pending, *list_lost),
            not_durable_steps(&name, *repairs_pending, *list_lost)
        ),
        Some(DetachBody::Fenced) => {
            writeln!(out, "detached {name}; the lease was fenced by another host")
        }
        Some(DetachBody::Held) => {
            writeln!(out, "detached {name}; the lease is held by another host")
        }
    }
}

/// The causes of a not-durable detach, in words.
fn not_durable_why(repairs_pending: u64, list_lost: bool) -> String {
    let mut why = Vec::new();
    if repairs_pending > 0 {
        why.push(format!(
            "{repairs_pending} repairs of referenced bucket objects pending"
        ));
    }
    if list_lost {
        why.push("the condemned list was lost".to_owned());
    }
    if why.is_empty() {
        why.push("not proven durable".to_owned());
    }
    why.join(", ")
}

/// What the operator does next after a not-durable detach. The detach is over
/// and the volume is detached, so the first step is an attach; one pass is not
/// enough (the entry needs its HEAD after the settle time, an asynchronous
/// repair, an unlist and then a clearing pass), so the step names what to
/// look at before the next detach.
fn not_durable_steps(name: &str, repairs_pending: u64, list_lost: bool) -> String {
    let head = format!(
        "attach again; the collector repairs on its own passes (`lunix gc {name}` starts one); "
    );
    let tail = match (repairs_pending > 0, list_lost) {
        (true, false) => format!("detach once `lunix status {name}` shows nothing queued under gc repair"),
        (true, true) => format!(
            "detach once `lunix gc {name} --bucket-compare` shows the marker cleared and `lunix status {name}` shows nothing queued under gc repair"
        ),
        (false, true) => format!(
            "detach once `lunix gc {name} --bucket-compare` shows the marker cleared (its next-step line says why it stands)"
        ),
        (false, false) => format!(
            "detach again; if it repeats, `lunix gc {name} --bucket-compare` shows what the bucket lacks"
        ),
    };
    head + &tail
}

/// What a standing marker waits for, from the compare's own figures; the
/// first cause that holds. `None` when no marker stands.
fn compare_next_step(r: &BucketCompare, name: &str) -> Option<String> {
    if !r.list_lost || r.cleared {
        return None;
    }
    Some(if !r.complete {
        "the LIST did not finish: run the compare again".to_owned()
    } else if r.lost > 0 {
        "lost objects have no local copy that verifies (or the bucket holds another size under the same id) and publication has stopped: keep the local copy; waiting does not clear this".to_owned()
    } else if r.not_before_ms.is_some() {
        "wait until the not-before time, then run the compare again".to_owned()
    } else if r.repairing > 0 {
        "repairs are queued: the publisher puts the objects back; run the compare again once they are confirmed".to_owned()
    } else if r.listed > 0 {
        format!("the collector owns the listed objects: attach and `lunix gc {name}` to run a pass, then compare again")
    } else if r.unaccounted > 0 {
        "an index run the bucket lacks waits for the next FULL commit that names it: keep the volume attached until one is published, then compare again".to_owned()
    } else {
        "every object is accounted for: run the compare once more to clear the marker".to_owned()
    })
}

/// True when the detach released the lease, or had none to release.
pub fn released(o: Option<&DetachBody>) -> bool {
    matches!(o, None | Some(DetachBody::Released { .. }))
}

fn tier_name(t: VolumeTier) -> &'static str {
    match t {
        VolumeTier::Store => "a full local store",
        VolumeTier::Cache => "a cache of the bucket",
    }
}

/// `backend add` result.
pub fn backend_added(out: &mut dyn Write, name: &str, a: &BackendAdded) -> io::Result<()> {
    writeln!(
        out,
        "added backend {} to {}: the local store is {}, authority epoch {}{}",
        sanitize(&a.id),
        sanitize(name),
        tier_name(a.tier),
        a.epoch,
        if a.evicting { ", evicting" } else { "" }
    )?;
    // The remote half of the collector exists only in a process that attached
    // with the backend; the bucket keeps what is garbage until then.
    writeln!(
        out,
        "note: the remote garbage collector starts at the next attach; until then the bucket keeps its garbage"
    )?;
    if !a.evicting {
        writeln!(
            out,
            "note: {}",
            lunix_iface::ctl::EvictionStatus::StartsAtNextAttach.text()
        )?;
    }
    Ok(())
}

fn row_state(s: BackendRowState) -> &'static str {
    match s {
        BackendRowState::Joining => "joining",
        BackendRowState::CatchingUp => "catching-up",
        BackendRowState::InSync => "in-sync",
        BackendRowState::Draining => "draining",
        BackendRowState::Removed => "removed",
    }
}

fn role_name(r: BackendRole) -> &'static str {
    match r {
        BackendRole::Authority => "authority",
        BackendRole::Mirror => "mirror",
    }
}

/// `backend ls` result.
pub fn backend_list(out: &mut dyn Write, rows: &[BackendRow]) -> io::Result<()> {
    if rows.is_empty() {
        return writeln!(out, "no backends");
    }
    let w = rows
        .iter()
        .map(|r| sanitize(&r.id).len())
        .max()
        .unwrap_or(2)
        .max(2);
    writeln!(
        out,
        "{:<w$}  {:<9}  {:<11}  {:<9}  URL",
        "ID", "ROLE", "STATE", "AUTHORITY"
    )?;
    for r in rows {
        writeln!(
            out,
            "{:<w$}  {:<9}  {:<11}  {:<9}  {}",
            sanitize(&r.id),
            role_name(r.role),
            row_state(r.state),
            if r.authority { "yes" } else { "no" },
            sanitize(&r.url)
        )?;
    }
    Ok(())
}

/// `volume import` result.
pub fn imported(out: &mut dyn Write, name: &str, v: &VolumeImported) -> io::Result<()> {
    writeln!(
        out,
        "imported volume {} (uuid {}, {}, tip commit {}); the local store is {}",
        sanitize(name),
        sanitize(&v.uuid),
        mode_name(v.mode),
        v.tip_seq,
        tier_name(v.tier)
    )?;
    match v.index {
        ImportIndex::Lazy => writeln!(
            out,
            "the index loads in the background; gc waits until it is whole"
        ),
    }
}

/// `mode` result.
pub fn mode_applied(
    out: &mut dyn Write,
    name: &str,
    mode: ModeKind,
    applied: ModeApplied,
) -> io::Result<()> {
    let m = match mode {
        ModeKind::Async => "async",
        ModeKind::Local => "local",
        ModeKind::Sync => "sync",
        ModeKind::WriteThrough => "write-through",
    };
    let when = match applied {
        ModeApplied::Now => "now",
        ModeApplied::NextAttach => "at the next attach",
    };
    writeln!(out, "mode of {} is {m} ({when})", sanitize(name))
}

fn scan_summary(out: &mut dyn Write, s: &ScanSummary) -> io::Result<()> {
    writeln!(out, "remote scan:")?;
    kv(out, "map packs", &s.packs.to_string())?;
    kv(out, "index runs", &s.runs.to_string())?;
    kv(
        out,
        "commits",
        &s.commits
            .map_or_else(|| "not finished".to_owned(), |c| c.to_string()),
    )?;
    kv(out, "gc evidence", &s.evidence.to_string())?;
    kv(out, "unknown keys", &s.unknown.to_string())?;
    kv(
        out,
        "complete",
        if s.complete {
            "yes"
        } else {
            "no (a listing did not reach its end)"
        },
    )
}

/// The note printed on stderr after the first attach on a host.
pub const FIRST_ATTACH_NOTE: &str = "\
note: this host had no rollback floor for this volume. A rollback of its history
before this attach cannot be detected; the floor is recorded now, and later
rollbacks are refused.";

/// `status` result for one volume.
pub fn status(out: &mut dyn Write, s: &VolumeStatusBody) -> io::Result<()> {
    kv(out, "volume", &format!("{} (uuid {})", s.name, s.uuid))?;
    kv(out, "state", state_name(&s.state))?;
    kv(out, "mode", mode_name(s.mode))?;
    kv(
        out,
        "size",
        &if s.size_bytes == 0 {
            "unknown (sealed in the commits)".to_owned()
        } else {
            size_with_bytes(s.size_bytes)
        },
    )?;
    kv(out, "chunk size", &format_bytes(u64::from(s.chunk_size)))?;
    kv(out, "device", s.device.as_deref().unwrap_or("-"))?;
    let last = match s.last_commit_ms {
        Some(ms) => format!("seq {}, {}", s.last_commit_seq, format_utc_ms(ms)),
        None => format!("seq {}", s.last_commit_seq),
    };
    kv(out, "last commit", &last)?;
    kv(
        out,
        "rollback floor",
        &match &s.rollback_floor {
            Some(f) => format!("seq {}, tip {}", f.max_commit_seq, f.tip_hash),
            None => "none recorded on this host".to_owned(),
        },
    )?;
    kv(
        out,
        "journal",
        &format!(
            "{} of {} used",
            format_bytes(s.journal_used),
            format_bytes(s.journal_capacity)
        ),
    )?;
    let ratio = |r: Option<f64>| r.map_or_else(|| "n/a".to_owned(), |r| format!("{r:.2}"));
    kv(out, "dedup ratio", &ratio(s.dedup_ratio))?;
    kv(out, "compression", &ratio(s.compression_ratio))?;
    let st = &s.stats;
    kv(
        out,
        "reads",
        &format!("{} ops, {}", st.ops_read, format_bytes(st.bytes_read)),
    )?;
    kv(
        out,
        "writes",
        &format!("{} ops, {}", st.ops_write, format_bytes(st.bytes_written)),
    )?;
    kv(
        out,
        "other ops",
        &format!(
            "{} flush, {} discard, {} write-zeroes",
            st.ops_flush, st.ops_discard, st.ops_write_zeroes
        ),
    )?;
    kv(
        out,
        "chunks",
        &format!(
            "{} total, {} zero, {} dedup hits",
            st.chunks_total, st.chunks_zero, st.dedup_hits
        ),
    )?;
    kv(out, "commits", &st.commits.to_string())?;
    if st.extent_auth_failures > 0 {
        kv(
            out,
            "AUTH FAILURES",
            &format!("{} extents failed verification", st.extent_auth_failures),
        )?;
    }
    if st.read_revalidated > 0 || st.read_revalidate_exhausted > 0 {
        kv(
            out,
            "read revalidations",
            &format!(
                "{} retried after a stale entry, {} gave up (EIO)",
                st.read_revalidated, st.read_revalidate_exhausted
            ),
        )?;
    }
    if st.read_retry_max > 0 {
        let h = st.read_retry_hist;
        kv(
            out,
            "read retries",
            &format!(
                "at most {} per part; parts by retries 1: {}, 2: {}, 3-4: {}, 5-8: {}, 9+: {}",
                st.read_retry_max, h[0], h[1], h[2], h[3], h[4]
            ),
        )?;
    }
    if st.read_stale_age_max_ms > 0 {
        kv(
            out,
            "stale hint age",
            &format!(
                "{} to {} before a read found its extent gone",
                human_ms(st.read_stale_age_min_ms),
                human_ms(st.read_stale_age_max_ms)
            ),
        )?;
    }
    figures(out, &s.space)?;
    throttle(out, &s.throttle)?;
    if let Some(b) = &s.backend {
        backend_status(out, b)?;
    }
    Ok(())
}

/// The bucket side of `status`: the lease, the publisher, the index, the
/// cache, the evictor and the remote half of the collector, one `bucket ...`
/// line each; the attach note comes first when the volume is not attached.
fn backend_status(out: &mut dyn Write, b: &BackendStatus) -> io::Result<()> {
    if let Some(note) = &b.attach_note {
        kv(out, "bucket", note)?;
    }
    let mut lease = format!("{}, authority epoch {}", b.lease.state, b.authority_epoch);
    if let Some(ms) = b.lease.valid_for_ms {
        lease.push_str(&format!(", valid for {}", human_ms(ms)));
    }
    if let Some(h) = &b.lease.holder {
        lease.push_str(&format!(", holder {h}"));
    }
    kv(out, "bucket lease", &lease)?;
    if !b.fence.is_empty() {
        kv(out, "bucket fence", &b.fence)?;
    }
    let mut publish = b.publish.state.clone();
    if let Some(f) = &b.publish.fatal {
        publish.push_str(&format!(", stopped by: {f}"));
    }
    kv(out, "bucket publish", &publish)?;
    kv(
        out,
        "bucket unsynced",
        &format!(
            "{} of at most {}, oldest {}",
            format_bytes(b.unsynced_bytes),
            format_bytes(b.unsynced_max),
            // Absent is "n/a", never a zero that reads as "nothing unpublished".
            b.rpo_age_ms.map_or_else(|| "n/a".to_owned(), human_ms)
        ),
    )?;
    kv(
        out,
        "bucket commits",
        &format!(
            "published cut seq {}, authority tip seq {}",
            b.published_cut_seq, b.authority_tip
        ),
    )?;
    kv(
        out,
        "bucket index",
        &match b.index_state {
            IndexState::Complete => "complete".to_owned(),
            IndexState::Lazy { runs_left: Some(n) } => format!("lazy, {n} runs left"),
            IndexState::Lazy { runs_left: None } => "lazy, runs left not counted yet".to_owned(),
        },
    )?;
    kv(
        out,
        "bucket warm",
        &format!("{}, {} left", b.warm.phase, b.warm.left),
    )?;
    let r = &b.requests;
    kv(
        out,
        "bucket requests",
        &format!(
            "{} get, {} put, {} list, {} head, {} delete, {} failed, {} hedged",
            r.get,
            r.put,
            r.list,
            r.head,
            r.delete,
            r.errors.map_or_else(|| "n/a".to_owned(), |n| n.to_string()),
            b.hedges
        ),
    )?;
    kv(
        out,
        "bucket cache",
        &format!(
            "hit ratio {}, slab {}, {} segments evicted, {} remote read timeouts, {} cold read-modify-writes",
            b.cache_hit_ratio
                .map_or_else(|| "n/a".to_owned(), |r| format!("{r:.2}")),
            format_bytes(b.slab_bytes),
            b.evicted_segments,
            b.remote_read_timeouts,
            b.cold_rmw
        ),
    )?;
    kv(out, "bucket eviction", b.eviction.text())?;
    kv(
        out,
        "bucket trust",
        &format!(
            "remote state {}, outage exposure {}",
            if b.remote_trusted {
                "trusted for deletes"
            } else {
                "not trusted for deletes"
            },
            b.outage_exposure
                .map_or_else(|| "n/a".to_owned(), format_bytes)
        ),
    )?;
    if b.set_aside_bytes > 0 {
        kv(
            out,
            "bucket set aside",
            &format!(
                "{} of unpublished commits",
                size_with_bytes(b.set_aside_bytes)
            ),
        )?;
    }
    remote_gc(out, &b.remote_gc)
}

/// The remote half of the collector: its state in one line, then one line
/// for each condition an operator can act on or must know about.
fn remote_gc(out: &mut dyn Write, g: &RemoteGcStatus) -> io::Result<()> {
    let state = if g.starts_at_next_attach {
        "remote gc starts at next attach"
    } else if g.closed {
        "closed"
    } else if g.armed {
        "armed"
    } else {
        "not armed"
    };
    let scan = g.scan_age_ms.map_or_else(
        || "no scan yet".to_owned(),
        |ms| format!("last scan {} ago", human_ms(ms)),
    );
    kv(
        out,
        "remote gc",
        &format!(
            "{state}, {scan}, {} deletes sent, {} ambiguous",
            g.sent, g.ambiguous
        ),
    )?;
    if g.compaction_off_until_reattach {
        kv(
            out,
            "gc compaction",
            "off until the next attach (the remote half closed)",
        )?;
    }
    let closed: Vec<&str> = [
        (g.kinds_closed, "kind evidence"),
        (g.heads_closed, "head evidence"),
        (g.commit_reads_closed, "commit reads"),
    ]
    .into_iter()
    .filter_map(|(c, name)| c.then_some(name))
    .collect();
    if !closed.is_empty() {
        kv(out, "gc closed", &closed.join(", "))?;
    }
    if g.uncondemned_after_send > 0 || g.uncondemned_marked > 0 {
        kv(
            out,
            "gc uncondemned",
            &format!(
                "{} after a delete was sent, {} still marked",
                g.uncondemned_after_send, g.uncondemned_marked
            ),
        )?;
    }
    // Absent (not counted yet, or the index is lazy) says nothing.
    if let Some(n) = g.runs_without_local_file.filter(|n| *n > 0) {
        kv(
            out,
            "gc orphan runs",
            &format!(
                "{n} index runs in the bucket have no local file (space no pass of this host frees)"
            ),
        )?;
    }
    if g.repair.queued > 0 || g.repair.done > 0 || g.repair.lost > 0 {
        kv(
            out,
            "gc repair",
            &format!(
                "{} queued, {} done, {} lost",
                g.repair.queued, g.repair.done, g.repair.lost
            ),
        )?;
    }
    if g.unproven > 0 {
        kv(
            out,
            "evict unproven",
            &format!(
                "{} segments absent from the bucket at the local size (kept local)",
                g.unproven
            ),
        )?;
    }
    if g.list_lost {
        kv(
            out,
            "gc list lost",
            "the condemned list was lost: every entry is proven against the bucket first",
        )?;
    }
    if g.kind_read_backoffs > 0 {
        kv(
            out,
            "gc backoffs",
            &format!(
                "{} passes put off by commit reads that failed",
                g.kind_read_backoffs
            ),
        )?;
    }
    Ok(())
}

/// Milliseconds for the throttle line: `850 ms`, `42 s`, `2.4 s`; the long
/// ones in the shared `1m`, `2h` form.
fn human_ms(ms: u64) -> String {
    if ms < 1_000 {
        format!("{ms} ms")
    } else if ms >= 100_000 {
        format_duration_ms(ms)
    } else if ms.is_multiple_of(1_000) {
        format!("{} s", ms / 1_000)
    } else {
        format!("{:.1} s", ms as f64 / 1_000.0)
    }
}

/// The write throttle (ADR-32): one line when the state is not `open`, for
/// example `slowdown for 42 s, 38 MiB/s, headroom 3.1 GiB of 48 GiB, 17
/// writes waiting, longest wait 2.4 s`; an open volume that was throttled
/// since the attach says how much.
fn throttle(out: &mut dyn Write, t: &ThrottleStatus) -> io::Result<()> {
    if t.state == ThrottleState::Open {
        // The store pace (P1') can pace while the raw headroom is above the
        // soft mark: the state is open, the rate is not empty.
        if let Some(r) = t.rate {
            kv(
                out,
                "throttle",
                &format!(
                    "open, paced above soft, {}/s, headroom {} of {}, longest wait {}",
                    format_bytes(r),
                    format_bytes(t.headroom),
                    format_bytes(t.limit),
                    human_ms(t.delay_max_ms)
                ),
            )?;
            return Ok(());
        }
        if t.throttled_ms > 0 || t.delayed_writes > 0 || t.enospc > 0 {
            kv(
                out,
                "throttle",
                &format!(
                    "open; since the attach {} throttled, {} writes delayed (longest {}), {} refused with ENOSPC",
                    human_ms(t.throttled_ms),
                    t.delayed_writes,
                    human_ms(t.delay_max_ms),
                    t.enospc
                ),
            )?;
        }
        return Ok(());
    }
    let mut line = format!("{} for {}", t.state.name(), human_ms(t.state_for_ms));
    if let Some(r) = t.rate {
        line.push_str(&format!(", {}/s", format_bytes(r)));
    }
    line.push_str(&format!(
        ", headroom {} of {}",
        format_bytes(t.headroom),
        format_bytes(t.limit)
    ));
    let waiting = t.paced_waiters + t.space_waiters;
    if waiting > 0 {
        line.push_str(&format!(", {waiting} writes waiting"));
    }
    line.push_str(&format!(", longest wait {}", human_ms(t.delay_max_ms)));
    if t.gc_pressure != GcPressure::Normal {
        line.push_str(&format!(
            ", gc {}",
            match t.gc_pressure {
                GcPressure::Normal => "normal",
                GcPressure::Raised => "raised",
                GcPressure::Urgent => "urgent",
            }
        ));
    }
    kv(out, "throttle", &line)
}

fn figures(out: &mut dyn Write, f: &SpaceFigures) -> io::Result<()> {
    kv(
        out,
        "space used",
        &format!("{} of {}", format_bytes(f.used), format_bytes(f.limit)),
    )?;
    kv(out, "host free", &format_bytes(f.fs_free))?;
    kv(
        out,
        "space by kind",
        &format!(
            "segments {}, cache {}, map {}, index {}, commits {}, journal {}, headroom {}",
            format_bytes(f.segments),
            format_bytes(f.cache),
            format_bytes(f.map),
            format_bytes(f.index),
            format_bytes(f.commits),
            format_bytes(f.journal),
            format_bytes(f.headroom_held)
        ),
    )?;
    if f.waiters > 0 {
        kv(out, "waiting writers", &f.waiters.to_string())?;
    }
    Ok(())
}

/// `space` result.
pub fn space(out: &mut dyn Write, name: &str, b: &SpaceBody) -> io::Result<()> {
    kv(out, "volume", name)?;
    kv(
        out,
        "floor",
        &match &b.settings.free_floor {
            FreeFloor::Bytes(n) => format_bytes(*n),
            FreeFloor::Percent(p) => p.clone(),
        },
    )?;
    kv(
        out,
        "on full",
        match b.settings.on_full {
            OnFull::Wait => "wait",
            OnFull::Error => "error",
        },
    )?;
    kv(
        out,
        "full timeout",
        &b.settings
            .full_timeout_ms
            .map_or_else(|| "none".to_owned(), format_duration_ms),
    )?;
    let cap = match (b.settings.cache_max_percent, b.settings.cache_max) {
        (Some(p), _) => format!("{p} % of the size"),
        (None, Some(c)) => format_bytes(c),
        (None, None) => "none".to_owned(),
    };
    kv(out, "cache max", &cap)?;
    kv(out, "headroom", &format_bytes(b.settings.headroom))?;
    figures(out, &b.figures)
}

/// `gc` result.
pub fn gc_summary(out: &mut dyn Write, name: &str, g: &GcPassSummary) -> io::Result<()> {
    if g.dry_run {
        writeln!(out, "gc dry run for {} (nothing changed):", sanitize(name))?;
    } else {
        writeln!(out, "gc pass {} finished for {}:", g.pass, sanitize(name))?;
    }
    let (freed, moved) = if g.dry_run {
        ("would free", "would rewrite")
    } else {
        ("freed", "rewrote")
    };
    kv(
        out,
        "condemned",
        &format!("{} segments", g.segments_condemned),
    )?;
    if !g.dry_run {
        kv(out, "deleted", &format!("{} segments", g.segments_deleted))?;
    }
    kv(out, "map packs", &g.packs_deleted.to_string())?;
    kv(out, "index runs", &g.runs_deleted.to_string())?;
    kv(out, "commits", &g.commits_deleted.to_string())?;
    kv(
        out,
        "compacted",
        &format!("{} segments", g.segments_compacted),
    )?;
    kv(out, freed, &format_bytes(g.bytes_freed))?;
    kv(out, moved, &format_bytes(g.bytes_moved))?;
    match &g.scan {
        Some(s) => scan_summary(out, s),
        None => Ok(()),
    }
}

/// `gc --bucket-compare` result.
pub fn bucket_compare(out: &mut dyn Write, name: &str, r: &BucketCompare) -> io::Result<()> {
    writeln!(
        out,
        "bucket compare for {} ({} local sealed objects):",
        sanitize(name),
        r.local
    )?;
    kv(out, "complete", if r.complete { "yes" } else { "no" })?;
    kv(out, "on the bucket", &r.on_bucket.to_string())?;
    kv(out, "this tenure's", &r.this_tenure.to_string())?;
    kv(out, "on the list", &r.listed.to_string())?;
    kv(out, "repairing", &r.repairing.to_string())?;
    kv(out, "lost", &r.lost.to_string())?;
    kv(out, "unaccounted", &r.unaccounted.to_string())?;
    if let Some(ms) = r.not_before_ms {
        kv(
            out,
            "not before",
            &format!("{} (nothing is repaired or cleared yet)", human_ms(ms)),
        )?;
    }
    if r.marked {
        kv(
            out,
            "marker",
            "written: objects the bucket lacks were found",
        )?;
    } else if r.cleared {
        kv(
            out,
            "marker",
            "cleared: every local sealed object is accounted for",
        )?;
    } else if r.list_lost {
        kv(out, "marker", "stands")?;
    } else {
        kv(out, "marker", "none")?;
    }
    if let Some(step) = compare_next_step(r, &sanitize(name)) {
        kv(out, "next step", &step)?;
    }
    Ok(())
}

/// `gc --status` result.
pub fn gc_status(out: &mut dyn Write, name: &str, g: &GcStatusSnapshot) -> io::Result<()> {
    kv(out, "volume", name)?;
    kv(out, "state", g.state.map_or("idle", gc_state_name))?;
    kv(
        out,
        "condemned",
        &format!("{} waiting out the grace period", g.condemned_pending),
    )?;
    kv(
        out,
        "moved pending",
        &format!("{} segments", g.moved_pending),
    )?;
    kv(
        out,
        "last pass",
        &match (&g.last_pass, g.last_finished_ms) {
            (Some(p), Some(ms)) => format!(
                "{} at {}, freed {}",
                p.pass,
                format_utc_ms(ms),
                format_bytes(p.bytes_freed)
            ),
            (Some(p), None) => format!("{}, freed {}", p.pass, format_bytes(p.bytes_freed)),
            _ => "none".to_owned(),
        },
    )?;
    kv(
        out,
        "totals",
        &format!(
            "{} passes, {} freed, {} compacted, live {}, dead {}",
            g.stats.passes,
            format_bytes(g.stats.bytes_freed),
            g.stats.segments_compacted,
            format_bytes(g.stats.live_bytes),
            format_bytes(g.stats.dead_bytes)
        ),
    )?;
    let r = &g.reclaim;
    if r.fast_passes > 0 {
        kv(
            out,
            "recheck-only",
            &format!(
                "{} passes, {} segments deleted, {} freed",
                r.fast_passes,
                r.fast_segments_deleted,
                format_bytes(r.fast_bytes_freed)
            ),
        )?;
    }
    if r.fast_passes + r.regular_passes > 0 {
        kv(
            out,
            "pass kinds",
            &format!(
                "{} regular, {} recheck-only",
                r.regular_passes, r.fast_passes
            ),
        )?;
    }
    if let Some(mean) = r.recheck_lag_ms_sum.checked_div(r.recheck_lag_count) {
        kv(
            out,
            "recheck lag",
            &format!(
                "mean {mean} ms, max {} ms over {} deletes",
                r.recheck_lag_ms_max, r.recheck_lag_count
            ),
        )?;
    }
    if let Some(mean) = r.fast_lag_ms_sum.checked_div(r.fast_lag_count) {
        kv(
            out,
            "recheck-only lag",
            &format!(
                "mean {mean} ms, max {} ms over {} deletes",
                r.fast_lag_ms_max, r.fast_lag_count
            ),
        )?;
    }
    if g.segment_grace_ms > 0 {
        kv(out, "segment grace", &human_ms(g.segment_grace_ms))?;
    }
    let m = &g.mark;
    if m.marks > 0 {
        let (l, t) = (&m.last, &m.total);
        kv(
            out,
            "marks",
            &format!(
                "{} marks, {} ms in all; the last: {} units in {} ms over {} segments and {} entries \
                 (init {} ms, nodes {} ms, leaves {} ms, finish {} ms, hold {} ms); footers {} loads in {} ms, \
                 {} hits, cache {} of {} ({} cap); index {} gets and {} batches ({} ids, {} blocks, {}) in {} ms, \
                 {} mismatches (must be 0), {} prefix lookups in {} ms",
                m.marks,
                t.unit_us / 1000,
                l.units,
                l.unit_us / 1000,
                l.segments,
                l.entries,
                l.init_us / 1000,
                l.nodes_us / 1000,
                l.leaves_us / 1000,
                l.finish_us / 1000,
                l.hold_us / 1000,
                l.footer_loads,
                l.footer_load_us / 1000,
                l.footer_hits,
                format_bytes(l.footer_peak_bytes),
                format_bytes(l.footer_cap_bytes),
                format_bytes(t.footer_cap_bytes),
                l.index_gets,
                l.index_batches,
                l.index_ids,
                l.index_blocks,
                format_bytes(l.index_bytes),
                l.index_get_us / 1000,
                t.index_mismatch,
                l.prefix_lookups,
                l.prefix_us / 1000
            ),
        )?;
    }
    if r.pgrace_deletes + r.pgrace_uncondemned > 0 {
        kv(
            out,
            "short grace",
            &format!(
                "{} segments deleted ({} freed), least wait {} ms, {} un-condemned by the recheck",
                r.pgrace_deletes,
                format_bytes(r.pgrace_bytes),
                r.pgrace_min_wait_ms,
                r.pgrace_uncondemned
            ),
        )?;
    }
    if r.orphan_deferrals + r.cuts_requested + r.hold_marks + r.segment_delete_verdicts > 0 {
        kv(
            out,
            "durability holds",
            &format!(
                "{} of {} segment delete verdicts deferred by an orphan copy, {} cuts asked for; \
                 {} marks read {} footers for it, {} unreadable (must be 0)",
                r.orphan_deferrals,
                r.segment_delete_verdicts,
                r.cuts_requested,
                r.hold_marks,
                r.hold_footers,
                r.hold_footer_errors
            ),
        )?;
    }
    if r.proposals_offered + r.proposals_deferred + r.mark_condemned_segments > 0 {
        kv(
            out,
            "proposals",
            &format!(
                "{} offered, {} condemned ({}), {} deleted ({}), {} un-condemned by a recheck; \
                 rejected: {} pinned, {} early (must be 0), {} kept, {} no room; {} errors, {} refused while busy; \
                 the marks condemned {} segments ({}) themselves; {} named by an older root (must be 0); \
                 {} calls took {} us (longest {} us)",
                r.proposals_offered,
                r.proposal_condemned,
                size_with_bytes(r.proposal_condemned_bytes),
                r.proposal_deleted,
                size_with_bytes(r.proposal_deleted_bytes),
                r.proposal_uncondemned,
                r.proposal_rejected_pins,
                r.proposal_rejected_early,
                r.proposal_rejected_kept,
                r.proposal_rejected_room,
                r.propose_errors,
                r.proposals_deferred,
                r.mark_condemned_segments,
                size_with_bytes(r.mark_condemned_bytes),
                r.proposal_named,
                r.propose_calls,
                r.propose_us_sum,
                r.propose_us_max,
            ),
        )?;
    }
    if let Some(t) = g.refs.as_deref().filter(|t| t.state != RefsState::Off) {
        kv(
            out,
            "refs table",
            &format!(
                "{:?}: {} segments, {} zero not offered ({} cuts queued), drift {} over {} rebases, {} report mismatches",
                t.state,
                t.segments,
                t.zero_waiting,
                t.queue_len,
                t.drift_segments,
                t.rebases,
                t.report_mismatches
            )
            .to_lowercase(),
        )?;
        let judged = t.shadow_confirmed + t.shadow_missed + t.shadow_early_by_mark;
        let recall = (t.shadow_confirmed * 100).checked_div(judged);
        kv(
            out,
            "refs shadow",
            &format!(
                "{} offered ({} idle, {} busy), {} confirmed, {} live by id, {} kept, {} listed, {} revived, \
                 {} named by a retained root (must be 0); {} early by the mark, {} not known to the table; recall {}",
                t.shadow_would_propose,
                t.shadow_offered_idle,
                t.shadow_offered_busy,
                t.shadow_confirmed,
                t.shadow_unconfirmed_live,
                t.shadow_unconfirmed_kept,
                t.shadow_unconfirmed_listed,
                t.shadow_revived,
                t.shadow_unconfirmed_named,
                t.shadow_early_by_mark,
                t.shadow_missed,
                recall.map_or_else(|| "n/a".to_owned(), |r| format!("{r} %")),
            ),
        )?;
        let judged_bytes = t
            .shadow_confirmed_bytes
            .saturating_add(t.shadow_early_bytes)
            .saturating_add(t.shadow_missed_bytes);
        let recall_bytes =
            (u128::from(t.shadow_confirmed_bytes) * 100).checked_div(u128::from(judged_bytes));
        kv(
            out,
            "refs bytes",
            &format!(
                "confirmed {}, early by the mark {}, not known to the table {}; recall {}; lead {} byte-ms",
                size_with_bytes(t.shadow_confirmed_bytes),
                size_with_bytes(t.shadow_early_bytes),
                size_with_bytes(t.shadow_missed_bytes),
                recall_bytes.map_or_else(|| "n/a".to_owned(), |r| format!("{r} %")),
                t.shadow_lead_byte_ms,
            ),
        )?;
        if let Some(mean) = t.shadow_lead_ms_sum.checked_div(t.shadow_confirmed_lead) {
            kv(
                out,
                "refs lead",
                &format!(
                    "mean {mean} ms, max {} ms over {} offers ({} without a lead)",
                    t.shadow_lead_ms_max, t.shadow_confirmed_lead, t.shadow_confirmed_no_lead
                ),
            )?;
        }
        let lag = t.condemn_lag_ms_sum.checked_div(t.condemn_lag_count);
        let wait = t.idle_wait_ms_sum.checked_div(t.idle_wait_count);
        kv(
            out,
            "refs timing",
            &format!(
                "first ready {} ms, first proposal {} ms, its first delete {} ms, first mark condemn {} ms after attach; \
                 zero to offer mean {} ms; idle wait mean {} ms, max {} ms ({} waiting); {} offers taken, {} withheld for a pin",
                t.first_ready_ms.map_or_else(|| "-".to_owned(), |v| v.to_string()),
                t.first_proposal_ms
                    .map_or_else(|| "-".to_owned(), |v| v.to_string()),
                t.first_proposal_delete_ms
                    .map_or_else(|| "-".to_owned(), |v| v.to_string()),
                t.first_mark_condemn_ms
                    .map_or_else(|| "-".to_owned(), |v| v.to_string()),
                lag.map_or_else(|| "-".to_owned(), |v| v.to_string()),
                wait.map_or_else(|| "-".to_owned(), |v| v.to_string()),
                t.idle_wait_ms_max,
                t.idle_waiting,
                t.proposals_taken,
                t.pin_blocked
            ),
        )?;
    }
    Ok(())
}

#[cfg(test)]
mod reclaim_tests {
    use super::*;
    use lunix_iface::gc::GcReclaimStats;

    fn render(g: &GcStatusSnapshot) -> String {
        let mut out = Vec::new();
        gc_status(&mut out, "vol1", g).expect("render");
        String::from_utf8(out).expect("utf8")
    }

    #[test]
    fn the_default_reclaim_figures_print_nothing() {
        let t = render(&GcStatusSnapshot::default());
        assert!(!t.contains("recheck") && !t.contains("pass kinds"), "{t}");
    }

    #[test]
    fn the_refs_table_prints_only_when_it_exists() {
        use lunix_iface::gc::RefsStats;
        assert!(!render(&GcStatusSnapshot::default()).contains("refs"));
        let g = GcStatusSnapshot {
            refs: Some(Box::new(RefsStats {
                state: RefsState::Ready,
                segments: 12,
                drift_segments: 3,
                rebases: 4,
                shadow_would_propose: 7,
                shadow_confirmed: 6,
                shadow_missed: 2,
                shadow_lead_ms_sum: 900,
                shadow_lead_ms_max: 500,
                shadow_confirmed_lead: 3,
                shadow_unconfirmed_named: 1,
                shadow_confirmed_bytes: 3 << 20,
                shadow_early_bytes: 1 << 20,
                shadow_missed_bytes: 0,
                shadow_lead_byte_ms: 123_456,
                first_ready_ms: Some(5_500),
                ..RefsStats::default()
            })),
            ..GcStatusSnapshot::default()
        };
        let t = render(&g);
        assert!(t.contains("ready: 12 segments"), "{t}");
        assert!(t.contains("drift 3 over 4 rebases"), "{t}");
        assert!(t.contains("7 offered"), "{t}");
        assert!(t.contains("recall 75 %"), "{t}");
        assert!(t.contains("1 named by a retained root (must be 0)"), "{t}");
        assert!(t.contains("confirmed 3 MiB (3145728 bytes)"), "{t}");
        assert!(t.contains("early by the mark 1 MiB (1048576 bytes)"), "{t}");
        assert!(t.contains("not known to the table 0 B; recall 75 %"), "{t}");
        assert!(t.contains("lead 123456 byte-ms"), "{t}");
        assert!(t.contains("mean 300 ms, max 500 ms over 3 offers"), "{t}");
        assert!(t.contains("first ready 5500 ms"), "{t}");
    }

    #[test]
    fn the_reclaim_figures_print_their_own_lines() {
        let g = GcStatusSnapshot {
            reclaim: Box::new(GcReclaimStats {
                fast_passes: 4,
                regular_passes: 9,
                fast_segments_deleted: 11,
                fast_bytes_freed: 3 << 20,
                recheck_lag_ms_sum: 10_000,
                recheck_lag_ms_max: 2_500,
                recheck_lag_count: 5,
                fast_lag_ms_sum: 3_000,
                fast_lag_ms_max: 1_500,
                fast_lag_count: 3,
                ..GcReclaimStats::default()
            }),
            ..GcStatusSnapshot::default()
        };
        let t = render(&g);
        assert!(t.contains("9 regular, 4 recheck-only"), "{t}");
        assert!(t.contains("4 passes, 11 segments deleted"), "{t}");
        assert!(
            t.contains("mean 2000 ms, max 2500 ms over 5 deletes"),
            "{t}"
        );
        assert!(
            t.contains("mean 1000 ms, max 1500 ms over 3 deletes"),
            "{t}"
        );
    }

    #[test]
    fn an_unknown_unpublished_count_prints_unknown() {
        let left = |n| DetachBody::LeftToExpire {
            reason: "the bucket stopped answering".into(),
            unpublished_bytes: n,
        };
        let mut out = Vec::new();
        detached(&mut out, "v", Some(&left(u64::MAX))).expect("render");
        let t = String::from_utf8(out).expect("utf8");
        assert!(t.contains("; unknown not published)"), "{t}");
        assert!(!t.contains("18446744073709551615"), "{t}");
        let mut out = Vec::new();
        detached(&mut out, "v", Some(&left(4096))).expect("render");
        let t = String::from_utf8(out).expect("utf8");
        assert!(t.contains("4 KiB (4096 bytes) not published"), "{t}");
    }
}
