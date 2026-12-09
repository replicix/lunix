//! The two measured gates of M10: a cold 4 KiB read costs the bucket's round
//! trip plus 5 ms, and a warm restart of a 16 GiB slab (1 M entries) reads no
//! payload and finishes in 5 s.

mod miss_common;

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_cache::slab::entry::{Key, Kind, ENTRY_HEADER_LEN};
use lunix_cache::slab::file::{encode_file_header, file_name, FILE_HEADER_LEN};
use lunix_cache::slab::index::{encode, Loc};
use lunix_cache::slab::io::{OpenMode, OsIo, SlabFile, SlabIo};
use lunix_cache::slab::Slab;
use lunix_cache::slab::{CACHE_DIR, INDEX_FILE};
use lunix_format::segment::ContainerKind;
use lunix_s3fault::{Calls, Fault, Latency, OpKind, Select};
use miss_common::real::{build, cells, obj};
use miss_common::tier::{hint, sealed, Bed, Opts};
use miss_common::{cfg, roomy, OVH};

/// A fixed 25 ms bucket: the read ends within 30 ms of virtual time, with
/// exactly one GET and no HEAD. Hedging, a retry on the first attempt, an
/// extra sequential HEAD or a collector delay timer would each show here.
#[tokio::test(start_paused = true)]
async fn cold_4k_read_25ms_plus_5ms() {
    for f in cells() {
        let bed = Bed::here(&f, Opts::default());
        let b = build(&f, ContainerKind::Segment, obj(1), 1, 4);
        bed.put(&b).await;
        bed.fault.script(
            Select::Any,
            "",
            Calls::Every,
            Fault::Latency(Latency::Fixed(Duration::from_millis(25))),
        );
        let before = bed.reads().len();
        let t0 = tokio::time::Instant::now();
        let got = bed
            .tier
            .read_extent_async(&hint(&b, 1))
            .await
            .expect("a cold read");
        let took = t0.elapsed();
        assert_eq!(&got[..], &sealed(&b, 1)[..], "{f:?}");
        assert!(took >= Duration::from_millis(25), "{f:?}: {took:?}");
        assert!(
            took <= Duration::from_millis(30),
            "{f:?}: the bucket's 25 ms plus at most 5 ms, got {took:?}"
        );
        eprintln!("gate cold read {f:?}: {took:?} of virtual time over a 25 ms bucket");
        assert_eq!(bed.reads().len() - before, 1, "{f:?}: one request");
        assert_eq!(bed.count(OpKind::Head), 0, "{f:?}: no HEAD");
    }
}

/// The real file system, counting every pread and the largest one.
#[derive(Debug, Default)]
struct Counting {
    reads: AtomicU64,
    largest: AtomicU64,
}

#[derive(Debug)]
struct CountedFile {
    inner: Arc<dyn SlabFile>,
    seen: Arc<Counting>,
}

impl SlabFile for CountedFile {
    fn size(&self) -> io::Result<u64> {
        self.inner.size()
    }
    fn read_at(&self, off: u64, buf: &mut [u8]) -> io::Result<()> {
        self.seen.reads.fetch_add(1, Ordering::SeqCst);
        self.seen
            .largest
            .fetch_max(u64::try_from(buf.len()).expect("len"), Ordering::SeqCst);
        self.inner.read_at(off, buf)
    }
    fn write_at(&self, off: u64, data: &[u8]) -> io::Result<()> {
        self.inner.write_at(off, data)
    }
    fn sync_data(&self) -> io::Result<()> {
        self.inner.sync_data()
    }
    fn set_len(&self, len: u64) -> io::Result<()> {
        self.inner.set_len(len)
    }
}

#[derive(Debug)]
struct CountingIo {
    seen: Arc<Counting>,
}

impl SlabIo for CountingIo {
    fn create_dir_all(&self, dir: &Path) -> io::Result<()> {
        OsIo.create_dir_all(dir)
    }
    fn list(&self, dir: &Path) -> io::Result<Vec<String>> {
        OsIo.list(dir)
    }
    fn open(&self, path: &Path, mode: OpenMode) -> io::Result<Arc<dyn SlabFile>> {
        let inner = OsIo.open(path, mode)?;
        // The checkpoint is read whole (30 MB for a million entries, the cost
        // the report records); what the gate counts is the slab files.
        let is_slab = path
            .file_name()
            .and_then(|n| n.to_str())
            .is_some_and(|n| n.starts_with("slab-"));
        if !is_slab {
            return Ok(inner);
        }
        Ok(Arc::new(CountedFile {
            inner,
            seen: Arc::clone(&self.seen),
        }))
    }
    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        OsIo.rename(from, to)
    }
    fn remove(&self, path: &Path) -> io::Result<()> {
        OsIo.remove(path)
    }
    fn sync_dir(&self, dir: &Path) -> io::Result<()> {
        OsIo.sync_dir(dir)
    }
}

const FILES: u32 = 256;
const FILE_LEN: u64 = 64 << 20;
/// One entry fills 16 KiB: header, overhead and a payload that makes it so.
const ENTRY: u64 = 16 << 10;
const PER_FILE: u64 = FILE_LEN / ENTRY - 1;

/// 256 files of 64 MiB (sparse, 16 GiB logical), a checkpoint naming 1 M
/// entries: the slab opens from the checkpoint alone, reads no payload and no
/// header, and does it within 5 s.
#[test]
fn slab_warm_restart_16gib_under_5s() {
    let dir = tempfile::tempdir().expect("tmp");
    let cache = dir.path().join(CACHE_DIR);
    std::fs::create_dir_all(&cache).expect("cache dir");
    let clen = u32::try_from(ENTRY - 36 - u64::from(OVH)).expect("clen");
    let valid = FILE_HEADER_LEN + PER_FILE * ENTRY;
    let mut files = Vec::new();
    let mut records = Vec::new();
    for n in 0..FILES {
        let path = cache.join(file_name(n));
        let f = std::fs::File::create(&path).expect("create");
        f.set_len(FILE_LEN).expect("sparse");
        std::os::unix::fs::FileExt::write_all_at(&f, &encode_file_header(n), 0).expect("header");
        files.push((n, valid));
        for j in 0..PER_FILE {
            records.push((
                Key {
                    kind: Kind::Data,
                    seg: u64::from(n) + 1,
                    off: u32::try_from(j * ENTRY).expect("off"),
                    clen,
                },
                Loc {
                    file: n,
                    off: FILE_HEADER_LEN + j * ENTRY,
                },
            ));
        }
    }
    assert!(records.len() >= 1_000_000, "{}", records.len());
    std::fs::write(cache.join(INDEX_FILE), encode(&files, &records)).expect("checkpoint");

    let t0 = std::time::Instant::now();
    let seen = Arc::new(Counting::default());
    let s = Slab::open(
        Arc::new(CountingIo {
            seen: Arc::clone(&seen),
        }),
        dir.path(),
        cfg(FILE_LEN),
        roomy(),
    )
    .expect("open");
    let took = t0.elapsed();
    let st = s.stats();
    assert_eq!(st.entries, u64::try_from(records.len()).expect("len"));
    assert_eq!(st.files, u64::from(FILES));
    assert_eq!(st.bad_checkpoints, 0, "the checkpoint was used");
    assert_eq!(st.payload_reads, 0, "no payload is read to open");
    // One entry header per file: the bounded look past the checkpoint's end.
    assert!(
        st.header_reads <= u64::from(FILES),
        "{} headers read: no scan of the files",
        st.header_reads
    );
    eprintln!(
        "gate warm restart: {} entries in {} files opened in {took:?}, {} payload reads, {} header reads",
        st.entries, st.files, st.payload_reads, st.header_reads
    );
    // Through the file seam: no read of the open is as long as an entry
    // header, so no payload was read, and at most a header per file.
    let (preads, largest) = (
        seen.reads.load(Ordering::SeqCst),
        seen.largest.load(Ordering::SeqCst),
    );
    assert!(
        largest <= u64::try_from(ENTRY_HEADER_LEN).expect("len"),
        "a read of {largest} bytes at open"
    );
    assert!(preads <= 2 * u64::from(FILES), "{preads} preads at open");
    eprintln!("gate warm restart: {preads} preads at open, the largest {largest} bytes");
    assert!(took < Duration::from_secs(5), "opened in {took:?}");
}
