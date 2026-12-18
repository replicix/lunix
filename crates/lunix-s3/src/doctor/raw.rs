//! The requests `object_store` 0.14 cannot express, sent hand-signed (SigV4):
//! a `CompleteMultipartUpload` with `If-None-Match: *`, the bucket's `Date`
//! header (the clock-skew probe), and the open multipart uploads under the
//! run's prefix. The conditional complete is only reported: phase 2 relies on
//! none. Credentials stay in memory and never reach an error text.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use bytes::Bytes;
use hmac::{Hmac, KeyInit, Mac};
use lunix_iface::clock::Clock;
use sha2::{Digest, Sha256};

use crate::spec::{BackendSpec, S3Credentials};

/// Why a hand-signed request failed, or its answer could not be read. Callers
/// match the variant, never the text.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum RawError {
    /// [`RawS3::new`] could not build its HTTP client: a fault of this
    /// process's configuration, not of the bucket.
    #[error("signed client setup failed")]
    Config,
    /// The signing key was refused by the MAC.
    #[error("signing key")]
    SigningKey,
    /// The request method is not an HTTP method.
    #[error("bad method")]
    BadMethod,
    /// The request got no answer.
    #[error("signed request failed: {0}")]
    Request(String),
    /// The answer's body could not be read.
    #[error("signed reply unreadable: {0}")]
    Unreadable(String),
    /// The bucket answered a step with a status that is not the expected one.
    #[error("{step} answered {status}")]
    Status {
        /// The step that was answered.
        step: &'static str,
        /// The HTTP status.
        status: u16,
    },
    /// The answer has no `Date` header, or one that cannot be read.
    #[error("the reply has no readable Date header")]
    NoDate,
    /// The `Date` header is too large to turn into milliseconds.
    #[error("Date header out of range")]
    DateRange,
    /// The listing of open uploads has a further page.
    #[error("more open uploads than one page")]
    TooManyUploads,
}

/// How the bucket answered the two conditional completes of
/// [`RawProbe::conditional_complete`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CondComplete {
    /// `If-None-Match: *` on a key that is not there (200 where supported).
    pub absent_status: u16,
    /// The same on a key that exists (412 where it is enforced).
    pub existing_status: u16,
    /// Requests sent, aborts included.
    pub requests: u64,
}

/// A multipart upload that was created and neither completed nor aborted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingUpload {
    /// The full object key.
    pub key: String,
    /// The upload id.
    pub id: String,
}

/// What the doctor needs besides `object_store`. Keys are full object keys
/// (the backend prefix included).
#[async_trait]
pub trait RawProbe: Send + Sync + fmt::Debug {
    /// The bucket's own clock in Unix milliseconds, read from the `Date`
    /// header of one request (second resolution).
    async fn server_time_ms(&self) -> Result<i64, RawError>;

    /// Two multipart uploads of `key`, each completed with `If-None-Match: *`:
    /// the first onto an absent key, the second onto the key the first made.
    /// An upload whose complete did not succeed is aborted. The object stays
    /// for the caller to delete.
    async fn conditional_complete(&self, key: &str) -> Result<CondComplete, RawError>;

    /// The open uploads whose key starts with `prefix` (one page).
    async fn open_uploads(&self, prefix: &str) -> Result<Vec<PendingUpload>, RawError>;

    /// Aborts one upload.
    async fn abort_upload(&self, key: &str, id: &str) -> Result<(), RawError>;
}

type HmacSha256 = Hmac<Sha256>;

/// The production [`RawProbe`]: reqwest and a SigV4 signature.
pub struct RawS3 {
    http: reqwest::Client,
    /// `scheme://host[:port]`, no trailing slash.
    base: String,
    /// `/bucket` for path style, empty for virtual-hosted style.
    path_prefix: String,
    region: String,
    creds: S3Credentials,
    clock: Arc<dyn Clock>,
}

impl fmt::Debug for RawS3 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("RawS3")
            .field("base", &self.base)
            .field("region", &self.region)
            .finish_non_exhaustive()
    }
}

struct Resp {
    status: u16,
    etag: Option<String>,
    date: Option<String>,
    body: String,
}

impl Resp {
    /// An S3 error can hide in a 200 body of `CompleteMultipartUpload`.
    fn effective_status(&self) -> u16 {
        if self.status == 200 && self.body.contains("<Error>") {
            500
        } else {
            self.status
        }
    }
}

fn tag(body: &str, name: &str) -> Option<String> {
    let open = format!("<{name}>");
    let a = body.find(&open)?.checked_add(open.len())?;
    let rest = body.get(a..)?;
    let b = rest.find(&format!("</{name}>"))?;
    rest.get(..b).map(str::to_string)
}

fn hex(b: &[u8]) -> String {
    let mut out = String::with_capacity(b.len().saturating_mul(2));
    for &x in b {
        for nibble in [x >> 4, x & 15] {
            out.push(char::from_digit(u32::from(nibble), 16).expect("a nibble is below 16"));
        }
    }
    out
}

fn sha_hex(b: &[u8]) -> String {
    hex(Sha256::digest(b).as_slice())
}

fn hmac(key: &[u8], data: &[u8]) -> Result<Vec<u8>, RawError> {
    let mut m = HmacSha256::new_from_slice(key).map_err(|_| RawError::SigningKey)?;
    m.update(data);
    Ok(m.finalize().into_bytes().as_slice().to_vec())
}

/// SigV4's URI encoding; `/` is kept in a path.
fn enc(s: &str, keep_slash: bool) -> String {
    let mut o = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                o.push(char::from(b));
            }
            b'/' if keep_slash => o.push('/'),
            _ => {
                o.push('%');
                o.push_str(&hex(&[b]).to_ascii_uppercase());
            }
        }
    }
    o
}

/// Days since 1970-01-01 of a civil date (Hinnant's algorithm).
fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = y.div_euclid(400);
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

/// `(YYYYMMDD, YYYYMMDDTHHMMSSZ)` for Unix seconds.
fn amz_stamp(secs: i64) -> (String, String) {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if m <= 2 { y + 1 } else { y };
    let date = format!("{y:04}{m:02}{d:02}");
    let dt = format!(
        "{date}T{:02}{:02}{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    );
    (date, dt)
}

/// Unix seconds of an HTTP date (`Sun, 06 Nov 1994 08:49:37 GMT`).
pub(crate) fn parse_http_date(s: &str) -> Option<i64> {
    const MONTHS: [&str; 12] = [
        "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
    ];
    let rest = s.split_once(", ")?.1;
    let mut it = rest.split_whitespace();
    let day: i64 = it.next()?.parse().ok()?;
    let month = it.next()?;
    let month = i64::try_from(MONTHS.iter().position(|m| *m == month)?)
        .ok()?
        .checked_add(1)?;
    let year: i64 = it.next()?.parse().ok()?;
    let mut hms = it.next()?.split(':');
    let h: i64 = hms.next()?.parse().ok()?;
    let m: i64 = hms.next()?.parse().ok()?;
    let sec: i64 = hms.next()?.parse().ok()?;
    if it.next()? != "GMT" || hms.next().is_some() {
        return None;
    }
    if !(1970..=9999).contains(&year)
        || !(1..=31).contains(&day)
        || !(0..24).contains(&h)
        || !(0..60).contains(&m)
        || !(0..61).contains(&sec)
    {
        return None;
    }
    Some(days_from_civil(year, month, day) * 86_400 + h * 3600 + m * 60 + sec)
}

impl RawS3 {
    /// A client for `spec` with static credentials. The address is path style
    /// at the endpoint when there is one, `bucket.s3.<region>.amazonaws.com`
    /// otherwise.
    pub fn new(
        spec: &BackendSpec,
        creds: S3Credentials,
        clock: Arc<dyn Clock>,
    ) -> Result<Self, RawError> {
        let region = spec.region.clone().unwrap_or_else(|| "us-east-1".into());
        let (base, path_prefix) = match &spec.endpoint {
            Some(e) => (
                e.trim_end_matches('/').to_string(),
                format!("/{}", spec.bucket),
            ),
            None => (
                format!("https://{}.s3.{region}.amazonaws.com", spec.bucket),
                String::new(),
            ),
        };
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(30))
            .connect_timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|_| RawError::Config)?;
        Ok(Self {
            http,
            base,
            path_prefix,
            region,
            creds,
            clock,
        })
    }

    /// One signed request. `key` is the full object key (`""` for the bucket).
    async fn send(
        &self,
        method: &str,
        key: &str,
        query: &[(&str, &str)],
        extra: &[(&str, &str)],
        body: Bytes,
    ) -> Result<Resp, RawError> {
        let path = format!("{}/{key}", self.path_prefix);
        let cpath = enc(&path, true);
        let mut q: Vec<(String, String)> = query
            .iter()
            .map(|(k, v)| (enc(k, false), enc(v, false)))
            .collect();
        q.sort();
        let cq = q
            .iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("&");
        let sep = if cq.is_empty() { "" } else { "?" };
        let url = format!("{}{cpath}{sep}{cq}", self.base);
        let host = self
            .base
            .trim_start_matches("https://")
            .trim_start_matches("http://")
            .to_string();
        let now_secs = i64::try_from(self.clock.now().0 / 1000).unwrap_or(i64::MAX);
        let (date, dt) = amz_stamp(now_secs);
        let phash = sha_hex(&body);
        let mut hs: Vec<(String, String)> = vec![
            ("host".into(), host),
            ("x-amz-content-sha256".into(), phash.clone()),
            ("x-amz-date".into(), dt.clone()),
        ];
        if let Some(t) = &self.creds.session_token {
            hs.push(("x-amz-security-token".into(), t.clone()));
        }
        for (k, v) in extra {
            hs.push((k.to_lowercase(), (*v).to_string()));
        }
        hs.sort();
        let chead: String = hs
            .iter()
            .map(|(k, v)| format!("{k}:{}\n", v.trim()))
            .collect();
        let signed = hs
            .iter()
            .map(|(k, _)| k.as_str())
            .collect::<Vec<_>>()
            .join(";");
        let creq = format!("{method}\n{cpath}\n{cq}\n{chead}\n{signed}\n{phash}");
        let scope = format!("{date}/{}/s3/aws4_request", self.region);
        let sts = format!(
            "AWS4-HMAC-SHA256\n{dt}\n{scope}\n{}",
            sha_hex(creq.as_bytes())
        );
        let k = hmac(
            format!("AWS4{}", self.creds.secret_access_key).as_bytes(),
            date.as_bytes(),
        )?;
        let k = hmac(&k, self.region.as_bytes())?;
        let k = hmac(&k, b"s3")?;
        let k = hmac(&k, b"aws4_request")?;
        let sig = hex(&hmac(&k, sts.as_bytes())?);
        let auth = format!(
            "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed}, Signature={sig}",
            self.creds.access_key_id
        );
        let m = reqwest::Method::from_bytes(method.as_bytes()).map_err(|_| RawError::BadMethod)?;
        let mut rb = self.http.request(m, &url).header("authorization", auth);
        for (k, v) in &hs {
            if k != "host" {
                rb = rb.header(k.as_str(), v.as_str());
            }
        }
        let r = rb
            .body(body)
            .send()
            .await
            .map_err(|e| RawError::Request(e.without_url().to_string()))?;
        let status = r.status().as_u16();
        let header = |name: &str| {
            r.headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .map(String::from)
        };
        let etag = header("etag");
        let date = header("date");
        let body = r
            .text()
            .await
            .map_err(|e| RawError::Unreadable(e.without_url().to_string()))?;
        Ok(Resp {
            status,
            etag,
            date,
            body,
        })
    }

    /// Create, one part, complete with `If-None-Match: *`; an upload that did
    /// not complete is aborted. Returns the complete's status and the requests.
    async fn one_complete(&self, key: &str) -> Result<(u16, u64), RawError> {
        let created = self
            .send("POST", key, &[("uploads", "")], &[], Bytes::new())
            .await?;
        let id = match (created.status, tag(&created.body, "UploadId")) {
            (200, Some(id)) => id,
            (status, _) => {
                return Err(RawError::Status {
                    step: "multipart create",
                    status,
                });
            }
        };
        let mut requests: u64 = 1;
        let step = async {
            let part = self
                .send(
                    "PUT",
                    key,
                    &[("partNumber", "1"), ("uploadId", &id)],
                    &[],
                    Bytes::from_static(&[0x5a; 1024]),
                )
                .await?;
            requests += 1;
            let etag = match (part.status, part.etag) {
                (200, Some(e)) => e,
                (status, _) => {
                    return Err(RawError::Status {
                        step: "part upload",
                        status,
                    })
                }
            };
            let xml = format!(
                "<CompleteMultipartUpload><Part><PartNumber>1</PartNumber><ETag>{}</ETag></Part></CompleteMultipartUpload>",
                etag.replace('"', "&quot;")
            );
            let done = self
                .send(
                    "POST",
                    key,
                    &[("uploadId", &id)],
                    &[("If-None-Match", "*")],
                    Bytes::from(xml.into_bytes()),
                )
                .await?;
            requests += 1;
            Ok(done.effective_status())
        };
        let outcome: Result<u16, RawError> = step.await;
        match outcome {
            Ok(200) => Ok((200, requests)),
            other => {
                // The upload is still open: close it before reporting.
                self.abort_upload(key, &id).await?;
                requests += 1;
                other.map(|status| (status, requests))
            }
        }
    }
}

#[async_trait]
impl RawProbe for RawS3 {
    async fn server_time_ms(&self) -> Result<i64, RawError> {
        let r = self.send("HEAD", "", &[], &[], Bytes::new()).await?;
        let secs = r
            .date
            .as_deref()
            .and_then(parse_http_date)
            .ok_or(RawError::NoDate)?;
        // The header is truncated to the second: take the middle of it.
        secs.checked_mul(1000)
            .and_then(|ms| ms.checked_add(500))
            .ok_or(RawError::DateRange)
    }

    async fn conditional_complete(&self, key: &str) -> Result<CondComplete, RawError> {
        let (absent_status, a) = self.one_complete(key).await?;
        let (existing_status, b) = self.one_complete(key).await?;
        Ok(CondComplete {
            absent_status,
            existing_status,
            requests: a.saturating_add(b),
        })
    }

    async fn open_uploads(&self, prefix: &str) -> Result<Vec<PendingUpload>, RawError> {
        let r = self
            .send(
                "GET",
                "",
                &[("uploads", ""), ("prefix", prefix)],
                &[],
                Bytes::new(),
            )
            .await?;
        if r.status != 200 {
            return Err(RawError::Status {
                step: "listing open uploads",
                status: r.status,
            });
        }
        if r.body.contains("<IsTruncated>true</IsTruncated>") {
            return Err(RawError::TooManyUploads);
        }
        let mut out = Vec::new();
        let mut rest = r.body.as_str();
        while let Some(i) = rest.find("<Upload>") {
            let tail = rest.get(i..).unwrap_or_default();
            let end = tail.find("</Upload>").unwrap_or(tail.len());
            let seg = tail.get(..end).unwrap_or_default();
            if let (Some(key), Some(id)) = (tag(seg, "Key"), tag(seg, "UploadId")) {
                out.push(PendingUpload { key, id });
            }
            rest = tail.get(end..).unwrap_or_default();
        }
        Ok(out)
    }

    async fn abort_upload(&self, key: &str, id: &str) -> Result<(), RawError> {
        let r = self
            .send("DELETE", key, &[("uploadId", id)], &[], Bytes::new())
            .await?;
        match r.status {
            200..=299 | 404 => Ok(()),
            status => Err(RawError::Status {
                step: "abort",
                status,
            }),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_dates_parse() {
        assert_eq!(
            parse_http_date("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777)
        );
        assert_eq!(parse_http_date("Thu, 01 Jan 1970 00:00:00 GMT"), Some(0));
        assert_eq!(parse_http_date("Sun, 06 Nov 1994 08:49:37 PST"), None);
        assert_eq!(parse_http_date("garbage"), None);
        assert_eq!(parse_http_date("Sun, 32 Nov 1994 08:49:37 GMT"), None);
    }

    #[test]
    fn amz_stamp_formats_a_known_instant() {
        let (d, dt) = amz_stamp(784_111_777);
        assert_eq!(d, "19941106");
        assert_eq!(dt, "19941106T084937Z");
    }

    #[test]
    fn sigv4_encoding_keeps_unreserved_and_slashes() {
        assert_eq!(enc("a b/c~d", true), "a%20b/c~d");
        assert_eq!(enc("a/b", false), "a%2Fb");
    }

    #[test]
    fn hmac_matches_the_rfc_4231_case_1() {
        let key = [0x0b_u8; 20];
        let mac = hmac(&key, b"Hi There").expect("a valid key");
        assert_eq!(
            hex(&mac),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
    }
}
