//! The checks an extent passes before it is cached or served: length, header,
//! tag, the chunk id recomputed from the plaintext, plaintext length, and the
//! map node rules, in all three volume modes at both chunk sizes.

mod miss_common;

use lunix_cache::tier::verify::{check_data, check_node, VerifyError};
use lunix_format::{ChunkId, ExtentKind};
use lunix_iface::ErrorKind;
use miss_common::real::{cells, noise, seal, seal_as, Fixture};

fn clen_of(f: &Fixture, extent: &[u8]) -> u32 {
    u32::try_from(extent.len()).expect("len") - f.ovh
}

#[test]
fn a_good_extent_opens() {
    for f in cells() {
        let plain = noise(1, usize::try_from(f.chunk_size).expect("chunk"));
        let (id, bytes) = seal(&f, ExtentKind::Data, &plain);
        let meta = check_data(&*f.extents, f.chunk_size, clen_of(&f, &bytes), &bytes)
            .unwrap_or_else(|e| panic!("{f:?}: {e}"));
        assert_eq!(meta.chunk_id, id, "{f:?}");
        let (_, node) = seal(&f, ExtentKind::Node, &plain);
        let len = u32::try_from(node.len()).expect("len");
        check_node(&*f.extents, len, &node).unwrap_or_else(|e| panic!("{f:?}: {e}"));
    }
}

/// An extent whose tag is valid for its bytes but whose header id is not the
/// hash of its plaintext: only the recomputation notices.
#[test]
fn id_recompute_mismatch_refused() {
    for f in cells() {
        let chunk = usize::try_from(f.chunk_size).expect("chunk");
        let plain = noise(2, chunk);
        let other = noise(3, chunk);
        let wrong_id: ChunkId = f.extents.chunk_id(ExtentKind::Data, &other);
        let forged = seal_as(&f, ExtentKind::Data, &wrong_id, &plain);
        let err = check_data(&*f.extents, f.chunk_size, clen_of(&f, &forged), &forged).expect_err(
            &format!("{f:?}: an id that is not the content's was accepted"),
        );
        assert!(matches!(err, VerifyError::Open(_)), "{f:?}: {err}");
        let e: lunix_iface::Error = err.into();
        assert!(
            matches!(e.kind(), ErrorKind::Auth | ErrorKind::Corrupt),
            "{f:?}: {e}"
        );
        // The same plaintext under its own id passes.
        let (_, good) = seal(&f, ExtentKind::Data, &plain);
        check_data(&*f.extents, f.chunk_size, clen_of(&f, &good), &good).expect("good");
    }
}

#[test]
fn the_length_must_be_exactly_ovh_plus_clen() {
    for f in cells() {
        let chunk = usize::try_from(f.chunk_size).expect("chunk");
        let (_, bytes) = seal(&f, ExtentKind::Data, &noise(4, chunk));
        let clen = clen_of(&f, &bytes);
        let mut longer = bytes.clone();
        longer.push(0);
        for (bad, why) in [
            (&bytes[..bytes.len() - 1], "one short"),
            (&longer[..], "one long"),
            (&bytes[..0], "empty"),
        ] {
            let e = check_data(&*f.extents, f.chunk_size, clen, bad)
                .expect_err(&format!("{f:?}: {why}"));
            assert!(matches!(e, VerifyError::Length), "{f:?} {why}: {e}");
        }
        // A hint that names another length refuses the extent.
        for other in [clen - 1, clen + 1] {
            check_data(&*f.extents, f.chunk_size, other, &bytes)
                .expect_err(&format!("{f:?}: hint clen {other}"));
        }
        let e = check_node(&*f.extents, clen_of(&f, &bytes), &bytes[..bytes.len() - 1])
            .expect_err("node length");
        assert!(matches!(e, VerifyError::Length), "{e}");
    }
}

#[test]
fn the_plaintext_must_be_one_chunk() {
    for f in cells() {
        // A shorter plaintext sealed whole is a valid extent of the volume's
        // codec and not a chunk.
        let short = noise(5, usize::try_from(f.chunk_size / 2).expect("half"));
        let (_, bytes) = seal(&f, ExtentKind::Data, &short);
        let e = check_data(&*f.extents, f.chunk_size, clen_of(&f, &bytes), &bytes)
            .expect_err(&format!("{f:?}: half a chunk"));
        assert!(
            matches!(e, VerifyError::PlaintextLen | VerifyError::Open(_)),
            "{f:?}: {e}"
        );
    }
}

/// A node presented as data is refused where the data id is keyed (the node
/// extent's header holds the unkeyed node hash). Plain volumes have public ids
/// and no such protection; the other direction, data as a node, is the map's
/// R2 (a node's id is not recomputable from its stored bytes).
#[test]
fn a_node_presented_as_data_is_refused_in_the_keyed_modes() {
    for f in cells() {
        if f.mode == lunix_format::CryptoMode::Plain {
            continue;
        }
        let chunk = usize::try_from(f.chunk_size).expect("chunk");
        let (_, node) = seal(&f, ExtentKind::Node, &noise(6, chunk));
        check_data(&*f.extents, f.chunk_size, clen_of(&f, &node), &node)
            .expect_err(&format!("{f:?}: a node served as data"));
    }
}

/// Every byte of an extent is covered: a flip anywhere is refused, never
/// accepted. The head and the tag are tried at every byte, the payload at a
/// stride that still touches every 97th byte.
#[test]
fn a_flipped_byte_is_refused() {
    let mut refused = 0u64;
    for f in cells() {
        let chunk = usize::try_from(f.chunk_size).expect("chunk");
        let (_, bytes) = seal(&f, ExtentKind::Data, &noise(7, chunk));
        let clen = clen_of(&f, &bytes);
        let ovh = usize::try_from(f.ovh).expect("ovh");
        let mut positions: Vec<usize> = (0..ovh).collect();
        positions.extend((ovh..bytes.len()).step_by(97));
        positions.push(bytes.len() - 1);
        for at in positions {
            for mask in [0x01u8, 0x80] {
                let mut bad = bytes.clone();
                bad[at] ^= mask;
                check_data(&*f.extents, f.chunk_size, clen, &bad)
                    .expect_err(&format!("{f:?}: flip {mask:#x} at {at} was accepted"));
                refused += 1;
            }
        }
    }
    assert!(refused > 5000, "{refused} flips tried");
}

#[test]
fn a_flipped_node_byte_is_refused() {
    let mut refused = 0u64;
    for f in cells() {
        let chunk = usize::try_from(f.chunk_size).expect("chunk");
        let (_, bytes) = seal(&f, ExtentKind::Node, &noise(8, chunk));
        let len = u32::try_from(bytes.len()).expect("len");
        let ovh = usize::try_from(f.ovh).expect("ovh");
        let mut positions: Vec<usize> = (0..ovh).collect();
        positions.extend((ovh..bytes.len()).step_by(211));
        positions.push(bytes.len() - 1);
        for at in positions {
            let mut bad = bytes.clone();
            bad[at] ^= 0x10;
            check_node(&*f.extents, len, &bad)
                .expect_err(&format!("{f:?}: node flip at {at} was accepted"));
            refused += 1;
        }
    }
    assert!(refused > 1000, "{refused} flips tried");
}

/// Another volume's extent (other keys) is refused in the keyed modes.
#[test]
fn another_volumes_extent_is_refused() {
    use miss_common::real::fixture;
    for mode in [
        lunix_format::CryptoMode::Integrity,
        lunix_format::CryptoMode::Encrypted,
    ] {
        let (mine, theirs) = (fixture(mode, 16 << 10, 3), fixture(mode, 16 << 10, 9));
        let (_, bytes) = seal(&theirs, ExtentKind::Data, &noise(9, 16 << 10));
        check_data(
            &*mine.extents,
            mine.chunk_size,
            clen_of(&mine, &bytes),
            &bytes,
        )
        .expect_err(&format!("{mode:?}: another volume's extent was accepted"));
    }
}
