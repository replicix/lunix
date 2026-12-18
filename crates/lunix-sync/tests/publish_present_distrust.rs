//! Final review S1: an object whose DELETE was (or may have been) sent and that
//! a FULL names again is re-PUT before that FULL, and a distrusted object with
//! no local file stops the publisher instead of being named.

mod chain_common;
mod lease_common;
mod publish_common;

use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lunix_format::{CryptoMode, Epoch};
use lunix_gc::condemned::{CondemnedEntry, CondemnedList};
use lunix_gc::ObjectRef;
use lunix_iface::gc::DeleteFence;
use lunix_iface::store::{CondemnedState, GcStateStore};
use lunix_sync::publish::{Distrusted, Drained, ObjRef, PublishState};
use lunix_testkit::MemStore;
use publish_common::*;

/// The probe of the tests: the objects the test names.
#[derive(Default)]
struct Flags(Mutex<HashSet<ObjRef>>);

impl Flags {
    fn set(&self, o: ObjRef, on: bool) {
        let mut g = self.0.lock().expect("flags");
        if on {
            g.insert(o);
        } else {
            g.remove(&o);
        }
    }
}

impl Distrusted for Flags {
    fn distrusted(&self, objs: &[ObjRef]) -> HashSet<ObjRef> {
        let g = self.0.lock().expect("flags");
        objs.iter().copied().filter(|o| g.contains(o)).collect()
    }
}

/// A world whose base FULL 5 is on the bucket with its objects (a first life
/// that crashed), reopened with the probe installed. Returns the probe and the
/// base FULL's run. Not begun yet.
fn opened(w: &mut World) -> (Arc<Flags>, ObjRef) {
    // F5 names the run F4 created.
    w.feed_as(1, Feed::default(), false);
    w.feed_as(1, Feed::default(), false);
    w.open();
    w.begin(3).expect("begin");
    assert_eq!(w.drain(5).expect("drain"), Drained::Done);
    w.wait_published(5);
    w.crash();

    w.open();
    let flags = Arc::new(Flags::default());
    w.publisher()
        .set_distrusted(flags.clone())
        .expect("the probe is installed while idle");
    let run = *w.manifest.lock().expect("manifest").first().expect("a run");
    let obj = ObjRef::IndexRun(run);
    assert!(w.objs.contains(obj), "the run is local");
    (flags, obj)
}

fn delete_on_bucket(w: &World, obj: ObjRef) {
    let key = w
        .rig
        .env
        .backend
        .volume_key(&obj.key().expect("key"))
        .expect("volume key");
    assert!(w.bucket_keys().contains(&obj.key().expect("key")));
    let fence = DeleteFence {
        epoch: Epoch(0),
        valid_until: Duration::from_secs(1 << 40),
    };
    w.rig.env.backend.delete(&key, &fence).expect("delete");
    assert!(!w.bucket_keys().contains(&obj.key().expect("key")));
}

fn go_live(w: &World) {
    let k = w.bucket_tip();
    w.begin(k).expect("begin");
    assert_eq!(w.drain(k).expect("drain"), Drained::Done);
    drop(w.go_live());
}

/// The base FULL names the run, the run's DELETE landed (and the object stays
/// referenced), and the next FULL names it again: it is PUT before that FULL.
#[test]
fn a_distrusted_object_in_the_base_full_is_re_put_before_the_next_full() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let (flags, obj) = opened(&mut w);
    delete_on_bucket(&w, obj);
    flags.set(obj, true);
    let pre = w.bucket_keys();
    go_live(&w);

    let full = w.feed(Feed {
        new_run: false,
        ..Feed::default()
    });
    w.wait_published(full.0);
    let key = obj.key().expect("key");
    assert!(w.names(full.0).contains(&key), "the FULL names the run");
    assert!(
        w.bucket_keys().contains(&key),
        "the run is back on the bucket"
    );
    w.assert_chains_equal();
    // The re-PUT precedes the FULL that names it (the key is not in `pre`).
    w.check_order_n(&pre, 1);
}

/// A distrusted object whose local file is gone stops the publisher, loudly:
/// the FULL naming it is never sent.
#[test]
fn a_distrusted_object_with_no_local_file_stops_the_publisher() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let (flags, obj) = opened(&mut w);
    flags.set(obj, true);
    assert!(w.objs.remove(obj));
    go_live(&w);

    let full = w.feed(Feed {
        new_run: false,
        ..Feed::default()
    });
    w.wait_state("stopped on the missing run", |s| {
        matches!(s, PublishState::Stopped(r) if format!("{r:?}").contains("LocalObjectMissing"))
    });
    assert!(
        w.rig.env.stored(full.0).is_none(),
        "the FULL naming the absent object was not published"
    );
}

/// The publication of a FULL does not vouch for an object that is distrusted
/// when it is published: once the distrust is over (the mark cleared because
/// the bucket copy is gone), a later FULL naming it PUTs it again.
#[test]
fn a_full_does_not_keep_an_object_present_that_is_distrusted_at_its_publication() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let (flags, obj) = opened(&mut w);
    go_live(&w);

    // The probe turns on inside the first FULL's account step, which is the
    // step that prunes the present set (after the hint, before the tip rises).
    let armed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    {
        let (flags, armed) = (flags.clone(), armed.clone());
        w.points.probe(Arc::new(move |name| {
            if name == "sync.account.after_hint" && armed.load(std::sync::atomic::Ordering::SeqCst)
            {
                flags.set(obj, true);
            }
        }));
    }
    armed.store(true, std::sync::atomic::Ordering::SeqCst);
    let a = w.feed(Feed {
        new_run: false,
        ..Feed::default()
    });
    w.wait_published(a.0);
    armed.store(false, std::sync::atomic::Ordering::SeqCst);
    assert!(
        !flags.distrusted(&[obj]).is_empty(),
        "the probe was on at the publication"
    );

    // The distrust ends and the bucket copy is gone: the next FULL names it.
    flags.set(obj, false);
    delete_on_bucket(&w, obj);
    let b = w.feed(Feed {
        new_run: false,
        ..Feed::default()
    });
    w.wait_published(b.0);
    let key = obj.key().expect("key");
    assert!(w.names(b.0).contains(&key));
    assert!(w.bucket_keys().contains(&key), "the run was PUT again");
}

/// Review S5: an entry that names no object asks the probe nothing (the real
/// probe reads the condemned list on every call).
struct Counting {
    calls: std::sync::atomic::AtomicUsize,
    empty: std::sync::atomic::AtomicUsize,
}

impl Distrusted for Counting {
    fn distrusted(&self, objs: &[ObjRef]) -> HashSet<ObjRef> {
        use std::sync::atomic::Ordering::SeqCst;
        self.calls.fetch_add(1, SeqCst);
        if objs.is_empty() {
            self.empty.fetch_add(1, SeqCst);
        }
        HashSet::new()
    }
}

#[test]
fn an_entry_with_no_objects_does_not_call_the_probe() {
    use std::sync::atomic::Ordering::SeqCst;
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let (_flags, _obj) = opened(&mut w);
    let probe = Arc::new(Counting {
        calls: Default::default(),
        empty: Default::default(),
    });
    w.publisher()
        .set_distrusted(probe.clone())
        .expect("the probe is installed while idle");
    go_live(&w);
    let with = w.feed(Feed::default());
    w.wait_published(with.0);
    assert!(probe.calls.load(SeqCst) > 0, "an entry with objects asks");
    let none = w.feed(Feed {
        segs: 0,
        packs: 0,
        new_run: false,
        ..Feed::default()
    });
    w.wait_published(none.0);
    assert_eq!(
        probe.empty.load(SeqCst),
        0,
        "no call with an empty object list"
    );
}

/// The daemon's probe, over the volume's stored condemned list: an object the
/// collector listed is distrusted (the same read as `TierDistrust` in
/// `lunixd`, over the same record).
struct ListProbe(MemStore);

impl Distrusted for ListProbe {
    fn distrusted(&self, objs: &[ObjRef]) -> HashSet<ObjRef> {
        let listed: HashSet<ObjectRef> = match self.0.condemned_state().expect("state") {
            CondemnedState::List(file) => CondemnedList::from_file(&file)
                .expect("a decodable list")
                .entries
                .keys()
                .copied()
                .collect(),
            CondemnedState::Absent => HashSet::new(),
            CondemnedState::Invalid => panic!("the list the test wrote is not invalid"),
        };
        objs.iter()
            .copied()
            .filter(|o| match o {
                ObjRef::IndexRun(r) => listed.contains(&ObjectRef::Run(*r)),
                ObjRef::Segment(s) => listed.contains(&ObjectRef::Segment(*s)),
                ObjRef::MapPack(p) => listed.contains(&ObjectRef::Pack(*p)),
                ObjRef::Evidence(_) => false,
            })
            .collect()
    }
}

fn store_list(store: &MemStore, objs: &[ObjectRef]) {
    let mut list = CondemnedList::default();
    for o in objs {
        list.entries.insert(
            *o,
            CondemnedEntry {
                condemned_at: lunix_format::TimeMs(1),
                bytes: 1,
            },
        );
    }
    store
        .store_condemned(&list.to_file().expect("encodes"))
        .expect("the list is stored");
}

/// S2 of the final reviews: the distrust follows the collector's record. The
/// collector found the run referenced after its DELETE landed (the integrity
/// event): the entry stays on the stored list, and the next FULL that names the
/// run PUTs it first. When the collector's repair ends the entry (it unlists),
/// the object is no longer distrusted.
#[test]
fn distrust_follows_a_collector_integrity_event() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    let (_flags, obj) = opened(&mut w);
    let ObjRef::IndexRun(run) = obj else {
        panic!("the base FULL's object is a run");
    };
    let probe = Arc::new(ListProbe(w.store.clone()));
    w.publisher()
        .set_distrusted(probe.clone())
        .expect("the probe is installed while idle");
    assert!(
        probe.distrusted(&[obj]).is_empty(),
        "nothing is listed: nothing is distrusted"
    );
    // The collector's record after the event: the entry stays listed, and the
    // DELETE had landed.
    store_list(&w.store, &[ObjectRef::Run(run)]);
    delete_on_bucket(&w, obj);
    assert_eq!(probe.distrusted(&[obj]), HashSet::from([obj]));
    let pre = w.bucket_keys();
    go_live(&w);

    let full = w.feed(Feed {
        new_run: false,
        ..Feed::default()
    });
    w.wait_published(full.0);
    let key = obj.key().expect("key");
    assert!(w.names(full.0).contains(&key), "the FULL names the run");
    assert!(
        w.bucket_keys().contains(&key),
        "the listed run was put back before the FULL named it"
    );
    w.assert_chains_equal();
    w.check_order_n(&pre, 1);

    // The repair is over: the collector unlists, and the distrust ends.
    store_list(&w.store, &[]);
    assert!(probe.distrusted(&[obj]).is_empty());
}
