//! The backend URL as the CONFIG will carry it.
//!
//! The URL goes into a signed commit that anyone reading the bucket sees, so
//! step 0 refuses everything that could hold a secret or an option the
//! CONFIG does not model: userinfo, a query, a fragment. What is left is
//! `s3://bucket[/prefix]`; the normalised form (no trailing slash) is what the
//! intent stores and what a resume compares.

use std::str::FromStr;

use lunix_s3::BackendSpec;

use super::error::UrlRefused;

/// Parses `url`, refusing userinfo, query and fragment, and returns the spec
/// and the normalised URL.
///
/// # Errors
/// [`UrlRefused`].
pub fn normalise(url: &str) -> Result<(BackendSpec, String), UrlRefused> {
    let rest = url.strip_prefix("s3://").ok_or(UrlRefused::Invalid {
        why: "the URL must start with s3://",
    })?;
    // The authority ends at the first '/', '?' or '#'; an '@' before that is userinfo.
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.contains('@') {
        return Err(UrlRefused::Userinfo);
    }
    if rest.contains('#') {
        return Err(UrlRefused::Fragment);
    }
    if rest.contains('?') {
        return Err(UrlRefused::Query);
    }
    let spec = BackendSpec::from_str(url).map_err(|e| match e {
        lunix_iface::Error::Invalid { why } => UrlRefused::Invalid { why },
        _ => UrlRefused::Invalid {
            why: "the URL does not parse",
        },
    })?;
    let normal = if spec.prefix.is_empty() {
        format!("s3://{}", spec.bucket)
    } else {
        format!("s3://{}/{}", spec.bucket, spec.prefix)
    };
    Ok((spec, normal))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_normal_form_has_no_trailing_slash_and_equal_urls_compare_equal() {
        for (typed, want) in [
            ("s3://my-bucket", "s3://my-bucket"),
            ("s3://my-bucket/", "s3://my-bucket"),
            ("s3://my-bucket/vol/a", "s3://my-bucket/vol/a"),
            ("s3://my-bucket/vol/a/", "s3://my-bucket/vol/a"),
        ] {
            let (spec, got) = normalise(typed).expect("valid");
            assert_eq!(got, want);
            assert_eq!(spec.bucket, "my-bucket");
        }
    }

    #[test]
    fn userinfo_query_and_fragment_are_refused_each_with_its_own_error() {
        for (url, want) in [
            ("s3://AKIA:secret@my-bucket/p", UrlRefused::Userinfo),
            ("s3://key@my-bucket", UrlRefused::Userinfo),
            ("s3://my-bucket/p?region=eu-west-1", UrlRefused::Query),
            ("s3://my-bucket?endpoint=http://x", UrlRefused::Query),
            ("s3://my-bucket/p#frag", UrlRefused::Fragment),
            ("s3://my-bucket#frag", UrlRefused::Fragment),
        ] {
            assert_eq!(normalise(url).expect_err(url), want, "{url}");
        }
    }

    #[test]
    fn something_that_is_not_an_s3_url_is_invalid() {
        for url in ["", "https://my-bucket/p", "s3://", "s3://B/p", "my-bucket"] {
            assert!(
                matches!(normalise(url), Err(UrlRefused::Invalid { .. })),
                "{url}"
            );
        }
    }
}
