//! The local manifest `index/manifest` (not a frozen format, plan M6).
//!
//! It names the runs of the index in recency order (oldest first), the
//! condemned segments and the dropped segments. It is replaced atomically and
//! the previous generation is kept as `manifest.prev`, so a manifest or a run
//! that is damaged costs one generation, never the index: `catch_up` restores
//! the entries from segment footers.
//!
//! ```text
//! magic "LXIM" | ver u8 = 1 | reserved [3] | generation u64
//! nruns u32 | nruns x (run u64, size u64, entries u64)
//! ncondemned u32 | ncondemned x seg u64      (ascending)
//! ndropped u32   | ndropped x seg u64        (ascending)
//! npending u32   | npending x run u64        (strictly ascending)
//! nabsorb u32    | nabsorb x seg u64         (strictly ascending)
//! flags u8 (bit 0 lazy, bit 1 lost) | reserved [3]
//! crc32c of everything before it (u32)
//! ```
//!
//! The lazy state (M13): `pending` are runs the volume names that live in a
//! bucket and are not installed yet, `absorb` are segments whose footers must
//! be indexed before the index is whole, `lazy` says the index is not whole
//! until both are done, and `lost` says an earlier open found the manifest
//! damaged, so `pending` may be incomplete until the engine re-derives it
//! from the chain. `pending` and `absorb` are empty unless `lazy` or `lost`
//! is set; a manifest that says otherwise does not decode.

use std::collections::BTreeSet;

use lunix_format::bytes::{crc32c, Put, Reader};
use lunix_format::{ObjId, RunId, SegId};
use lunix_iface::{Error, Result};

const MAGIC: &[u8; 4] = b"LXIM";
const WHAT: &str = "index manifest";
const MAX_RUNS: u32 = 1 << 16;
const MAX_SEGS: u32 = 1 << 24;

/// One run as the manifest names it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct RunMeta {
    pub id: RunId,
    pub size: u64,
    pub entries: u64,
}

#[derive(Clone, PartialEq, Eq, Debug, Default)]
pub(crate) struct Manifest {
    pub generation: u64,
    pub runs: Vec<RunMeta>,
    pub condemned: BTreeSet<SegId>,
    pub dropped: BTreeSet<SegId>,
    /// Runs named by the volume that are not installed, ascending.
    pub pending: Vec<RunId>,
    /// Segments whose footers must be indexed, ascending.
    pub absorb: Vec<SegId>,
    /// The index is not whole until `pending` and `absorb` are done.
    pub lazy: bool,
    /// The lazy state may have been lost to a damaged manifest.
    pub lost: bool,
}

const FLAG_LAZY: u8 = 1;
const FLAG_LOST: u8 = 2;

fn strictly_ascending<T: Ord>(v: &[T]) -> bool {
    v.windows(2).all(|w| w[0] < w[1])
}

impl Manifest {
    pub(crate) fn encode(&self) -> Vec<u8> {
        let mut b = Vec::with_capacity(32 + self.runs.len() * 24);
        b.extend_from_slice(MAGIC);
        b.put_u8(1);
        b.put_zeros(3);
        b.put_u64(self.generation);
        b.put_u32(self.runs.len() as u32);
        for r in &self.runs {
            b.put_u64(r.id.raw());
            b.put_u64(r.size);
            b.put_u64(r.entries);
        }
        for set in [&self.condemned, &self.dropped] {
            b.put_u32(set.len() as u32);
            for s in set {
                b.put_u64(s.raw());
            }
        }
        b.put_u32(self.pending.len() as u32);
        for r in &self.pending {
            b.put_u64(r.raw());
        }
        b.put_u32(self.absorb.len() as u32);
        for s in &self.absorb {
            b.put_u64(s.raw());
        }
        b.put_u8((u8::from(self.lazy) * FLAG_LAZY) | (u8::from(self.lost) * FLAG_LOST));
        b.put_zeros(3);
        let crc = crc32c(&b);
        b.put_u32(crc);
        b
    }

    pub(crate) fn decode(buf: &[u8]) -> Result<Self> {
        let body = buf.len().checked_sub(4).ok_or(Error::Corrupt {
            what: WHAT,
            detail: "too short",
        })?;
        let mut r = Reader::new(&buf[..body], WHAT);
        let mut crc = Reader::new(&buf[body..], WHAT);
        if crc.u32()? != crc32c(&buf[..body]) {
            return Err(Error::Corrupt {
                what: WHAT,
                detail: "checksum",
            });
        }
        r.magic(MAGIC)?;
        r.version_u8(1)?;
        r.reserved(3)?;
        let generation = r.u64()?;
        let nruns = r.u32()?;
        r.check_count("runs", u64::from(nruns), u64::from(MAX_RUNS), 24)?;
        let mut runs = Vec::with_capacity(nruns as usize);
        for _ in 0..nruns {
            runs.push(RunMeta {
                id: ObjId::from_raw(r.u64()?)?,
                size: r.u64()?,
                entries: r.u64()?,
            });
        }
        let mut sets = [BTreeSet::new(), BTreeSet::new()];
        for set in &mut sets {
            let n = r.u32()?;
            r.check_count("segments", u64::from(n), u64::from(MAX_SEGS), 8)?;
            for _ in 0..n {
                set.insert(ObjId::from_raw(r.u64()?)?);
            }
        }
        let mut lists = [Vec::new(), Vec::new()];
        for list in &mut lists {
            let n = r.u32()?;
            r.check_count("lazy list", u64::from(n), u64::from(MAX_SEGS), 8)?;
            for _ in 0..n {
                list.push(ObjId::from_raw(r.u64()?)?);
            }
        }
        let flags = r.u8()?;
        r.reserved(3)?;
        r.finish()?;
        let [pending, absorb] = lists;
        if flags & !(FLAG_LAZY | FLAG_LOST) != 0 {
            return Err(Error::Corrupt {
                what: WHAT,
                detail: "unknown flags",
            });
        }
        let lazy = flags & FLAG_LAZY != 0;
        let lost = flags & FLAG_LOST != 0;
        if !strictly_ascending(&pending) || !strictly_ascending(&absorb) {
            return Err(Error::Corrupt {
                what: WHAT,
                detail: "lazy lists must strictly ascend",
            });
        }
        if !lazy && !lost && !(pending.is_empty() && absorb.is_empty()) {
            return Err(Error::Corrupt {
                what: WHAT,
                detail: "lazy lists without the lazy flag",
            });
        }
        let [condemned, dropped] = sets;
        Ok(Self {
            generation,
            runs,
            condemned,
            dropped,
            pending,
            absorb,
            lazy,
            lost,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u64) -> ObjId {
        ObjId::new(0, n).expect("id")
    }

    fn lazy() -> Manifest {
        Manifest {
            generation: 3,
            runs: vec![RunMeta {
                id: id(9),
                size: 4096,
                entries: 5,
            }],
            condemned: BTreeSet::from([id(2)]),
            dropped: BTreeSet::from([id(3)]),
            pending: vec![id(4), id(6)],
            absorb: vec![id(1), id(7)],
            lazy: true,
            lost: false,
        }
    }

    #[test]
    fn lazy_manifest_roundtrip() {
        for m in [
            lazy(),
            Manifest::default(),
            Manifest {
                lost: true,
                ..Manifest::default()
            },
        ] {
            assert_eq!(Manifest::decode(&m.encode()).expect("decode"), m);
        }
    }

    /// Re-seals `m` after `edit` so only the rule under test can reject it.
    fn refused(edit: impl FnOnce(&mut Manifest)) -> bool {
        let mut m = lazy();
        edit(&mut m);
        Manifest::decode(&m.encode()).is_err()
    }

    #[test]
    fn lazy_manifest_rejects_what_it_must() {
        assert!(!refused(|_| {}), "the control decodes");
        assert!(refused(|m| m.pending = vec![id(6), id(4)]), "descending");
        assert!(refused(|m| m.pending = vec![id(4), id(4)]), "duplicate");
        assert!(refused(|m| m.absorb = vec![id(7), id(1)]), "descending");
        assert!(refused(|m| m.lazy = false), "lists without the flag");
        assert!(!refused(|m| {
            m.lazy = false;
            m.lost = true;
        }));
        let mut b = lazy().encode();
        let at = b.len() - 8;
        b[at] = 0x80;
        let crc = crc32c(&b[..b.len() - 4]);
        let n = b.len();
        b[n - 4..].copy_from_slice(&crc.to_le_bytes());
        assert!(Manifest::decode(&b).is_err(), "unknown flag bit");
    }
}
