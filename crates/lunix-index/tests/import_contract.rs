//! The lazy-index contract suite against the real index.

mod common;

use std::sync::Arc;

use lunix_format::index_run::{IndexEntry, IndexRun};
use lunix_format::{ChunkId, Hint, RunId, SegId};
use lunix_iface::contract::index::{IndexFixture, LazyIndexFixture};
use lunix_iface::index::ChunkIndex;
use lunix_iface::store::SegmentFooters;
use lunix_index::LsmIndex;
use tempfile::TempDir;

use common::{open, Footers, Ids};

struct Fix {
    dir: TempDir,
    ids: Arc<Ids>,
    index: Option<LsmIndex>,
    footers: Footers,
}

impl Fix {
    fn new() -> Self {
        let dir = tempfile::tempdir().expect("tempdir");
        let ids = Ids::new();
        let index = Some(open(dir.path(), &ids));
        Self {
            dir,
            ids,
            index,
            footers: Footers::default(),
        }
    }
}

impl IndexFixture for Fix {
    fn index(&self) -> &dyn ChunkIndex {
        self.index.as_ref().expect("open")
    }
    fn footers(&self) -> &dyn SegmentFooters {
        &self.footers
    }
    fn add_segment(&mut self, seg: SegId, entries: &[(ChunkId, Hint)]) {
        self.footers.add(seg, entries);
    }
    fn reopen(&mut self) {
        self.index = None;
        self.index = Some(open(self.dir.path(), &self.ids));
    }
}

impl LazyIndexFixture for Fix {
    fn run_bytes(&self, id: RunId, entries: &[(ChunkId, Hint)], covered: &[SegId]) -> Vec<u8> {
        let mut es: Vec<IndexEntry> = entries
            .iter()
            .map(|(c, h)| IndexEntry {
                chunk_id: *c,
                seg: h.seg,
                off: h.off,
                clen: h.clen,
            })
            .collect();
        es.sort_by_key(|e| e.chunk_id);
        let run = IndexRun::seal(id, es, covered.to_vec(), |b| *blake3::hash(b).as_bytes())
            .expect("seal");
        let mut out = Vec::new();
        run.encode(&mut out).expect("encode");
        out
    }
}

lunix_iface::contract_index_lazy_suite!(contract_index_lazy, Fix::new);
