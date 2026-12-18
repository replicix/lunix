use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use lunix_iface::clock::SystemClock;
use lunix_iface::ctl::ErrorCode;

use super::creds::{profile_credentials, resolve, CredentialError, Credentials};
use super::redact::{assert_clean, lookup, sentinel_env, SENTINELS};
use super::runtime::BucketRuntime;
use super::{backend_config, BackendFactory, BackendKind, ConfigBackends, FactoryError};
use crate::config::{BackendConf, DaemonConfig};

fn cfg(text: &str) -> DaemonConfig {
    DaemonConfig::parse(text).expect("config parses")
}

fn clock() -> Arc<dyn lunix_iface::clock::Clock> {
    Arc::new(SystemClock)
}

fn factory(text: &str, env: Vec<(String, String)>, file: Option<&'static str>) -> ConfigBackends {
    let c = cfg(text);
    let rt = Arc::new(BucketRuntime::new(c.remote.s3_threads));
    ConfigBackends::with_sources(
        &c,
        rt,
        Box::new(lookup(&env)),
        Box::new(move || file.map(str::to_owned)),
    )
}

/// A client that opens (no network at open) and whose address nothing
/// answers: all the tests that only look at the factory's own checks need.
fn dummy_backend(rt: &tokio::runtime::Runtime) -> lunix_s3::Backend {
    let spec = lunix_s3::BackendSpec {
        bucket: "d".into(),
        prefix: "p".into(),
        region: Some("us-east-1".into()),
        endpoint: Some("http://127.0.0.1:1".into()),
        path_style: true,
        allow_http: true,
    };
    let creds = lunix_s3::S3Credentials {
        access_key_id: "k".into(),
        secret_access_key: "s".into(),
        session_token: None,
    };
    lunix_s3::Backend::open(
        "d",
        &spec,
        Some(creds),
        rt.handle().clone(),
        lunix_s3::BackendConfig::default(),
    )
    .expect("a client opens without the network")
}

fn probe_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .expect("rt")
}

// ---------------------------------------------------------------- runtime

#[test]
fn the_bucket_runtime_is_lazy_multi_thread_named_and_sized() {
    let rt = BucketRuntime::new(3);
    assert!(!rt.is_built(), "nothing is built before the first use");
    let h = rt.handle().expect("built");
    assert!(rt.is_built());
    assert_eq!(
        h.runtime_flavor(),
        tokio::runtime::RuntimeFlavor::MultiThread
    );
    assert_eq!(h.metrics().num_workers(), 3);
    let name = h
        .block_on(async {
            tokio::spawn(async { std::thread::current().name().map(str::to_owned) }).await
        })
        .expect("task")
        .expect("a named thread");
    assert!(name.starts_with("lunixd-s3"), "{name}");
    // The same runtime again, not a second one.
    assert_eq!(rt.handle().expect("again").metrics().num_workers(), 3);
    rt.shutdown();
}

#[test]
fn dropping_the_runtime_inside_an_async_context_does_not_panic() {
    let rt = BucketRuntime::new(1);
    let _ = rt.handle().expect("built");
    let outer = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("outer");
    outer.block_on(async move { drop(rt) });
}

// ---------------------------------------------------------------- credentials

fn conf(prefix: Option<&str>, profile: Option<&str>) -> BackendConf {
    BackendConf {
        env_prefix: prefix.map(str::to_owned),
        profile: profile.map(str::to_owned),
        ..BackendConf::default()
    }
}

fn kv(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let v: Vec<(String, String)> = pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect();
    move |n| v.iter().find(|(k, _)| k == n).map(|(_, v)| v.clone())
}

fn no_file() -> Option<String> {
    None
}

const PROFILES: &str = "\
# a comment
[default]
aws_access_key_id = DEFAULTKEY
aws_secret_access_key = DEFAULTSECRET

[lunix]
aws_access_key_id = PROFKEY
AWS_SECRET_ACCESS_KEY = PROFSECRET
aws_session_token = PROFTOKEN

[sso]
sso_session = x
";

fn static_of(c: Credentials) -> lunix_s3::S3Credentials {
    c.into_static().expect("static keys")
}

#[test]
fn credentials_come_from_the_default_prefix() {
    let env = kv(&[
        ("LUNIX_S3_MAIN_ACCESS_KEY_ID", "k"),
        ("LUNIX_S3_MAIN_SECRET_ACCESS_KEY", "s"),
        ("LUNIX_S3_MAIN_SESSION_TOKEN", "t"),
    ]);
    let c = static_of(resolve("main", &conf(None, None), &env, &no_file).expect("resolves"));
    assert_eq!(
        (c.access_key_id.as_str(), c.secret_access_key.as_str()),
        ("k", "s")
    );
    assert_eq!(c.session_token.as_deref(), Some("t"));
}

#[test]
fn an_id_with_punctuation_maps_to_an_underscore_prefix() {
    let env = kv(&[
        ("LUNIX_S3_EU_WEST_1_ACCESS_KEY_ID", "k"),
        ("LUNIX_S3_EU_WEST_1_SECRET_ACCESS_KEY", "s"),
    ]);
    let c = static_of(resolve("eu-west.1", &conf(None, None), &env, &no_file).expect("resolves"));
    assert_eq!(c.access_key_id, "k");
}

#[test]
fn a_configured_prefix_replaces_the_default_and_never_mixes() {
    let env = kv(&[
        ("LUNIX_S3_MAIN_ACCESS_KEY_ID", "wrong"),
        ("LUNIX_S3_MAIN_SECRET_ACCESS_KEY", "wrong"),
        ("SMOKE_ACCESS_KEY_ID", "k"),
        ("SMOKE_SECRET_ACCESS_KEY", "s"),
    ]);
    let c =
        static_of(resolve("main", &conf(Some("SMOKE"), None), &env, &no_file).expect("resolves"));
    assert_eq!(
        (c.access_key_id.as_str(), c.secret_access_key.as_str()),
        ("k", "s")
    );
    // Another prefix, nothing set: no keys (not the default prefix's), and
    // the chain was not asked for.
    assert!(matches!(
        resolve("main", &conf(Some("OTHER"), None), &env, &no_file),
        Err(CredentialError::NoSource { .. })
    ));
}

#[test]
fn one_key_without_the_other_is_refused() {
    let env = kv(&[("LUNIX_S3_MAIN_ACCESS_KEY_ID", "k")]);
    assert!(matches!(
        resolve("main", &conf(None, None), &env, &no_file),
        Err(CredentialError::Env(_))
    ));
}

#[test]
fn no_variables_and_no_profile_are_refused_unless_the_chain_is_asked_for() {
    let env = kv(&[]);
    match resolve("main", &conf(None, None), &env, &no_file) {
        Err(CredentialError::NoSource { id, prefix }) => {
            assert_eq!((id.as_str(), prefix.as_str()), ("main", "LUNIX_S3_MAIN"));
        }
        other => panic!("the default is no chain: {other:?}"),
    }
    let chain = BackendConf {
        chain: true,
        ..conf(None, None)
    };
    assert!(matches!(
        resolve("main", &chain, &env, &no_file),
        Ok(Credentials::Chain)
    ));
}

#[test]
fn the_chain_key_is_off_by_default_and_parses() {
    assert!(!BackendConf::default().chain);
    let c = cfg("backend.a.region = \"x\"\nbackend.b.chain = true\n");
    assert!(!c.backends["a"].chain);
    assert!(c.backends["b"].chain);
    assert!(DaemonConfig::parse("backend.a.chain = 1").is_err());
}

#[test]
fn a_chain_key_never_overrides_keys_that_were_given() {
    let env = kv(&[
        ("LUNIX_S3_MAIN_ACCESS_KEY_ID", "k"),
        ("LUNIX_S3_MAIN_SECRET_ACCESS_KEY", "s"),
    ]);
    let chain = BackendConf {
        chain: true,
        ..conf(None, None)
    };
    let c = static_of(resolve("main", &chain, &env, &no_file).expect("resolves"));
    assert_eq!(c.access_key_id, "k");
}

#[test]
fn a_backend_without_keys_and_without_the_chain_does_not_open() {
    let f = factory("backend.main.region = \"us-east-1\"\n", vec![], None);
    let e = f
        .open("main", "s3://test-bucket/vol", BackendKind::Lease, clock())
        .expect_err("no keys, no chain");
    assert!(
        matches!(
            e,
            FactoryError::Credentials {
                source: CredentialError::NoSource { .. },
                ..
            }
        ),
        "{e:?}"
    );
    assert_eq!(e.ctl().code, ErrorCode::Invalid);
}

#[test]
fn the_environment_wins_over_a_profile() {
    let env = kv(&[
        ("LUNIX_S3_MAIN_ACCESS_KEY_ID", "envkey"),
        ("LUNIX_S3_MAIN_SECRET_ACCESS_KEY", "envsecret"),
    ]);
    let file = || Some(PROFILES.to_owned());
    let c = static_of(resolve("main", &conf(None, Some("lunix")), &env, &file).expect("ok"));
    assert_eq!(c.access_key_id, "envkey");
}

#[test]
fn a_profile_gives_its_static_keys() {
    let env = kv(&[]);
    let file = || Some(PROFILES.to_owned());
    let c = static_of(resolve("main", &conf(None, Some("lunix")), &env, &file).expect("ok"));
    assert_eq!(
        (
            c.access_key_id.as_str(),
            c.secret_access_key.as_str(),
            c.session_token.as_deref()
        ),
        ("PROFKEY", "PROFSECRET", Some("PROFTOKEN"))
    );
    // Only the named profile's keys, not the default's.
    assert_eq!(
        profile_credentials("default", PROFILES)
            .expect("ok")
            .access_key_id,
        "DEFAULTKEY"
    );
}

#[test]
fn a_profile_that_cannot_give_keys_is_an_error_not_the_chain() {
    let env = kv(&[]);
    let file = || Some(PROFILES.to_owned());
    for (profile, want) in [("absent", "missing"), ("sso", "incomplete")] {
        let e = resolve("main", &conf(None, Some(profile)), &env, &file).expect_err(profile);
        match (want, &e) {
            ("missing", CredentialError::ProfileMissing { .. })
            | ("incomplete", CredentialError::ProfileIncomplete { .. }) => {}
            _ => panic!("{profile}: {e:?}"),
        }
    }
    assert!(matches!(
        resolve("main", &conf(None, Some("lunix")), &env, &no_file),
        Err(CredentialError::FileUnreadable { .. })
    ));
}

#[test]
fn profile_errors_name_the_profile_never_a_key() {
    for e in [
        profile_credentials("absent", PROFILES).expect_err("missing"),
        profile_credentials("sso", PROFILES).expect_err("incomplete"),
    ] {
        let t = format!("{e} {e:?}");
        assert!(t.contains("absent") || t.contains("sso"), "{t}");
        for secret in [
            "PROFKEY",
            "PROFSECRET",
            "PROFTOKEN",
            "DEFAULTKEY",
            "DEFAULTSECRET",
        ] {
            assert!(!t.contains(secret), "{t}");
        }
    }
}

// ---------------------------------------------------------------- the factory

#[test]
fn not_configured_answers_before_any_io() {
    let calls = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&calls);
    let c = cfg("backend.other.region = \"x\"");
    let rt = Arc::new(BucketRuntime::new(1));
    let f = ConfigBackends::with_sources(
        &c,
        Arc::clone(&rt),
        Box::new(move |_| {
            seen.fetch_add(1, Ordering::SeqCst);
            None
        }),
        Box::new(|| None),
    );
    assert!(!f.configured("main"));
    assert!(f.configured("other"));
    let prt = probe_runtime();
    let dummy = dummy_backend(&prt);
    for r in [
        f.open("main", "s3://bucket-name/p", BackendKind::Data, clock())
            .map(|_| ()),
        f.server_time_ms("main", &dummy, clock()).map(|_| ()),
    ] {
        let e = r.expect_err("not configured");
        assert!(matches!(e, FactoryError::NotConfigured { .. }), "{e:?}");
        assert_eq!(e.ctl().code, ErrorCode::BackendNotConfigured);
    }
    assert_eq!(
        calls.load(Ordering::SeqCst),
        0,
        "the environment was not read"
    );
    assert!(!rt.is_built(), "the runtime was not started");
}

#[test]
fn factory_errors_map_to_their_codes() {
    let f = factory(
        "backend.main.region = \"x\"",
        vec![("LUNIX_S3_MAIN_ACCESS_KEY_ID".into(), "k".into())],
        None,
    );
    let e = f
        .open("main", "s3://bucket-name/p", BackendKind::Data, clock())
        .map(|_| ())
        .expect_err("half a key pair");
    assert_eq!(e.ctl().code, ErrorCode::Invalid);
    let e = f
        .open("main", "https://not-s3/x", BackendKind::Data, clock())
        .map(|_| ())
        .expect_err("not an s3 url");
    assert!(matches!(e, FactoryError::Url { .. }), "{e:?}");
    assert_eq!(e.ctl().code, ErrorCode::Invalid);
}

#[test]
fn blocking_calls_from_a_runtime_thread_are_refused_not_panicked() {
    let f = factory(
        "backend.main.region = \"x\"",
        sentinel_env("LUNIX_S3_MAIN"),
        None,
    );
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .build()
        .expect("rt");
    let prt = probe_runtime();
    let dummy = dummy_backend(&prt);
    let r = rt.block_on(async { f.server_time_ms("main", &dummy, clock()) });
    assert!(matches!(r, Err(FactoryError::Runtime(_))), "{r:?}");
}

#[test]
fn the_lease_backend_call_cap_is_ten_seconds_and_the_data_one_thirty() {
    let lease = backend_config(BackendKind::Lease, clock());
    let data = backend_config(BackendKind::Data, clock());
    assert_eq!(lease.call_cap, Duration::from_secs(10));
    assert_eq!(data.call_cap, Duration::from_secs(30));
    lease.validate().expect("the lease config is valid");
    data.validate().expect("the data config is valid");
}

// ---------------------------------------------------------------- redaction

const URL: &str = "s3://bucket-name/p";

fn sentinel_factory() -> ConfigBackends {
    // A closed loopback port: the client opens (no network at open) and every
    // call fails fast.
    factory(
        "backend.main.endpoint = \"http://127.0.0.1:1\"\nbackend.main.allow_http = true\nbackend.main.path_style = true\nbackend.main.region = \"us-east-1\"\nbackend.main.env_prefix = \"SMOKE\"",
        sentinel_env("SMOKE"),
        None,
    )
}

#[test]
fn credentials_never_reach_debug_display_or_error_text() {
    let f = sentinel_factory();
    let mut texts = vec![format!("{f:?}")];
    // The resolved credentials print redacted.
    let c = resolve(
        "main",
        &conf(Some("SMOKE"), None),
        &lookup(&sentinel_env("SMOKE")),
        &no_file,
    )
    .expect("resolves");
    assert!(c.into_static().is_some(), "the sentinels are in force");
    let again = resolve(
        "main",
        &conf(Some("SMOKE"), None),
        &lookup(&sentinel_env("SMOKE")),
        &no_file,
    )
    .expect("resolves");
    texts.push(format!("{again:?}"));
    // Opening and probing: whatever happens, the text is clean.
    match f.open("main", URL, BackendKind::Lease, clock()) {
        Ok(b) => {
            texts.push(format!("{b:?}"));
            texts.push(format!("{:?}", b.stats()));
        }
        Err(e) => {
            texts.push(format!("{e} {e:?} {}", e.ctl().message));
        }
    }
    let backend = f
        .open("main", URL, BackendKind::Lease, clock())
        .expect("a client opens without the network");
    let e = f
        .server_time_ms("main", &backend, clock())
        .expect_err("nothing listens");
    assert!(matches!(e, FactoryError::Probe { .. }), "{e:?}");
    assert_eq!(e.ctl().code, ErrorCode::BucketUnreachable);
    texts.push(format!("{e} {e:?} {}", e.ctl().message));
    for t in &texts {
        assert_eq!(assert_clean(t), Ok(()), "{t}");
    }
    assert!(texts.len() >= 4, "every probe contributed text");
}

#[test]
fn the_scaffold_finds_every_sentinel() {
    for (var, value) in SENTINELS {
        let leak = assert_clean(&format!("prefix {value} suffix")).expect_err(var);
        assert_eq!(leak.variable, var);
    }
    assert_eq!(assert_clean("nothing here"), Ok(()));
}

// ---------------------------------------------------------------- doctor

const MAIN: &str = "backend.main.endpoint = \"http://127.0.0.1:1\"\nbackend.main.allow_http = true\nbackend.main.path_style = true\nbackend.main.region = \"us-east-1\"\n";

/// The production factory hands out the real doctor for a configured backend
/// (no network at construction), and refuses an id it does not have before
/// anything else is touched.
#[test]
fn the_production_factory_has_a_doctor_for_a_configured_backend() {
    let env = vec![
        ("LUNIX_S3_MAIN_ACCESS_KEY_ID".to_owned(), "k".to_owned()),
        ("LUNIX_S3_MAIN_SECRET_ACCESS_KEY".to_owned(), "s".to_owned()),
    ];
    let f = factory(MAIN, env, None);
    let probe = f.authority_probe("main", "s3://bkt/p");
    assert!(probe.is_ok(), "{:?}", probe.err());
    let e = f
        .authority_probe("other", "s3://bkt/p")
        .err()
        .expect("not configured");
    assert!(matches!(e, FactoryError::NotConfigured { .. }), "{e:?}");
    assert_eq!(e.ctl().code, ErrorCode::BackendNotConfigured);
}

/// A factory that does not say how to run the doctor never gets an add
/// through: the default is a refusal, never an assumed verdict.
#[test]
fn a_factory_without_a_doctor_refuses_the_add() {
    #[derive(Debug)]
    struct NoDoctor;
    impl BackendFactory for NoDoctor {
        fn configured(&self, _: &str) -> bool {
            true
        }
        fn open(
            &self,
            id: &str,
            _: &str,
            _: BackendKind,
            _: Arc<dyn lunix_iface::clock::Clock>,
        ) -> Result<lunix_s3::Backend, FactoryError> {
            Err(FactoryError::NotConfigured { id: id.to_owned() })
        }
        fn runtime(&self) -> Result<tokio::runtime::Handle, FactoryError> {
            Err(FactoryError::NotConfigured { id: "x".into() })
        }
        fn server_time_ms(
            &self,
            id: &str,
            _: &lunix_s3::Backend,
            _: Arc<dyn lunix_iface::clock::Clock>,
        ) -> Result<i64, FactoryError> {
            Err(FactoryError::NotConfigured { id: id.to_owned() })
        }
    }
    let e = NoDoctor
        .authority_probe("main", "s3://bkt/p")
        .err()
        .expect("refused");
    assert!(matches!(e, FactoryError::NoDoctor { .. }), "{e:?}");
    assert_eq!(e.ctl().code, ErrorCode::Internal);
}

/// M17 c3 S4: a probe that cannot be set up (the client build, the signer, the
/// method) is a hard refusal with the clock code, never `Probe` (which the
/// attach retries inside `--wait`); only an unanswered request is `Probe`.
#[test]
fn only_an_unanswered_probe_may_be_retried() {
    use lunix_s3::ServerTimeError as E;
    for (cause, retry) in [
        (E::Unreachable, true),
        (E::Config, false),
        (E::NoDate, false),
        (E::Credentials, false),
        (E::NoProbe, false),
        (E::OnRuntimeThread, false),
    ] {
        let e = super::probe_error("main", cause);
        assert_eq!(matches!(e, FactoryError::Probe { .. }), retry, "{cause:?}");
        let want = if retry {
            ErrorCode::BucketUnreachable
        } else {
            ErrorCode::ClockSkew
        };
        assert_eq!(e.ctl().code, want, "{cause:?}");
    }
}
