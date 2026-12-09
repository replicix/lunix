//! Footers: the pure checks over a container's trailer and footer, in all three
//! modes, and the sidecar files that keep them on the local disk: round trip,
//! authentication on every use, a bad sidecar as a missing one, and power loss
//! at every I/O call of a put.

mod miss_common;

use std::path::Path;
use std::sync::Arc;

use lunix_cache::inventory::sidecar::{decode, encode, SidecarError, Sidecars, FOOT_DIR};
use lunix_cache::slab::io::{OpenMode, SlabIo};
use lunix_cache::tier::footer::{
    check_seg_hash, object_name, open_footer, open_whole, parse_trailer, Footer, FooterError,
};
use lunix_format::segment::{ContainerKind, Trailer};
use lunix_format::ObjId;
use lunix_iface::ErrorKind;
use miss_common::real::{build, build_as, cells, obj, reseal, Built, Fixture};
use miss_common::{power_loss_at_every_call, Cut, MemDisk};

const VOL: &str = "vol";

fn vol() -> &'static Path {
    Path::new(VOL)
}

fn trailer_of(b: &Built) -> Trailer {
    parse_trailer(
        b.trailer_bytes(),
        Some(u64::try_from(b.object.len()).expect("len")),
        b.kind,
        b.id,
    )
    .expect("trailer")
}

fn footer_of(f: &Fixture, b: &Built) -> Footer {
    open_footer(&*f.meta, f.ovh, b.kind, b.id, &trailer_of(b), b.envelope()).expect("footer")
}

fn sidecars(disk: &MemDisk) -> Sidecars {
    Sidecars::open(Arc::new(disk.clone()), vol()).expect("open sidecars")
}

fn name(id: ObjId) -> String {
    id.to_string()
}

const KINDS: [ContainerKind; 2] = [ContainerKind::Segment, ContainerKind::MapPack];

#[test]
fn footer_remote_authenticated() {
    for f in cells() {
        for kind in KINDS {
            let b = build(&f, kind, obj(7), 1, 3);
            let size = u64::try_from(b.object.len()).expect("len");
            let t = parse_trailer(b.trailer_bytes(), Some(size), kind, b.id).expect("trailer");
            let footer = open_footer(&*f.meta, f.ovh, kind, b.id, &t, b.envelope())
                .unwrap_or_else(|e| panic!("{f:?} {kind:?}: {e}"));
            assert_eq!(footer.body.entries.len(), 3);
            assert_eq!(footer.body.object_id, b.id);

            // A flipped byte anywhere in the envelope: refused.
            let mut refused = 0;
            for at in 0..b.envelope().len() {
                let mut env = b.envelope().to_vec();
                env[at] ^= 0x04;
                let e = open_footer(&*f.meta, f.ovh, kind, b.id, &t, &env)
                    .expect_err(&format!("{f:?} {kind:?}: flip at {at} was accepted"));
                let e: lunix_iface::Error = e.into();
                assert!(
                    matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt),
                    "{f:?} {kind:?} at {at}: {e}"
                );
                refused += 1;
            }
            assert!(refused > 40, "{refused} flips tried");

            // A flipped trailer byte: its own crc refuses it.
            for at in 0..64 {
                let mut tb = b.trailer_bytes().to_vec();
                tb[at] ^= 0x20;
                parse_trailer(&tb, Some(size), kind, b.id)
                    .expect_err(&format!("{f:?} {kind:?}: trailer flip at {at}"));
            }
            // A trailer that does not end at the object's size.
            for wrong in [size - 1, size + 1] {
                let e =
                    parse_trailer(b.trailer_bytes(), Some(wrong), kind, b.id).expect_err("size");
                assert!(matches!(e, FooterError::Size), "{e}");
            }
            // The other kind of container, or another id, under this name.
            let other = match kind {
                ContainerKind::Segment => ContainerKind::MapPack,
                ContainerKind::MapPack => ContainerKind::Segment,
            };
            for (k, id) in [(other, b.id), (kind, obj(8))] {
                let e = parse_trailer(b.trailer_bytes(), Some(size), k, id).expect_err("identity");
                assert!(matches!(e, FooterError::Identity), "{e}");
            }
        }
    }
}

/// A footer that is another container's, under this one's name: refused in
/// every mode, however the pieces are mixed.
#[test]
fn a_footer_of_another_segment_under_this_name_is_refused() {
    for f in cells() {
        let a = build(&f, ContainerKind::Segment, obj(1), 11, 3);
        let b = build(&f, ContainerKind::Segment, obj(2), 12, 3);
        let (ta, tb) = (trailer_of(&a), trailer_of(&b));
        // B's envelope with A's trailer under A's name.
        let e = open_footer(&*f.meta, f.ovh, a.kind, a.id, &ta, b.envelope());
        assert!(e.is_err(), "{f:?}: B's footer accepted under A");
        // B's envelope behind a trailer that claims A and B's lengths.
        let claims_a = Trailer {
            object_id: a.id,
            ..tb
        };
        let e = open_footer(&*f.meta, f.ovh, a.kind, a.id, &claims_a, b.envelope());
        assert!(e.is_err(), "{f:?}: a relabelled trailer accepted");
        // A's own, for the control.
        open_footer(&*f.meta, f.ovh, a.kind, a.id, &ta, a.envelope()).expect("own footer");
        // A footer sealed under the wrong name (an object moved) is refused
        // wherever the mode binds the name, and by the identity checks where
        // it does not.
        let other_name = object_name(ContainerKind::Segment, obj(2));
        let moved = build_as(&f, ContainerKind::Segment, obj(1), 11, 3, Some(&other_name));
        let tm = trailer_of(&moved);
        assert!(
            open_footer(&*f.meta, f.ovh, moved.kind, moved.id, &tm, moved.envelope()).is_err()
                || f.mode == lunix_format::CryptoMode::Plain,
            "{f:?}: a footer sealed for another name was accepted"
        );
    }
}

#[test]
fn a_whole_object_opens_and_its_region_is_hashed_only_when_asked() {
    for f in cells() {
        let b = build(&f, ContainerKind::Segment, obj(3), 21, 4);
        let (footer, region) = open_whole(&*f.meta, f.ovh, b.kind, b.id, &b.object)
            .unwrap_or_else(|e| panic!("{f:?}: {e}"));
        assert_eq!(region, b.region());
        check_seg_hash(&footer, region).expect("seg_hash");
        // A flipped byte in the middle of the region: the footer still opens
        // (the extents are not read), the hash does not match.
        let mid = b.region_len / 2;
        let mut bad = b.object.clone();
        bad[mid] ^= 1;
        let (footer, region) =
            open_whole(&*f.meta, f.ovh, b.kind, b.id, &bad).expect("footer of a damaged object");
        assert!(matches!(
            check_seg_hash(&footer, region),
            Err(FooterError::SegHash)
        ));
        // A region of the right hash and the wrong length.
        assert!(check_seg_hash(&footer, &b.region()[1..]).is_err());
        // A flip in the footer or the trailer: the object does not open.
        for at in [
            b.region_len,
            b.region_len + 7,
            b.object.len() - 1,
            b.object.len() - 40,
        ] {
            let mut bad = b.object.clone();
            bad[at] ^= 1;
            assert!(
                open_whole(&*f.meta, f.ovh, b.kind, b.id, &bad).is_err(),
                "{f:?}: flip at {at}"
            );
        }
        assert!(open_whole(&*f.meta, f.ovh, b.kind, obj(4), &b.object).is_err());
        assert!(open_whole(&*f.meta, f.ovh, b.kind, b.id, &b.object[..30]).is_err());
    }
}

#[test]
fn footer_sidecar_roundtrip() {
    for f in cells() {
        for kind in KINDS {
            let disk = MemDisk::new();
            let sc = sidecars(&disk);
            let b = build(&f, kind, obj(5), 31, 3);
            let want = footer_of(&f, &b);
            assert_eq!(sc.open_footer(&*f.meta, f.ovh, kind, b.id), None);
            sc.put(b.id, &want.trailer, b.envelope()).expect("put");
            let got = sc.open_footer(&*f.meta, f.ovh, kind, b.id);
            assert_eq!(got.as_ref(), Some(&want), "{f:?} {kind:?}");
            assert_eq!(sc.ids(), [b.id]);
            let st = sc.stats();
            assert_eq!((st.files, st.puts, st.hits, st.missing), (1, 1, 1, 1));
            assert_eq!(
                st.bytes,
                u64::try_from(disk.read(&name(b.id)).expect("file").len()).expect("len")
            );

            // Across a restart (a clean one and a power loss: put returned).
            drop(sc);
            disk.crash();
            let again = sidecars(&disk);
            assert_eq!(again.stats().files, 1);
            assert_eq!(again.stats().bytes, st.bytes);
            assert_eq!(
                again.open_footer(&*f.meta, f.ovh, kind, b.id).as_ref(),
                Some(&want),
                "{f:?} {kind:?}: after a power loss"
            );
        }
    }
}

#[test]
fn the_layout_is_exact() {
    let f = &cells()[0];
    let b = build(f, ContainerKind::Segment, obj(5), 1, 2);
    let t = trailer_of(&b);
    let bytes = encode(&t, b.envelope()).expect("encode");
    assert_eq!(&bytes[..4], b"LXFS");
    assert_eq!(bytes[4], 1);
    assert_eq!(&bytes[5..8], [0, 0, 0]);
    assert_eq!(&bytes[8..72], b.trailer_bytes());
    assert_eq!(
        u32::from_le_bytes(bytes[72..76].try_into().expect("4")),
        t.footer_len
    );
    assert_eq!(&bytes[76..bytes.len() - 4], b.envelope());
    assert_eq!(bytes.len(), 76 + b.envelope().len() + 4);
    let (t2, env) = decode(&bytes).expect("decode");
    assert_eq!((t2, env), (t, b.envelope()));
    // Anything but the exact bytes is refused: every truncation, every flip.
    for n in 0..bytes.len() {
        assert!(decode(&bytes[..n]).is_err(), "truncated to {n}");
    }
    for at in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[at] ^= 0x40;
        assert!(decode(&bad).is_err(), "flip at {at}");
    }
    // An envelope that is not the trailer's length cannot be encoded.
    assert_eq!(encode(&t, &b.envelope()[1..]), Err(SidecarError::EnvLen));
}

/// A sidecar that does not open is a missing sidecar: removed, never an error
/// that stops a mark, and replaced by the refetch (the refetch itself is the
/// tier's: here the put after it).
#[test]
fn bad_sidecar_is_refetched() {
    for f in cells() {
        let b = build(&f, ContainerKind::Segment, obj(5), 41, 3);
        let other = build(&f, ContainerKind::Segment, obj(6), 42, 3);
        let want = footer_of(&f, &b);
        let disk = MemDisk::new();
        let sc = sidecars(&disk);
        sc.put(b.id, &want.trailer, b.envelope()).expect("put");
        let good = disk.read(&name(b.id)).expect("file");
        let other_t = trailer_of(&other);
        // The bytes of another container's sidecar.
        let foreign = encode(&other_t, other.envelope()).expect("encode");
        let mut damages: Vec<(String, Vec<u8>)> = vec![
            ("empty".into(), Vec::new()),
            ("another segment's sidecar".into(), foreign),
            ("trailing byte".into(), [&good[..], &[0]].concat()),
        ];
        for at in (0..good.len()).step_by(3) {
            let mut bad = good.clone();
            bad[at] ^= 0x08;
            damages.push((format!("flip at {at}"), bad));
        }
        for cut in (0..good.len()).step_by(7) {
            damages.push((format!("cut to {cut}"), good[..cut].to_vec()));
        }
        // A sidecar whose crc is right and whose envelope is not the
        // container's (a forged sidecar).
        let forged = encode(&want.trailer, &vec![0u8; b.envelope().len()]).expect("encode");
        damages.push(("forged envelope".into(), forged));
        // Another segment's authentic footer under this name, crc and all.
        let mixed = encode(&trailer_of(&b), other.envelope());
        if let Ok(m) = mixed {
            damages.push(("another footer under this trailer".into(), m));
        }
        let mut bad_count = 0;
        for (what, bytes) in damages {
            if bytes == good {
                continue;
            }
            disk.damage(&name(b.id), |v| *v = bytes.clone());
            let got = sc.open_footer(&*f.meta, f.ovh, b.kind, b.id);
            assert_eq!(got, None, "{f:?}: {what} was accepted");
            assert!(
                disk.read(&name(b.id)).is_none(),
                "{f:?}: {what} was not removed"
            );
            assert!(sc.ids().is_empty(), "{what}");
            bad_count += 1;
            assert_eq!(sc.stats().bad, bad_count, "{what}");
            // The refetch replaces it.
            sc.put(b.id, &want.trailer, b.envelope()).expect("replace");
            assert_eq!(
                sc.open_footer(&*f.meta, f.ovh, b.kind, b.id).as_ref(),
                Some(&want),
                "{f:?}: after the replace of {what}"
            );
        }
        assert!(bad_count > 20, "{bad_count} damages tried");
    }
}

#[test]
fn a_sidecar_opened_as_the_other_kind_is_refused() {
    let f = &cells()[1];
    let b = build(f, ContainerKind::MapPack, obj(5), 51, 2);
    let disk = MemDisk::new();
    let sc = sidecars(&disk);
    sc.put(b.id, &trailer_of(&b), b.envelope()).expect("put");
    assert_eq!(
        sc.open_footer(&*f.meta, f.ovh, ContainerKind::Segment, b.id),
        None
    );
    assert!(sc.ids().is_empty(), "removed as bad");
}

#[test]
fn a_missing_sidecar_is_a_miss_and_a_read_error_is_not_a_removal() {
    let f = &cells()[1];
    let b = build(f, ContainerKind::Segment, obj(5), 61, 2);
    let disk = MemDisk::new();
    let sc = sidecars(&disk);
    assert_eq!(sc.open_footer(&*f.meta, f.ovh, b.kind, b.id), None);
    assert_eq!(sc.stats().missing, 1);
    sc.put(b.id, &trailer_of(&b), b.envelope()).expect("put");
    disk.fail_reads(true);
    assert_eq!(sc.open_footer(&*f.meta, f.ovh, b.kind, b.id), None);
    disk.fail_reads(false);
    let st = sc.stats();
    assert_eq!((st.read_errors, st.bad), (1, 0));
    assert!(
        sc.open_footer(&*f.meta, f.ovh, b.kind, b.id).is_some(),
        "the file stayed"
    );
}

#[test]
fn put_refuses_what_does_not_belong_and_a_failed_put_changes_nothing() {
    let f = &cells()[1];
    let b = build(f, ContainerKind::Segment, obj(5), 71, 2);
    let t = trailer_of(&b);
    let disk = MemDisk::new();
    let sc = sidecars(&disk);
    assert!(sc.put(obj(6), &t, b.envelope()).is_err(), "another id");
    assert!(
        sc.put(b.id, &t, &b.envelope()[1..]).is_err(),
        "another length"
    );
    assert!(sc.ids().is_empty() && disk.read(&name(b.id)).is_none());
    disk.fail_writes(true);
    assert!(sc.put(b.id, &t, b.envelope()).is_err());
    disk.fail_writes(false);
    assert!(sc.ids().is_empty());
    assert_eq!(sc.stats().put_failures, 1);
    sc.put(b.id, &t, b.envelope()).expect("put");
}

#[test]
fn remove_is_durable_and_temp_names_are_removed_at_open() {
    let f = &cells()[1];
    let b = build(f, ContainerKind::Segment, obj(5), 81, 2);
    let disk = MemDisk::new();
    let sc = sidecars(&disk);
    sc.put(b.id, &trailer_of(&b), b.envelope()).expect("put");
    assert!(sc.remove(b.id).expect("remove"));
    assert!(!sc.remove(b.id).expect("again"));
    disk.crash();
    assert!(
        sidecars(&disk).ids().is_empty(),
        "a removal that returned stays"
    );
    // A temp file a crash left, and names that are not ours.
    let tmp = format!("{}.tmp", name(obj(9)));
    for n in [&tmp, "junk", "inventory.tmp", "slab.idx.tmp"] {
        disk.open(Path::new(n), OpenMode::CreateNew)
            .expect("create");
    }
    disk.sync_dir(Path::new("x")).expect("sync");
    let sc = sidecars(&disk);
    assert_eq!(sc.stats().temps_removed, 1);
    let left = disk.names();
    assert!(!left.contains(&tmp), "{left:?}");
    for keep in ["junk", "inventory.tmp", "slab.idx.tmp"] {
        assert!(
            left.iter().any(|n| n == keep),
            "{keep} is not ours: {left:?}"
        );
    }
    assert_eq!(FOOT_DIR, "foot");
}

/// Power loss at every I/O call of a put over an older sidecar and of a first
/// put: the old sidecar or the new one, never a torn one, and a put that
/// returned is there after the power loss.
#[test]
fn sidecar_put_power_loss_at_every_call() {
    for f in cells().into_iter().filter(|f| f.chunk_size == 16 << 10) {
        let b = build(&f, ContainerKind::Segment, obj(5), 91, 3);
        let first = build(&f, ContainerKind::Segment, obj(6), 92, 3);
        let t = trailer_of(&b);
        let want = footer_of(&f, &b);
        let want_first = footer_of(&f, &first);
        // Two valid envelopes for one footer: encrypted and integrity modes
        // seal with a fresh nonce.
        let old_env = b.envelope().to_vec();
        let new_env = reseal(&f, &b);
        struct Acks {
            old: bool,
            new: bool,
            first: bool,
        }
        let run = |disk: &MemDisk| {
            let mut acks = Acks {
                old: false,
                new: false,
                first: false,
            };
            let Ok(sc) = Sidecars::open(Arc::new(disk.clone()), vol()) else {
                return acks;
            };
            acks.old = sc.put(b.id, &t, &old_env).is_ok();
            if acks.old {
                acks.new = sc.put(b.id, &t, &new_env).is_ok();
                acks.first = sc
                    .put(first.id, &trailer_of(&first), first.envelope())
                    .is_ok();
            }
            acks
        };
        let check = |disk: &MemDisk, acks: &Acks, cut: Cut| {
            let sc = sidecars(disk);
            // Never a torn one: nothing is bad.
            let got = sc.open_footer(&*f.meta, f.ovh, b.kind, b.id);
            let got_first = sc.open_footer(&*f.meta, f.ovh, b.kind, first.id);
            assert_eq!(sc.stats().bad, 0, "{f:?} {cut:?}: a torn sidecar");
            if acks.old {
                assert_eq!(
                    got.as_ref(),
                    Some(&want),
                    "{f:?} {cut:?}: an acknowledged put is gone"
                );
            } else {
                assert!(
                    got.is_none() || got.as_ref() == Some(&want),
                    "{f:?} {cut:?}"
                );
            }
            if acks.first {
                assert_eq!(got_first.as_ref(), Some(&want_first), "{f:?} {cut:?}");
            } else {
                assert!(
                    got_first.is_none() || got_first.as_ref() == Some(&want_first),
                    "{f:?} {cut:?}"
                );
            }
            if cut == Cut::After {
                assert!(acks.old && acks.new && acks.first);
            }
        };
        let total = power_loss_at_every_call(run, check);
        assert!(total >= 12, "{total} calls");
    }
}
