//! M7: the unsynced figures and `B_max`: growth under an outage, the stall,
//! the paced band, resumption.

mod chain_common;
mod lease_common;
mod publish_common;

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use lunix_format::CryptoMode;
use lunix_iface::clock::Clock;
use lunix_iface::space::PressureLevel;
use lunix_s3fault::{Calls, Fault, Latency, OpKind, PartitionMode};
use publish_common::*;

const MIB: u64 = 1 << 20;

/// The publisher's side of `B_max` (plan G2): its figures follow the
/// admitted bytes exactly while nothing is published, `level()` changes at
/// 3/4 and at the cap, and the stall ends with the first success on virtual
/// time. The bound "unsynced <= `B_max` + one cut + 1 MiB" belongs to the gate
/// that holds writes at `Stalled` (M8, `bmax_throttle_end_to_end`): the writer
/// here deliberately ignores the level.
#[test]
fn s3_down_unsynced_grows_then_throttles_at_bmax() {
    for mode in [CryptoMode::Integrity, CryptoMode::Encrypted] {
        let mut w = World::new(mode, 16_384);
        w.unsynced_max = 64 * MIB;
        w.manual_time = true;
        w.pump = Some(Pump::realtime(w.rig.clock.clone()));
        let pre = w.bucket_keys();
        let _ = w.attach_live();
        w.wait_published(4); // the EPOCH is confirmed
        let p = w.publisher().pressure();
        let h = &w.host.handle;
        let now = h.now();
        h.partition(now, now + Duration::from_secs(3600), PartitionMode::Before);
        let cut = 8 * MIB;
        let mut cuts = 0u64;
        for i in 1..=70u64 {
            w.adm.0.fetch_add(MIB, Ordering::SeqCst);
            assert_eq!(
                p.unsynced_bytes(),
                i * MIB,
                "{mode:?}: nothing is published, all of it is unsynced"
            );
            let want = if i * MIB >= 64 * MIB {
                PressureLevel::Stalled
            } else if i * MIB >= 48 * MIB {
                PressureLevel::Paced
            } else {
                PressureLevel::Clear
            };
            assert_eq!(p.level(), want, "{mode:?}: level at {i} MiB");
            if (i * MIB).is_multiple_of(cut) {
                w.feed(Feed {
                    admit: 0,
                    ..Feed::default()
                });
                cuts += 1;
            }
        }
        assert_eq!(p.unsynced_max(), 64 * MIB);
        assert!(
            w.publisher()
                .status()
                .authority_tip
                .is_some_and(|t| t.0 == 4),
            "nothing was published"
        );
        // Heal: it drains in order; the stall ends with the first success.
        h.heal();
        let last = w.eng.local_tip();
        let start = Instant::now();
        let mut first: Option<Duration> = None;
        let mut resumed: Option<Duration> = None;
        while !w
            .publisher()
            .status()
            .authority_tip
            .is_some_and(|t| t.0 >= last)
        {
            let tip = w.publisher().status().authority_tip.map_or(0, |t| t.0);
            if first.is_none() && tip > 4 {
                first = Some(w.rig.clock.monotonic());
            }
            if let (Some(f), None) = (first, resumed) {
                if p.level() != PressureLevel::Stalled {
                    resumed = Some(w.rig.clock.monotonic().saturating_sub(f));
                }
            }
            assert!(start.elapsed() < Duration::from_secs(60), "drain");
            std::thread::yield_now();
        }
        let resumed = resumed.unwrap_or(Duration::ZERO);
        assert!(
            resumed <= Duration::from_secs(1),
            "{mode:?}: writes resumed {resumed:?} (virtual) after the first success"
        );
        w.assert_chains_equal();
        w.check_order_n(&pre, usize::try_from(cuts).expect("small"));
        assert_eq!(cuts, 8);
        assert_eq!(
            p.unsynced_bytes(),
            6 * MIB,
            "the writes after the last cut stay unsynced"
        );
        assert_eq!(p.level(), PressureLevel::Clear);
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
