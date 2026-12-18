//! M17 B: the rebuild LIST asks before every page whether the caller was
//! stopped. A stopped driver then overhangs one page request at most (the one
//! already on the wire), never the rest of the listing.

mod miss_common;

use std::cell::Cell;
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use std::sync::Arc;

use lunix_cache::inventory::{Entry, Inventory, State, INVENTORY_FILE};
use lunix_format::ObjId;
use lunix_iface::{Error, ErrorKind, Result};
use lunix_s3::{ListEntry, ListPage};
use miss_common::real::obj;
use miss_common::MemDisk;

fn key(id: ObjId) -> String {
    format!("segments/{id}")
}

/// Pages of `page` names out of `names`, sorted.
fn page_of(names: &[String], page: usize, after: Option<&str>) -> ListPage {
    let rest: Vec<&String> = names
        .iter()
        .filter(|k| after.is_none_or(|a| k.as_str() > a))
        .collect();
    let entries: Vec<ListEntry> = rest
        .iter()
        .take(page)
        .map(|k| ListEntry {
            key: (*k).clone(),
            size: 1,
        })
        .collect();
    let next = (rest.len() > page)
        .then(|| entries.last().map(|e| e.key.clone()))
        .flatten();
    ListPage { entries, next }
}

#[test]
fn a_cancelled_rebuild_asks_for_no_further_page_and_changes_nothing() {
    let mut names: Vec<String> = (1..=2500u64).map(|i| key(obj(i))).collect();
    names.sort();
    let disk = MemDisk::new();
    let inv = Inventory::open(Arc::new(disk.clone()), Path::new("vol")).expect("open");
    inv.mark_evicted(obj(7), 70).expect("an old record");
    let before: (BTreeMap<ObjId, Entry>, bool) =
        (inv.entries().into_iter().collect(), inv.listed());
    assert_eq!(
        before.0,
        BTreeMap::from([(
            obj(7),
            Entry {
                size: 70,
                state: State::Evicted
            }
        )]),
        "state exists before the cancel"
    );
    let file = disk.read(INVENTORY_FILE);
    let stopped = Cell::new(false);
    let pages = Cell::new(0usize);
    let none = BTreeSet::new();
    let e = inv
        .rebuild_skipping(
            &none,
            &mut |after| -> Result<ListPage> {
                pages.set(pages.get() + 1);
                // The stop arrives while the first page is on the wire.
                stopped.set(true);
                Ok(page_of(&names, 1000, after))
            },
            &|_| false,
            &|| stopped.get(),
        )
        .expect_err("a stopped rebuild ends");
    assert_eq!(e.kind(), ErrorKind::Closed, "{e}");
    assert!(matches!(e, Error::Closed));
    assert_eq!(pages.get(), 1, "a page was asked for after the stop");
    assert_eq!(
        (
            inv.entries().into_iter().collect::<BTreeMap<_, _>>(),
            inv.listed(),
            disk.read(INVENTORY_FILE)
        ),
        (before.0, before.1, file),
        "a stopped rebuild persisted something"
    );
    assert!(!inv.listed() && inv.needs_rebuild());
}

#[test]
fn a_rebuild_that_is_not_stopped_lists_every_page() {
    let mut names: Vec<String> = (1..=2500u64).map(|i| key(obj(i))).collect();
    names.sort();
    let disk = MemDisk::new();
    let inv = Inventory::open(Arc::new(disk.clone()), Path::new("vol")).expect("open");
    let pages = Cell::new(0usize);
    let none = BTreeSet::new();
    let report = inv
        .rebuild_skipping(
            &none,
            &mut |after| -> Result<ListPage> {
                pages.set(pages.get() + 1);
                Ok(page_of(&names, 1000, after))
            },
            &|_| false,
            &|| false,
        )
        .expect("the control rebuild");
    assert_eq!(pages.get(), 3, "2500 names in pages of 1000");
    assert_eq!(report.kept, 2500);
    assert!(inv.listed());
}
