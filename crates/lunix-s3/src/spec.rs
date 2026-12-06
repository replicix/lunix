//! `BackendSpec`: where a backend lives, parsed from `s3://bucket/prefix?...`
//! or read from `LUNIX_S3_<ID>_*` environment variables. Credentials are
//! kept apart ([`S3Credentials`]) and never written to a file.

use std::fmt;
use std::str::FromStr;

use lunix_iface::{Error, Result};
use object_store::path::Path;

/// The address of a bucket and a key prefix in it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BackendSpec {
    /// Bucket name.
    pub bucket: String,
    /// Key prefix (no leading or trailing slash, may be empty).
    pub prefix: String,
    /// Region; `None` leaves it to the AWS configuration chain.
    pub region: Option<String>,
    /// Endpoint URL for MinIO and other non-AWS providers.
    pub endpoint: Option<String>,
    /// Path-style addressing (`endpoint/bucket/key`).
    pub path_style: bool,
    /// Allow a plain `http://` endpoint (loopback MinIO).
    pub allow_http: bool,
}

/// Static credentials supplied by the caller. `Debug` shows nothing secret.
#[derive(Clone, PartialEq, Eq)]
pub struct S3Credentials {
    /// Access key id.
    pub access_key_id: String,
    /// Secret access key.
    pub secret_access_key: String,
    /// Session token for temporary credentials.
    pub session_token: Option<String>,
}

impl fmt::Debug for S3Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("S3Credentials")
            .field("access_key_id", &"<redacted>")
            .field("secret_access_key", &"<redacted>")
            .field(
                "session_token",
                &self.session_token.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

fn bad(why: &'static str) -> Error {
    Error::Invalid { why }
}

fn percent_decode(s: &str) -> Result<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while let Some(&c) = b.get(i) {
        if c == b'%' {
            let hex = s
                .get(i + 1..i + 3)
                .ok_or(bad("truncated percent escape in backend spec"))?;
            let v = u8::from_str_radix(hex, 16)
                .map_err(|_| bad("bad percent escape in backend spec"))?;
            out.push(v);
            i += 3;
        } else {
            out.push(c);
            i += 1;
        }
    }
    String::from_utf8(out).map_err(|_| bad("backend spec is not UTF-8"))
}

fn flag(v: &str) -> Result<bool> {
    match v {
        "1" | "true" | "yes" => Ok(true),
        "0" | "false" | "no" => Ok(false),
        _ => Err(bad("backend spec flag must be 0 or 1")),
    }
}

fn valid_bucket(b: &str) -> bool {
    (3..=63).contains(&b.len())
        && b.chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '.' || c == '-')
        && b.starts_with(|c: char| c.is_ascii_alphanumeric())
}

impl BackendSpec {
    fn checked(self) -> Result<Self> {
        if !valid_bucket(&self.bucket) {
            return Err(bad("bucket name is not valid"));
        }
        if !self.prefix.is_empty() {
            Path::parse(&self.prefix).map_err(|_| bad("prefix is not a valid bucket path"))?;
        }
        if let Some(ep) = &self.endpoint {
            let https = ep.starts_with("https://");
            let http = ep.starts_with("http://");
            if !(https || http) {
                return Err(bad("endpoint must start with http:// or https://"));
            }
            if http && !self.allow_http {
                return Err(bad("a plain http endpoint needs allow_http"));
            }
        }
        Ok(self)
    }

    /// Reads `LUNIX_S3_<ID>_{BUCKET,PREFIX,ENDPOINT,REGION,PATH_STYLE,ALLOW_HTTP}`
    /// through `var` (the process environment in production, a map in
    /// tests). `id` is upper-cased.
    pub fn from_env(id: &str, var: impl Fn(&str) -> Option<String>) -> Result<Self> {
        let id = id.to_ascii_uppercase();
        let get = |name: &str| var(&format!("LUNIX_S3_{id}_{name}")).filter(|v| !v.is_empty());
        let flag_of = |name: &str| -> Result<bool> {
            match get(name) {
                Some(v) => flag(&v),
                None => Ok(false),
            }
        };
        BackendSpec {
            bucket: get("BUCKET").ok_or(bad("LUNIX_S3_<ID>_BUCKET is not set"))?,
            prefix: get("PREFIX")
                .unwrap_or_default()
                .trim_matches('/')
                .to_string(),
            region: get("REGION"),
            endpoint: get("ENDPOINT"),
            path_style: flag_of("PATH_STYLE")?,
            allow_http: flag_of("ALLOW_HTTP")?,
        }
        .checked()
    }

    /// The credentials `LUNIX_S3_<ID>_{ACCESS_KEY_ID,SECRET_ACCESS_KEY,SESSION_TOKEN}`
    /// name; `None` when neither key variable is set (the AWS chain decides).
    pub fn credentials_from_env(
        id: &str,
        var: impl Fn(&str) -> Option<String>,
    ) -> Result<Option<S3Credentials>> {
        let id = id.to_ascii_uppercase();
        let get = |name: &str| var(&format!("LUNIX_S3_{id}_{name}")).filter(|v| !v.is_empty());
        match (get("ACCESS_KEY_ID"), get("SECRET_ACCESS_KEY")) {
            (None, None) => Ok(None),
            (Some(access_key_id), Some(secret_access_key)) => Ok(Some(S3Credentials {
                access_key_id,
                secret_access_key,
                session_token: get("SESSION_TOKEN"),
            })),
            _ => Err(bad(
                "access key id and secret access key must be set together",
            )),
        }
    }
}

impl FromStr for BackendSpec {
    type Err = Error;

    fn from_str(s: &str) -> Result<Self> {
        let rest = s
            .strip_prefix("s3://")
            .ok_or(bad("backend spec must start with s3://"))?;
        let (loc, query) = match rest.split_once('?') {
            Some((l, q)) => (l, Some(q)),
            None => (rest, None),
        };
        let (bucket, prefix) = loc.split_once('/').unwrap_or((loc, ""));
        let mut spec = BackendSpec {
            bucket: bucket.to_string(),
            prefix: prefix.trim_matches('/').to_string(),
            region: None,
            endpoint: None,
            path_style: false,
            allow_http: false,
        };
        for pair in query
            .into_iter()
            .flat_map(|q| q.split('&'))
            .filter(|p| !p.is_empty())
        {
            let (k, v) = pair
                .split_once('=')
                .ok_or(bad("backend spec option needs a value"))?;
            let v = percent_decode(v)?;
            match k {
                "region" => spec.region = Some(v),
                "endpoint" => spec.endpoint = Some(v),
                "path_style" => spec.path_style = flag(&v)?,
                "allow_http" => spec.allow_http = flag(&v)?,
                _ => return Err(bad("unknown backend spec option")),
            }
        }
        spec.checked()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_minio_style() {
        let s: BackendSpec = "s3://lunix-test/a/b/?region=us-east-1&endpoint=http%3A%2F%2F127.0.0.1%3A9000&path_style=1&allow_http=1"
            .parse()
            .expect("valid spec");
        assert_eq!(s.bucket, "lunix-test");
        assert_eq!(s.prefix, "a/b");
        assert_eq!(s.endpoint.as_deref(), Some("http://127.0.0.1:9000"));
        assert!(s.path_style && s.allow_http);
    }

    #[test]
    fn refuses_what_it_does_not_know() {
        for spec in [
            "http://bkt/p",
            "s3://B_B/p",
            "s3://abc/p?color=red",
            "s3://abc/p?endpoint=http%3A%2F%2Fx",
            "s3://abc/../p",
            "s3://abc/p?path_style=maybe",
        ] {
            assert!(spec.parse::<BackendSpec>().is_err(), "{spec}");
        }
    }

    #[test]
    fn env_and_credentials() {
        let env = |k: &str| match k {
            "LUNIX_S3_X_BUCKET" => Some("bkt-1".to_string()),
            "LUNIX_S3_X_ACCESS_KEY_ID" => Some("AKTEST1".to_string()),
            "LUNIX_S3_X_SECRET_ACCESS_KEY" => Some("SKTEST9".to_string()),
            _ => None,
        };
        let spec = BackendSpec::from_env("x", env).expect("env spec");
        assert_eq!(spec.bucket, "bkt-1");
        let creds = BackendSpec::credentials_from_env("x", env)
            .expect("creds")
            .expect("some");
        let shown = format!("{creds:?}");
        assert!(!shown.contains("AKTEST1") && !shown.contains("SKTEST9"));
        let half = |k: &str| (k == "LUNIX_S3_X_ACCESS_KEY_ID").then(|| "AKTEST1".to_string());
        assert!(BackendSpec::credentials_from_env("x", half).is_err());
    }
}
