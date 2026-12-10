//! `check_remote_trailer`: the warmer refuses a run whose HEAD length the
//! trailer does not state before it reserves a byte for it.

use lunix_format::index_run::{IndexEntry, IndexRun, TRAILER_LEN};
use lunix_format::{ChunkId, ObjId, RunId, SegId};
use lunix_iface::ErrorKind;
use lunix_index::check_remote_trailer;

fn id(n: u64) -> RunId {
    ObjId::new(0, n).expect("run id")
}

fn seg(n: u64) -> SegId {
    ObjId::new(0, n).expect("seg id")
}

/// A run of 300 entries (four blocks) covering two segments.
fn bytes(run: RunId) -> Vec<u8> {
    let mut es: Vec<IndexEntry> = (0..300u64)
        .map(|n| IndexEntry {
            chunk_id: ChunkId(*blake3::hash(&n.to_le_bytes()).as_bytes()),
            seg: seg(9),
            off: 0,
            clen: 500,
        })
        .collect();
    es.sort_by_key(|e| e.chunk_id);
    let run = IndexRun::seal(run, es, vec![seg(8), seg(9)], |b| {
        *blake3::hash(b).as_bytes()
    })
    .expect("seal");
    let mut out = Vec::new();
    run.encode(&mut out).expect("encode");
    out
}

fn tail(b: &[u8]) -> &[u8] {
    &b[b.len() - TRAILER_LEN..]
}

#[test]
fn a_trailer_that_states_the_length_passes() {
    let b = bytes(id(3));
    check_remote_trailer(id(3), b.len() as u64, tail(&b)).expect("a good run");
}

#[test]
fn a_length_the_trailer_does_not_state_is_corrupt() {
    let b = bytes(id(3));
    let len = b.len() as u64;
    for (what, run, len, t) in [
        ("another run's id", id(4), len, tail(&b).to_vec()),
        ("a longer object", id(3), len + 1, tail(&b).to_vec()),
        ("a shorter object", id(3), len - 4096, tail(&b).to_vec()),
        ("less than a trailer", id(3), 10, tail(&b).to_vec()),
        ("a short tail", id(3), len, tail(&b)[1..].to_vec()),
        ("no tail", id(3), len, Vec::new()),
    ] {
        let e = check_remote_trailer(run, len, &t).expect_err(what);
        assert_eq!(e.kind(), ErrorKind::Corrupt, "{what}: {e}");
    }
    let mut bad = tail(&b).to_vec();
    let last = bad.len() - 1;
    bad[last] ^= 1;
    let e = check_remote_trailer(id(3), len, &bad).expect_err("magic");
    assert_eq!(e.kind(), ErrorKind::Corrupt, "{e}");
}
