//! WebSocket opening-handshake helpers.
use base64::{Engine, engine::general_purpose::STANDARD as base64};

use crate::http::header::HeaderName;
use crate::http::{HeaderMap, RequestHead, Response, ResponseBuilder};
use crate::http::{Method, StatusCode, header};

use super::{error::HandshakeError, proto::accept_field};

/// Verifies a WebSocket opening-handshake request and creates its response.
///
/// # Errors
///
/// Returns [`HandshakeError`] when the request method or required upgrade
/// headers are invalid.
pub fn handshake(req: &RequestHead) -> Result<ResponseBuilder, HandshakeError> {
    verify_handshake(req)?;
    Ok(handshake_response(req))
}

/// Verifies a WebSocket opening-handshake request.
///
/// The request must use `GET`, request a connection upgrade to WebSocket,
/// include a `Sec-WebSocket-Key`, and use WebSocket version 13.
///
/// # Errors
///
/// Returns [`HandshakeError`] when the request method or required upgrade
/// headers are invalid.
pub fn verify_handshake(req: &RequestHead) -> Result<(), HandshakeError> {
    // WebSocket accepts only GET
    if req.method != Method::GET {
        return Err(HandshakeError::GetMethodRequired);
    }

    // Check for "UPGRADE" to websocket header
    if !header_contains_token(req.headers(), &header::UPGRADE, "websocket") {
        return Err(HandshakeError::NoWebsocketUpgrade);
    }

    // Upgrade connection
    if !header_contains_token(req.headers(), &header::CONNECTION, "upgrade") {
        return Err(HandshakeError::NoConnectionUpgrade);
    }

    // check supported version
    if !req.headers().contains_key(header::SEC_WEBSOCKET_VERSION) {
        return Err(HandshakeError::NoVersionHeader);
    }
    let mut versions = req.headers().get_all(header::SEC_WEBSOCKET_VERSION);
    if versions.next().is_none_or(|ver| ver != "13") || versions.next().is_some() {
        return Err(HandshakeError::UnsupportedVersion);
    }

    // check client handshake for validity
    let mut keys = req.headers().get_all(header::SEC_WEBSOCKET_KEY);
    let valid_key = keys
        .next()
        .is_some_and(|key| base64.decode_slice(key.as_bytes(), &mut [0; 16]) == Ok(16))
        && keys.next().is_none();
    if !valid_key {
        return Err(HandshakeError::BadWebsocketKey);
    }
    Ok(())
}

pub(super) fn header_contains_token(
    headers: &HeaderMap,
    name: &HeaderName,
    expected: &str,
) -> bool {
    headers.get_all(name).any(|value| {
        value.to_str().is_ok_and(|value| {
            value
                .split(',')
                .any(|token| token.trim().eq_ignore_ascii_case(expected))
        })
    })
}

/// Creates a WebSocket opening-handshake response.
///
/// The returned response builder has status `101 Switching Protocols` and the
/// required upgrade and challenge-response headers.
///
/// # Panics
///
/// Panics if `req` does not contain a `Sec-WebSocket-Key` header or the key
/// exceeds the length accepted by [`hash_key`](crate::ws::hash_key). Use
/// [`handshake`] when the request has not already been validated.
pub fn handshake_response(req: &RequestHead) -> ResponseBuilder {
    const WEBSOCKET: header::HeaderValue = header::HeaderValue::from_static("websocket");

    let key = req.headers().get(header::SEC_WEBSOCKET_KEY).unwrap();
    let accept = accept_field(key.as_ref()).expect("validated Sec-WebSocket-Key");

    Response::builder(StatusCode::SWITCHING_PROTOCOLS)
        .upgrade(WEBSOCKET)
        .header(header::SEC_WEBSOCKET_ACCEPT, &accept[..])
        .take()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::{error::ResponseError, test::TestRequest};

    /// STATEMENT: WebSocket handshakes validate method, tokenized upgrade headers, version, and challenge before switching protocols.
    ///
    /// HOW:
    /// - Build progressively valid requests and compare each missing or malformed component's handshake error.
    /// - Check the RFC 6455 example's accept header and absence of transfer encoding.
    /// - Reject valid base64 keys that decode to 15 or 17 bytes instead of 16.
    #[test]
    fn test_handshake() {
        let req = TestRequest::default().method(Method::POST).build();
        assert_eq!(
            HandshakeError::GetMethodRequired,
            verify_handshake(req.head()).err().unwrap()
        );

        let req = TestRequest::default().build();
        assert_eq!(
            HandshakeError::NoWebsocketUpgrade,
            verify_handshake(req.head()).err().unwrap()
        );

        let req = TestRequest::default()
            .header(header::UPGRADE, header::HeaderValue::from_static("test"))
            .build();
        assert_eq!(
            HandshakeError::NoWebsocketUpgrade,
            verify_handshake(req.head()).err().unwrap()
        );

        let req = TestRequest::default()
            .header(
                header::UPGRADE,
                header::HeaderValue::from_static("notwebsocket"),
            )
            .build();
        assert_eq!(
            HandshakeError::NoWebsocketUpgrade,
            verify_handshake(req.head()).err().unwrap()
        );

        let req = TestRequest::default()
            .header(
                header::UPGRADE,
                header::HeaderValue::from_static("WebSocket"),
            )
            .build();
        assert_eq!(
            HandshakeError::NoConnectionUpgrade,
            verify_handshake(req.head()).err().unwrap()
        );

        let req = TestRequest::default()
            .header(
                header::UPGRADE,
                header::HeaderValue::from_static("websocket"),
            )
            .header(
                header::CONNECTION,
                header::HeaderValue::from_static("keep-alive, Upgrade"),
            )
            .build();
        assert_eq!(
            HandshakeError::NoVersionHeader,
            verify_handshake(req.head()).err().unwrap()
        );

        let req = TestRequest::default()
            .header(
                header::UPGRADE,
                header::HeaderValue::from_static("websocket"),
            )
            .header(
                header::CONNECTION,
                header::HeaderValue::from_static("keep-alive, upgraded"),
            )
            .build();
        assert_eq!(
            HandshakeError::NoConnectionUpgrade,
            verify_handshake(req.head()).err().unwrap()
        );

        let req = TestRequest::default()
            .header(
                header::UPGRADE,
                header::HeaderValue::from_static("websocket"),
            )
            .header(
                header::CONNECTION,
                header::HeaderValue::from_static("upgrade"),
            )
            .header(
                header::SEC_WEBSOCKET_VERSION,
                header::HeaderValue::from_static("5"),
            )
            .build();
        assert_eq!(
            HandshakeError::UnsupportedVersion,
            verify_handshake(req.head()).err().unwrap()
        );

        let req = TestRequest::default()
            .header(
                header::UPGRADE,
                header::HeaderValue::from_static("websocket"),
            )
            .header(
                header::CONNECTION,
                header::HeaderValue::from_static("upgrade"),
            )
            .header(
                header::SEC_WEBSOCKET_VERSION,
                header::HeaderValue::from_static("13"),
            )
            .build();
        assert_eq!(
            HandshakeError::BadWebsocketKey,
            verify_handshake(req.head()).err().unwrap()
        );

        let req = TestRequest::default()
            .header(
                header::UPGRADE,
                header::HeaderValue::from_static("websocket"),
            )
            .header(
                header::CONNECTION,
                header::HeaderValue::from_static("upgrade"),
            )
            .header(
                header::SEC_WEBSOCKET_VERSION,
                header::HeaderValue::from_static("13"),
            )
            .header(
                header::SEC_WEBSOCKET_KEY,
                header::HeaderValue::from_static("13"),
            )
            .build();
        assert_eq!(
            HandshakeError::BadWebsocketKey,
            verify_handshake(req.head()).err().unwrap()
        );

        let mut req = TestRequest::default()
            .header(
                header::UPGRADE,
                header::HeaderValue::from_static("websocket"),
            )
            .header(
                header::CONNECTION,
                header::HeaderValue::from_static("upgrade"),
            )
            .header(
                header::SEC_WEBSOCKET_VERSION,
                header::HeaderValue::from_static("13"),
            )
            .header(
                header::SEC_WEBSOCKET_KEY,
                header::HeaderValue::from_static("dGhlIHNhbXBsZSBub25jZQ=="),
            )
            .build();
        verify_handshake(req.head()).unwrap();
        let response = handshake_response(req.head()).build();
        assert_eq!(StatusCode::SWITCHING_PROTOCOLS, response.status());
        assert!(!response.headers().contains_key(header::TRANSFER_ENCODING));
        assert_eq!(
            response
                .headers()
                .get(header::SEC_WEBSOCKET_ACCEPT)
                .unwrap(),
            "s3pPLMBiTxaQ9kYGzzhZRbK+xOo="
        );

        for key in [base64.encode([0; 15]), base64.encode([0; 17])] {
            req.headers_mut()
                .insert(header::SEC_WEBSOCKET_KEY, key.try_into().unwrap());
            assert_eq!(
                verify_handshake(req.head()),
                Err(HandshakeError::BadWebsocketKey)
            );
        }
    }

    /// STATEMENT: WebSocket handshakes accept only a single version-13 declaration.
    ///
    /// HOW:
    /// - Verify version 13 succeeds while older versions and repeated mixed version headers fail.
    #[test]
    fn test_only_version_13_is_supported() {
        let req = |versions: &[&'static str]| {
            let mut req = TestRequest::default();
            req.header(header::UPGRADE, "websocket")
                .header(header::CONNECTION, "upgrade")
                .header(header::SEC_WEBSOCKET_KEY, "dGhlIHNhbXBsZSBub25jZQ==");
            for ver in versions {
                req.header(header::SEC_WEBSOCKET_VERSION, *ver);
            }
            req.build()
        };
        assert!(verify_handshake(req(&["13"]).head()).is_ok());
        for versions in [&["8"][..], &["7"], &["13", "8"]] {
            assert_eq!(
                verify_handshake(req(versions).head()),
                Err(HandshakeError::UnsupportedVersion)
            );
        }
    }

    /// STATEMENT: Handshake failures map to appropriate HTTP statuses and advertise the supported version when needed.
    ///
    /// HOW:
    /// - Convert each handshake error into a response and inspect method-not-allowed or bad-request status.
    /// - Check the unsupported-version response includes version 13.
    #[test]
    fn test_wserror_http_response() {
        let resp: Response = HandshakeError::GetMethodRequired.error_response();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        let resp: Response = HandshakeError::NoWebsocketUpgrade.error_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp: Response = HandshakeError::NoConnectionUpgrade.error_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp: Response = HandshakeError::NoVersionHeader.error_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp: Response = HandshakeError::UnsupportedVersion.error_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        assert_eq!(
            resp.headers().get(header::SEC_WEBSOCKET_VERSION).unwrap(),
            "13"
        );
        let resp: Response = HandshakeError::BadWebsocketKey.error_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
        let resp: Response = HandshakeError::BadWebsocketProtocol.error_response();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
    }
}
