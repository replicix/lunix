//! `LocalVolume::segment_tail`: the raw trailer and envelope of a sealed local
//! segment (design Q14, 5.2 step 2), checked against the file's own bytes and
//! through the footer sidecar they are meant for.

mod miss_common;

use std::path::Path;
use std::sync::Arc;

use lunix_cache::inventory::sidecar::Sidecars;
use lunix_cache::tier::footer::{open_footer, parse_trailer};
use lunix_format::local::VolumeJson;
use lunix_format::paths::local as lpath;
use lunix_format::segment::{ContainerKind, TRAILER_LEN};
use lunix_format::volume::{CodecPolicy, VolumeDescriptor};
use lunix_format::{CryptoMode, ExtentKind, FamilyId, IdLen, ObjId, Profile, TimeMs, VolumeUuid};
use lunix_iface::store::SegmentStore;
use lunix_iface::ErrorKind;
use lunix_store::{LocalVolume, StoreOptions};
use miss_common::real::{cells, noise, seal, Fixture};
use miss_common::MemDisk;

fn volume(dir: &Path, f: &Fixture) -> LocalVolume {
    let d = VolumeDescriptor {
        crypto_mode: f.mode,
        profile: Profile::Default,
        block_size: 4096,
        chunk_size: f.chunk_size,
        map_fanout: 512,
        id_len: IdLen::ThirtyTwo,
        codec_policy: CodecPolicy::Auto,
        codec_level: 1,
        volume_uuid: VolumeUuid([7; 16]),
        family_id: FamilyId([9; 16]),
        kmk_fingerprint: if f.mode == CryptoMode::Plain {
            [0; 16]
        } else {
            [5; 16]
        },
        created_at: TimeMs(0),
        lineage: Vec::new(),
        mac: [0; 32],
    };
    let mut bytes = Vec::new();
    d.encode(&mut bytes).expect("descriptor");
    let json = VolumeJson::new("tail", dir.to_str().expect("utf-8 dir"));
    let opts = StoreOptions {
        allow_tmpfs: true,
        ..StoreOptions::default()
    };
    LocalVolume::create(dir, &bytes, &json, f.meta.clone(), opts).expect("create the volume")
}

fn seal_segment(vol: &LocalVolume, f: &Fixture, extents: u64) -> ObjId {
    let mut w = vol.open_segment().expect("open a segment");
    for i in 0..extents {
        let plain = noise(100 + i, usize::try_from(f.chunk_size).expect("chunk"));
        let (id, bytes) = seal(f, ExtentKind::Data, &plain);
        w.append_extent(&id, None, &bytes).expect("append");
    }
    let seg = w.id();
    let _sealed = w.seal(None).expect("seal");
    seg
}

fn tempdir() -> tempfile::TempDir {
    let root = std::env::current_exe()
        .expect("exe")
        .parent()
        .and_then(Path::parent)
        .expect("profile dir")
        .join("evict-tail-tests");
    std::fs::create_dir_all(&root).expect("scratch root");
    tempfile::tempdir_in(root).expect("tempdir")
}

#[test]
fn the_tail_is_the_files_own_bytes_and_opens_as_a_footer() {
    for f in cells() {
        let dir = tempdir();
        let vol = volume(&dir.path().join("vol"), &f);
        let with_entries = seal_segment(&vol, &f, 3);
        let one = seal_segment(&vol, &f, 1);
        for seg in [with_entries, one] {
            let path = dir.path().join("vol").join(lpath::segment_sealed(seg));
            let file = std::fs::read(&path).expect("the sealed file");
            let before: Vec<_> = std::fs::read_dir(path.parent().expect("dir"))
                .expect("list")
                .map(|e| e.expect("entry").file_name())
                .collect();

            let (trailer, envelope) = vol.segment_tail(seg).expect("tail");
            assert_eq!(trailer[..], file[file.len() - TRAILER_LEN..], "{f:?}");
            let t = parse_trailer(
                &trailer,
                Some(u64::try_from(file.len()).expect("len")),
                ContainerKind::Segment,
                seg,
            )
            .expect("the trailer parses against the file size");
            let off = usize::try_from(t.footer_off).expect("off");
            assert_eq!(
                envelope[..],
                file[off..off + usize::try_from(t.footer_len).expect("len")],
                "{f:?}"
            );

            // Authenticates as the footer the store itself serves, and is what
            // a sidecar can hold.
            let want = vol.footer(seg).expect("footer");
            let opened = open_footer(&*f.meta, f.ovh, ContainerKind::Segment, seg, &t, &envelope)
                .expect("the raw tail opens as a footer");
            assert_eq!(opened.body, want, "{f:?}");
            let disk = MemDisk::new();
            let sc = Sidecars::open(Arc::new(disk), Path::new("vol")).expect("sidecars");
            sc.put(seg, &t, &envelope).expect("put");
            assert_eq!(
                sc.open_footer(&*f.meta, f.ovh, ContainerKind::Segment, seg)
                    .map(|x| x.body),
                Some(want),
                "{f:?}"
            );

            // Read-only: the file and the directory are as they were.
            assert_eq!(std::fs::read(&path).expect("again"), file);
            let after: Vec<_> = std::fs::read_dir(path.parent().expect("dir"))
                .expect("list")
                .map(|e| e.expect("entry").file_name())
                .collect();
            assert_eq!(before, after);
        }
    }
}

#[test]
fn a_segment_that_is_not_sealed_here_has_no_tail() {
    let f = &cells()[0];
    let dir = tempdir();
    let vol = volume(&dir.path().join("vol"), f);
    let seg = seal_segment(&vol, f, 2);
    // Never existed.
    let e = vol
        .segment_tail(ObjId::new(1, 999).expect("id"))
        .expect_err("absent");
    assert_eq!(e.kind(), ErrorKind::NotFound);
    // Still being written.
    let open = vol.open_segment().expect("open");
    let e = vol.segment_tail(open.id()).expect_err("an open segment");
    assert_eq!(e.kind(), ErrorKind::NotFound);
    drop(open);
    // Deleted.
    vol.delete(seg).expect("delete");
    let e = vol.segment_tail(seg).expect_err("deleted");
    assert_eq!(e.kind(), ErrorKind::NotFound);
}

#[test]
fn a_damaged_file_is_corrupt_not_a_tail() {
    let f = &cells()[0];
    let dir = tempdir();
    let root = dir.path().join("vol");
    let vol = volume(&root, f);
    let seg = seal_segment(&vol, f, 2);
    drop(vol);
    let path = root.join(lpath::segment_sealed(seg));
    let file = std::fs::read(&path).expect("file");
    std::fs::write(&path, &file[..file.len() - 10]).expect("truncate");
    let vol = LocalVolume::open(
        &root,
        f.meta.clone(),
        StoreOptions {
            allow_tmpfs: true,
            ..StoreOptions::default()
        },
    )
    .expect("reopen");
    let e = vol.segment_tail(seg).expect_err("a cut file");
    assert!(
        matches!(e.kind(), ErrorKind::Corrupt | ErrorKind::NotFound),
        "{e}"
    );
}

/// A store that does not define `segment_tail` answers `Unsupported`, so the
/// caller falls back (the door reads through the first extent's fd).
#[test]
fn the_default_segment_tail_is_unsupported() {
    use lunix_iface::store::{SegmentInfo, SegmentStore, SegmentWriter};
    struct Bare;
    impl SegmentStore for Bare {
        fn open_segment(&self) -> lunix_iface::Result<Box<dyn SegmentWriter>> {
            unreachable!("not used")
        }
        fn read_extent(&self, _: &lunix_format::Hint, _: &mut Vec<u8>) -> lunix_iface::Result<()> {
            unreachable!("not used")
        }
        fn read_extent_cached(
            &self,
            _: &lunix_format::Hint,
            _: &mut Vec<u8>,
        ) -> lunix_iface::Result<()> {
            unreachable!("not used")
        }
        fn reject_extent(&self, _: &lunix_format::Hint) {}
        fn locate(
            &self,
            _: &lunix_format::Hint,
        ) -> lunix_iface::Result<lunix_iface::store::ExtentLocation> {
            unreachable!("not used")
        }
        fn footer(
            &self,
            _: lunix_format::SegId,
        ) -> lunix_iface::Result<lunix_format::segment::FooterBody> {
            unreachable!("not used")
        }
        fn list(&self) -> lunix_iface::Result<Vec<SegmentInfo>> {
            Ok(Vec::new())
        }
        fn list_local(&self) -> lunix_iface::Result<Vec<SegmentInfo>> {
            Ok(Vec::new())
        }
        fn delete(&self, _: lunix_format::SegId) -> lunix_iface::Result<u64> {
            Ok(0)
        }
    }
    let e = Bare
        .segment_tail(ObjId::new(1, 1).expect("id"))
        .expect_err("no tail");
    assert_eq!(e.kind(), ErrorKind::Unsupported);
}
