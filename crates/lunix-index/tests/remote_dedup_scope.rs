//! The dedup scope and the vouch list of the real index (M14, FZ9): the
//! contract suite, and the open that sets the scope before any call.

mod common;

use std::sync::Arc;

use lunix_format::{ChunkId, Hint, IdLen, SegId};
use lunix_iface::contract::index::IndexFixture;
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

lunix_iface::contract_index_dedup_suite!(contract_dedup, Fix::new);

#[test]
fn open_scoped_sets_the_scope_before_any_call() {
    let dir = tempfile::tempdir().expect("tempdir");
    let ids = Ids::new();
    let ix = LsmIndex::open_scoped(dir.path(), ids.clone(), IdLen::Sixteen, 7).expect("open");
    assert_eq!(ix.dedup_scope(), 7);
    ix.set_dedup_scope(3);
    assert_eq!(ix.dedup_scope(), 7, "a later call lowered the scope");
    drop(ix);
    // The scope is not on disk: a plain open starts at 0.
    assert_eq!(open(dir.path(), &ids).dedup_scope(), 0);
}
