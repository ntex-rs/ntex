use std::fmt;

use super::header::{self, HeaderMap};
use crate::util::{Bytes, BytesMut};

/// Writes `headers` for the `Debug` output of a message, without credentials.
pub(crate) fn fmt_headers(f: &mut fmt::Formatter<'_>, headers: &HeaderMap) -> fmt::Result {
    writeln!(f, "  headers:")?;
    for (key, val) in headers {
        if [
            header::AUTHORIZATION,
            header::PROXY_AUTHORIZATION,
            header::COOKIE,
            header::SET_COOKIE,
        ]
        .contains(key)
        {
            writeln!(f, "    {key:?}: <REDACTED>")?;
        } else {
            writeln!(f, "    {key:?}: {val:?}")?;
        }
    }
    Ok(())
}

/// Checks target syntax and the method/protocol's target form without rewriting it.
pub(crate) fn is_valid_target(
    method: &super::Method,
    version: super::Version,
    uri: &urly::Url,
) -> bool {
    if uri.validate_target().is_err() {
        return false;
    }
    if method == super::Method::CONNECT {
        !uri.is_absolute()
            && uri.authority().is_some()
            && uri.path().is_empty()
            && uri.query().is_none()
    } else if version != super::Version::HTTP_2 && uri.is_absolute() {
        uri.authority().is_some()
    } else {
        (version == super::Version::HTTP_2 || uri.authority().is_none())
            && (uri.path().as_str().starts_with('/')
                || (uri.path() == "*" && uri.query().is_none() && method == super::Method::OPTIONS))
    }
}

/// Bytes of `uri-host [":" port]`: unreserved, `%`, sub-delims, `:` and the
/// IP-literal brackets, see [RFC 3986 section 3.2.2](https://www.rfc-editor.org/rfc/rfc3986#section-3.2.2).
static HOST_BYTES: [bool; 256] = {
    let mut table = [false; 256];
    let mut i = 0;
    while i < table.len() {
        table[i] = (i as u8).is_ascii_alphanumeric();
        i += 1;
    }
    let other = b"-._~%!$&'()*+,;=:[]";
    let mut i = 0;
    while i < other.len() {
        table[other[i] as usize] = true;
        i += 1;
    }
    table
};

/// Checks that a `Host` value only has bytes of `uri-host [":" port]`.
///
/// Rejects userinfo, a path, query or fragment, whitespace (a list of hosts)
/// and non-ASCII bytes. The port and IP-literal syntax is only checked by
/// [`HttpServiceConfig::set_host_validation`](super::HttpServiceConfig::set_host_validation).
pub(crate) fn is_host_bytes(val: &[u8]) -> bool {
    val.iter().all(|&b| HOST_BYTES[usize::from(b)])
}

/// How request targets are processed while decoding.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum TargetPolicy {
    /// Targets are passed on as received.
    Raw,
    /// Malformed targets are rejected, valid ones are passed on unchanged.
    Validate,
    /// Malformed targets are rejected, valid ones are normalized.
    Normalize,
}

/// Validates and optionally normalizes the HTTP target according to `policy`.
#[inline]
pub(crate) fn process_request_target(
    policy: TargetPolicy,
    method: &super::Method,
    version: super::Version,
    uri: &mut urly::Url,
) -> Result<(), super::error::DecodeError> {
    // RFC 9112 §3.2.4, RFC 9113 §8.3.1: asterisk-form is OPTIONS only,
    // enforced regardless of the policy
    if uri.path() == "*" && method != super::Method::OPTIONS {
        return Err(super::error::DecodeError::InvalidInput(
            "asterisk-form request-target is only valid for OPTIONS",
        ));
    }
    // the default policy stays inline, it runs for every request
    if policy == TargetPolicy::Raw {
        Ok(())
    } else {
        check_request_target(policy, method, version, uri)
    }
}

#[inline(never)]
fn check_request_target(
    policy: TargetPolicy,
    method: &super::Method,
    version: super::Version,
    uri: &mut urly::Url,
) -> Result<(), super::error::DecodeError> {
    if !is_valid_target(method, version, uri) {
        return Err(super::error::DecodeError::InvalidInput(
            "invalid request-target",
        ));
    }
    if policy == TargetPolicy::Validate {
        return Ok(());
    }
    if version == super::Version::HTTP_2 && uri.path() == "*" {
        *uri = urly::Url::from_static("*");
    } else {
        uri.normalize()?;
    }
    Ok(())
}

/// Takes the data of `buf`, copied if more than a fifth of the buffer would
/// be unused.
///
/// A body read into a growing buffer can leave almost half of it unused, and
/// the frozen body keeps all of it alive.
pub(crate) fn take_trimmed(buf: &mut BytesMut) -> Bytes {
    let len = buf.len();
    if buf.capacity() > len + len / 4 {
        let body = Bytes::copy_from_slice(buf);
        buf.clear();
        body
    } else {
        buf.take()
    }
}

/// Appends `name=value` of a cookie to a `Cookie` header value.
///
/// Name and value are percent-encoded, only unreserved characters are kept.
#[cfg(feature = "cookie")]
pub(crate) fn push_cookie(buf: &mut Vec<u8>, name: &str, value: &str) {
    use urly::quoting::{Component, quote};

    if !buf.is_empty() {
        buf.extend_from_slice(b"; ");
    }
    buf.extend_from_slice(quote(name, Component::Opaque).as_bytes());
    buf.push(b'=');
    buf.extend_from_slice(quote(value, Component::Opaque).as_bytes());
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{Request, header::HeaderValue};

    /// STATEMENT: Debug output of headers hides the values of credential headers only.
    ///
    /// HOW:
    /// - Format a request with `Authorization`, `Proxy-Authorization`, `Cookie`, `Set-Cookie`
    ///   and `Host` headers.
    /// - Check the first four are printed as redacted and the `Host` value is printed.
    #[test]
    fn debug_hides_credentials() {
        let secret = [
            header::AUTHORIZATION,
            header::PROXY_AUTHORIZATION,
            header::COOKIE,
            header::SET_COOKIE,
        ];
        let mut req = Request::new();
        for name in secret.clone() {
            req.headers_mut()
                .insert(name, HeaderValue::from_static("secret"));
        }
        req.headers_mut()
            .insert(header::HOST, HeaderValue::from_static("localhost"));

        let dbg = format!("{req:?}");
        for name in secret {
            assert!(dbg.contains(&format!("{name:?}: <REDACTED>")), "{dbg}");
        }
        assert!(!dbg.contains("secret"), "{dbg}");
        assert!(dbg.contains("\"host\": \"localhost\""), "{dbg}");
    }

    /// STATEMENT: Body extraction copies only when retaining the buffer would waste excessive capacity.
    ///
    /// HOW:
    /// - Extract nearly-full and half-full buffers and compare bytes, pointer reuse, and emptied source buffers.
    #[test]
    fn trimmed() {
        let mut buf = BytesMut::with_capacity(1024);
        buf.extend_from_slice(&[1; 1000]);
        let ptr = buf.as_ptr();
        let body = take_trimmed(&mut buf);
        assert_eq!(body, [1; 1000][..]);
        assert_eq!(body.as_ptr(), ptr);
        assert!(buf.is_empty());

        buf.reserve(1024);
        buf.extend_from_slice(&[2; 512]);
        let ptr = buf.as_ptr();
        let body = take_trimmed(&mut buf);
        assert_eq!(body, [2; 512][..]);
        assert_ne!(body.as_ptr(), ptr);
        assert!(buf.is_empty());
    }
}
