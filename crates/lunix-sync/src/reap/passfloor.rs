//! The pass floor (G12, FZ5; design 6).
//!
//! A new owner, or an import, has an empty local `gc/` while an earlier owner's
//! `gc/<pass>` objects are in the bucket. The collector numbers its passes
//! above the highest local object, and the publisher uploads evidence
//! create-only: a pass number the bucket already holds would collide and the
//! evidence would be lost. [`seed`] reads the highest pass the bucket holds
//! (one LIST of `gc/`) and gives it to the store before the first pass. The
//! daemon wiring (M16) calls it at attach.

use lunix_iface::store::GcStateStore;
use lunix_iface::Result;
use lunix_s3::Backend;

use crate::publish::bucket_gc_high;

/// Seeds `store`'s pass floor from the bucket; returns the highest pass the
/// bucket holds (0 for none). On a LIST error nothing is seeded and the error
/// is returned: the first pass must not run on a guess.
///
/// # Errors
/// The client's error for any page of the LIST.
pub fn seed(backend: &Backend, store: &dyn GcStateStore) -> Result<u64> {
    let high = bucket_gc_high(backend)?;
    store.seed_pass_floor(high);
    Ok(high)
}
