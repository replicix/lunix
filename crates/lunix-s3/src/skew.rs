//! The bucket's own clock (M16, clock-skew probe at attach): the `Date` header
//! of one signed HEAD. [`AsyncBackend::server_time_ms`](crate::AsyncBackend)
//! signs it with the credential provider the backend opened with (a static pair
//! and the AWS chain alike); [`server_time_ms`] is the same over a given static
//! pair.

use std::fmt;
use std::sync::Arc;

use lunix_iface::clock::Clock;
use object_store::aws::{AwsCredential, AwsCredentialProvider};

use crate::doctor::{RawError, RawProbe, RawS3};
use crate::spec::{BackendSpec, S3Credentials};

/// The bucket's clock in Unix milliseconds, second resolution (the middle of
/// the second the `Date` header names). One HEAD of the bucket; no retry, the
/// caller decides what a failure means.
///
/// # Errors
/// [`RawError`] when the signed client cannot be set up, the request fails, or
/// the reply has no readable `Date` header.
pub async fn server_time_ms(
    spec: &BackendSpec,
    creds: S3Credentials,
    clock: Arc<dyn Clock>,
) -> Result<i64, RawError> {
    let raw = RawS3::new(spec, creds, clock)?;
    RawProbe::server_time_ms(&raw).await
}

/// Why the bucket's clock could not be read. What the caller does differs: an
/// unreachable bucket may come back, a reply without a date will not.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum ServerTimeError {
    /// This backend was not opened with credentials of its own (a backend over
    /// a given store).
    #[error("this backend has no clock probe")]
    NoProbe,
    /// Called from a runtime thread by the blocking facade.
    #[error("blocking call on a runtime thread")]
    OnRuntimeThread,
    /// The credential provider gave nothing to sign with.
    #[error("no credentials to sign the clock probe with")]
    Credentials,
    /// The request did not get an answer.
    #[error("the bucket did not answer the clock probe")]
    Unreachable,
    /// The answer has no `Date` header, or one that cannot be read.
    #[error("the bucket's answer has no readable Date header")]
    NoDate,
}

/// The spec and the credential provider of an open backend.
pub(crate) struct TimeProbe {
    spec: BackendSpec,
    provider: AwsCredentialProvider,
}

impl fmt::Debug for TimeProbe {
    // The provider and the bucket's address are not printed.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TimeProbe").finish_non_exhaustive()
    }
}

impl TimeProbe {
    pub(crate) fn new(spec: BackendSpec, provider: AwsCredentialProvider) -> Self {
        Self { spec, provider }
    }

    /// The credentials are asked of the provider at every probe, so a provider
    /// that rotates (the chain's, an instance role) signs with the current ones.
    pub(crate) async fn read(&self, clock: Arc<dyn Clock>) -> Result<i64, ServerTimeError> {
        let cred: Arc<AwsCredential> = self
            .provider
            .get_credential()
            .await
            .map_err(|_| ServerTimeError::Credentials)?;
        let creds = S3Credentials {
            access_key_id: cred.key_id.clone(),
            secret_access_key: cred.secret_key.clone(),
            session_token: cred.token.clone(),
        };
        let raw = RawS3::new(&self.spec, creds, clock).map_err(|_| ServerTimeError::Unreachable)?;
        match RawProbe::server_time_ms(&raw).await {
            Ok(ms) => Ok(ms),
            // The doctor's one text for a reply that has a status but no usable
            // date (pinned by `a_reply_without_a_date_is_not_unreachable`).
            Err(e) if e.0.contains("Date header") => Err(ServerTimeError::NoDate),
            Err(_) => Err(ServerTimeError::Unreachable),
        }
    }
}
