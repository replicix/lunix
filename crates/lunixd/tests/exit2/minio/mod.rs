//! The real-MinIO plumbing of the exit2 cells (X1-B, X2 on MinIO): the
//! environment of `tools/minio.sh` (a missing one is a failed gate, never a
//! skip), the bucket gate's control socket (`tests/exit2/tcpgate.py`:
//! partitions, held requests, request counts) and a bucket client factory that
//! builds the clients the way the daemon's own factory does (`lunix_s3::Backend`
//! over the endpoint, the real doctor, the bucket's clock), scoped to a key
//! prefix of its own per iteration.
//!
//! Nothing here prints a credential: `Env` keeps them inside
//! `S3Credentials`, whose `Debug` shows nothing.

#![allow(
    dead_code,
    reason = "the X1-B and the X2 MinIO cells use different parts"
)]

use std::io::{BufRead as _, BufReader, Write as _};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use futures::TryStreamExt as _;
use lunix_iface::clock::Clock;
use lunix_s3::{Backend, BackendSpec, S3Credentials};
use lunix_sync::backendadd::{AuthorityProbe, DoctorProbe};
use lunixd::bucket::{backend_config, BackendKind, FactoryError};
use object_store::aws::AmazonS3Builder;
use object_store::path::Path as OsPath;
use object_store::{ObjectStore, ObjectStoreExt as _};

/// `LUNIX_EXIT2_MINIO=1`: the cell runs on MinIO.
pub fn enabled() -> bool {
    std::env::var("LUNIX_EXIT2_MINIO").is_ok_and(|v| v == "1")
}

/// What `tools/minio.sh env` exports, plus the gate's control socket.
#[derive(Clone, Debug)]
pub struct Env {
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub path_style: bool,
    pub allow_http: bool,
    creds: S3Credentials,
    pub gate_ctl: Option<PathBuf>,
    /// The run's id: the first path component of every key the run writes.
    pub run: String,
}

impl Env {
    /// The environment, or the first thing missing.
    pub fn load() -> Result<Self, String> {
        let get = |k: &str| {
            std::env::var(format!("LUNIX_S3_TEST_{k}"))
                .ok()
                .filter(|v| !v.is_empty())
        };
        let need = |k: &str| get(k).ok_or_else(|| format!("blocked: LUNIX_S3_TEST_{k} is not set"));
        let flag = |k: &str| get(k).is_some_and(|v| v == "1" || v == "true");
        Ok(Self {
            // A host of a two-host cell reaches MinIO through its own gate
            // (`LUNIX_EXIT2_ENDPOINT`), the others through the main one.
            endpoint: match std::env::var("LUNIX_EXIT2_ENDPOINT")
                .ok()
                .filter(|v| !v.is_empty())
            {
                Some(e) => e,
                None => need("ENDPOINT")?,
            },
            bucket: need("BUCKET")?,
            region: get("REGION").unwrap_or_else(|| "us-east-1".into()),
            path_style: flag("PATH_STYLE"),
            allow_http: flag("ALLOW_HTTP"),
            creds: S3Credentials {
                access_key_id: need("ACCESS_KEY_ID")?,
                secret_access_key: need("SECRET_ACCESS_KEY")?,
                session_token: None,
            },
            gate_ctl: std::env::var_os("LUNIX_EXIT2_GATE_CTL").map(PathBuf::from),
            run: std::env::var("LUNIX_EXIT2_RUN")
                .unwrap_or_else(|_| format!("run{}", std::process::id())),
        })
    }
}

/// The process's environment. A MinIO cell without it **fails** (the lead
/// guarantees MinIO; plan M17 "Common conditions").
///
/// # Panics
/// With `blocked: ...` when the environment is incomplete.
pub fn env() -> &'static Env {
    static ENV: OnceLock<Env> = OnceLock::new();
    ENV.get_or_init(|| {
        Env::load().unwrap_or_else(|e| {
            panic!("{e} (a MinIO cell fails without MinIO; run it through tests/exit2/*.sh)")
        })
    })
}

// ------------------------------------------------------------------ the gate

/// The gate's control socket.
#[derive(Clone, Debug)]
pub struct Gate(PathBuf);

/// What the gate counted.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Counts {
    pub total: u64,
    pub get: u64,
    pub put: u64,
    pub delete: u64,
    pub head: u64,
    pub post: u64,
}

impl Gate {
    pub fn from_env(env: &Env) -> Option<Self> {
        env.gate_ctl.clone().map(Self)
    }

    pub fn at(path: &Path) -> Self {
        Self(path.to_path_buf())
    }

    /// One control command.
    ///
    /// # Errors
    /// The socket's or the gate's answer.
    pub fn cmd(&self, line: &str) -> Result<String, String> {
        let mut s = UnixStream::connect(&self.0).map_err(|e| format!("gate connect: {e}"))?;
        s.set_read_timeout(Some(Duration::from_secs(10)))
            .and_then(|()| s.set_write_timeout(Some(Duration::from_secs(10))))
            .map_err(|e| format!("gate socket: {e}"))?;
        s.write_all(format!("{line}\n").as_bytes())
            .map_err(|e| format!("gate write: {e}"))?;
        let mut out = String::new();
        BufReader::new(s)
            .read_line(&mut out)
            .map_err(|e| format!("gate read: {e}"))?;
        let out = out.trim().to_owned();
        if out.starts_with("error") {
            Err(out)
        } else {
            Ok(out)
        }
    }

    pub fn partition(&self, on: bool) -> Result<(), String> {
        self.cmd(if on { "mode partition" } else { "mode pass" })
            .map(drop)
    }

    pub fn mode(&self) -> Result<String, String> {
        self.cmd("mode")
    }

    /// Parks the next `n` requests whose method is one of `methods` (a comma
    /// list) and whose target contains `target`.
    pub fn hold(&self, methods: &str, n: u32, target: &str) -> Result<(), String> {
        self.cmd(&format!("hold {methods} {n} {target}")).map(drop)
    }

    pub fn release(&self) -> Result<(), String> {
        self.cmd("release").map(drop)
    }

    pub fn held(&self) -> Result<usize, String> {
        self.cmd("held")?.parse().map_err(|e| format!("held: {e}"))
    }

    pub fn reset(&self) -> Result<(), String> {
        self.cmd("reset").map(drop)
    }

    pub fn counts(&self) -> Result<Counts, String> {
        let v: serde_json::Value =
            serde_json::from_str(&self.cmd("counts")?).map_err(|e| format!("counts: {e}"))?;
        let m = |k: &str| v["methods"][k].as_u64().unwrap_or(0);
        Ok(Counts {
            total: v["total"].as_u64().unwrap_or(0),
            get: m("GET"),
            put: m("PUT"),
            delete: m("DELETE"),
            head: m("HEAD"),
            post: m("POST"),
        })
    }
}

// ------------------------------------------------------------------ the store

/// The key prefix of one iteration (or one scenario): the run's id and a
/// name, so that no two iterations share an object and one prefix empties by
/// itself at the end.
pub fn iteration_prefix(env: &Env, name: &str) -> String {
    format!("exit2/{}/{name}", env.run)
}

/// A bucket scoped to one iteration's prefix.
pub struct MinioStore {
    env: &'static Env,
    prefix: String,
    rt: Arc<tokio::runtime::Runtime>,
    admin: Arc<dyn ObjectStore>,
}

impl std::fmt::Debug for MinioStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MinioStore")
            .field("prefix", &self.prefix)
            .finish()
    }
}

impl MinioStore {
    pub fn new(env: &'static Env, prefix: String) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("the bucket runtime builds");
        let mut b = AmazonS3Builder::new()
            .with_endpoint(&env.endpoint)
            .with_bucket_name(&env.bucket)
            .with_region(&env.region)
            .with_access_key_id(&env.creds.access_key_id)
            .with_secret_access_key(&env.creds.secret_access_key)
            .with_virtual_hosted_style_request(!env.path_style);
        if env.allow_http {
            b = b.with_allow_http(true);
        }
        // The admin client (listing, reading and the fixture tampers of a
        // cell) goes to the same endpoint as the daemon's, so the gate counts
        // it too: a cell that wants a quiet gate reads through the gate off.
        let admin: Arc<dyn ObjectStore> = Arc::new(b.build().expect("the admin client"));
        Self {
            env,
            prefix,
            rt: Arc::new(rt),
            admin,
        }
    }

    pub fn runtime(&self) -> tokio::runtime::Handle {
        self.rt.handle().clone()
    }

    pub fn prefix(&self) -> &str {
        &self.prefix
    }

    /// The spec of `url` (the cells' `s3://test-bucket/vol`) in this store:
    /// MinIO's bucket and endpoint, the iteration's prefix in front of the
    /// URL's.
    ///
    /// # Errors
    /// The URL's refusal.
    pub fn spec(&self, id: &str, url: &str) -> Result<BackendSpec, FactoryError> {
        let (mut spec, _) =
            lunix_sync::backendadd::url::normalise(url).map_err(|e| FactoryError::Url {
                id: id.to_owned(),
                why: e.to_string(),
            })?;
        spec.bucket = self.env.bucket.clone();
        spec.prefix = if spec.prefix.is_empty() {
            self.prefix.clone()
        } else {
            format!("{}/{}", self.prefix, spec.prefix)
        };
        spec.region = Some(self.env.region.clone());
        spec.endpoint = Some(self.env.endpoint.clone());
        spec.path_style = self.env.path_style;
        spec.allow_http = self.env.allow_http;
        Ok(spec)
    }

    /// A client of kind `kind`, as the daemon's factory opens one. `short`
    /// shortens the call span (a partition ends a call soon), as the fault
    /// cells' hosts do.
    ///
    /// # Errors
    /// As the factory's.
    pub fn open(
        &self,
        id: &str,
        url: &str,
        kind: BackendKind,
        clock: Arc<dyn Clock>,
        short: bool,
    ) -> Result<Backend, FactoryError> {
        let spec = self.spec(id, url)?;
        let mut cfg = backend_config(kind, clock);
        if short {
            cfg.call_cap = Duration::from_secs(1);
            cfg.min_rate = 1 << 40;
        }
        Backend::open(
            id,
            &spec,
            Some(self.env.creds.clone()),
            self.rt.handle().clone(),
            cfg,
        )
        .map_err(|source| FactoryError::Open {
            id: id.to_owned(),
            source,
        })
    }

    /// The real doctor of the bucket (the add asks it before a byte leaves).
    ///
    /// # Errors
    /// As the factory's.
    pub fn authority_probe(
        &self,
        id: &str,
        url: &str,
    ) -> Result<Arc<dyn AuthorityProbe>, FactoryError> {
        let spec = self.spec(id, url)?;
        Ok(Arc::new(DoctorProbe::new(
            spec,
            Some(self.env.creds.clone()),
        )))
    }

    /// The bucket's own clock through `backend` (one signed request's `Date`).
    ///
    /// # Errors
    /// [`FactoryError::Probe`] when the bucket does not answer, a hard refusal
    /// otherwise.
    pub fn server_time_ms(&self, id: &str, backend: &Backend) -> Result<i64, FactoryError> {
        backend
            .server_time_ms()
            .map_err(|_| FactoryError::Probe { id: id.to_owned() })
    }

    /// Every object under the iteration's prefix: key relative to it (so
    /// `vol/...`, as the directory bucket names them) and bytes.
    pub fn objects(&self) -> Vec<(String, Vec<u8>)> {
        let root = OsPath::from(self.prefix.as_str());
        let metas: Vec<_> = self
            .rt
            .block_on(self.admin.list(Some(&root)).try_collect::<Vec<_>>())
            .expect("the bucket lists");
        let mut out = Vec::with_capacity(metas.len());
        for m in metas {
            let bytes = self
                .rt
                .block_on(async { self.admin.get(&m.location).await?.bytes().await })
                .expect("the object reads");
            let key = m.location.as_ref();
            let rel = key
                .strip_prefix(self.prefix.as_str())
                .and_then(|r| r.strip_prefix('/'))
                .unwrap_or(key);
            out.push((rel.to_owned(), bytes.to_vec()));
        }
        out.sort();
        out
    }

    /// Removes `rel` behind the daemon's back (a fixture tamper).
    pub fn tamper_delete(&self, rel: &str) {
        let loc = OsPath::from(format!("{}/{rel}", self.prefix));
        self.rt
            .block_on(self.admin.delete(&loc))
            .expect("the tamper delete");
    }

    /// Removes every object of the prefix (the end of an iteration).
    pub fn empty(&self) {
        let root = OsPath::from(self.prefix.as_str());
        let metas: Vec<_> = self
            .rt
            .block_on(self.admin.list(Some(&root)).try_collect::<Vec<_>>())
            .unwrap_or_default();
        for m in metas {
            let _ = self.rt.block_on(self.admin.delete(&m.location));
        }
    }
}
