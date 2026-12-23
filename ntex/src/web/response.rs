use std::fmt;

use crate::http::body::{Body, MessageBody, ResponseBody};
use crate::http::helpers::fmt_headers;
use crate::http::{HeaderMap, Response, ResponseHead, StatusCode};

use super::{HttpRequest, State, WebResponseError};

/// An http service response.
pub struct WebResponse {
    request: HttpRequest,
    response: Response<Body>,
}

impl WebResponse {
    /// Create web response instance.
    pub fn new(response: Response<Body>, request: HttpRequest) -> Self {
        WebResponse { request, response }
    }

    #[must_use]
    /// Create web response from the error.
    pub fn from_err<St>(
        st: &St,
        err: &impl WebResponseError<St, St::Error>,
        request: HttpRequest,
    ) -> Self
    where
        St: State,
    {
        let res = err.error_response(st);

        if res.head().status == StatusCode::INTERNAL_SERVER_ERROR {
            log::error!("Internal Server Error: {err:?}");
        } else {
            log::debug!("Error in response: {err:?}");
        }

        WebResponse {
            request,
            response: res.into_body(),
        }
    }

    #[inline]
    #[must_use]
    /// Create web response for error.
    pub fn error_response<St>(self, st: &St, err: &impl WebResponseError<St, St::Error>) -> Self
    where
        St: State,
    {
        Self::from_err(st, err, self.request)
    }

    #[inline]
    #[must_use]
    /// Create web response.
    pub fn into_response(self, response: Response) -> WebResponse {
        WebResponse::new(response, self.request)
    }

    #[inline]
    #[must_use]
    /// Get reference to original request.
    pub fn request(&self) -> &HttpRequest {
        &self.request
    }

    #[inline]
    /// Get reference to response.
    pub fn response(&self) -> &Response<Body> {
        &self.response
    }

    #[inline]
    /// Get mutable reference to response.
    pub fn response_mut(&mut self) -> &mut Response<Body> {
        &mut self.response
    }

    #[inline]
    /// Get the response status code.
    pub fn status(&self) -> StatusCode {
        self.response.status()
    }

    #[inline]
    /// Returns response's headers.
    pub fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }

    #[inline]
    /// Returns mutable response's headers.
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        self.response.headers_mut()
    }

    #[must_use]
    /// Extract response body.
    pub fn take_body(&mut self) -> ResponseBody<Body> {
        self.response.take_body()
    }

    #[must_use]
    /// Set a new body.
    pub fn map_body<F>(self, f: F) -> WebResponse
    where
        F: FnOnce(&mut ResponseHead, ResponseBody<Body>) -> ResponseBody<Body>,
    {
        let response = self.response.map_body(f);

        WebResponse {
            response,
            request: self.request,
        }
    }

    /// Destruct response into parts.
    pub fn into_parts(self) -> (Response<Body>, HttpRequest) {
        (self.response, self.request)
    }
}

impl From<WebResponse> for Response<Body> {
    fn from(res: WebResponse) -> Response<Body> {
        res.response
    }
}

impl fmt::Debug for WebResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let res = writeln!(
            f,
            "\nWebResponse {:?} {}{}",
            self.response.head().version,
            self.response.head().status,
            self.response.head().reason.unwrap_or(""),
        );
        let _ = fmt_headers(f, &self.response.head().headers);
        let _ = writeln!(f, "  body: {:?}", self.response.body().size());
        res
    }
}

#[cfg(test)]
mod tests {
    use crate::http::{self, StatusCode};
    use crate::web::{HttpResponse, test::TestRequest};

    /// STATEMENT: Replacing a `WebResponse` or rendering an error updates its status.
    ///
    /// HOW:
    /// - Replace an OK response with `BadRequest` and assert the resulting status.
    /// - Render `PayloadError::Overflow` and assert `PAYLOAD_TOO_LARGE`.
    #[test]
    fn test_response() {
        let res = TestRequest::default().to_srv_response(HttpResponse::Ok().build());
        let res = res.into_response(HttpResponse::BadRequest().build());
        assert_eq!(res.response().status(), StatusCode::BAD_REQUEST);

        let err = http::error::PayloadError::Overflow;
        let res = res.error_response::<()>(&(), &err);
        assert_eq!(res.response().status(), StatusCode::PAYLOAD_TOO_LARGE);
    }

    /// STATEMENT: Response accessors preserve the request while exposing mutable status and body.
    ///
    /// HOW:
    /// - Build a response for `/path`, change its status, and take its byte body.
    /// - Split it into parts and assert the changed status and original request path.
    #[test]
    fn test_response_accessors() {
        use crate::http::body::{Body, ResponseBody};
        use crate::util::Bytes;

        let mut res =
            TestRequest::with_uri("/path").to_srv_response(HttpResponse::Ok().body("body"));
        assert_eq!(res.request().path(), "/path");
        assert_eq!(res.status(), StatusCode::OK);
        *res.response_mut().status_mut() = StatusCode::CREATED;
        assert_eq!(res.status(), StatusCode::CREATED);
        assert!(matches!(
            res.take_body(),
            ResponseBody::Body(Body::Bytes(b)) if b == Bytes::from_static(b"body")
        ));

        let (resp, req) = res.into_parts();
        assert_eq!(resp.status(), StatusCode::CREATED);
        assert_eq!(req.path(), "/path");
    }

    /// STATEMENT: `WebResponse` debug output redacts cookies.
    ///
    /// HOW:
    /// - Format a response with `Set-Cookie` and `Content-Type` headers.
    /// - Assert the cookie value is redacted and the content type is printed.
    #[test]
    fn test_debug_redacts_cookies() {
        let res = TestRequest::default().to_srv_response(
            HttpResponse::Ok()
                .header("set-cookie", "sid=secret")
                .header("content-type", "text/plain")
                .build(),
        );
        let dbg = format!("{res:?}");
        assert!(dbg.contains("\"set-cookie\": <REDACTED>"), "{dbg}");
        assert!(dbg.contains("\"content-type\": \"text/plain\""), "{dbg}");
    }

    /// STATEMENT: An unclassified I/O error produces an internal-server-error response.
    ///
    /// HOW:
    /// - Pass `std::io::Error::other` and a request to `WebResponse::from_err`.
    /// - Assert the response status is `INTERNAL_SERVER_ERROR`.
    #[test]
    fn test_from_err() {
        let req = TestRequest::default().to_http_request();
        let res = super::WebResponse::from_err(&(), &std::io::Error::other("err"), req);
        assert_eq!(res.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }
}
