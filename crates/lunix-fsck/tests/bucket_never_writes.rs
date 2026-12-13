//! `fsck_never_writes`: the bucket check never writes to the bucket (the op
//! log of its handle shows no mutation and no multipart request, asserted in
//! every bucket test by `BucketFix::check`) and never writes to a local volume
//! directory it was given (the tree is byte for byte the same). The sources of
//! the bucket check name no write call.

#[path = "common/bucketfix.rs"]
mod bucketfix;
mod common;

use std::collections::BTreeMap;
use std::path::Path;

use bucketfix::BucketFix;
use common::*;
use lunix_format::CryptoMode;

fn tree(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fn walk(base: &Path, dir: &Path, out: &mut BTreeMap<String, Vec<u8>>) {
        for e in std::fs::read_dir(dir).expect("read_dir").flatten() {
            let p = e.path();
            if p.is_dir() {
                walk(base, &p, out);
            } else {
                let rel = p
                    .strip_prefix(base)
                    .expect("under base")
                    .to_string_lossy()
                    .into_owned();
                out.insert(rel, std::fs::read(&p).expect("read"));
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

#[test]
fn fsck_never_writes() {
    for mode in ALL_MODES {
        let f = BucketFix::dead(&Spec::new(mode, 16 * 1024));
        // A local copy of the volume gives the floor, max_epoch and the
        // condemned list; it must come out untouched.
        let before = tree(&f.built.dir);
        assert!(before.len() > 10, "a real tree");
        let mut o = f.deep();
        o.read_local(&f.built.dir).expect("local state");
        assert!(o.floor.is_some(), "the local copy has a floor");
        let r = f.check(&o);
        assert_eq!(r.exit_code(), 0, "{}", r.render_text());
        assert!(!r.has(lunix_fsck::code::NO_FLOOR), "the floor was used");
        assert_eq!(tree(&f.built.dir), before, "the local volume changed");
        // The bucket: the same objects, byte for byte.
        let img = f.rt.block_on(f.bucket.image()).expect("image");
        let again = f.check(&o);
        assert_eq!(again.exit_code(), 0);
        let img2 = f.rt.block_on(f.bucket.image()).expect("image");
        let a: Vec<_> = img
            .objects()
            .map(|(k, v)| (k.to_owned(), v.clone()))
            .collect();
        let b: Vec<_> = img2
            .objects()
            .map(|(k, v)| (k.to_owned(), v.clone()))
            .collect();
        assert!(!a.is_empty());
        assert_eq!(a, b, "the bucket changed");
    }
}

#[test]
fn the_sources_of_the_bucket_check_name_no_write_call() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    let mut files = vec![root.join("bucket.rs"), root.join("remote.rs")];
    for e in std::fs::read_dir(root.join("bucket"))
        .expect("bucket dir")
        .flatten()
    {
        files.push(e.path());
    }
    assert!(files.len() >= 10, "{files:?}");
    for f in files {
        let text = std::fs::read_to_string(&f).expect("source");
        for (n, line) in text.lines().enumerate() {
            let code = line.split("//").next().unwrap_or_default();
            for bad in [
                "put_plain",
                "put_cas",
                "put_create",
                "put_large",
                ".delete(",
                "multipart",
                "fs::write",
                "File::create",
                "OpenOptions",
                "remove_file",
                "remove_dir",
                "fs::rename",
                "create_dir",
                "set_permissions",
                "write_all",
            ] {
                assert!(
                    !code.contains(bad),
                    "{}:{} names {bad}: {line}",
                    f.display(),
                    n + 1
                );
            }
        }
    }
}

#[test]
fn a_run_that_cannot_open_the_bucket_prints_no_credential() {
    // The canary stands for a secret key and an endpoint that cannot be
    // reached; whatever happens, no output holds it.
    let canary = "CANARYSECRET0123456789";
    let id = "CANARYKEYID0123456789";
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_lunix-fsck"))
        .args([
            "--bucket",
            "s3://canary-bucket/prefix",
            "--volume",
            "17171717-1717-1717-1717-171717171717",
            "--json",
        ])
        .env("LUNIX_S3_FSCK_ACCESS_KEY_ID", id)
        .env("LUNIX_S3_FSCK_SECRET_ACCESS_KEY", canary)
        .env("LUNIX_S3_FSCK_ENDPOINT", "http://127.0.0.1:1")
        .env("LUNIX_S3_FSCK_ALLOW_HTTP", "1")
        .env("LUNIX_S3_FSCK_PATH_STYLE", "1")
        .output()
        .expect("run lunix-fsck");
    let all = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(!all.contains(canary) && !all.contains(id), "{all}");
    assert_eq!(
        out.status.code(),
        Some(2),
        "an unreadable bucket is an error:\n{all}"
    );
    let _ = CryptoMode::Plain;
}

#[test]
fn the_binary_refuses_a_bucket_run_without_a_volume_or_with_a_repair_flag() {
    for args in [
        vec!["--bucket", "s3://canary-bucket"],
        vec![
            "--bucket",
            "s3://canary-bucket",
            "--volume",
            "17171717-1717-1717-1717-171717171717",
            "--repair",
        ],
        vec![
            "--volume",
            "17171717-1717-1717-1717-171717171717",
            "/nonexistent",
        ],
    ] {
        let out = std::process::Command::new(env!("CARGO_BIN_EXE_lunix-fsck"))
            .args(&args)
            .output()
            .expect("run lunix-fsck");
        assert_eq!(out.status.code(), Some(64), "{args:?}");
    }
}

#[test]
fn the_binary_refuses_sample_without_deep_and_prints_no_url_userinfo() {
    // An unreachable endpoint: past the argument checks the run is exit 2.
    let run = |args: &[&str]| {
        std::process::Command::new(env!("CARGO_BIN_EXE_lunix-fsck"))
            .args(args)
            .env("LUNIX_S3_FSCK_ACCESS_KEY_ID", "k")
            .env("LUNIX_S3_FSCK_SECRET_ACCESS_KEY", "s")
            .env("LUNIX_S3_FSCK_ENDPOINT", "http://127.0.0.1:1")
            .env("LUNIX_S3_FSCK_ALLOW_HTTP", "1")
            .env("LUNIX_S3_FSCK_PATH_STYLE", "1")
            .output()
            .expect("run lunix-fsck")
    };
    let vol = "17171717-1717-1717-1717-171717171717";
    let out = run(&[
        "--bucket",
        "s3://canary-bucket",
        "--volume",
        vol,
        "--sample",
        "50%",
    ]);
    assert_eq!(out.status.code(), Some(64), "--sample needs --deep");
    // A URL that does not parse: whatever the message says, not its secret;
    // a secret with `/` included (AWS secret keys have them).
    for (url, secrets) in [
        (
            "ftp://AKIAUSER:s3cretpw@host/bucket",
            ["s3cretpw", "AKIAUSER"],
        ),
        ("ftp://AKIAUSER:s3cr/etpw@host/bucket", ["etpw", "AKIAUSER"]),
    ] {
        let out = run(&["--bucket", url, "--volume", vol]);
        let all = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(out.status.code(), Some(64), "{all}");
        // The backend's messages are fixed sentences and do not echo the URL
        // today; the redaction itself is proven on its text in the binary's
        // unit test, so this only guards against an error that starts to.
        assert!(all.contains("backend spec must start with s3://"), "{all}");
        for secret in secrets {
            assert!(!all.contains(secret), "{secret} leaked: {all}");
        }
    }
}
