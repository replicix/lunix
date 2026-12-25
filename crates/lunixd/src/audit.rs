//! The audit log: one JSON object per mutating control call (who, what,
//! outcome), appended to `<state_dir>/audit.log` (mode 0600) and logged.
//!
//! Only the method, the volume name and the outcome are recorded, never the
//! parameters: a passphrase or a key never reaches this file (the response
//! messages it copies never contain one either).

use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::Mutex;

use lunix_iface::ctl::{ErrorCode, Request};
use serde::Serialize;

/// Who made a call (`SO_PEERCRED`).
#[derive(Clone, Copy, Debug, Default, Serialize, PartialEq, Eq)]
pub struct Peer {
    /// User id.
    pub uid: Option<u32>,
    /// Group id.
    pub gid: Option<u32>,
    /// Process id.
    pub pid: Option<i32>,
}

#[derive(Serialize)]
struct AuditLine<'a> {
    ts_ms: u128,
    #[serde(flatten)]
    peer: Peer,
    method: &'a str,
    volume: Option<&'a str>,
    outcome: &'a str,
    code: Option<ErrorCode>,
    message: Option<&'a str>,
    /// The backend id of a `backend_add` or `volume_import`.
    #[serde(skip_serializing_if = "Option::is_none")]
    backend: Option<&'a str>,
    /// The normalised bucket URL (never userinfo, query or fragment: the
    /// normaliser refuses them, and a refused URL is not logged).
    #[serde(skip_serializing_if = "Option::is_none")]
    url: Option<String>,
    /// The data directory of a `volume_import`.
    #[serde(skip_serializing_if = "Option::is_none")]
    dir: Option<&'a str>,
    /// Operator overrides the request used (ADR-31: `allow_unverifiable_fork`,
    /// and the lease, import, scan and add overrides of M16).
    #[serde(skip_serializing_if = "Vec::is_empty")]
    overrides: Vec<&'static str>,
}

/// The backend id a request names, if any.
fn backend_of(req: &Request) -> Option<&str> {
    match req {
        Request::BackendAdd(a) => Some(&a.id),
        Request::VolumeImport(i) => i.backend.as_deref(),
        _ => None,
    }
}

/// The normalised URL a request names, if it has one that normalises.
fn url_of(req: &Request) -> Option<String> {
    let raw = match req {
        Request::BackendAdd(a) => &a.url,
        Request::VolumeImport(i) => &i.url,
        _ => return None,
    };
    lunix_sync::backendadd::url::normalise(raw)
        .ok()
        .map(|(_, normal)| normal)
}

/// The operator overrides a request uses. Each one is audited as an intent
/// before the call runs, so a crash during it still leaves the line.
pub fn overrides(req: &Request) -> Vec<&'static str> {
    let mut v = Vec::new();
    let mut add = |on: bool, name: &'static str| {
        if on {
            v.push(name);
        }
    };
    match req {
        Request::Attach(a) => {
            add(a.allow_unverifiable_fork, "allow_unverifiable_fork");
            add(a.steal, "steal");
            add(a.reclaim, "reclaim");
            // Refused as `unsupported` before any I/O, and audited as an
            // intent all the same (M1).
            add(a.floor_override, "floor_override");
        }
        Request::Detach(d) => add(d.no_wait, "no_wait"),
        Request::VolumeImport(i) => add(i.force, "force"),
        Request::Gc(g) => add(g.remote_scan, "remote_scan"),
        Request::BackendAdd(a) => add(a.keep_store, "keep_store"),
        _ => {}
    }
    v
}

/// The method name of a request (snake case, as on the wire).
pub fn method(req: &Request) -> &'static str {
    match req {
        Request::Ping => "ping",
        Request::VolumeCreate(_) => "volume_create",
        Request::VolumeList => "volume_list",
        Request::VolumeStatus(_) => "volume_status",
        Request::Attach(_) => "attach",
        Request::Detach(_) => "detach",
        Request::Resize(_) => "resize",
        Request::Space(_) => "space",
        Request::QuiesceAll => "quiesce_all",
        Request::Gc(_) => "gc",
        Request::GcStatus(_) => "gc_status",
        Request::GcBucketCompare(_) => "gc_bucket_compare",
        Request::BackendAdd(_) => "backend_add",
        Request::BackendList(_) => "backend_list",
        Request::VolumeImport(_) => "volume_import",
        Request::Mode(_) => "mode",
    }
}

/// The volume a request names, if any.
pub fn volume(req: &Request) -> Option<&str> {
    match req {
        Request::Ping | Request::VolumeList | Request::QuiesceAll => None,
        Request::VolumeCreate(c) => Some(&c.name),
        Request::Detach(d) => Some(&d.name),
        Request::VolumeStatus(p)
        | Request::GcStatus(p)
        | Request::GcBucketCompare(p)
        | Request::BackendList(p) => Some(&p.name),
        Request::BackendAdd(a) => Some(&a.name),
        Request::VolumeImport(i) => Some(&i.name),
        Request::Mode(m) => Some(&m.name),
        Request::Attach(a) => Some(&a.name),
        Request::Resize(r) => Some(&r.name),
        Request::Space(s) => Some(&s.name),
        Request::Gc(g) => Some(&g.name),
    }
}

/// True for the calls that change something (and are audit-logged). A
/// `space` call that only queries is not.
pub fn is_mutating(req: &Request) -> bool {
    match req {
        Request::Ping
        | Request::VolumeList
        | Request::VolumeStatus(_)
        | Request::GcStatus(_)
        | Request::BackendList(_) => false,
        Request::Space(s) => {
            s.free_floor.is_some()
                || s.on_full.is_some()
                || s.full_timeout_ms.is_some()
                || s.cache_max.is_some()
        }
        Request::Gc(g) => !g.dry_run,
        _ => true,
    }
}

/// The audit sink.
#[derive(Debug)]
pub struct Audit {
    path: PathBuf,
    lock: Mutex<()>,
}

impl Audit {
    /// An audit log at `path`.
    pub fn new(path: PathBuf) -> Self {
        Self {
            path,
            lock: Mutex::new(()),
        }
    }

    /// Records that a call is about to run (operator overrides), before its
    /// outcome is known.
    pub fn record_intent(&self, peer: Peer, req: &Request) {
        self.write(peer, req, "intent", None, None);
    }

    /// Records one call. Failures to write are logged, never fatal.
    pub fn record(&self, peer: Peer, req: &Request, result: Result<(), (ErrorCode, &str)>) {
        let (outcome, code, message) = match result {
            Ok(()) => ("ok", None, None),
            Err((c @ ErrorCode::Unsupported, m)) => ("unsupported", Some(c), Some(m)),
            Err((c, m)) => ("error", Some(c), Some(m)),
        };
        self.write(peer, req, outcome, code, message);
    }

    fn write(
        &self,
        peer: Peer,
        req: &Request,
        outcome: &str,
        code: Option<ErrorCode>,
        message: Option<&str>,
    ) {
        let line = AuditLine {
            ts_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis()),
            peer,
            method: method(req),
            volume: volume(req),
            outcome,
            code,
            message,
            backend: backend_of(req),
            url: url_of(req),
            dir: match req {
                Request::VolumeImport(i) => Some(&i.dir),
                _ => None,
            },
            overrides: overrides(req),
        };
        let Ok(mut text) = serde_json::to_string(&line) else {
            return;
        };
        tracing::info!(target: "lunixd::audit", "{text}");
        text.push('\n');
        if let Err(e) = self.append(text.as_bytes()) {
            tracing::warn!(error = %e, path = %self.path.display(), "audit log not written");
        }
    }

    fn append(&self, line: &[u8]) -> std::io::Result<()> {
        let _g = crate::lock(&self.lock);
        let created = !self.path.exists();
        OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(&self.path)
            .and_then(|mut f| {
                f.write_all(line)?;
                f.sync_data()
            })?;
        if created {
            // The first line of a fresh log (a steal's intent, say) must
            // survive a crash: the directory entry is synced too.
            if let Some(dir) = self.path.parent() {
                std::fs::File::open(dir)?.sync_all()?;
            }
        }
        Ok(())
    }

    /// Writes one event line (`kind: "event"`, the same file) and reports a
    /// failed write: a caller that must not go on without the line (a steal's
    /// intent) refuses.
    ///
    /// # Errors
    /// The log could not be written.
    pub fn event(&self, name: &str, fields: serde_json::Value) -> std::io::Result<()> {
        let line = serde_json::json!({
            "ts_ms": std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_millis()),
            "kind": "event",
            "event": name,
            "fields": fields,
        });
        let mut text = line.to_string();
        tracing::info!(target: "lunixd::audit", "{text}");
        text.push('\n');
        self.append(text.as_bytes())
    }
}

/// The remote driver's event lines in the daemon's log: a line that cannot be
/// written is logged, never fatal (the event records a state the driver has
/// already acted on).
#[derive(Debug, Clone)]
pub struct DriverEvents(pub std::sync::Arc<Audit>);

impl crate::stack::EventSink for DriverEvents {
    fn event(&self, name: &str, fields: serde_json::Value) {
        if let Err(e) = self.0.event(name, fields) {
            tracing::warn!(error = %e, event = name, path = %self.0.path.display(), "audit event not written");
        }
    }
}

/// A repair's put and loss in the daemon's log (`gc_repair_put`,
/// `gc_repair_lost`): the bucket-relative key only, never a URL, a credential
/// or the bucket's address.
#[derive(Clone)]
pub struct RepairAudit(pub std::sync::Arc<dyn crate::stack::EventSink>);

impl std::fmt::Debug for RepairAudit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RepairAudit").finish_non_exhaustive()
    }
}

impl lunix_sync::publish::RepairEvents for RepairAudit {
    fn put(&self, key: &str) {
        self.0
            .event("gc_repair_put", serde_json::json!({"key": key}));
    }

    fn lost(&self, key: &str) {
        self.0
            .event("gc_repair_lost", serde_json::json!({"key": key}));
    }
}

/// The lease's audit sink over the daemon's log: a steal's intent is on disk
/// before its CAS, or the steal does not happen.
#[derive(Debug, Clone)]
pub struct LeaseAudit(pub std::sync::Arc<Audit>);

impl lunix_sync::lease::AuditSink for LeaseAudit {
    fn record(&self, event: &lunix_sync::lease::AuditEvent) -> lunix_iface::Result<()> {
        use lunix_sync::lease::{AuditEvent, StealResult};
        let (name, fields) = match event {
            AuditEvent::StealIntent {
                volume,
                from_host,
                from_cluster,
                from_epoch,
                new_epoch,
            } => (
                "steal_intent",
                serde_json::json!({
                    "volume": volume.to_string(),
                    "from_host": from_host,
                    "from_cluster": from_cluster,
                    "from_epoch": from_epoch.0,
                    "new_epoch": new_epoch.0,
                }),
            ),
            AuditEvent::StealDone { new_epoch, result } => (
                "steal_done",
                serde_json::json!({
                    "new_epoch": new_epoch.0,
                    "result": match result {
                        StealResult::Won => "won",
                        StealResult::Lost => "lost",
                        StealResult::Unknown => "unknown",
                    },
                }),
            ),
        };
        self.0.event(name, fields).map_err(lunix_iface::Error::Io)
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lunix_sync::publish::RepairEvents;

    use super::*;

    /// M17 A1b: a repair's put and loss are audit event lines naming the
    /// bucket-relative key and nothing else: no URL, no credential, no bucket
    /// address.
    #[test]
    fn repair_events_are_audit_lines_with_the_normalised_key_only() {
        let dir = tempfile::tempdir().expect("scratch");
        let path = dir.path().join("audit.log");
        let audit = Arc::new(Audit::new(path.clone()));
        let sink = RepairAudit(Arc::new(DriverEvents(Arc::clone(&audit))));
        sink.put("segments/0000000100000007");
        sink.lost("map/0000000100000009");
        let text = std::fs::read_to_string(&path).expect("the log");
        let lines: Vec<serde_json::Value> = text
            .lines()
            .map(|l| serde_json::from_str(l).expect("a JSON line"))
            .collect();
        assert_eq!(lines.len(), 2, "one line each: {text}");
        let want = [
            ("gc_repair_put", "segments/0000000100000007"),
            ("gc_repair_lost", "map/0000000100000009"),
        ];
        for (line, (event, key)) in lines.iter().zip(want) {
            assert_eq!(line["kind"], "event", "{line}");
            assert_eq!(line["event"], event, "{line}");
            assert_eq!(line["fields"], serde_json::json!({"key": key}), "{line}");
        }
        for banned in ["://", "secret", "token", "password", "access", "@"] {
            assert!(
                !text.contains(banned),
                "{banned} in the audit lines: {text}"
            );
        }
    }
}
