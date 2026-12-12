//! Warnings about plain volumes (D16, DESIGN §16).

use std::io::{BufRead, IsTerminal, Write};

use lunix_iface::ctl::{Request, Response, VolumeMode};

use crate::client::Client;
use crate::error::CliError;

/// Printed on stderr by `volume create --plain`.
pub const PLAIN_CREATE_WARNING: &str = "\
warning: this is a plain volume. Plain mode detects corruption only: its
checksums are unkeyed, so it protects against nobody who can write to the
volume's storage. It has no key material and no key slots, and its mode can
never be changed. Use the default integrity mode or --encrypt to detect
tampering.";

/// Printed (and confirmed) before a backend is added to a plain volume.
pub const PLAIN_BACKEND_WARNING: &str = "\
warning: this volume is plain. Plain mode detects corruption only: with a
backend added, anyone who can write to the bucket can change the volume's
contents without detection, and nothing in the volume can be authenticated.
The mode is fixed in the descriptor and cannot be changed later.";

/// Printed by `attach --steal` before anything is sent.
pub const STEAL_CONSEQUENCE: &str = "\
warning: --steal takes a lease that is still live. The other host's unpublished
commits are lost when it is fenced, and its in-flight bucket deletes may still
land: this voids the delete fence of that host.";

/// Printed by `volume import --force` before anything is sent.
pub const FORCE_CONSEQUENCE: &str = "\
warning: --force imports a volume whose CONFIG says it is detached from its
backends.";

/// Printed on stderr after a successful `backend add` of a keyed volume (G14).
pub const KEY_MATERIAL_NOTE: &str = "\
note: the bucket does not hold this volume's key. To import the volume on
another host you need its key file (integrity.key) or a passphrase slot; keep a
copy of it.";

/// How the operator can answer a question: the stream of the answer and
/// whether it is a terminal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Tty(pub bool);

impl Tty {
    /// Whether standard input is a terminal.
    pub fn stdin() -> Self {
        Self(std::io::stdin().is_terminal())
    }
}

/// The volume's mode, from a status call.
///
/// # Errors
/// Whatever the status call returns, and `Protocol` for an unexpected reply.
pub fn volume_mode(client: &mut Client, name: &str) -> Result<VolumeMode, CliError> {
    match client.call(Request::VolumeStatus(lunix_iface::ctl::NameParam {
        name: name.to_owned(),
    }))? {
        Response::VolumeStatus(s) => Ok(s.mode),
        _ => Err(CliError::Protocol(
            "unexpected reply to a status request".to_owned(),
        )),
    }
}

/// The backend warning when `mode` is plain.
pub fn plain_backend_warning(mode: VolumeMode) -> Option<&'static str> {
    (mode == VolumeMode::Plain).then_some(PLAIN_BACKEND_WARNING)
}

/// Prints `warning` and asks to continue unless `yes`; true to go ahead. Only
/// a line starting with `y` or `Y` is a yes. Without `yes` and without a
/// terminal nothing is read: closed or piped input must not answer for the
/// operator.
///
/// # Errors
/// `Usage` ("needs --yes") when there is no terminal and no `yes`; I/O
/// failure on the streams.
pub fn confirm<R: BufRead, W: Write + ?Sized>(
    warning: &str,
    yes: bool,
    tty: Tty,
    input: &mut R,
    err: &mut W,
) -> Result<bool, CliError> {
    writeln!(err, "{warning}")?;
    if yes {
        return Ok(true);
    }
    if !tty.0 {
        return Err(CliError::Usage(
            "needs --yes: standard input is not a terminal, so the warning above cannot be answered"
                .to_owned(),
        ));
    }
    write!(err, "Continue? [y/N] ")?;
    err.flush()?;
    let mut line = String::new();
    input.read_line(&mut line)?;
    Ok(matches!(
        line.trim_start().bytes().next(),
        Some(b'y' | b'Y')
    ))
}

/// Prints the consequence of `flag` and requires `--yes` for it, always: a
/// terminal answer does not stand in for the flag.
///
/// # Errors
/// `Usage` ("needs --yes") without `yes`; I/O failure on the stream.
pub fn require_yes<W: Write + ?Sized>(
    flag: &str,
    consequence: &str,
    yes: bool,
    err: &mut W,
) -> Result<(), CliError> {
    writeln!(err, "{consequence}")?;
    if yes {
        return Ok(());
    }
    Err(CliError::Usage(format!(
        "{flag} needs --yes to go ahead (run it again with --yes once you accept the above)"
    )))
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use super::*;

    #[test]
    fn confirm_accepts_only_yes_on_a_terminal() {
        for (input, want) in [
            ("y\n", true),
            ("Yes\n", true),
            ("n\n", false),
            ("\n", false),
            ("", false),
        ] {
            let mut err = Vec::new();
            let got = confirm(
                "w",
                false,
                Tty(true),
                &mut Cursor::new(input.as_bytes()),
                &mut err,
            )
            .unwrap();
            assert_eq!(got, want, "{input:?}");
        }
        let mut err = Vec::new();
        assert!(confirm("w", true, Tty(false), &mut Cursor::new(&b""[..]), &mut err).unwrap());
        assert_eq!(String::from_utf8(err).unwrap(), "w\n");
    }

    #[test]
    fn without_a_terminal_and_without_yes_nothing_is_read() {
        // The input would say yes: it must not be consulted.
        let mut input = Cursor::new(&b"y\n"[..]);
        let mut err = Vec::new();
        let e = confirm("w", false, Tty(false), &mut input, &mut err).unwrap_err();
        assert!(
            matches!(&e, CliError::Usage(m) if m.contains("needs --yes")),
            "{e}"
        );
        assert_eq!(input.position(), 0);
        assert_eq!(String::from_utf8(err).unwrap(), "w\n");
    }

    #[test]
    fn require_yes_prints_the_consequence_and_insists_on_the_flag() {
        let mut err = Vec::new();
        let e = require_yes("--steal", "consequence", false, &mut err).unwrap_err();
        assert!(
            matches!(&e, CliError::Usage(m) if m.contains("--steal needs --yes")),
            "{e}"
        );
        assert_eq!(String::from_utf8(err).unwrap(), "consequence\n");
        let mut err = Vec::new();
        require_yes("--steal", "consequence", true, &mut err).unwrap();
        assert_eq!(String::from_utf8(err).unwrap(), "consequence\n");
    }

    #[test]
    fn only_plain_gets_the_backend_warning() {
        assert_eq!(
            plain_backend_warning(VolumeMode::Plain),
            Some(PLAIN_BACKEND_WARNING)
        );
        assert_eq!(plain_backend_warning(VolumeMode::Integrity), None);
        assert_eq!(plain_backend_warning(VolumeMode::Encrypted), None);
    }
}
