//! Two daemons (here eight) against one bucket: conditional-write races. The
//! rounds differ: each writer starts after a random delay, each handle adds a
//! random latency, the order the futures are polled in is shuffled, and the
//! tests assert over the whole run that the winner, the loser statuses and the
//! mid-race read all vary. All of it comes from a seed.

mod common;

use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use common::*;
use futures::future::join_all;
use lunix_s3fault::{Bucket, Calls, Fault, FaultyStore, Latency, OpKind, Preset};
use object_store::Error;

const ROUNDS: usize = 1000;

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }

    fn shuffled(&mut self, n: usize) -> Vec<usize> {
        let mut v: Vec<usize> = (0..n).collect();
        for i in (1..n).rev() {
            let j = usize::try_from(self.below(u64::try_from(i + 1).unwrap())).unwrap();
            v.swap(i, j);
        }
        v
    }
}

fn body(handle: usize, round: usize) -> Vec<u8> {
    // Unique to its writer and round, and long enough to tear.
    let mut v = format!("writer-{handle}-round-{round}-").into_bytes();
    v.resize(4096, b'a' + u8::try_from(handle).unwrap());
    v
}

fn handles(bucket: &Arc<Bucket>, n: usize, jitter: bool) -> Vec<Arc<FaultyStore>> {
    (0..n)
        .map(|i| {
            let h = bucket.handle(&format!("d{i}"));
            if jitter {
                h.script(
                    OpKind::Put,
                    "",
                    Calls::Every,
                    Fault::Latency(Latency::Uniform {
                        min: Duration::ZERO,
                        max: Duration::from_millis(3),
                    }),
                );
            }
            h
        })
        .collect()
}

#[derive(Default)]
struct Stats {
    winners: BTreeSet<usize>,
    read_old: usize,
    read_new: usize,
    status_409: usize,
    status_412: usize,
}

impl Stats {
    fn check(&self, what: &str) {
        assert!(
            self.winners.len() >= 6,
            "{what}: only {:?} ever won",
            self.winners
        );
        assert!(
            self.read_old > 0 && self.read_new > 0,
            "{what}: the mid-race read never varied"
        );
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn eight_way_create_one_winner_1000_rounds() {
    let bucket = Bucket::builder().seed(0xC0FFEE).build();
    let hs = handles(&bucket, 8, true);
    let reader = bucket.handle("reader");
    let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
    let mut stats = Stats::default();
    for round in 0..ROUNDS {
        let key = format!("commit/{round:05}");
        let order = rng.shuffled(8);
        let delays: Vec<u64> = (0..9).map(|_| rng.below(4000)).collect();
        let writes = order
            .iter()
            .map(|&i| {
                let (h, key, b, d) = (hs[i].clone(), key.clone(), body(i, round), delays[i]);
                async move {
                    tokio::time::sleep(Duration::from_micros(d)).await;
                    (i, create(&h, &key, &b).await)
                }
            })
            .collect::<Vec<_>>();
        let mid_read = {
            let (key, reader, d) = (key.clone(), reader.clone(), delays[8]);
            async move {
                tokio::time::sleep(Duration::from_micros(d)).await;
                read(&reader, &key).await
            }
        };
        let (results, seen) = futures::join!(join_all(writes), mid_read);
        let winners: Vec<usize> = results
            .iter()
            .filter(|(_, r)| r.is_ok())
            .map(|(i, _)| *i)
            .collect();
        assert_eq!(winners.len(), 1, "round {round}: exactly one winner");
        for (_, r) in results.iter().filter(|(_, r)| r.is_err()) {
            let e = r.as_ref().expect_err("a loser");
            assert!(
                matches!(e, Error::AlreadyExists { .. }),
                "round {round}: {e}"
            );
        }
        let want = body(winners[0], round);
        assert_eq!(
            stored(&bucket, &key).await.as_deref(),
            Some(&want[..]),
            "round {round}"
        );
        match seen {
            Ok(b) => {
                assert_eq!(b.as_ref(), &want[..], "round {round}: a torn read");
                stats.read_new += 1;
            }
            Err(Error::NotFound { .. }) => stats.read_old += 1,
            Err(e) => panic!("round {round}: {e}"),
        }
        stats.winners.insert(winners[0]);
    }
    stats.check("create");
    assert_total_order(&bucket).await;
}

async fn swap_rounds_paused(preset: Preset, rounds: usize) -> Stats {
    let bucket = Bucket::builder().preset(preset).seed(0xBEEF).build();
    let hs = handles(&bucket, 8, true);
    let reader = bucket.handle("reader");
    let mut rng = Rng(0xD1B5_4A32_D192_ED03);
    let mut stats = Stats::default();
    let mut etag = put(&hs[0], "authority/tip", &body(0, 0))
        .await
        .unwrap()
        .e_tag
        .expect("the store gives an etag");
    let mut last = body(0, 0);
    let mut bounds = Vec::new();
    for round in 1..=rounds {
        let first_n = bucket.counters().total();
        let order = rng.shuffled(8);
        let delays: Vec<u64> = (0..9).map(|_| rng.below(4000)).collect();
        let swaps = order
            .iter()
            .map(|&i| {
                let (h, b, etag, d) = (hs[i].clone(), body(i, round), etag.clone(), delays[i]);
                async move {
                    tokio::time::sleep(Duration::from_micros(d)).await;
                    (i, swap(&h, "authority/tip", &b, &etag).await)
                }
            })
            .collect::<Vec<_>>();
        let mid_read = {
            let (reader, d) = (reader.clone(), delays[8]);
            async move {
                tokio::time::sleep(Duration::from_micros(d)).await;
                read(&reader, "authority/tip").await
            }
        };
        let (results, seen) = futures::join!(join_all(swaps), mid_read);
        let winners: Vec<usize> = results
            .iter()
            .filter(|(_, r)| r.is_ok())
            .map(|(i, _)| *i)
            .collect();
        assert_eq!(winners.len(), 1, "round {round}: exactly one winner");
        let want = body(winners[0], round);
        assert_eq!(
            stored(&bucket, "authority/tip").await.as_deref(),
            Some(&want[..])
        );
        let seen = seen.expect("the tip exists");
        if seen.as_ref() == &want[..] {
            stats.read_new += 1;
        } else {
            assert_eq!(seen.as_ref(), &last[..], "round {round}: torn");
            stats.read_old += 1;
        }
        let mut statuses = Vec::new();
        for (i, r) in &results {
            if let Err(e) = r {
                let text = chain_text(e);
                let status = if text.contains("409") { 409 } else { 412 };
                assert!(
                    text.contains("409") || text.contains("412"),
                    "round {round}: {text}"
                );
                match status {
                    409 => stats.status_409 += 1,
                    _ => stats.status_412 += 1,
                }
                statuses.push((*i, status));
            }
        }
        bounds.push((first_n, bucket.counters().total(), winners[0], statuses));
        etag = results
            .iter()
            .find(|(_, r)| r.is_ok())
            .unwrap()
            .1
            .as_ref()
            .unwrap()
            .e_tag
            .clone()
            .unwrap();
        last = want;
        stats.winners.insert(winners[0]);
    }
    // The loser's status follows when it started relative to the landing: before
    // it, an overlapping swap (409 on AWS); after it, a plain stale one (412).
    let ops = bucket.ops();
    let mut after_checked = 0;
    for (first, end, winner, statuses) in bounds {
        let slice: Vec<_> = ops
            .iter()
            .filter(|r| r.n >= first && r.n < end && r.kind == OpKind::Put)
            .collect();
        let w = slice
            .iter()
            .find(|r| r.applied)
            .expect("the winner's record");
        assert_eq!(&*w.handle, format!("d{winner}"));
        let landed = w.t_applied.expect("a landing time");
        for (i, status) in statuses {
            let r = slice
                .iter()
                .find(|r| *r.handle == *format!("d{i}"))
                .expect("the loser's record");
            if r.t_start > landed {
                assert_eq!(status, 412, "{r} started after the landing at {landed:?}");
                after_checked += 1;
            } else if r.t_start < landed && preset == Preset::AwsLike {
                assert_eq!(status, 409, "{r} started before the landing at {landed:?}");
            }
        }
    }
    if preset == Preset::AwsLike {
        assert!(
            after_checked > 0,
            "no loser ever started after the winner landed"
        );
    }
    assert_total_order(&bucket).await;
    stats
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn eight_way_swap_one_winner_409s_awslike_1000_rounds() {
    let stats = swap_rounds_paused(Preset::AwsLike, ROUNDS).await;
    stats.check("awslike swap");
    assert!(
        stats.status_409 > 0 && stats.status_412 > 0,
        "both 409 and 412 losers occur: {} {}",
        stats.status_409,
        stats.status_412
    );
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn eight_way_swap_one_winner_412s_miniolike() {
    let stats = swap_rounds_paused(Preset::MinioLike, 200).await;
    assert_eq!(stats.status_409, 0, "MinIO never answers 409");
    assert!(stats.status_412 > 0);
    assert!(stats.winners.len() >= 6);
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn awslike_losers_are_already_exists_in_object_store_terms() {
    let bucket = Bucket::builder().preset(Preset::AwsLike).build();
    let hs = handles(&bucket, 8, false);
    let etag = put(&hs[0], "t", b"v0").await.unwrap().e_tag.unwrap();
    let results = join_all(hs.iter().enumerate().map(|(i, h)| {
        let etag = etag.clone();
        async move { swap(h, "t", format!("v{i}").as_bytes(), &etag).await }
    }))
    .await;
    let losers: Vec<_> = results.iter().filter_map(|r| r.as_ref().err()).collect();
    assert_eq!(losers.len(), 7);
    for e in losers {
        assert!(
            matches!(e, Error::AlreadyExists { .. }),
            "object_store types a 409 so: {e}"
        );
    }
}

/// Real parallelism: no virtual time, no latency, requests spawned on worker
/// threads. Whatever interleaving happens, the invariants hold.
async fn multi_thread_rounds(preset: Preset, create_race: bool) {
    let bucket = Bucket::builder().preset(preset).build();
    let hs = handles(&bucket, 8, false);
    let reader = bucket.handle("reader");
    let mut etag = put(&hs[0], "tip", &body(0, 0))
        .await
        .unwrap()
        .e_tag
        .unwrap();
    let mut last = body(0, 0);
    let mut winners = BTreeSet::new();
    for round in 1..=200 {
        let key = if create_race {
            format!("c/{round}")
        } else {
            "tip".to_string()
        };
        let tasks: Vec<_> = (0..8)
            .map(|i| {
                let (h, key, b, etag) = (hs[i].clone(), key.clone(), body(i, round), etag.clone());
                tokio::spawn(async move {
                    if create_race {
                        create(&h, &key, &b).await
                    } else {
                        swap(&h, &key, &b, &etag).await
                    }
                })
            })
            .collect();
        let reading = {
            let (reader, key) = (reader.clone(), key.clone());
            tokio::spawn(async move { read(&reader, &key).await })
        };
        let mut results = Vec::new();
        for t in tasks {
            results.push(t.await.unwrap());
        }
        let seen = reading.await.unwrap();
        let won: Vec<usize> = results
            .iter()
            .enumerate()
            .filter(|(_, r)| r.is_ok())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(won.len(), 1, "round {round}: exactly one winner");
        for r in results.iter().filter_map(|r| r.as_ref().err()) {
            let text = chain_text(r);
            if create_race {
                assert!(matches!(r, Error::AlreadyExists { .. }), "{text}");
            } else if preset == Preset::AwsLike {
                assert!(text.contains("409") || text.contains("412"), "{text}");
            } else {
                assert!(text.contains("412"), "{text}");
            }
        }
        let want = body(won[0], round);
        assert_eq!(stored(&bucket, &key).await.as_deref(), Some(&want[..]));
        match seen {
            Ok(b) => assert!(
                b.as_ref() == &want[..] || (!create_race && b.as_ref() == &last[..]),
                "round {round}: torn"
            ),
            Err(Error::NotFound { .. }) if create_race => {}
            Err(e) => panic!("round {round}: {e}"),
        }
        if !create_race {
            etag = results[won[0]].as_ref().unwrap().e_tag.clone().unwrap();
            last = want;
        }
        winners.insert(won[0]);
    }
    // Which writer wins is up to the scheduler here; the invariants are the test.
    assert!(!winners.is_empty());
    assert_total_order_with(&bucket, false).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eight_way_create_multi_thread_200_rounds() {
    multi_thread_rounds(Preset::MinioLike, true).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn eight_way_swap_awslike_multi_thread_200_rounds() {
    multi_thread_rounds(Preset::AwsLike, false).await;
}
