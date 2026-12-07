//! M7: the publisher keeps a rate-capped store busy (>= 80 % of its cap with
//! 16 MiB segments).

mod chain_common;
mod lease_common;
mod publish_common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use lunix_format::CryptoMode;
use lunix_s3::{Backend, BackendConfig};
use lunix_s3fault::{Calls, Fault, OpKind};
use lunix_sync::lease::MemLeaseOwn;
use publish_common::*;

const SEG: usize = 16 << 20;

#[test]
fn throughput_vs_goodput() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    // The default share limiter would cap the lane at 80 % by itself: off.
    let cfg = BackendConfig {
        upload_share: 1.0,
        ..chain_common::fast_config()
    };
    let handle = w.rig.env.bucket.handle("hp");
    let backend = Backend::from_store(
        "chain",
        chain_common::PREFIX,
        handle.clone(),
        w.rig.env.rt.handle().clone(),
        cfg,
    )
    .expect("backend")
    .for_volume(&chain_common::volume_uuid());
    w.host = lease_common::Host {
        name: "hp".to_owned(),
        backend,
        handle: handle.clone(),
        own: Arc::new(MemLeaseOwn::new()),
        audit: lease_common::TestAudit::default(),
    };
    let _ = w.attach_live();
    // The store accepts four 16 MiB segments per second (64 MiB/s).
    let cap_per_s = 4u32;
    handle.script(
        OpKind::Put,
        "segments/",
        Calls::Every,
        Fault::Throttle { rps: cap_per_s },
    );
    let n = 24u64;
    let t0 = Instant::now();
    let mut last = 0;
    for _ in 0..n {
        last = w
            .feed(Feed {
                segs: 1,
                packs: 0,
                new_run: false,
                admit: 1,
                seg_bytes: SEG,
            })
            .0;
    }
    w.wait_published(last);
    let secs = t0.elapsed().as_secs_f64();
    let goodput = (n as f64) / secs;
    assert!(
        goodput >= 0.8 * f64::from(cap_per_s),
        "{goodput:.2} segments/s of {cap_per_s} ({secs:.1} s)"
    );
    let _ = Duration::ZERO;
}
