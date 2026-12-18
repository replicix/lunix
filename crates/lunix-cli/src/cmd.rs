//! Running the socket subcommands.

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use lunix_iface::ctl::{
    Attach, BackendAdd, Credential, Detach, DetachBody, GcRequest, ModeRequest, NameParam, Request,
    Resize, Response, SpaceRequest, VolumeCreate, VolumeImport, VolumeStatusBody,
};
use serde::Serialize;

use crate::cli::{
    AttachArgs, BackendAddArgs, BackendCommand, BackendLsArgs, Cli, Command, CreateArgs,
    CredentialMode, DetachArgs, GcArgs, ImportArgs, ListArgs, ModeCmdArgs, ResizeArgs, SpaceArgs,
    StatusArgs, VolumeCommand,
};
use crate::client::Client;
use crate::doctor::run_doctor_to;
use crate::error::{attach_hint, busy_hint, CliError, EXIT_GENERIC};
use crate::fsck::run_fsck;
use crate::key::run_key;
use crate::render;

/// An error plus the advice that goes with it.
#[derive(Debug)]
pub struct Failure {
    /// The error.
    pub error: CliError,
    /// A second line of advice.
    pub hint: Option<String>,
}

impl From<CliError> for Failure {
    fn from(error: CliError) -> Self {
        Self { error, hint: None }
    }
}

impl From<std::io::Error> for Failure {
    fn from(e: std::io::Error) -> Self {
        CliError::from(e).into()
    }
}

/// Runs a parsed command line, writing results to `out` and diagnostics to
/// `err`, and returns the process exit code.
pub fn run(cli: Cli, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    let Cli {
        socket,
        timeout,
        command,
    } = cli;
    let result = match command {
        Command::Fsck(mut a) => {
            a.socket = socket;
            return run_fsck(a);
        }
        Command::Key(mut a) => {
            a.socket = socket;
            return run_key(a);
        }
        Command::Doctor(a) => return run_doctor_to(&a, out, err),
        other => dispatch(&socket, Duration::from_millis(timeout), other, out, err),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(f) => {
            let code = f.error.exit_code();
            let _ = writeln!(err, "lunix: {}: {}", f.error.class(), f.error);
            if let Some(h) = f.hint {
                let _ = writeln!(err, "hint: {h}");
            }
            ExitCode::from(if code == 0 { EXIT_GENERIC } else { code })
        }
    }
}

fn dispatch(
    socket: &Path,
    timeout: Duration,
    command: Command,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Failure> {
    let mut c = Client::connect_with_timeout(socket, timeout)?;
    match command {
        Command::Volume(v) => match v.command {
            VolumeCommand::Create(a) => create(&mut c, a, out, err),
            VolumeCommand::List(a) => list(&mut c, &a, out),
            VolumeCommand::Import(a) => import(&mut c, a, out, err),
        },
        Command::Attach(a) => attach(&mut c, a, out, err),
        Command::Detach(a) => detach(&mut c, &a, out),
        Command::Backend(b) => match b.command {
            BackendCommand::Add(a) => backend_add(&mut c, a, out, err),
            BackendCommand::Ls(a) => backend_ls(&mut c, &a, out),
        },
        Command::Mode(a) => mode(&mut c, &a, out),
        Command::Status(a) => status(&mut c, &a, out),
        Command::Resize(a) => resize(&mut c, a, out),
        Command::Space(a) => space(&mut c, a, out),
        Command::Gc(a) => gc(&mut c, &a, out),
        Command::Fsck(_) | Command::Key(_) | Command::Doctor(_) => {
            Err(CliError::Other("unreachable".into()).into())
        }
    }
}

fn unexpected(what: &str) -> CliError {
    CliError::Protocol(format!("unexpected reply to {what}"))
}

fn detach(c: &mut Client, a: &DetachArgs, out: &mut dyn Write) -> Result<(), Failure> {
    let req = Detach {
        name: a.name.clone(),
        // --no-wait leaves the lease to expire; everything else releases it.
        release: !a.no_wait,
        no_wait: a.no_wait,
    };
    let outcome = match c.call(Request::Detach(req))? {
        Response::Detached { outcome } => outcome,
        _ => return Err(unexpected("detach").into()),
    };
    render::detached(out, &a.name, outcome.as_ref())?;
    // Not durable is never a success, with or without `--release` (exit 12,
    // its own code, not the not-released one): the local copy may be the last
    // one of an object the bucket lacks.
    if matches!(outcome, Some(DetachBody::NotDurable { .. })) {
        return Err(CliError::NotDurable(
            "the volume is not durable and the lease was not released: keep the local copy (see above)"
                .to_owned(),
        )
        .into());
    }
    if a.release && !render::released(outcome.as_ref()) {
        return Err(CliError::NotReleased(
            "--release was given and the lease was not released (see above)".to_owned(),
        )
        .into());
    }
    Ok(())
}

/// Refuses a bucket URL that carries credentials, without echoing it: a
/// secret typed here must reach neither the daemon, nor a log, nor the
/// screen. `keys_from` says where the keys come from instead.
pub(crate) fn refuse_url_credentials(url: &str, keys_from: &str) -> Result<(), CliError> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return Err(CliError::Usage(format!(
            "the bucket URL must not carry credentials (user:password@): {keys_from}"
        )));
    }
    Ok(())
}

const DAEMON_KEYS: &str = "the daemon reads its keys from its own environment";

fn backend_add(
    c: &mut Client,
    a: BackendAddArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Failure> {
    refuse_url_credentials(&a.url, DAEMON_KEYS)?;
    let mut req = BackendAdd {
        name: a.name.clone(),
        url: a.url,
        id: a.id,
        role: a.role.into(),
        keep_store: a.keep_store,
        ack_plain: false,
        accept_warnings: a.accept_warnings,
    };
    Request::BackendAdd(req.clone())
        .validate()
        .map_err(|e| CliError::Usage(e.to_string()))?;
    let mode = crate::warn::volume_mode(c, &a.name)?;
    if let Some(w) = crate::warn::plain_backend_warning(mode) {
        let tty = crate::warn::Tty::stdin();
        if !crate::warn::confirm(w, a.yes, tty, &mut std::io::stdin().lock(), err)? {
            return Err(CliError::Other("aborted: the warning was not accepted".to_owned()).into());
        }
        req.ack_plain = true;
    }
    match c.call(Request::BackendAdd(req))? {
        Response::BackendAdded(b) => {
            render::backend_added(out, &a.name, &b)?;
            if mode != lunix_iface::ctl::VolumeMode::Plain {
                writeln!(err, "{}", crate::warn::KEY_MATERIAL_NOTE)?;
            }
            Ok(())
        }
        _ => Err(unexpected("backend add").into()),
    }
}

fn backend_ls(c: &mut Client, a: &BackendLsArgs, out: &mut dyn Write) -> Result<(), Failure> {
    match c.call(Request::BackendList(NameParam {
        name: a.name.clone(),
    }))? {
        Response::BackendList { backends } => {
            if a.json {
                json_out(out, &backends)
            } else {
                render::backend_list(out, &backends)?;
                Ok(())
            }
        }
        _ => Err(unexpected("backend ls").into()),
    }
}

fn import(
    c: &mut Client,
    a: ImportArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Failure> {
    if a.force {
        crate::warn::require_yes("--force", crate::warn::FORCE_CONSEQUENCE, a.yes, err)?;
    }
    refuse_url_credentials(&a.url, DAEMON_KEYS)?;
    let key_file = a
        .key_file
        .as_deref()
        .map(|p| abs(p, "--key-file"))
        .transpose()?;
    let wants_cred = key_file.is_some() || a.pass.wanted() || a.fingerprint.is_some();
    let cred = |passphrase| Credential {
        passphrase,
        key_file: key_file.clone(),
        fingerprint: a.fingerprint.clone(),
        mode: None,
    };
    let mut req = VolumeImport {
        name: a.name.clone(),
        url: a.url,
        dir: abs(&a.dir, "--dir")?,
        backend: a.backend,
        credential: wants_cred.then(|| cred(None)),
        force: a.force,
    };
    // Check everything but the secret before prompting for it.
    Request::VolumeImport(req.clone())
        .validate()
        .map_err(|e| CliError::Usage(e.to_string()))?;
    if wants_cred {
        req.credential = Some(cred(a.pass.read(false)?));
    }
    match c.call(Request::VolumeImport(req))? {
        Response::VolumeImported(v) => {
            render::imported(out, &a.name, &v)?;
            Ok(())
        }
        _ => Err(unexpected("volume import").into()),
    }
}

fn mode(c: &mut Client, a: &ModeCmdArgs, out: &mut dyn Write) -> Result<(), Failure> {
    let kind: lunix_iface::ctl::ModeKind = a.mode.into();
    if kind != lunix_iface::ctl::ModeKind::Async
        && (a.interval.is_some() || a.max_unsynced.is_some())
    {
        return Err(CliError::Usage(
            "--interval and --max-unsynced apply to the async mode only".to_owned(),
        )
        .into());
    }
    match c.call(Request::Mode(ModeRequest {
        name: a.name.clone(),
        mode: kind,
        interval_ms: a.interval,
        max_unsynced: a.max_unsynced,
    }))? {
        Response::Mode { mode, applied } => {
            render::mode_applied(out, &a.name, mode, applied)?;
            Ok(())
        }
        _ => Err(unexpected("mode").into()),
    }
}

fn json_out<T: Serialize>(out: &mut dyn Write, v: &T) -> Result<(), Failure> {
    let s = serde_json::to_string_pretty(v)
        .map_err(|_| CliError::Other("cannot encode the output".into()))?;
    writeln!(out, "{s}")?;
    Ok(())
}

/// Makes a path absolute (the daemon's working directory is not ours) and
/// checks it is valid UTF-8.
fn abs(p: &Path, what: &str) -> Result<String, CliError> {
    let a = std::path::absolute(p)
        .map_err(|e| CliError::Usage(format!("{what}: cannot make the path absolute: {e}")))?;
    a.into_os_string()
        .into_string()
        .map_err(|_| CliError::Usage(format!("{what}: the path is not valid UTF-8")))
}

fn create(
    c: &mut Client,
    a: CreateArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Failure> {
    let mode = a.mode.mode();
    let mut req = VolumeCreate {
        name: a.name,
        dir: abs(&a.dir, "--dir")?,
        size_bytes: a.size,
        chunk_size: a.chunk,
        mode,
        compress: a.compress,
        id_len: a.id_len,
        map_fanout: None,
        key_file: a
            .key_file
            .as_deref()
            .map(|p| abs(p, "--key-file"))
            .transpose()?,
        passphrase: None,
        store_max_percent: a.store_max_percent,
    };
    // Check everything but the secret before prompting for it.
    Request::VolumeCreate(req.clone())
        .validate()
        .map_err(|e| CliError::Usage(e.to_string()))?;
    if mode == lunix_iface::ctl::VolumeMode::Plain {
        writeln!(err, "{}", crate::warn::PLAIN_CREATE_WARNING)?;
    }
    req.passphrase = a.pass.read(true)?;
    match c.call(Request::VolumeCreate(req))? {
        Response::VolumeCreated(v) => {
            render::created(out, &v)?;
            if let Some(k) = &v.key_file {
                if let Some(w) = key_file_warning(Path::new(k)) {
                    writeln!(err, "{w}")?;
                }
            }
            Ok(())
        }
        _ => Err(unexpected("volume create").into()),
    }
}

/// A warning when the generated key file can be read by others. Silent when
/// the file cannot be inspected from here (another user's directory).
pub fn key_file_warning(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mode = meta.permissions().mode() & 0o777;
    (mode & 0o077 != 0).then(|| {
        format!(
            "warning: the key file {} has mode {mode:04o}; it should be 0600",
            crate::error::sanitize(&path.display().to_string())
        )
    })
}

fn list(c: &mut Client, a: &ListArgs, out: &mut dyn Write) -> Result<(), Failure> {
    match c.call(Request::VolumeList)? {
        Response::VolumeList { volumes } => {
            if a.json {
                json_out(out, &volumes)
            } else {
                render::volume_list(out, &volumes)?;
                Ok(())
            }
        }
        _ => Err(unexpected("volume list").into()),
    }
}

fn attach(
    c: &mut Client,
    a: AttachArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<(), Failure> {
    let name = a.name.clone();
    if a.steal {
        crate::warn::require_yes("--steal", crate::warn::STEAL_CONSEQUENCE, a.yes, err)?;
    }
    let key_file = a
        .key_file
        .as_deref()
        .map(|p| abs(p, "--key-file"))
        .transpose()?;
    let mut req = Attach {
        name: a.name,
        queues: a.queues,
        depth: a.depth,
        cpus: a.cpus,
        max_io_buf_bytes: a.max_io_buf,
        credential: None,
        on_journal_damage: a.on_journal_damage.map(Into::into),
        allow_unverifiable_fork: a.allow_unverifiable_fork,
        wait_ms: match a.wait {
            Some(crate::cli::WaitArg::Ms(ms)) => Some(ms),
            Some(crate::cli::WaitArg::Default) | None => None,
        },
        wait_default: a.wait == Some(crate::cli::WaitArg::Default),
        steal: a.steal,
        reclaim: a.reclaim,
        ..Attach::default()
    };
    let wants_cred = key_file.is_some()
        || a.pass.wanted()
        || a.fingerprint.is_some()
        || a.credential_mode.is_some();
    let cred = |passphrase| Credential {
        passphrase,
        key_file: key_file.clone(),
        fingerprint: a.fingerprint.clone(),
        mode: a.credential_mode.map(|m| match m {
            CredentialMode::Encrypted => lunix_iface::ctl::VolumeMode::Encrypted,
            CredentialMode::Integrity => lunix_iface::ctl::VolumeMode::Integrity,
        }),
    };
    if wants_cred {
        req.credential = Some(cred(None));
    }
    Request::Attach(req.clone())
        .validate()
        .map_err(|e| CliError::Usage(e.to_string()))?;
    if wants_cred {
        req.credential = Some(cred(a.pass.read(false)?));
    }
    match c.call(Request::Attach(req)) {
        Ok(Response::Attached(at)) => {
            render::attached(out, &name, &at)?;
            if at.first_attach {
                writeln!(err, "{}", render::FIRST_ATTACH_NOTE)?;
            }
            Ok(())
        }
        Ok(_) => Err(unexpected("attach").into()),
        Err(CliError::Daemon(e)) => {
            let hint = busy_hint(&e).or_else(|| attach_hint(e.code, &name));
            Err(Failure {
                error: CliError::Daemon(e),
                hint,
            })
        }
        Err(e) => Err(e.into()),
    }
}

fn one_status(c: &mut Client, name: &str) -> Result<VolumeStatusBody, CliError> {
    match c.call(Request::VolumeStatus(NameParam {
        name: name.to_owned(),
    }))? {
        Response::VolumeStatus(s) => Ok(*s),
        _ => Err(unexpected("status")),
    }
}

fn status(c: &mut Client, a: &StatusArgs, out: &mut dyn Write) -> Result<(), Failure> {
    if let Some(name) = &a.name {
        let s = one_status(c, name)?;
        return if a.json {
            json_out(out, &s)
        } else {
            render::status(out, &s)?;
            Ok(())
        };
    }
    let volumes = match c.call(Request::VolumeList)? {
        Response::VolumeList { volumes } => volumes,
        _ => return Err(unexpected("volume list").into()),
    };
    let mut all = Vec::with_capacity(volumes.len());
    for v in &volumes {
        all.push(one_status(c, &v.name)?);
    }
    if a.json {
        return json_out(out, &all);
    }
    if all.is_empty() {
        writeln!(out, "no volumes")?;
    }
    for (i, s) in all.iter().enumerate() {
        if i > 0 {
            writeln!(out)?;
        }
        render::status(out, s)?;
    }
    Ok(())
}

fn resize(c: &mut Client, a: ResizeArgs, out: &mut dyn Write) -> Result<(), Failure> {
    match c.call(Request::Resize(Resize {
        name: a.name.clone(),
        size_bytes: a.size,
    }))? {
        Response::Resized { size_bytes } => {
            writeln!(
                out,
                "resized {} to {}",
                crate::error::sanitize(&a.name),
                crate::parse::format_bytes(size_bytes)
            )?;
            Ok(())
        }
        _ => Err(unexpected("resize").into()),
    }
}

fn space(c: &mut Client, a: SpaceArgs, out: &mut dyn Write) -> Result<(), Failure> {
    let req = SpaceRequest {
        name: a.name.clone(),
        free_floor: a.floor,
        on_full: a.on_full.map(Into::into),
        full_timeout_ms: a.full_timeout,
        cache_max: a.cache_max,
    };
    match c.call(Request::Space(req))? {
        Response::Space(b) => {
            if a.json {
                json_out(out, &b)
            } else {
                render::space(out, &a.name, &b)?;
                Ok(())
            }
        }
        _ => Err(unexpected("space").into()),
    }
}

fn gc(c: &mut Client, a: &GcArgs, out: &mut dyn Write) -> Result<(), Failure> {
    if a.status {
        return match c.call(Request::GcStatus(NameParam {
            name: a.name.clone(),
        }))? {
            Response::GcStatus(g) => {
                if a.json {
                    json_out(out, &g)
                } else {
                    render::gc_status(out, &a.name, &g)?;
                    Ok(())
                }
            }
            _ => Err(unexpected("gc status").into()),
        };
    }
    if a.bucket_compare {
        return match c.call(Request::GcBucketCompare(NameParam {
            name: a.name.clone(),
        }))? {
            Response::GcBucketCompare(r) => {
                if a.json {
                    json_out(out, &r)
                } else {
                    render::bucket_compare(out, &a.name, &r)?;
                    Ok(())
                }
            }
            _ => Err(unexpected("gc --bucket-compare").into()),
        };
    }
    match c.call(Request::Gc(GcRequest {
        name: a.name.clone(),
        dry_run: a.dry_run,
        remote_scan: a.remote_scan,
    }))? {
        Response::Gc(g) => {
            if a.json {
                json_out(out, &g)
            } else {
                render::gc_summary(out, &a.name, &g)?;
                Ok(())
            }
        }
        _ => Err(unexpected("gc").into()),
    }
}
