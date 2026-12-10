//! What an offline reconcile discards, and the lines it writes about it.
//!
//! The journal is scanned before it is unlinked: a count of files and bytes is
//! all the audit line needs (the journal's records are not decoded here), and a
//! non-empty journal is the one thing an offline run destroys that the
//! operator may have acknowledged writes in. The set-aside commits are named
//! with their sizes and the line says they cannot be replayed: their segments
//! are deleted (N8).

use std::path::Path;

use lunix_format::{CommitSeq, SegId};

use super::ReconcileError;

/// The journal as the scan found it.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub struct JournalScan {
    /// Ring files (`q*.j`, `m*.j`) and their temporary files.
    pub files: u32,
    /// Their sizes added.
    pub bytes: u64,
}

/// One local commit that was set aside.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct AsideCommit {
    /// Its `commit_seq`.
    pub seq: CommitSeq,
    /// The size of its object.
    pub bytes: u64,
}

/// What one offline run did, for the operator and the tests.
#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub struct Audit {
    /// The journal found (and discarded).
    pub journal: JournalScan,
    /// Entries removed from `cache/`.
    pub cache_entries: u32,
    /// Their bytes.
    pub cache_bytes: u64,
    /// The volume had been attached before (a floor was recorded): its
    /// journal may hold records, so the journal line is written.
    pub attached_before: bool,
    /// Files of `journal/` that are not ring files by the format's name rule:
    /// reported and left where they are.
    pub stray_journal: Vec<String>,
    /// Local segments kept: named by a window FULL, footer opened.
    pub segments_kept: Vec<SegId>,
    /// Local segments deleted.
    pub segments_deleted: Vec<SegId>,
    /// Local commits set aside, in the order they were (tip first).
    pub aside: Vec<AsideCommit>,
    /// There was a common commit to compare with (`k` is `Some`).
    pub compared: bool,
    /// Window commits (and the CONFIG below the floor) that were written.
    pub written: Vec<CommitSeq>,
}

impl Audit {
    /// The lines for the log and the status. None when nothing was lost: with
    /// no journal and no local commit to set aside no loss line is written.
    pub fn lines(&self) -> Vec<String> {
        let mut out = Vec::new();
        // Ring files exist on any volume that ever attached, with or without
        // records above the last commit: the line says what was discarded, not
        // what was lost. A volume that never attached has no journal to speak of.
        if self.journal.files > 0 && self.attached_before {
            out.push(format!(
                "reconcile: discarded {} journal file(s), up to {} bytes; records above \
                 the last commit, if there were any, are lost",
                self.journal.files, self.journal.bytes
            ));
        }
        if !self.stray_journal.is_empty() {
            out.push(format!(
                "reconcile: left {} file(s) in journal/ that are not ring files: {}",
                self.stray_journal.len(),
                self.stray_journal.join(", ")
            ));
        }
        if self.cache_entries > 0 {
            out.push(format!(
                "reconcile: wiped {} cache entr(ies), {} bytes",
                self.cache_entries, self.cache_bytes
            ));
        }
        if !self.aside.is_empty() {
            let names: Vec<String> = self
                .aside
                .iter()
                .map(|a| format!("{} ({} bytes)", a.seq.0, a.bytes))
                .collect();
            let what = if self.compared {
                "above the commit local and bucket share were not published and"
            } else {
                "could not be compared with the bucket and"
            };
            out.push(format!(
                "reconcile: {} local commit(s) {} were set aside: {}; they cannot be \
                 replayed, their segments are deleted",
                self.aside.len(),
                what,
                names.join(", ")
            ));
        }
        if !self.segments_deleted.is_empty() {
            out.push(format!(
                "reconcile: deleted {} local segment(s) the bucket's newest window does not name",
                self.segments_deleted.len()
            ));
        }
        out
    }
}

/// True for a ring file of the journal directory by the format's rule
/// (`q<lane:02x>-<ordinal:08x>.j`, the mark ring `m00-<ordinal:08x>.j`) or its
/// temporary (`.j.tmp`).
fn is_journal_file(name: &str) -> bool {
    let Some(stem) = name
        .strip_suffix(".j.tmp")
        .or_else(|| name.strip_suffix(".j"))
    else {
        return false;
    };
    let hex = |s: &str, n: usize| s.len() == n && s.bytes().all(|b| b.is_ascii_hexdigit());
    let Some((lane, ord)) = stem
        .strip_prefix('q')
        .or_else(|| stem.strip_prefix('m'))
        .and_then(|rest| rest.split_once('-'))
    else {
        return false;
    };
    hex(lane, 2) && hex(ord, 8)
}

fn io(op: &'static str) -> impl FnOnce(std::io::Error) -> ReconcileError {
    move |source| ReconcileError::Local {
        op,
        source: lunix_iface::Error::Io(source),
    }
}

/// What `dir/journal/` holds: the ring files as `(name, bytes)`, and the names
/// of everything else.
type JournalListing = (Vec<(String, u64)>, Vec<String>);

/// The ring files of `dir/journal/`, as `(name, bytes)`, never following a
/// link (a link is listed with the length of the link itself).
fn journal_listing(dir: &Path) -> Result<JournalListing, ReconcileError> {
    let jdir = dir.join("journal");
    let rd = match std::fs::read_dir(&jdir) {
        Ok(rd) => rd,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((Vec::new(), Vec::new())),
        Err(e) => return Err(io("list the journal directory")(e)),
    };
    let mut out = Vec::new();
    let mut stray = Vec::new();
    for ent in rd {
        let ent = ent.map_err(io("list the journal directory"))?;
        let Some(name) = ent.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        if !is_journal_file(&name) {
            stray.push(name);
            continue;
        }
        let meta = std::fs::symlink_metadata(ent.path()).map_err(io("look at a journal file"))?;
        out.push((name, meta.len()));
    }
    out.sort();
    stray.sort();
    Ok((out, stray))
}

/// The ring files of `dir/journal/`.
fn journal_files(dir: &Path) -> Result<Vec<(String, u64)>, ReconcileError> {
    Ok(journal_listing(dir)?.0)
}

/// What is in `journal/` and is not a ring file: reported, never removed.
pub(crate) fn stray_journal(dir: &Path) -> Result<Vec<String>, ReconcileError> {
    Ok(journal_listing(dir)?.1)
}

/// Counts the ring files of the journal.
pub(crate) fn scan_journal(dir: &Path) -> Result<JournalScan, ReconcileError> {
    let files = journal_files(dir)?;
    let bytes = files
        .iter()
        .try_fold(0u64, |acc, (_, n)| acc.checked_add(*n));
    Ok(JournalScan {
        files: u32::try_from(files.len()).unwrap_or(u32::MAX),
        // A sum that overflows is not a size: saturate for the line.
        bytes: bytes.unwrap_or(u64::MAX),
    })
}

/// Unlinks every ring file (a link is removed, not followed) and makes the
/// directory durable. A file that is already gone is fine: the step repeats.
pub(crate) fn remove_journal(
    dir: &Path,
    fs: &dyn lunix_store::FsOps,
) -> Result<(), ReconcileError> {
    let jdir = dir.join("journal");
    for (name, _) in journal_files(dir)? {
        match std::fs::remove_file(jdir.join(&name)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(io("unlink a journal file")(e)),
        }
    }
    match fs.fsync_dir(&jdir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(io("sync the journal directory")(e)),
    }
}
