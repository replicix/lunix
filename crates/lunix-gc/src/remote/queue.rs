//! Keys and the table that maps a settled key back to its object (stage A to
//! stage C, design 5.1). Memory only: the condemned list is the record (R3).

use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use lunix_iface::gc::RemoteKey;
use lunix_iface::Result;

use crate::condemned::ObjectRef;

/// The bucket key of `obj`: `segments/<id>`, `map/<id>`, `index/<id>` or
/// `commits/<seq>`, 16 lowercase hex digits (the strict form `reap::keys`
/// accepts).
///
/// # Errors
/// `Invalid` when the name is not a valid remote key (cannot happen for these
/// forms; kept as an error, not a panic).
pub fn key_of(obj: ObjectRef) -> Result<RemoteKey> {
    let (dir, raw) = match obj {
        ObjectRef::Segment(id) => ("segments", id.raw()),
        ObjectRef::Pack(id) => ("map", id.raw()),
        ObjectRef::Run(id) => ("index", id.raw()),
        ObjectRef::Commit(seq) => ("commits", seq.0),
    };
    RemoteKey::new(format!("{dir}/{raw:016x}"))
}

/// The objects handed to the reaper and not yet drained.
#[derive(Debug, Default)]
pub(super) struct InFlight {
    by_key: Mutex<BTreeMap<RemoteKey, ObjectRef>>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    // A poisoned table is still a consistent map (no panic point inside).
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl InFlight {
    /// Records `key -> obj` before the key is submitted, so a result that
    /// settles at once can be mapped back.
    pub(super) fn add(&self, key: RemoteKey, obj: ObjectRef) {
        lock(&self.by_key).insert(key, obj);
    }

    /// Takes the object of a settled key.
    pub(super) fn take(&self, key: &RemoteKey) -> Option<ObjectRef> {
        lock(&self.by_key).remove(key)
    }

    /// Drops a key that was not accepted.
    pub(super) fn drop_key(&self, key: &RemoteKey) {
        lock(&self.by_key).remove(key);
    }

    /// The number of unsettled objects.
    pub(super) fn len(&self) -> usize {
        lock(&self.by_key).len()
    }
}

#[cfg(test)]
mod tests {
    use lunix_format::{CommitSeq, ObjId};

    use super::*;

    #[test]
    fn keys_are_the_strict_reaper_form() {
        let id = ObjId::new(1, 7).expect("id");
        assert_eq!(
            key_of(ObjectRef::Segment(id)).expect("key").as_str(),
            format!("segments/{:016x}", id.raw())
        );
        assert_eq!(
            key_of(ObjectRef::Pack(id)).expect("key").as_str(),
            format!("map/{:016x}", id.raw())
        );
        assert_eq!(
            key_of(ObjectRef::Run(id)).expect("key").as_str(),
            format!("index/{:016x}", id.raw())
        );
        assert_eq!(
            key_of(ObjectRef::Commit(CommitSeq(255)))
                .expect("key")
                .as_str(),
            "commits/00000000000000ff"
        );
    }

    #[test]
    fn a_settled_key_maps_back_once() {
        let t = InFlight::default();
        let obj = ObjectRef::Commit(CommitSeq(3));
        let key = key_of(obj).expect("key");
        t.add(key.clone(), obj);
        assert_eq!(t.len(), 1);
        assert_eq!(t.take(&key), Some(obj));
        assert_eq!(t.take(&key), None);
    }
}
