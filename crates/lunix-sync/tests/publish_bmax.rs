//! M7: the unsynced figures and `B_max`: growth under an outage, the stall,
//! the paced band, resumption.

mod chain_common;
mod lease_common;
mod publish_common;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use lunix_format::CryptoMode;
use lunix_iface::space::PressureLevel;
use lunix_s3fault::{Calls, Fault, Latency, OpKind, PartitionMode};
use publish_common::*;

const MIB: u64 = 1 << 20;

#[test]
fn s3_down_unsynced_grows_then_throttles_at_bmax() {
    for mode in [CryptoMode::Integrity, CryptoMode::Encrypted] {
        let mut w = World::new(mode, 16_384);
        w.unsynced_max = 64 * MIB;
        let _ = w.attach_live();
        let p = w.publisher().pressure();
        let h = &w.host.handle;
        let now = h.now();
        h.partition(now, now + Duration::from_secs(3600), PartitionMode::Before);
        let (cut, unit) = (8 * MIB, MIB);
        let mut max_unsynced = 0u64;
        let mut stalled = false;
        let mut cuts = 0;
        for i in 0..200u64 {
            if p.level() == PressureLevel::Stalled {
                stalled = true;
                break;
            }
            w.adm.0.fetch_add(unit, Ordering::SeqCst);
            max_unsynced = max_unsynced.max(p.unsynced_bytes());
            if (i + 1) % (cut / unit) == 0 {
                w.feed(Feed {
                    admit: 0,
                    ..Feed::default()
                });
                cuts += 1;
            }
        }
        assert!(stalled, "{mode:?}: the gate reaches B_max");
        assert!(cuts >= 7);
        let bound = 64 * MIB + cut + MIB;
        assert!(
            p.unsynced_bytes() <= bound && max_unsynced <= bound,
            "{mode:?}: {max_unsynced} > {bound}"
        );
        assert_eq!(p.unsynced_max(), 64 * MIB);
        // Heal: it drains in order and the stall ends with the first success.
        h.heal();
        let healed = Instant::now();
        let mut resumed: Option<Duration> = None;
        let start = Instant::now();
        let last = w.eng.local_tip();
        while !w
            .publisher()
            .status()
            .authority_tip
            .is_some_and(|t| t.0 >= last)
        {
            if resumed.is_none() && p.level() != PressureLevel::Stalled {
                resumed = Some(healed.elapsed());
            }
            assert!(start.elapsed() < Duration::from_secs(60), "drain");
            std::thread::sleep(Duration::from_millis(2));
        }
        w.assert_chains_equal();
        assert_eq!(p.unsynced_bytes(), 0);
        // Level-triggered: the stall ends the moment the first success has
        // brought the figure under B_max (no latch, no timer).
        let resumed = resumed.unwrap_or_else(|| healed.elapsed());
        assert_eq!(p.level(), PressureLevel::Clear);
        assert!(
            resumed < Duration::from_secs(30),
            "{mode:?}: resumed after {resumed:?}"
        );
        let _ = Calls::Every;
    }
}

#[test]
fn bmax_paced_band_rate() {
    let mut w = World::new(CryptoMode::Integrity, 16_384);
    w.manual_time = true;
    w.pump = Some(Pump::realtime(w.rig.clock.clone()));
    w.unsynced_max = 32 * MIB;
    let _ = w.attach_live();
    // The bucket drains at about 1 MiB per 35 ms (latency per object PUT).
    w.host.handle.script(
        OpKind::Put,
        "",
        Calls::Every,
        Fault::Latency(Latency::Fixed(Duration::from_millis(30))),
    );
    let p = w.publisher().pressure();
    let unit = 64 * 1024u64;
    let cut = MIB;
    let (mut writes, mut in_band_since) = (0u64, None::<(Instant, u64, u64)>);
    let t0 = Instant::now();
    let mut result = None;
    while t0.elapsed() < Duration::from_secs(40) {
        match p.level() {
            PressureLevel::Stalled => std::thread::sleep(Duration::from_millis(1)),
            lvl => {
                if lvl == PressureLevel::Paced {
                    if in_band_since.is_none() {
                        in_band_since = Some((
                            Instant::now(),
                            w.adm.0.load(Ordering::SeqCst),
                            w.adm.0.load(Ordering::SeqCst) - p.unsynced_bytes(),
                        ));
                    }
                    if let Some(rate) = p.drain_rate() {
                        let d = Duration::from_secs_f64(unit as f64 / rate as f64);
                        std::thread::sleep(d);
                    }
                    if let Some((t, a0, pub0)) = in_band_since {
                        if t.elapsed() > Duration::from_secs(4) {
                            let secs = t.elapsed().as_secs_f64();
                            let a1 = w.adm.0.load(Ordering::SeqCst);
                            let pub1 = a1 - p.unsynced_bytes();
                            result = Some(((a1 - a0) as f64 / secs, (pub1 - pub0) as f64 / secs));
                            break;
                        }
                    }
                }
                w.adm.0.fetch_add(unit, Ordering::SeqCst);
                writes += 1;
                if writes % (cut / unit) == 0 {
                    w.feed(Feed {
                        admit: 0,
                        ..Feed::default()
                    });
                }
            }
        }
    }
    let (admitted_rate, drained_rate) = result.expect("the band was entered and measured");
    let ratio = admitted_rate / drained_rate;
    assert!(
        (0.8..=1.2).contains(&ratio),
        "admitted {admitted_rate:.0} B/s vs drained {drained_rate:.0} B/s"
    );
}
