//! Error strings of every fault kind hold nothing credential-like.

mod common;

use common::*;
use futures::TryStreamExt;
use lunix_s3fault::{s3_error, Bucket, Calls, Fault, Select};
use object_store::{ObjectStore, ObjectStoreExt, PutMode};

/// Markers of an actual credential or a signed request. `object_store` words
/// its 401 as "lacked valid authentication credentials", so the bare word is not
/// a leak; what matters is a key, a secret, a token or a signature value.
const FORBIDDEN: &[&str] = &[
    "secret",
    "password",
    "passwd",
    "token",
    "bearer",
    "api-key",
    "apikey",
    "access_key",
    "access-key",
    "session_key",
    "x-amz-",
    "authorization",
    "signature",
    "credential=",
    "credential:",
];

fn clean(what: &str, text: &str) {
    let lower = text.to_ascii_lowercase();
    for bad in FORBIDDEN {
        assert!(!lower.contains(bad), "{what}: {text:?} contains {bad:?}");
    }
    // An AWS access key id: AKIA or ASIA and 16 more upper-case letters or digits.
    let bytes = text.as_bytes();
    for (i, w) in bytes.windows(4).enumerate() {
        if w == b"AKIA" || w == b"ASIA" {
            let tail = &bytes[i + 4..];
            assert!(
                !(tail.len() >= 16
                    && tail[..16]
                        .iter()
                        .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())),
                "{what}: {text:?} holds an access key id"
            );
        }
    }
}

#[tokio::test(flavor = "current_thread", start_paused = true)]
async fn no_error_string_holds_a_credential_like_substring() {
    let faults = [
        Fault::Status(409),
        Fault::Status(412),
        Fault::Status(500),
        Fault::Status(503),
        Fault::Status(403),
        Fault::Status(404),
        Fault::Status(501),
        Fault::Bodiless(403),
        Fault::Bodiless(404),
        Fault::Timeout,
        Fault::AppliedThen(500),
        Fault::AppliedThenTimeout,
        Fault::Reject412OnRetry,
        Fault::Throttle { rps: 0 },
    ];
    let mut seen = 0;
    for fault in faults {
        let bucket = Bucket::new();
        let a = bucket.handle("a");
        put(&a, "obj", b"x").await.unwrap();
        a.script(Select::Any, "", Calls::Every, fault);
        let mut errors: Vec<object_store::Error> = Vec::new();
        errors.extend(put(&a, "obj", b"y").await.err());
        errors.extend(create(&a, "obj", b"y").await.err());
        errors.extend(swap(&a, "obj", b"y", "1").await.err());
        errors.extend(a.get(&path("obj")).await.err());
        errors.extend(a.get_range(&path("obj"), 0..1).await.err());
        errors.extend(a.head(&path("obj")).await.err());
        errors.extend(a.delete(&path("obj")).await.err());
        errors.extend(a.list(None).try_collect::<Vec<_>>().await.err());
        errors.extend(a.copy(&path("obj"), &path("o2")).await.err());
        errors.extend(
            a.begin_multipart(&path("m"), Default::default())
                .await
                .err(),
        );
        for e in &errors {
            clean(&format!("{fault:?}"), &chain_text(e));
            clean(&format!("{fault:?} (debug)"), &format!("{e:?}"));
            seen += 1;
        }
    }
    assert!(seen > 100, "the check must look at many errors: {seen}");
    for status in [304, 401, 403, 404, 409, 412, 429, 500, 503] {
        for mode in [PutMode::Create, PutMode::Overwrite] {
            clean(
                "s3_error",
                &chain_text(&s3_error("some/key", status, &mode)),
            );
        }
    }
}
