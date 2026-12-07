//! The advisory `head` object (FZ1): `<commit_seq:016x>\n`, UTF-8, written
//! with a plain PUT on the bulk lane after a commit's publication, best
//! effort. A reader parses it tolerantly: a missing or unparsable body is "no
//! hint", and tip discovery never depends on it for correctness.

use bytes::Bytes;
use lunix_format::paths;
use lunix_format::CommitSeq;
use lunix_iface::{ErrorKind, Result};
use lunix_s3::{Backend, Lane};

/// Reads the hint out of a `head` body: ASCII whitespace around 1 to 16 hex
/// digits (either case). Anything else is `None`.
pub fn parse_head(body: &[u8]) -> Option<CommitSeq> {
    let text = std::str::from_utf8(body).ok()?;
    let digits = text.trim_matches(|c: char| c.is_ascii_whitespace());
    if digits.is_empty() || digits.len() > 16 || !digits.bytes().all(|b| b.is_ascii_hexdigit()) {
        return None;
    }
    u64::from_str_radix(digits, 16).ok().map(CommitSeq)
}

/// The body `publish_head` writes: `<seq:016x>\n` (17 bytes).
pub fn head_body(seq: CommitSeq) -> Vec<u8> {
    format!("{:016x}\n", seq.0).into_bytes()
}

/// Writes the advisory `head` for `seq` (bulk lane, unconditional). The error
/// is returned for the caller to count and drop: a missed `head` costs the
/// next attach one LIST, never correctness.
///
/// # Errors
/// The client's error.
pub fn publish_head(backend: &Backend, seq: CommitSeq) -> Result<()> {
    let key = backend.volume_key(&paths::head())?;
    backend
        .put_plain(&key, Bytes::from(head_body(seq)), Lane::Bulk)
        .map(|_| ())
}

/// Reads and parses `head`. A 404 and a body that does not parse are "no
/// hint"; a failure to read it at all (a timeout or a refusal after the
/// client's retries) is an error, not "no hint": discovery without a readable
/// hint can take a lagging LIST at its word, and the attach retries instead.
pub(crate) fn read_head(backend: &Backend) -> Result<Option<CommitSeq>> {
    let key = backend.volume_key(&paths::head())?;
    match backend.get(&key, 64) {
        Ok(got) => Ok(parse_head(&got.body)),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_head_is_tolerant_and_strict_about_digits() {
        assert_eq!(parse_head(b"000000000000002a\n"), Some(CommitSeq(42)));
        assert_eq!(parse_head(b"  2A \r\n"), Some(CommitSeq(42)));
        assert_eq!(parse_head(b"0"), Some(CommitSeq(0)));
        for bad in [
            &b""[..],
            b"\n",
            b"0x2a",
            b"ffffffffffffffff0",
            b"2a\n3b",
            b"\xff\xfe",
            b"-1",
        ] {
            assert_eq!(parse_head(bad), None, "{bad:?}");
        }
        assert_eq!(head_body(CommitSeq(42)), b"000000000000002a\n");
        assert_eq!(head_body(CommitSeq(42)).len(), 17);
    }
}
