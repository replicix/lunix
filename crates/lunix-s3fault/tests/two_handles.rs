//! Two daemons (here eight) against one bucket: conditional-write races.

mod common;

use common::*;
use futures::future::join_all;
use lunix_s3fault::{Bucket, FaultyStore, Preset};
use object_store::Error;
use std::sync::Arc;

const ROUNDS: usize = 1000;

fn body(handle: usize, round: usize) -> Vec<u8> {
    // Unique to its writer and round, and long enough to tear.
    let mut v = format!("writer-{handle}-round-{round}-").into_bytes();
    v.resize(4096, b'a' + u8::try_from(handle).unwrap());
    v
}

fn handles(bucket: &Arc<Bucket>, n: usize) -> Vec<Arc<FaultyStore>> {
    (0..n).map(|i| bucket.handle(&format!("d{i}"))).collect()
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn eight_way_create_one_winner_1000_rounds() {
    let bucket = Bucket::new();
    let hs = handles(&bucket, 8);
    let reader = bucket.handle("reader");
    for round in 0..ROUNDS {
        let key = format!("commit/{round:05}");
        let writes = hs
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let (key, b) = (key.clone(), body(i, round));
                async move { create(h, &key, &b).await }
            })
            .collect::<Vec<_>>();
        let mid_read = {
            let key = key.clone();
            let reader = reader.clone();
            async move { read(&reader, &key).await }
        };
        let (results, seen) = futures::join!(join_all(writes), mid_read);
        let winners: Vec<usize> = results
            .iter()
            .enumerate()
            .filter(|(_, r)| r.is_ok())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(winners.len(), 1, "round {round}: exactly one winner");
        for (i, r) in results.iter().enumerate() {
            if i != winners[0] {
                let e = r.as_ref().expect_err("a loser");
                assert!(
                    matches!(e, Error::AlreadyExists { .. }),
                    "round {round}: {e}"
                );
            }
        }
        let want = body(winners[0], round);
        assert_eq!(
            stored(&bucket, &key).await.as_deref(),
            Some(&want[..]),
            "round {round}"
        );
        match seen {
            Ok(b) => assert_eq!(b.as_ref(), &want[..], "round {round}: a torn read"),
            Err(Error::NotFound { .. }) => {}
            Err(e) => panic!("round {round}: {e}"),
        }
    }
    assert_total_order(&bucket).await;
}

async fn swap_rounds(preset: Preset, rounds: usize, loser_status: &str) {
    let bucket = Bucket::builder().preset(preset).build();
    let hs = handles(&bucket, 8);
    let reader = bucket.handle("reader");
    let mut etag = put(&hs[0], "authority/tip", &body(0, 0))
        .await
        .unwrap()
        .e_tag
        .expect("the store gives an etag");
    let mut last = body(0, 0);
    for round in 1..=rounds {
        let swaps = hs
            .iter()
            .enumerate()
            .map(|(i, h)| {
                let (b, etag) = (body(i, round), etag.clone());
                async move { swap(h, "authority/tip", &b, &etag).await }
            })
            .collect::<Vec<_>>();
        let mid_read = {
            let reader = reader.clone();
            async move { read(&reader, "authority/tip").await }
        };
        let (results, seen) = futures::join!(join_all(swaps), mid_read);
        let winners: Vec<usize> = results
            .iter()
            .enumerate()
            .filter(|(_, r)| r.is_ok())
            .map(|(i, _)| i)
            .collect();
        assert_eq!(winners.len(), 1, "round {round}: exactly one winner");
        for (i, r) in results.iter().enumerate() {
            if i != winners[0] {
                let e = r.as_ref().expect_err("a loser");
                assert!(
                    chain_text(e).contains(loser_status),
                    "round {round}: {}",
                    chain_text(e)
                );
            }
        }
        let want = body(winners[0], round);
        assert_eq!(
            stored(&bucket, "authority/tip").await.as_deref(),
            Some(&want[..])
        );
        // No torn read: the reader saw the old object or the winner's, whole.
        let seen = seen.expect("the tip exists");
        assert!(
            seen.as_ref() == &last[..] || seen.as_ref() == &want[..],
            "round {round}: torn"
        );
        etag = results[winners[0]].as_ref().unwrap().e_tag.clone().unwrap();
        last = want;
    }
    assert_total_order(&bucket).await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn eight_way_swap_one_winner_409s_awslike_1000_rounds() {
    swap_rounds(Preset::AwsLike, ROUNDS, "409").await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn eight_way_swap_one_winner_412s_miniolike() {
    swap_rounds(Preset::MinioLike, 200, "412").await;
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn awslike_losers_are_all_409_and_the_variant_is_already_exists() {
    let bucket = Bucket::builder().preset(Preset::AwsLike).build();
    let hs = handles(&bucket, 8);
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
