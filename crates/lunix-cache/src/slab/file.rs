//! Slab files: names, the 16-byte file header and the appender.
//!
//! `cache/slab-<n:08x>`: `"LXSLAB01" | n u32 | 4 reserved zero bytes`, then
//! entries back to back. File numbers only grow: a number is never reused
//! (N5), so a stale checkpoint can never name a different file by accident.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use lunix_iface::crashpoint;

use super::entry::{encode_entry, EntryError, Key};
use super::io::{OpenMode, SlabFile, SlabIo};

/// Bytes of a file header.
pub const FILE_HEADER_LEN: u64 = 16;
/// The default file length: 64 MiB.
pub const DEFAULT_FILE_LEN: u64 = 64 << 20;

const FILE_MAGIC: [u8; 8] = *b"LXSLAB01";
const NAME_PREFIX: &str = "slab-";

/// The file name of slab file `n`.
pub fn file_name(n: u32) -> String {
    format!("{NAME_PREFIX}{n:08x}")
}

/// The number in a slab file name; `None` for any other name.
pub fn parse_file_name(name: &str) -> Option<u32> {
    let hex = name.strip_prefix(NAME_PREFIX)?;
    if hex.len() != 8
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

/// The header of slab file `n`.
pub fn encode_file_header(n: u32) -> [u8; FILE_HEADER_LEN as usize] {
    let mut b = [0u8; FILE_HEADER_LEN as usize];
    b[..8].copy_from_slice(&FILE_MAGIC);
    b[8..12].copy_from_slice(&n.to_le_bytes());
    b
}

/// True when `bytes` is the header of slab file `n`.
pub fn is_file_header(bytes: &[u8], n: u32) -> bool {
    bytes == encode_file_header(n)
}

/// Why an append did not happen.
#[derive(Debug, thiserror::Error)]
pub enum AppendError {
    /// The entry cannot fit an empty file.
    #[error("slab entry does not fit a slab file")]
    TooLarge,
    /// The entry cannot be encoded.
    #[error("slab entry cannot be encoded: {0}")]
    Entry(#[from] EntryError),
    /// The host failed; nothing was recorded.
    #[error("slab append failed: {0}")]
    Io(#[from] std::io::Error),
}

/// Where an append put an entry.
#[derive(Clone, Debug)]
pub struct Placed {
    /// The file number.
    pub file: u32,
    /// The file.
    pub handle: Arc<dyn SlabFile>,
    /// Offset of the entry header.
    pub off: u64,
    /// End of the entry; the file's length now.
    pub end: u64,
    /// True when this append created the file (its header is in the same
    /// write).
    pub created: bool,
}

#[derive(Debug)]
struct Active {
    n: u32,
    file: Arc<dyn SlabFile>,
    len: u64,
}

/// Appends entries to the newest slab file and rolls to a new one when the
/// next entry does not fit. One writer at a time (the caller's lock); a failed
/// write moves nothing, so the next append overwrites whatever it left.
#[derive(Debug)]
pub struct Appender {
    io: Arc<dyn SlabIo>,
    dir: PathBuf,
    file_len: u64,
    next: u32,
    active: Option<Active>,
}

impl Appender {
    /// An appender over `dir`. `next` is the number of the next new file (one
    /// above every number ever seen). `active` is an existing file to keep
    /// appending to, with its length.
    pub fn new(
        io: Arc<dyn SlabIo>,
        dir: PathBuf,
        file_len: u64,
        next: u32,
        active: Option<(u32, Arc<dyn SlabFile>, u64)>,
    ) -> Self {
        Self {
            io,
            dir,
            file_len,
            next,
            active: active.map(|(n, file, len)| Active { n, file, len }),
        }
    }

    /// The file appends go to now, if any.
    pub fn active_file(&self) -> Option<u32> {
        self.active.as_ref().map(|a| a.n)
    }

    /// Stops appending to the active file (it was deleted); the next append
    /// starts a new file. Numbers are never reused.
    pub fn forget_active(&mut self) {
        self.active = None;
    }

    /// The number the next new file gets.
    pub fn next_file(&self) -> u32 {
        self.next
    }

    /// Spends and returns the next file number, for a file another writer
    /// creates (the rewrite's copy).
    ///
    /// # Errors
    /// The numbers are exhausted.
    pub fn take_number(&mut self) -> std::io::Result<u32> {
        let n = self.next;
        self.next = n
            .checked_add(1)
            .ok_or_else(|| std::io::Error::other("slab file numbers are exhausted"))?;
        Ok(n)
    }

    /// True when an entry of `entry_len` bytes (header included) would start a
    /// new file now.
    pub fn needs_new_file(&self, entry_len: u64) -> bool {
        !self.active.as_ref().is_some_and(|a| {
            a.len
                .checked_add(entry_len)
                .is_some_and(|e| e <= self.file_len)
        })
    }

    /// The directory.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The file length that rolls.
    pub fn file_len(&self) -> u64 {
        self.file_len
    }

    /// Appends one entry.
    ///
    /// # Errors
    /// `TooLarge`, `Entry`, or the host error; in each case the entry is not
    /// recorded anywhere.
    pub fn append(&mut self, key: Key, payload: &[u8]) -> Result<Placed, AppendError> {
        let entry = encode_entry(key, payload)?;
        let n = u64::try_from(entry.len()).map_err(|_| AppendError::TooLarge)?;
        if n.checked_add(FILE_HEADER_LEN)
            .is_none_or(|total| total > self.file_len)
        {
            return Err(AppendError::TooLarge);
        }
        crashpoint!("slab.before_append");
        let fits = self
            .active
            .as_ref()
            .is_some_and(|a| a.len.checked_add(n).is_some_and(|e| e <= self.file_len));
        let placed = match (fits, self.active.as_mut()) {
            (true, Some(a)) => {
                a.file.write_at(a.len, &entry)?;
                let off = a.len;
                a.len += n;
                Placed {
                    file: a.n,
                    handle: Arc::clone(&a.file),
                    off,
                    end: a.len,
                    created: false,
                }
            }
            _ => self.roll_and_write(&entry, n)?,
        };
        crashpoint!("slab.after_append");
        Ok(placed)
    }

    /// Creates the next file and writes its header and the first entry in one
    /// write, so a file that exists is a file that holds an entry (or is
    /// removed again).
    fn roll_and_write(&mut self, entry: &[u8], n: u64) -> Result<Placed, AppendError> {
        let number = self.next;
        // The number is spent whether or not the create works.
        self.next = number
            .checked_add(1)
            .ok_or(AppendError::Io(std::io::Error::other(
                "slab file numbers are exhausted",
            )))?;
        let path = self.dir.join(file_name(number));
        let file = self.io.open(&path, OpenMode::CreateNew)?;
        let mut first = Vec::with_capacity(entry.len().saturating_add(FILE_HEADER_LEN as usize));
        first.extend_from_slice(&encode_file_header(number));
        first.extend_from_slice(entry);
        if let Err(e) = file.write_at(0, &first) {
            // Best effort: a file with no whole entry is cleaned at the next
            // open anyway (its header or its first entry is short).
            if let Err(rm) = self.io.remove(&path) {
                tracing::warn!(file = number, error = %rm, "slab: cannot remove a file whose first append failed");
            }
            return Err(e.into());
        }
        let end = FILE_HEADER_LEN + n;
        self.active = Some(Active {
            n: number,
            file: Arc::clone(&file),
            len: end,
        });
        Ok(Placed {
            file: number,
            handle: file,
            off: FILE_HEADER_LEN,
            end,
            created: true,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::super::entry::{EntryHeader, Kind, ENTRY_HEADER_LEN};
    use super::super::io::OsIo;
    use super::*;

    fn key(i: u32) -> Key {
        Key {
            kind: Kind::Node,
            seg: 7,
            off: i,
            clen: 100,
        }
    }

    fn appender(dir: &Path, file_len: u64) -> Appender {
        Appender::new(Arc::new(OsIo), dir.to_path_buf(), file_len, 1, None)
    }

    fn read_entry(dir: &Path, p: &Placed) -> (EntryHeader, Vec<u8>) {
        let bytes = std::fs::read(dir.join(file_name(p.file))).expect("file");
        let off = usize::try_from(p.off).expect("off");
        let head: [u8; ENTRY_HEADER_LEN] = bytes[off..off + ENTRY_HEADER_LEN]
            .try_into()
            .expect("header");
        let h = EntryHeader::decode(&head).expect("decode");
        let payload =
            bytes[off + ENTRY_HEADER_LEN..off + ENTRY_HEADER_LEN + h.len() as usize].to_vec();
        h.check_payload(&payload).expect("payload crc");
        (h, payload)
    }

    #[test]
    fn names_roundtrip_and_reject_others() {
        assert_eq!(file_name(0x1a2b), "slab-00001a2b");
        assert_eq!(parse_file_name("slab-00001a2b"), Some(0x1a2b));
        for bad in [
            "slab-1a2b",
            "slab-0000001A",
            "slab-0000000g",
            "slab.idx",
            "x-00000001",
        ] {
            assert_eq!(parse_file_name(bad), None, "{bad}");
        }
    }

    #[test]
    fn file_header_layout() {
        let h = encode_file_header(5);
        assert_eq!(&h[..8], b"LXSLAB01");
        assert_eq!(&h[8..12], &5u32.to_le_bytes());
        assert_eq!(&h[12..], &[0, 0, 0, 0]);
        assert!(is_file_header(&h, 5));
        assert!(!is_file_header(&h, 6));
    }

    #[test]
    fn append_places_entries_back_to_back_and_rolls() {
        let dir = tempfile::tempdir().expect("tmp");
        let entry = (ENTRY_HEADER_LEN + 100) as u64;
        // Room for the header and exactly three entries.
        let mut a = appender(dir.path(), FILE_HEADER_LEN + 3 * entry);
        let mut placed = Vec::new();
        for i in 0..7u32 {
            let payload = vec![u8::try_from(i).expect("small"); 100];
            placed.push(a.append(key(i), &payload).expect("append"));
        }
        let files: Vec<u32> = placed.iter().map(|p| p.file).collect();
        assert_eq!(files, [1, 1, 1, 2, 2, 2, 3]);
        let created: Vec<bool> = placed.iter().map(|p| p.created).collect();
        assert_eq!(created, [true, false, false, true, false, false, true]);
        assert_eq!(placed[0].off, FILE_HEADER_LEN);
        assert_eq!(placed[1].off, FILE_HEADER_LEN + entry);
        assert_eq!(placed[2].end, FILE_HEADER_LEN + 3 * entry);
        assert_eq!(a.active_file(), Some(3));
        assert_eq!(a.next_file(), 4);
        for (i, p) in placed.iter().enumerate() {
            let (h, payload) = read_entry(dir.path(), p);
            assert_eq!(h.key(), key(u32::try_from(i).expect("small")));
            assert_eq!(payload, vec![u8::try_from(i).expect("small"); 100]);
        }
        let head = std::fs::read(dir.path().join(file_name(2))).expect("file");
        assert!(is_file_header(&head[..16], 2));
        assert_eq!(head.len() as u64, FILE_HEADER_LEN + 3 * entry);
    }

    #[test]
    fn an_entry_larger_than_a_file_is_refused_and_creates_nothing() {
        let dir = tempfile::tempdir().expect("tmp");
        let mut a = appender(dir.path(), 100);
        assert!(matches!(
            a.append(key(0), &[0u8; 100]),
            Err(AppendError::TooLarge)
        ));
        assert_eq!(std::fs::read_dir(dir.path()).expect("dir").count(), 0);
        assert_eq!(a.next_file(), 1, "no number was spent");
    }

    #[test]
    fn adopting_a_file_continues_at_its_length() {
        let dir = tempfile::tempdir().expect("tmp");
        let mut first = appender(dir.path(), 1 << 20);
        let p = first.append(key(0), &[1u8; 100]).expect("append");
        let io = OsIo;
        let file = io
            .open(&dir.path().join(file_name(1)), OpenMode::Existing)
            .expect("open");
        let mut again = Appender::new(
            Arc::new(OsIo),
            dir.path().to_path_buf(),
            1 << 20,
            2,
            Some((1, file, p.end)),
        );
        let q = again.append(key(1), &[2u8; 100]).expect("append");
        assert_eq!((q.file, q.off, q.created), (1, p.end, false));
        let (h, _) = read_entry(dir.path(), &q);
        assert_eq!(h.key(), key(1));
    }
}
