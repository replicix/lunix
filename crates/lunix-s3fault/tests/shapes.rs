//! The injected errors have the shape of the real S3 client's: both go through
//! `replicix-objcas`' classifier and CAS mapper and must agree.

mod common;

use lunix_s3fault::scripted_http::{real_s3, scripted_s3, Reply};
use lunix_s3fault::{Bucket, Calls, Fault, Select};
use object_store::path::Path;
use object_store::{ObjectStore, ObjectStoreExt, PutMode, PutOptions, UpdateVersion};
use replicix_objcas::{cas, classify};

#[derive(Debug, Clone, Copy)]
enum Req {
    PutCreate,
    PutUpdate,
    PutOverwrite,
    Get,
    Head,
    Delete,
}

async fn put_mode(store: &dyn ObjectStore, mode: PutMode) -> object_store::Result<()> {
    let opts = PutOptions {
        mode,
        ..PutOptions::default()
    };
    store
        .put_opts(&Path::from("obj"), common::payload(b"x"), opts)
        .await
        .map(|_| ())
}

async fn run(store: &dyn ObjectStore, req: Req) -> object_store::Error {
    let p = Path::from("obj");
    let r = match req {
        Req::PutCreate | Req::PutUpdate | Req::PutOverwrite => put_mode(store, mode_of(req)).await,
        Req::Get => store.get(&p).await.map(|_| ()),
        Req::Head => store.head(&p).await.map(|_| ()),
        Req::Delete => store.delete(&p).await,
    };
    r.expect_err("the scripted reply is a failure")
}

fn mode_of(req: Req) -> PutMode {
    match req {
        Req::PutCreate => PutMode::Create,
        Req::PutUpdate => PutMode::Update(UpdateVersion {
            e_tag: Some("e1".into()),
            version: None,
        }),
        _ => PutMode::Overwrite,
    }
}

/// What a caller can tell apart: the variant, the status the CAS layer reads,
/// its class, and what the CAS mapper makes of it.
fn shape(e: &object_store::Error, mode: &PutMode) -> String {
    let variant = format!("{e:?}");
    let variant = variant.split([' ', '{']).next().unwrap_or("").to_string();
    format!(
        "{variant} status={:?} class={} cas={:?}",
        cas::http_status(e),
        classify(e).as_str(),
        cas::classify(e, mode)
    )
}

#[tokio::test]
async fn injected_errors_have_the_shape_of_the_real_clients() {
    let mut compared = 0;
    for status in [403u16, 404, 409, 412, 500, 503] {
        for req in [
            Req::PutCreate,
            Req::PutUpdate,
            Req::PutOverwrite,
            Req::Get,
            Req::Delete,
        ] {
            let (endpoint, _seen) = scripted_s3(vec![status]).await;
            let real = real_s3(&endpoint).expect("a real client");
            let real_err = run(real.as_ref(), req).await;

            let bucket = Bucket::new();
            let fake = bucket.handle("a");
            fake.script(Select::Any, "", Calls::Every, Fault::Status(status));
            let fake_err = run(fake.as_ref(), req).await;

            let mode = mode_of(req);
            assert_eq!(
                shape(&fake_err, &mode),
                shape(&real_err, &mode),
                "{req:?} answered {status}\n real: {real_err:?}\n fake: {fake_err:?}"
            );
            compared += 1;
        }
    }
    assert_eq!(compared, 30);
}

#[tokio::test]
async fn a_refused_head_has_no_body_like_the_real_one() {
    for status in [403u16, 404, 500] {
        let (endpoint, _seen) = scripted_s3(vec![status]).await;
        let real = real_s3(&endpoint).expect("a real client");
        let real_err = run(real.as_ref(), Req::Head).await;
        let bucket = Bucket::new();
        let fake = bucket.handle("a");
        fake.script(Select::Any, "", Calls::Every, Fault::Bodiless(status));
        let fake_err = run(fake.as_ref(), Req::Head).await;
        let mode = PutMode::Overwrite;
        assert_eq!(
            shape(&fake_err, &mode),
            shape(&real_err, &mode),
            "HEAD {status}"
        );
    }
}

#[tokio::test]
async fn a_timeout_is_transient_like_a_torn_response() {
    let (endpoint, _seen) = scripted_s3_hangup().await;
    let real = real_s3(&endpoint).expect("a real client");
    let real_err = run(real.as_ref(), Req::PutOverwrite).await;
    let bucket = Bucket::new();
    let fake = bucket.handle("a");
    fake.script(Select::Any, "", Calls::Every, Fault::Timeout);
    let fake_err = run(fake.as_ref(), Req::PutOverwrite).await;
    assert_eq!(
        classify(&fake_err).as_str(),
        classify(&real_err).as_str(),
        "real: {real_err:?} fake: {fake_err:?}"
    );
    assert_eq!(classify(&fake_err).as_str(), "transient");
}

async fn scripted_s3_hangup() -> (String, lunix_s3fault::scripted_http::Seen) {
    lunix_s3fault::scripted_http::scripted_s3_replies(vec![Reply::hang_up()]).await
}
