//! `lunix fsck NAME --bucket URL`: the read-only check of a volume's bucket
//! (`lunix_fsck::check_bucket`, M15).
//!
//! The check writes nothing, to the bucket or to a local copy, so it needs no
//! detached volume and no daemon unless the volume's directory has to be asked
//! for. The volume is named by NAME: its uuid and the local copy (rollback
//! floor, condemned leftovers, `retain_last`) come from the local volume
//! directory, found as for the local check. A volume with no local copy is
//! named by `--volume UUID`. The S3 keys come from `LUNIX_S3_FSCK_*` in this
//! process's environment, never from the command line; the URL may not carry
//! them either, so no error text can echo one.
//!
//! Exit codes are those of the local check (0 clean, 1 warnings, 2 errors,
//! 3 volume lock busy, 6 no working credential, 64 usage); a bucket that
//! cannot be opened at all is 2, as in the `lunix-fsck` binary.

use std::io::Write;
use std::path::PathBuf;
use std::str::FromStr;

use lunix_format::VolumeUuid;
use lunix_fsck::{BucketOptions, Credentials};
use lunix_s3::{Backend, BackendConfig, BackendSpec};

use crate::error::{sanitize, CliError};
use crate::fsck::{exit_code, locate, print_report, read_volume_json, FsckArgs};

/// The most `retain_last` a volume may have (the `volume.json` bound).
const MAX_RETAIN_LAST: u32 = 1000;

/// What a `--bucket` command line asks for, resolved against the local copy.
#[derive(Debug)]
pub(crate) struct Plan {
    /// The bucket URL.
    pub url: String,
    /// The volume in the bucket.
    pub volume: VolumeUuid,
    /// The local copy, read only, when there is one.
    pub local: Option<PathBuf>,
    /// `--sample`, `--rate`, `--retain-last` and `--deep` applied.
    pub opts: BucketOptions,
}

/// Runs the bucket check.
pub(crate) fn run(
    args: &FsckArgs,
    out: &mut dyn Write,
    err: &mut dyn Write,
) -> Result<u8, CliError> {
    let mut plan = plan(args, err)?;
    plan.opts.credentials = Credentials {
        key_file: args.key_file.clone(),
        passphrase: args.pass.read(false)?,
    };
    if let Some(dir) = &plan.local {
        if let Err(why) = plan.opts.read_local(dir) {
            writeln!(err, "lunix: fsck: {}", sanitize(&why))?;
            return Ok(2);
        }
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .map_err(|e| CliError::Other(format!("cannot start the runtime: {e}")))?;
    let backend = match open(&plan.url, &rt) {
        Ok(b) => b,
        Err(Opened::Usage(why)) => return Err(CliError::Usage(why)),
        Err(Opened::Failed(why)) => {
            writeln!(
                err,
                "lunix: fsck: cannot open the bucket: {}",
                sanitize(&why)
            )?;
            return Ok(2);
        }
    };
    let report = lunix_fsck::check_bucket(&backend, plan.volume, &plan.opts);
    let code = exit_code(&report);
    print_report(&report, code, args.json, out)?;
    if !args.json && report.has("credential") {
        writeln!(
            out,
            "hint: give the key with --key-file FILE, or --passphrase (prompt) or --passphrase-fd N"
        )?;
    }
    Ok(code)
}

/// Resolves the command line: the volume, its local copy and the options.
pub(crate) fn plan(args: &FsckArgs, err: &mut dyn Write) -> Result<Plan, CliError> {
    let url = args
        .bucket
        .clone()
        .ok_or_else(|| CliError::Other("no bucket given".to_owned()))?;
    refuse_credentials(&url)?;
    let mut opts = BucketOptions {
        deep: args.deep,
        rate_bytes_per_sec: match args.rate {
            Some(0) => return Err(CliError::Usage("--rate needs bytes per second".to_owned())),
            r => r,
        },
        ..BucketOptions::default()
    };
    if let Some(s) = &args.sample {
        opts.sample_percent = match s.trim_end_matches('%').parse::<u8>() {
            Ok(n) if (1..=100).contains(&n) => n,
            _ => {
                return Err(CliError::Usage(
                    "--sample needs a percentage from 1 to 100".to_owned(),
                ))
            }
        };
    }
    let given = args
        .volume
        .as_deref()
        .map(|v| {
            VolumeUuid::from_str(v)
                .map_err(|_| CliError::Usage("--volume is not a volume uuid".to_owned()))
        })
        .transpose()?;
    // The local copy is optional only when the volume is named by --volume.
    let (volume, local) = match (locate(&args.name, args.dir.as_deref(), &args.socket), given) {
        (Ok(dir), given) => {
            let found = dir
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| VolumeUuid::from_str(n).ok())
                .ok_or_else(|| {
                    CliError::Other(format!(
                        "{} is not a volume directory named by its uuid",
                        sanitize(&dir.display().to_string())
                    ))
                })?;
            if given.is_some_and(|g| g != found) {
                return Err(CliError::Usage(format!(
                    "--volume is not the uuid of the local volume {}",
                    sanitize(&args.name)
                )));
            }
            if let Some(j) = read_volume_json(&dir) {
                opts.retain_last = j.retain_last;
            }
            (found, Some(dir))
        }
        (Err(CliError::Usage(_) | CliError::Daemon(_)), Some(g)) => {
            writeln!(
                err,
                "note: no local copy of {} was found: the rollback floor is not checked",
                sanitize(&args.name)
            )?;
            (g, None)
        }
        (Err(e), _) => return Err(e),
    };
    if let Some(n) = args.retain_last {
        if !(1..=MAX_RETAIN_LAST).contains(&n) {
            return Err(CliError::Usage(
                "--retain-last needs a number from 1 to 1000".to_owned(),
            ));
        }
        opts.retain_last = n;
    }
    Ok(Plan {
        url,
        volume,
        local,
        opts,
    })
}

/// Refuses a URL with `user:secret@` without echoing it.
fn refuse_credentials(url: &str) -> Result<(), CliError> {
    let rest = url.split_once("://").map_or(url, |(_, r)| r);
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return Err(CliError::Usage(
            "the bucket URL must not carry credentials (user:password@): they come from LUNIX_S3_FSCK_ACCESS_KEY_ID and LUNIX_S3_FSCK_SECRET_ACCESS_KEY"
                .to_owned(),
        ));
    }
    Ok(())
}

enum Opened {
    Usage(String),
    Failed(String),
}

/// Opens the bucket with the `LUNIX_S3_FSCK_*` environment.
fn open(url: &str, rt: &tokio::runtime::Runtime) -> Result<Backend, Opened> {
    let var = |n: &str| std::env::var(n).ok();
    let mut spec =
        BackendSpec::from_str(url).map_err(|e| Opened::Usage(format!("--bucket: {e}")))?;
    let env = BackendSpec::from_env("fsck", |n| {
        if n.ends_with("_BUCKET") {
            Some(spec.bucket.clone())
        } else {
            var(n)
        }
    })
    .map_err(|e| Opened::Usage(format!("LUNIX_S3_FSCK_*: {e}")))?;
    spec.endpoint = spec.endpoint.take().or(env.endpoint);
    spec.region = spec.region.take().or(env.region);
    spec.path_style |= env.path_style;
    spec.allow_http |= env.allow_http;
    let creds = BackendSpec::credentials_from_env("fsck", var)
        .map_err(|e| Opened::Usage(format!("credentials: {e}")))?;
    Backend::open(
        "fsck",
        &spec,
        creds,
        rt.handle().clone(),
        BackendConfig::default(),
    )
    .map_err(|e| Opened::Failed(e.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::secret_input::PassphraseArgs;
    use lunix_format::local::VolumeJson;

    const UUID: [u8; 16] = [0x41; 16];
    const BUCKET: &str = "s3://bkt/pre?region=r";

    fn args(root: &std::path::Path) -> FsckArgs {
        FsckArgs {
            name: "v1".to_owned(),
            dir: Some(root.to_owned()),
            deep: false,
            rebuild_index: false,
            repair: false,
            gc: false,
            truncate_tip: false,
            reset_floor: false,
            delete_orphans: false,
            repair_pins: false,
            bucket: Some(BUCKET.to_owned()),
            volume: None,
            sample: None,
            rate: None,
            retain_last: None,
            key_file: None,
            pass: PassphraseArgs::default(),
            json: false,
            socket: root.join("no-daemon.sock"),
        }
    }

    /// A root with one volume `v1` whose `retain_last` is 7.
    fn root_with_volume() -> (tempfile::TempDir, PathBuf) {
        let tmp = tempfile::tempdir().expect("tempdir");
        let dir = tmp.path().join(VolumeUuid(UUID).to_string());
        std::fs::create_dir_all(&dir).expect("volume dir");
        let mut json = VolumeJson::new("v1", &dir.to_string_lossy());
        json.retain_last = 7;
        std::fs::write(
            dir.join("volume.json"),
            json.to_json_pretty().expect("json"),
        )
        .expect("volume.json");
        (tmp, dir)
    }

    fn plan_of(a: &FsckArgs) -> (Result<Plan, CliError>, String) {
        let mut err = Vec::new();
        let p = plan(a, &mut err);
        (p, String::from_utf8(err).expect("utf-8"))
    }

    #[test]
    fn the_local_volume_gives_the_uuid_the_copy_and_retain_last() {
        let (tmp, dir) = root_with_volume();
        let (p, err) = plan_of(&args(tmp.path()));
        let p = p.expect("plan");
        assert_eq!(p.volume, VolumeUuid(UUID));
        assert_eq!(p.local.as_deref(), Some(dir.as_path()));
        assert_eq!(p.opts.retain_last, 7, "the volume's own retain_last");
        assert_eq!(p.url, BUCKET);
        assert!(err.is_empty(), "{err}");
    }

    #[test]
    fn the_flags_reach_the_bucket_options() {
        let (tmp, _) = root_with_volume();
        let mut a = args(tmp.path());
        a.deep = true;
        a.sample = Some("25%".to_owned());
        a.rate = Some(4096);
        a.retain_last = Some(3);
        let p = plan_of(&a).0.expect("plan");
        assert!(p.opts.deep);
        assert_eq!(p.opts.sample_percent, 25);
        assert_eq!(p.opts.rate_bytes_per_sec, Some(4096));
        assert_eq!(p.opts.retain_last, 3, "the flag beats the volume's value");
        // The defaults of an unflagged run.
        let p = plan_of(&args(tmp.path())).0.expect("plan");
        assert!(!p.opts.deep);
        assert_eq!(p.opts.sample_percent, 100);
        assert_eq!(p.opts.rate_bytes_per_sec, None);
    }

    #[test]
    fn bad_values_are_usage_errors() {
        let (tmp, _) = root_with_volume();
        type Edit = fn(&mut FsckArgs);
        let cases: [(&str, Edit); 6] = [
            ("sample 0", |a| a.sample = Some("0%".to_owned())),
            ("sample 101", |a| a.sample = Some("101".to_owned())),
            ("sample text", |a| a.sample = Some("x%".to_owned())),
            ("rate 0", |a| a.rate = Some(0)),
            ("retain 0", |a| a.retain_last = Some(0)),
            ("retain 1001", |a| a.retain_last = Some(1001)),
        ];
        for (what, edit) in cases {
            let mut a = args(tmp.path());
            edit(&mut a);
            assert!(
                matches!(plan_of(&a).0, Err(CliError::Usage(_))),
                "{what} is a usage error"
            );
        }
        let mut a = args(tmp.path());
        a.volume = Some("not-a-uuid".to_owned());
        assert!(matches!(plan_of(&a).0, Err(CliError::Usage(_))));
    }

    #[test]
    fn a_volume_uuid_that_is_not_the_local_ones_is_refused() {
        let (tmp, _) = root_with_volume();
        let mut a = args(tmp.path());
        a.volume = Some(VolumeUuid([0x42; 16]).to_string());
        assert!(matches!(plan_of(&a).0, Err(CliError::Usage(_))));
        a.volume = Some(VolumeUuid(UUID).to_string());
        assert!(plan_of(&a).0.is_ok(), "the same uuid is fine");
    }

    #[test]
    fn without_a_local_copy_the_volume_flag_names_the_volume_and_a_note_says_so() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let mut a = args(tmp.path());
        let (p, _) = plan_of(&a);
        assert!(
            matches!(p, Err(CliError::Daemon(_))),
            "no local copy and no --volume: not found"
        );
        a.volume = Some(VolumeUuid(UUID).to_string());
        let (p, err) = plan_of(&a);
        let p = p.expect("plan");
        assert_eq!(p.volume, VolumeUuid(UUID));
        assert!(p.local.is_none());
        assert_eq!(p.opts.retain_last, 2, "the library default");
        assert!(err.contains("no local copy of v1"), "{err}");
    }

    #[test]
    fn a_url_with_credentials_is_refused_and_never_echoed() {
        let (tmp, _) = root_with_volume();
        let mut a = args(tmp.path());
        a.bucket = Some("s3://AKIDX:SECRETX@bkt/pre".to_owned());
        match plan_of(&a).0 {
            Err(CliError::Usage(m)) => {
                assert!(!m.contains("SECRETX") && !m.contains("AKIDX"), "{m}");
            }
            other => panic!("expected a usage error, got {other:?}"),
        }
    }
}
