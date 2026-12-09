//! `size()` is local only and `remote_size()` is the inventory's hint
//! (F10, Q4): GC reads `size()` as bytes a delete frees on this disk.

mod miss_common;

use lunix_cache::inventory::State;
use lunix_format::segment::ContainerKind;
use lunix_iface::store::SegmentStore;
use miss_common::real::{build, cells, obj};
use miss_common::tier::{Bed, Opts};

#[test]
fn size_is_local_only_and_remote_size_is_the_hint() {
    for f in cells() {
        let bed = Bed::sync(&f, Opts::default());
        let local = build(&f, ContainerKind::Segment, obj(1), 1, 2);
        bed.install_local(&local);
        let len = u64::try_from(local.object.len()).expect("len");
        let inv = bed.tier.inventory().expect("inventory");
        inv.mark_evicted(obj(2), 4321).expect("evicted");
        inv.mark_remote(obj(3), 999).expect("remote");

        // A local segment: its file's size, and no inventory record.
        assert_eq!(bed.tier.size(local.id).expect("local"), Some(len), "{f:?}");
        assert_eq!(bed.tier.remote_size(local.id), None, "{f:?}");

        // Evicted and remote-only segments occupy no local bytes.
        for id in [obj(2), obj(3)] {
            assert_eq!(bed.tier.size(id).expect("size"), None, "{f:?} {id}");
        }
        assert_eq!(bed.tier.remote_size(obj(2)), Some(4321), "{f:?}");
        assert_eq!(bed.tier.remote_size(obj(3)), Some(999), "{f:?}");
        assert_eq!(inv.get(obj(2)).map(|e| e.state), Some(State::Evicted));

        // Unknown everywhere.
        assert_eq!(bed.tier.size(obj(9)).expect("unknown"), None);
        assert_eq!(bed.tier.remote_size(obj(9)), None);

        // `list` still names everything, with the inventory's sizes.
        let listed: Vec<(u64, u64)> = bed
            .tier
            .list_local()
            .expect("list_local")
            .iter()
            .map(|s| (s.seg.raw(), s.size_bytes))
            .collect();
        assert_eq!(listed, [(local.id.raw(), len)], "{f:?}");
        assert!(
            bed.bucket.ops().is_empty(),
            "{f:?}: a size asked the bucket"
        );
    }
}
