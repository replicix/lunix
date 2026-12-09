//! The recovery scan: header only.
//!
//! A scan walks the entry headers of one file from an offset and indexes what
//! each valid header says. It never reads a payload: a torn payload under a
//! valid header is found by its crc on the one read that would serve it. A scan
//! stops a file at the first header that is invalid, whose length does not
//! follow from its key, or whose entry would pass the end of the file (fail
//! closed), and reports that offset: everything from there on is garbage, and
//! the file is truncated to it before anything is appended (S5).

use std::io;

use super::entry::{EntryHeader, Key, ENTRY_HEADER_LEN};
use super::io::SlabFile;

/// What a scan found.
#[derive(Debug, Default)]
pub struct Scanned {
    /// Live entries, in file order: `(key, offset of the header)`.
    pub live: Vec<(Key, u64)>,
    /// Tombstones skipped.
    pub dead: u64,
    /// Where the scan stopped: the end of the last whole entry. Equal to the
    /// file length when the file ended cleanly.
    pub stop: u64,
    /// Header reads made.
    pub header_reads: u64,
}

/// Scans `file` (of length `len`) from `from`, which is the start of an entry.
///
/// # Errors
/// A host read error: the scan cannot tell garbage from a failing disk, so it
/// stops the open rather than guess.
pub fn scan(file: &dyn SlabFile, from: u64, len: u64, ovh: u32) -> io::Result<Scanned> {
    let mut out = Scanned {
        stop: from,
        ..Scanned::default()
    };
    let mut pos = from;
    let head = ENTRY_HEADER_LEN as u64;
    while len.saturating_sub(pos) >= head {
        let mut b = [0u8; ENTRY_HEADER_LEN];
        file.read_at(pos, &mut b)?;
        out.header_reads += 1;
        let Ok(h) = EntryHeader::decode(&b) else {
            break;
        };
        if h.check_len(ovh).is_err() {
            break;
        }
        let Some(end) = pos.checked_add(h.entry_len()).filter(|e| *e <= len) else {
            break;
        };
        if h.is_dead() {
            out.dead += 1;
        } else {
            out.live.push((h.key(), pos));
        }
        pos = end;
        out.stop = pos;
    }
    Ok(out)
}
