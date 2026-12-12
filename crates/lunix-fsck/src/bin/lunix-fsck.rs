//! `lunix-fsck`: offline checker and repairer of a local volume.

use std::path::PathBuf;
use std::process::ExitCode;

use lunix_fsck::{check, Credentials, Options};
use lunix_iface::ctl::Secret;

const USAGE: &str = "\
usage: lunix-fsck [options] <volume-dir>
       lunix-fsck --bucket <s3://bucket[/prefix]> --volume <uuid> [options]

  --deep                 open every extent (tag or AEAD, id)
  --json                 machine-readable output
  --key-file <path>      key file of a keyed volume
  --passphrase-fd <N>    read the passphrase (bytes, one trailing newline removed)
                         from file descriptor N; never from argv or the environment
  --scratch-dir <dir>    where the private scratch copy of the index goes
                         (default: next to the volume directory)
  --rebuild-index        rewrite the index from the footers
  --repair               safe repairs: remove *.tmp and *.open, rebuild a
                         damaged index, rewrite a damaged checkpoint
  --delete-orphans       with --repair: delete unreferenced segments and packs
  --gc                   with --repair: finish a pending GC pass
  --truncate-tip         with --repair: move the damaged tip aside, make the
                         previous commit the tip, zero the checkpoint and
                         lower the rollback floor (loses journal records C9
                         already reclaimed)
  --reset-floor          with --repair: set the rollback floor to the verified tip
  --repair-pins          with --repair: replace a rejected state/pins from the
                         verified tip (gives up max_keyring_seq, max_epoch, the pin)

bucket mode (read only: never writes to the bucket or to a local volume):
  --bucket <url>         check the bucket instead of a local directory; the S3
                         credentials come from LUNIX_S3_FSCK_ACCESS_KEY_ID and
                         LUNIX_S3_FSCK_SECRET_ACCESS_KEY (or the AWS chain);
                         LUNIX_S3_FSCK_{ENDPOINT,REGION,PATH_STYLE,ALLOW_HTTP}
                         fill what the URL does not say; none is ever printed
  --volume <uuid>        the volume in the bucket (required with --bucket)
  --sample <N>%          with --deep: open about N percent of the extents
  --rate <bytes/s>       pace the bulk reads
  --retain-last <N>      the volume's retain_last (default 2), for chain_floor
  --local-dir <dir>      a local copy of the volume: its state/pins gives the
                         rollback floor and max_epoch, state/gc/condemned the
                         expected leftovers (read only)
  --deep --key-file --passphrase-fd --json work as above

exit status: 0 clean, 1 warnings only, 2 errors, 64 usage
";

fn main() -> ExitCode {
    let mut opts = Options::default();
    let mut json = false;
    let mut dir: Option<PathBuf> = None;
    let mut creds = Credentials::default();
    let mut bucket: Option<String> = None;
    let mut volume: Option<String> = None;
    let mut bopts = lunix_fsck::BucketOptions::default();
    let mut local_dir: Option<PathBuf> = None;
    let mut sample = false;
    let mut args = std::env::args().skip(1);
    while let Some(a) = args.next() {
        match a.as_str() {
            "--deep" => opts.deep = true,
            "--json" => json = true,
            "--rebuild-index" => opts.rebuild_index = true,
            "--repair" => opts.repair = true,
            "--delete-orphans" => opts.delete_orphans = true,
            "--gc" => opts.gc = true,
            "--truncate-tip" => opts.truncate_tip = true,
            "--reset-floor" => opts.reset_floor = true,
            "--key-file" => match args.next() {
                Some(p) => creds.key_file = Some(PathBuf::from(p)),
                None => return usage("--key-file needs a path"),
            },
            "--passphrase-fd" => match args.next().and_then(|v| v.parse::<u32>().ok()) {
                Some(fd) => match read_passphrase_fd(fd) {
                    Ok(p) => creds.passphrase = Some(p),
                    Err(why) => return usage(&why),
                },
                None => return usage("--passphrase-fd needs a descriptor number"),
            },
            "--scratch-dir" => match args.next() {
                Some(p) => opts.scratch_dir = Some(PathBuf::from(p)),
                None => return usage("--scratch-dir needs a path"),
            },
            "--repair-pins" => opts.repair_pins = true,
            "--bucket" => match args.next() {
                Some(u) => bucket = Some(u),
                None => return usage("--bucket needs a URL"),
            },
            "--volume" => match args.next() {
                Some(u) => volume = Some(u),
                None => return usage("--volume needs a uuid"),
            },
            "--sample" => match args.next().as_deref().map(|v| v.trim_end_matches('%')) {
                Some(v) => match v.parse::<u8>() {
                    Ok(n) if (1..=100).contains(&n) => {
                        bopts.sample_percent = n;
                        sample = true;
                    }
                    _ => return usage("--sample needs a percentage from 1 to 100"),
                },
                None => return usage("--sample needs a percentage"),
            },
            "--rate" => match args.next().and_then(|v| v.parse::<u64>().ok()) {
                Some(n) if n > 0 => bopts.rate_bytes_per_sec = Some(n),
                _ => return usage("--rate needs bytes per second"),
            },
            "--retain-last" => match args.next().and_then(|v| v.parse::<u32>().ok()) {
                Some(n) if (1..=1000).contains(&n) => bopts.retain_last = n,
                _ => return usage("--retain-last needs a number from 1 to 1000"),
            },
            "--local-dir" => match args.next() {
                Some(p) => local_dir = Some(PathBuf::from(p)),
                None => return usage("--local-dir needs a path"),
            },
            "-h" | "--help" => {
                print!("{USAGE}");
                return ExitCode::SUCCESS;
            }
            s if s.starts_with("--") => return usage("unknown option"),
            _ => {
                if dir.replace(PathBuf::from(a)).is_some() {
                    return usage("one volume directory only");
                }
            }
        }
    }
    if let Some(url) = bucket {
        let repairs = opts.repair
            || opts.rebuild_index
            || opts.delete_orphans
            || opts.gc
            || opts.truncate_tip
            || opts.reset_floor
            || opts.repair_pins;
        if repairs || dir.is_some() {
            return usage("--bucket is read only and takes no volume directory or repair flag");
        }
        if sample && !opts.deep {
            return usage("--sample needs --deep");
        }
        bopts.deep = opts.deep;
        bopts.credentials = creds;
        return run_bucket(&url, volume.as_deref(), bopts, local_dir.as_deref(), json);
    }
    if volume.is_some() || local_dir.is_some() {
        return usage("--volume and --local-dir belong to --bucket");
    }
    let Some(dir) = dir else {
        return usage("missing the volume directory");
    };
    opts.credentials = creds;
    let report = check(&dir, &opts);
    if json {
        println!("{}", report.to_json());
    } else {
        print!("{}", report.render_text());
    }
    ExitCode::from(u8::try_from(report.exit_code()).unwrap_or(2))
}

/// Opens the bucket and runs the bucket check. Exit 64 for a bad argument,
/// 2 when the bucket cannot be opened (reported as an error finding in the
/// JSON/text of a run that got that far; here nothing was read).
fn run_bucket(
    url: &str,
    volume: Option<&str>,
    mut bopts: lunix_fsck::BucketOptions,
    local_dir: Option<&std::path::Path>,
    json: bool,
) -> ExitCode {
    use std::str::FromStr;
    let Some(volume) = volume else {
        return usage("--bucket needs --volume <uuid>");
    };
    let Ok(volume) = lunix_format::VolumeUuid::from_str(volume) else {
        return usage("--volume is not a volume uuid");
    };
    if let Some(dir) = local_dir {
        if let Err(why) = bopts.read_local(dir) {
            eprintln!("lunix-fsck: {why}");
            return ExitCode::from(2);
        }
    }
    let var = |n: &str| std::env::var(n).ok();
    let mut spec = match lunix_s3::BackendSpec::from_str(url) {
        Ok(s) => s,
        Err(e) => return usage(&format!("--bucket: {}", redact_userinfo(&e.to_string()))),
    };
    match lunix_s3::BackendSpec::from_env("fsck", |n| {
        if n.ends_with("_BUCKET") {
            Some(spec.bucket.clone())
        } else {
            var(n)
        }
    }) {
        Ok(env) => {
            spec.endpoint = spec.endpoint.take().or(env.endpoint);
            spec.region = spec.region.take().or(env.region);
            spec.path_style |= env.path_style;
            spec.allow_http |= env.allow_http;
        }
        Err(e) => return usage(&format!("LUNIX_S3_FSCK_*: {e}")),
    }
    let creds = match lunix_s3::BackendSpec::credentials_from_env("fsck", var) {
        Ok(c) => c,
        Err(e) => return usage(&format!("credentials: {e}")),
    };
    let rt = match tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
    {
        Ok(rt) => rt,
        Err(e) => {
            eprintln!("lunix-fsck: cannot start the runtime: {e}");
            return ExitCode::from(2);
        }
    };
    let backend = match lunix_s3::Backend::open(
        "fsck",
        &spec,
        creds,
        rt.handle().clone(),
        lunix_s3::BackendConfig::default(),
    ) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("lunix-fsck: cannot open the bucket: {e}");
            return ExitCode::from(2);
        }
    };
    let report = lunix_fsck::check_bucket(&backend, volume, &bopts);
    if json {
        println!("{}", report.to_json());
    } else {
        print!("{}", report.render_text());
    }
    ExitCode::from(u8::try_from(report.exit_code()).unwrap_or(2))
}

/// `text` with the userinfo of every `scheme://user:secret@host` removed (a
/// URL given on the command line may carry a secret and an error may echo it).
fn redact_userinfo(text: &str) -> String {
    let mut out = String::new();
    let mut rest = text;
    while let Some(i) = rest.find("://") {
        let (head, tail) = rest.split_at(i + 3);
        out.push_str(head);
        // A secret may contain `/` (AWS secret keys do), so the authority is
        // not cut at the first `/`: it ends at the last `@` of the word. A
        // `@` in a path then costs the host its text, never a secret its
        // redaction.
        let end = tail.find(char::is_whitespace).unwrap_or(tail.len());
        match tail.get(..end).and_then(|word| word.rfind('@')) {
            Some(at) => {
                out.push_str("<redacted>@");
                rest = tail.get(at + 1..).unwrap_or_default();
            }
            None => rest = tail,
        }
    }
    out.push_str(rest);
    out
}

fn usage(why: &str) -> ExitCode {
    eprintln!("lunix-fsck: {why}\n\n{USAGE}");
    ExitCode::from(64)
}

/// The longest passphrase accepted.
const MAX_PASSPHRASE: usize = 4096;

/// Reads descriptor `fd` through `/proc/self/fd` (no unsafe code: the crate
/// forbids it) into one preallocated buffer, so nothing is copied by a
/// reallocation. Any bytes are accepted; one trailing `\n` (or `\r\n`) goes.
fn read_passphrase_fd(fd: u32) -> Result<Secret, String> {
    use std::io::Read;
    let mut f = std::fs::File::open(format!("/proc/self/fd/{fd}"))
        .map_err(|e| format!("cannot read descriptor {fd}: {e}"))?;
    let mut buf: Vec<u8> = Vec::with_capacity(MAX_PASSPHRASE + 2);
    f.by_ref()
        .take(MAX_PASSPHRASE as u64 + 1)
        .read_to_end(&mut buf)
        .map_err(|e| format!("cannot read descriptor {fd}: {e}"))?;
    if buf.last() == Some(&b'\n') {
        buf.pop();
        if buf.last() == Some(&b'\r') {
            buf.pop();
        }
    }
    if buf.is_empty() || buf.len() > MAX_PASSPHRASE {
        return Err("the passphrase is empty or longer than 4096 bytes".to_owned());
    }
    Ok(Secret::new(buf))
}

#[cfg(test)]
mod tests {
    use super::redact_userinfo;

    #[test]
    fn userinfo_of_a_url_in_a_message_is_removed() {
        assert_eq!(
            redact_userinfo("bad url s3://AKIA:s3cret@bucket/pre fix: no"),
            "bad url s3://<redacted>@bucket/pre fix: no"
        );
        // A secret with `/` is redacted whole.
        let out = redact_userinfo("bad s3://AK:se/cret+x@bucket/p q");
        assert_eq!(out, "bad s3://<redacted>@bucket/p q");
        assert!(!out.contains("cret"));
        // Fail closed: an `@` in a path is taken for userinfo.
        assert_eq!(
            redact_userinfo("bad url s3://bucket/a@b"),
            "bad url s3://<redacted>@b"
        );
        assert_eq!(redact_userinfo("no url"), "no url");
    }
}
