//! `lunix doctor s3://...`: may this bucket be an authority, and how fast is it.
//!
//! The probe runs in this process with the caller's credentials and needs no
//! daemon: `LUNIX_S3_<ID>_ACCESS_KEY_ID`, `_SECRET_ACCESS_KEY` and
//! `_SESSION_TOKEN` of the environment (id `--id`, default `DOCTOR`), or the
//! AWS credential chain when none is set. The probes live in
//! [`lunix_s3::doctor`]; this module is the command line around them.
//!
//! Exit codes: 0 authority-capable, 1 capable with warnings, 2 not capable,
//! mirror-only, or the run could not finish (a bad argument included).

use std::io::Write;
use std::process::ExitCode;

use clap::Args;
use lunix_s3::doctor::{run_blocking, Options};
use lunix_s3::BackendSpec;

/// Arguments of `lunix doctor`.
#[derive(Debug, Args)]
#[command(after_help = "\
The bucket is s3://BUCKET[/PREFIX][?region=R&endpoint=URL&path_style=1&allow_http=1].
Everything the probe writes goes under PREFIX/lunix-doctor/<run-id>/ and is removed.
A default run sends at most 400 requests and moves at most 64 MiB; --thorough raises
that to 10000 requests and 3 GB.
Exit codes: 0 authority-capable, 1 capable with warnings, 2 not capable or cannot run.")]
pub struct DoctorArgs {
    /// The bucket to probe.
    pub url: String,

    /// Print the report as JSON instead of a table.
    #[arg(long)]
    pub json: bool,

    /// The full P0.10 sweep: 20 create and 100 swap rounds, 16 MiB objects.
    #[arg(long)]
    pub thorough: bool,

    /// Names the environment variables the credentials are read from
    /// (`LUNIX_S3_<ID>_ACCESS_KEY_ID` and so on).
    #[arg(long, value_name = "ID", default_value = "doctor")]
    pub id: String,
}

/// Runs `lunix doctor`.
pub fn run_doctor(args: &DoctorArgs) -> ExitCode {
    run_doctor_to(
        args,
        &mut std::io::stdout().lock(),
        &mut std::io::stderr().lock(),
    )
}

/// [`run_doctor`] with the output streams given.
pub fn run_doctor_to(args: &DoctorArgs, out: &mut dyn Write, err: &mut dyn Write) -> ExitCode {
    match doctor(args, out) {
        Ok(code) => ExitCode::from(code),
        Err(why) => {
            // A closed error stream leaves nothing to say; the exit code still does.
            let _ = writeln!(err, "lunix: doctor: {why}");
            ExitCode::from(2)
        }
    }
}

fn doctor(args: &DoctorArgs, out: &mut dyn Write) -> Result<u8, String> {
    let spec: BackendSpec = args.url.parse().map_err(|e| format!("{e}"))?;
    let creds = BackendSpec::credentials_from_env(&args.id, |k| std::env::var(k).ok())
        .map_err(|e| format!("{e}"))?;
    let opts = Options {
        thorough: args.thorough,
        budget: None,
    };
    let report = run_blocking(&spec, creds, &opts).map_err(|e| format!("{e}"))?;
    let text = if args.json {
        report
            .json()
            .map_err(|e| format!("the report cannot be written as JSON: {e}"))?
    } else {
        report.table()
    };
    writeln!(out, "{}", text.trim_end()).map_err(|e| format!("cannot write the report: {e}"))?;
    Ok(report.exit_code)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(url: &str) -> DoctorArgs {
        DoctorArgs {
            url: url.into(),
            json: false,
            thorough: false,
            id: "doctor".into(),
        }
    }

    #[test]
    fn a_bad_address_is_refused_before_any_request() {
        let (mut out, mut err) = (Vec::new(), Vec::new());
        let code = run_doctor_to(&args("http://bucket/x"), &mut out, &mut err);
        assert!(
            out.is_empty(),
            "nothing is reported for an address that does not parse"
        );
        let text = String::from_utf8(err).expect("utf-8");
        assert!(text.contains("must start with s3://"), "{text}");
        assert_eq!(format!("{code:?}"), format!("{:?}", ExitCode::from(2)));
    }

    #[test]
    fn half_a_credential_pair_is_refused() {
        let spec = "s3://bucket-name/p?region=r&endpoint=http://127.0.0.1:9&allow_http=1";
        assert!(
            spec.parse::<BackendSpec>().is_ok(),
            "the address itself is fine"
        );
        let var = |k: &str| (k == "LUNIX_S3_HALF_ACCESS_KEY_ID").then(|| "id".to_string());
        assert!(BackendSpec::credentials_from_env("half", var).is_err());
    }
}
