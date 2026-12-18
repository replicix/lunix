//! Credential resolution per backend (ADR-24 item 5, G14b).
//!
//! The daemon reads a backend's keys from its own environment, never from
//! `lunixd.toml` and never from a request. Order, first hit wins:
//!
//! 1. the environment: `<prefix>_ACCESS_KEY_ID`, `<prefix>_SECRET_ACCESS_KEY`
//!    and optionally `<prefix>_SESSION_TOKEN`, `<prefix>` being
//!    `backend.<id>.env_prefix` (default `LUNIX_S3_<ID>`); one key without the
//!    other is an error;
//! 2. `backend.<id>.profile`: the static keys of that profile in the shared
//!    credentials file (`AWS_SHARED_CREDENTIALS_FILE`, else
//!    `$HOME/.aws/credentials`); a missing profile is an error, never a
//!    fall-through to the chain;
//! 3. neither configured: with `backend.<id>.chain = true` the AWS chain
//!    decides at open ([`Credentials::Chain`]); otherwise an error
//!    ([`CredentialError::NoSource`]), never a silent fall-through.
//!
//! Values live only in [`S3Credentials`] (redacting `Debug`). Error texts name
//! variables and profiles, never a value.

use lunix_s3::{BackendSpec, S3Credentials};

use crate::config::BackendConf;

/// What the resolution found.
#[derive(Debug)]
pub enum Credentials {
    /// Static keys.
    Static(S3Credentials),
    /// None named: the AWS credential chain decides when the client opens.
    Chain,
}

impl Credentials {
    /// The static keys, if any.
    pub fn into_static(self) -> Option<S3Credentials> {
        match self {
            Self::Static(c) => Some(c),
            Self::Chain => None,
        }
    }
}

/// Why resolution failed.
#[derive(Debug, thiserror::Error)]
pub enum CredentialError {
    /// The environment variables are inconsistent.
    #[error("environment credentials: {0}")]
    Env(String),
    /// The shared credentials file could not be read.
    #[error("profile {profile:?}: the shared credentials file cannot be read")]
    FileUnreadable {
        /// The profile name.
        profile: String,
    },
    /// The profile is not in the file.
    #[error("profile {profile:?} is not in the shared credentials file")]
    ProfileMissing {
        /// The profile name.
        profile: String,
    },
    /// No keys in the environment, no profile, and the chain was not asked for
    /// (`backend.<id>.chain = true`).
    #[error(
        "no credentials: set the environment variables of prefix {prefix}, a profile, or backend.{id}.chain = true"
    )]
    NoSource {
        /// The backend id.
        id: String,
        /// The environment prefix that was read.
        prefix: String,
    },
    /// The profile has no static key pair (SSO and role profiles are not
    /// supported here; use the environment or the AWS chain).
    #[error("profile {profile:?} has no static access key pair")]
    ProfileIncomplete {
        /// The profile name.
        profile: String,
    },
}

/// The text of the shared credentials file, if it can be read.
pub fn read_shared_credentials_file() -> Option<String> {
    let path = match std::env::var_os("AWS_SHARED_CREDENTIALS_FILE") {
        Some(p) if !p.is_empty() => std::path::PathBuf::from(p),
        _ => std::path::PathBuf::from(std::env::var_os("HOME")?)
            .join(".aws")
            .join("credentials"),
    };
    std::fs::read_to_string(path).ok()
}

/// Resolves backend `id`'s credentials from `env` and, for a configured
/// profile, the shared credentials file text from `file`.
///
/// # Errors
/// [`CredentialError`].
pub fn resolve(
    id: &str,
    conf: &BackendConf,
    env: &dyn Fn(&str) -> Option<String>,
    file: &dyn Fn() -> Option<String>,
) -> Result<Credentials, CredentialError> {
    let prefix = conf.env_prefix_for(id);
    // `credentials_from_env` reads `LUNIX_S3_<ID>_<FIELD>`; map that name onto
    // the configured prefix.
    let fixed = format!("LUNIX_S3_{}_", id.to_ascii_uppercase());
    let mapped = |name: &str| {
        let field = name.strip_prefix(&fixed)?;
        env(&format!("{prefix}_{field}"))
    };
    match BackendSpec::credentials_from_env(id, mapped) {
        Ok(Some(c)) => return Ok(Credentials::Static(c)),
        Ok(None) => {}
        Err(e) => return Err(CredentialError::Env(e.to_string())),
    }
    let Some(profile) = &conf.profile else {
        if !conf.chain {
            return Err(CredentialError::NoSource {
                id: id.to_owned(),
                prefix,
            });
        }
        tracing::info!(
            backend = id,
            env_prefix = %prefix,
            "no credentials in the environment and no profile: the AWS credential chain decides (chain = true)"
        );
        return Ok(Credentials::Chain);
    };
    let text = file().ok_or_else(|| CredentialError::FileUnreadable {
        profile: profile.clone(),
    })?;
    profile_credentials(profile, &text).map(Credentials::Static)
}

/// The static keys of `[profile]` in the text of a shared credentials file.
///
/// # Errors
/// The profile is missing or has no complete key pair.
pub fn profile_credentials(profile: &str, text: &str) -> Result<S3Credentials, CredentialError> {
    let mut in_profile = false;
    let mut found = false;
    let (mut key, mut secret, mut token) = (None, None, None);
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some(head) = line.strip_prefix('[') {
            let name = head.split_once(']').map_or(head, |(n, _)| n).trim();
            in_profile = name == profile;
            found |= in_profile;
            continue;
        }
        if !in_profile {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let v = v.trim();
            if v.is_empty() {
                continue;
            }
            match k.trim().to_ascii_lowercase().as_str() {
                "aws_access_key_id" => key = Some(v.to_owned()),
                "aws_secret_access_key" => secret = Some(v.to_owned()),
                "aws_session_token" => token = Some(v.to_owned()),
                _ => {}
            }
        }
    }
    if !found {
        return Err(CredentialError::ProfileMissing {
            profile: profile.to_owned(),
        });
    }
    match (key, secret) {
        (Some(access_key_id), Some(secret_access_key)) => Ok(S3Credentials {
            access_key_id,
            secret_access_key,
            session_token: token,
        }),
        _ => Err(CredentialError::ProfileIncomplete {
            profile: profile.to_owned(),
        }),
    }
}
