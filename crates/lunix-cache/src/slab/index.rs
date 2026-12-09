//! The in-memory index and the checkpoint file `cache/slab.idx`.
//!
//! The index maps a [`Key`] to where its entry starts. The checkpoint is a
//! hint that spares the restart a scan: little endian,
//! `"LXSI" | ver u8 = 1 | rsvd[3] | n_files u32 | n_entries u64`, per file
//! `n u32, valid_len u64` (entries below `valid_len` are in the records),
//! then `n_entries` records `kind u8, seg u64, off u32, clen u32, file u32,
//! foff u64` sorted by key, then `crc u32` over everything before it. A
//! checkpoint that does not decode exactly is no checkpoint.

use std::collections::BTreeMap;

use super::entry::{Key, Kind};

const MAGIC: [u8; 4] = *b"LXSI";
const VERSION: u8 = 1;
const HEAD_LEN: usize = 20;
const FILE_REC_LEN: usize = 12;
const KEY_REC_LEN: usize = 29;
const CRC_LEN: usize = 4;

/// Where an entry starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Loc {
    /// The slab file number.
    pub file: u32,
    /// Offset of the entry header in that file.
    pub off: u64,
}

/// The index.
pub type Index = BTreeMap<Key, Loc>;

/// A decoded checkpoint.
#[derive(Debug, PartialEq, Eq)]
pub struct Checkpoint {
    /// `(file number, valid_len)`, ascending by number.
    pub files: Vec<(u32, u64)>,
    /// The records, ascending by key.
    pub records: Vec<(Key, Loc)>,
}

/// Why a checkpoint is refused.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum CheckpointError {
    /// Shorter than its own header, or the counts do not match the length.
    #[error("slab checkpoint has the wrong length")]
    Length,
    /// The crc does not match.
    #[error("slab checkpoint crc mismatch")]
    Crc,
    /// Wrong magic, version or reserved bytes.
    #[error("slab checkpoint header is unknown")]
    Header,
    /// An unknown kind, an unsorted or repeated key or file, or a record that
    /// names a file the checkpoint does not list.
    #[error("slab checkpoint content is inconsistent")]
    Content,
}

fn kind_code(k: Kind) -> u8 {
    match k {
        Kind::Data => 0,
        Kind::Node => 1,
    }
}

fn kind_from(code: u8) -> Option<Kind> {
    match code {
        0 => Some(Kind::Data),
        1 => Some(Kind::Node),
        _ => None,
    }
}

/// Encodes a checkpoint. `records` must be ascending by key.
pub fn encode(files: &[(u32, u64)], records: &[(Key, Loc)]) -> Vec<u8> {
    let cap = HEAD_LEN
        .saturating_add(files.len().saturating_mul(FILE_REC_LEN))
        .saturating_add(records.len().saturating_mul(KEY_REC_LEN))
        .saturating_add(CRC_LEN);
    let mut b = Vec::with_capacity(cap);
    b.extend_from_slice(&MAGIC);
    b.push(VERSION);
    b.extend_from_slice(&[0, 0, 0]);
    // A slice length always fits a u64; the file count is bounded by u32 file
    // numbers.
    b.extend_from_slice(&u32::try_from(files.len()).unwrap_or(u32::MAX).to_le_bytes());
    b.extend_from_slice(
        &u64::try_from(records.len())
            .unwrap_or(u64::MAX)
            .to_le_bytes(),
    );
    for (n, valid) in files {
        b.extend_from_slice(&n.to_le_bytes());
        b.extend_from_slice(&valid.to_le_bytes());
    }
    for (k, loc) in records {
        b.push(kind_code(k.kind));
        b.extend_from_slice(&k.seg.to_le_bytes());
        b.extend_from_slice(&k.off.to_le_bytes());
        b.extend_from_slice(&k.clen.to_le_bytes());
        b.extend_from_slice(&loc.file.to_le_bytes());
        b.extend_from_slice(&loc.off.to_le_bytes());
    }
    let crc = crc32c::crc32c(&b);
    b.extend_from_slice(&crc.to_le_bytes());
    b
}

fn u32_at(b: &[u8], i: usize) -> u32 {
    let mut a = [0u8; 4];
    a.copy_from_slice(&b[i..i + 4]);
    u32::from_le_bytes(a)
}

fn u64_at(b: &[u8], i: usize) -> u64 {
    let mut a = [0u8; 8];
    a.copy_from_slice(&b[i..i + 8]);
    u64::from_le_bytes(a)
}

/// Decodes a checkpoint, refusing anything that is not exactly what
/// [`encode`] writes.
///
/// # Errors
/// See [`CheckpointError`].
pub fn decode(b: &[u8]) -> Result<Checkpoint, CheckpointError> {
    if b.len() < HEAD_LEN + CRC_LEN {
        return Err(CheckpointError::Length);
    }
    let n_files = usize::try_from(u32_at(b, 8)).map_err(|_| CheckpointError::Length)?;
    let n_entries = usize::try_from(u64_at(b, 12)).map_err(|_| CheckpointError::Length)?;
    let want = n_files
        .checked_mul(FILE_REC_LEN)
        .and_then(|f| {
            n_entries
                .checked_mul(KEY_REC_LEN)
                .and_then(|r| f.checked_add(r))
        })
        .and_then(|x| x.checked_add(HEAD_LEN + CRC_LEN))
        .ok_or(CheckpointError::Length)?;
    if b.len() != want {
        return Err(CheckpointError::Length);
    }
    let body = &b[..b.len() - CRC_LEN];
    if crc32c::crc32c(body) != u32_at(b, b.len() - CRC_LEN) {
        return Err(CheckpointError::Crc);
    }
    if b[..4] != MAGIC || b[4] != VERSION || b[5..8] != [0, 0, 0] {
        return Err(CheckpointError::Header);
    }
    let mut files: Vec<(u32, u64)> = Vec::with_capacity(n_files);
    let mut at = HEAD_LEN;
    for _ in 0..n_files {
        let f = (u32_at(b, at), u64_at(b, at + 4));
        if files.last().is_some_and(|l| l.0 >= f.0) {
            return Err(CheckpointError::Content);
        }
        files.push(f);
        at += FILE_REC_LEN;
    }
    let mut records: Vec<(Key, Loc)> = Vec::with_capacity(n_entries);
    for _ in 0..n_entries {
        let kind = kind_from(b[at]).ok_or(CheckpointError::Content)?;
        let key = Key {
            kind,
            seg: u64_at(b, at + 1),
            off: u32_at(b, at + 9),
            clen: u32_at(b, at + 13),
        };
        let loc = Loc {
            file: u32_at(b, at + 17),
            off: u64_at(b, at + 21),
        };
        if records.last().is_some_and(|l| l.0 >= key)
            || files.binary_search_by_key(&loc.file, |f| f.0).is_err()
        {
            return Err(CheckpointError::Content);
        }
        records.push((key, loc));
        at += KEY_REC_LEN;
    }
    Ok(Checkpoint { files, records })
}

#[cfg(test)]
mod tests {
    use super::*;

    type Sample = (Vec<(u32, u64)>, Vec<(Key, Loc)>);

    fn rec(i: u32) -> (Key, Loc) {
        (
            Key {
                kind: if i.is_multiple_of(2) {
                    Kind::Data
                } else {
                    Kind::Node
                },
                seg: 1,
                off: i,
                clen: 10 + i,
            },
            Loc {
                file: if i < 3 { 1 } else { 4 },
                off: 16 + u64::from(i) * 100,
            },
        )
    }

    fn sample() -> Sample {
        let mut records: Vec<_> = (0..6).map(rec).collect();
        records.sort_by_key(|r| r.0);
        (vec![(1, 5000), (4, 9000)], records)
    }

    #[test]
    fn roundtrip() {
        let (files, records) = sample();
        let bytes = encode(&files, &records);
        assert_eq!(bytes.len(), 20 + 2 * 12 + 6 * 29 + 4);
        let cp = decode(&bytes).expect("decode");
        assert_eq!(cp.files, files);
        assert_eq!(cp.records, records);
    }

    #[test]
    fn an_empty_checkpoint_roundtrips() {
        let cp = decode(&encode(&[], &[])).expect("decode");
        assert!(cp.files.is_empty() && cp.records.is_empty());
    }

    #[test]
    fn every_byte_flip_and_every_truncation_is_refused() {
        let (files, records) = sample();
        let bytes = encode(&files, &records);
        for i in 0..bytes.len() {
            let mut b = bytes.clone();
            b[i] ^= 0x10;
            assert!(decode(&b).is_err(), "flip at {i} was accepted");
        }
        for n in 0..bytes.len() {
            assert!(
                decode(&bytes[..n]).is_err(),
                "truncation to {n} was accepted"
            );
        }
        let mut longer = bytes.clone();
        longer.push(0);
        assert!(decode(&longer).is_err());
    }

    fn reseal(mut b: Vec<u8>) -> Vec<u8> {
        let n = b.len() - 4;
        let crc = crc32c::crc32c(&b[..n]);
        b[n..].copy_from_slice(&crc.to_le_bytes());
        b
    }

    #[test]
    fn inconsistent_content_with_a_valid_crc_is_refused() {
        let (files, records) = sample();
        let good = encode(&files, &records);
        let mut b = good.clone();
        b[4] = 2;
        assert_eq!(decode(&reseal(b)), Err(CheckpointError::Header));
        let mut b = good.clone();
        b[5] = 1;
        assert_eq!(decode(&reseal(b)), Err(CheckpointError::Header));
        // A record's file that is not listed.
        let mut b = good.clone();
        let at = 20 + 2 * 12 + 17;
        b[at] = 9;
        assert_eq!(decode(&reseal(b)), Err(CheckpointError::Content));
        // An unknown kind.
        let mut b = good.clone();
        b[20 + 2 * 12] = 7;
        assert_eq!(decode(&reseal(b)), Err(CheckpointError::Content));
        // Unsorted files.
        let unsorted = encode(&[(4, 1), (1, 1)], &[]);
        assert_eq!(decode(&unsorted), Err(CheckpointError::Content));
        // Unsorted records.
        let mut rev = records.clone();
        rev.reverse();
        assert_eq!(decode(&encode(&files, &rev)), Err(CheckpointError::Content));
    }

    #[test]
    fn a_huge_count_is_a_length_error_not_an_allocation() {
        let mut b = encode(&[], &[]);
        b[12..20].copy_from_slice(&u64::MAX.to_le_bytes());
        assert_eq!(decode(&reseal(b)), Err(CheckpointError::Length));
    }
}
