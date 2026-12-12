//! The bucket's own clock (M16, clock-skew probe at attach): the `Date` header
//! of one signed request, over the doctor's [`RawS3`].

use std::sync::Arc;

use lunix_iface::clock::Clock;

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
