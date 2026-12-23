//! Http response
use std::{cell::Ref, cell::RefMut, error::Error, fmt, fmt::Write, str};

use serde::Serialize;

#[cfg(feature = "cookie")]
use coo_kie::Cookie;

use crate::http::StatusCode;
use crate::http::body::{Body, BodyStream, MessageBody, ResponseBody};
use crate::http::error::{HttpError, ResponseError};
use crate::http::header::{self, HeaderMap, HeaderName, HeaderValue};
use crate::http::helpers::fmt_headers;
use crate::http::message::{ConnectionType, Message, ResponseHead};
use crate::util::{Bytes, BytesMut, Extensions, Stream};

pub(crate) const TEXT_PLAIN_UTF8: HeaderValue =
    HeaderValue::from_static("text/plain; charset=utf-8");
pub(crate) const APPLICATION_OCTET_STREAM: HeaderValue =
    HeaderValue::from_static("application/octet-stream");
pub(crate) const APPLICATION_JSON: HeaderValue = HeaderValue::from_static("application/json");

/// An HTTP response.
pub struct Response<B = Body> {
    body: ResponseBody<B>,
    head: Message<ResponseHead>,
}

impl Response<Body> {
    /// Creates a response builder with the given status.
    #[inline]
    pub fn builder(status: StatusCode) -> ResponseBuilder {
        ResponseBuilder::new(status)
    }

    /// Creates a response builder from another compatible value.
    ///
    /// See the `From` implementations of [`ResponseBuilder`] for what is kept;
    /// building from a [`ResponseHead`] moves its extensions into the builder.
    #[inline]
    pub fn builder_from<T: Into<ResponseBuilder>>(source: T) -> ResponseBuilder {
        source.into()
    }

    /// Constructs a response.
    #[inline]
    pub fn new(status: StatusCode) -> Response {
        Response {
            head: Message::with_status(status),
            body: ResponseBody::Body(Body::Empty),
        }
    }

    /// Renders a displayable value as a plain-text response body.
    #[inline]
    pub fn render_with<B: fmt::Display>(status: StatusCode, body: &B) -> Response {
        let mut resp = Response::new(status);
        let mut buf = BytesMut::new();
        let _ = write!(&mut buf, "{body}");
        resp.headers_mut()
            .insert(header::CONTENT_TYPE, TEXT_PLAIN_UTF8);
        resp.set_body(Body::from(buf))
    }

    /// Converts the default body into a custom response body type.
    pub fn into_body<B>(self) -> Response<B> {
        let b = match self.body {
            ResponseBody::Body(b) | ResponseBody::Other(b) => b,
        };
        Response {
            head: self.head,
            body: ResponseBody::Other(b),
        }
    }
}

impl<B> Response<B> {
    /// Creates a response with the given status and body.
    #[inline]
    pub fn with_body(status: StatusCode, body: B) -> Response<B> {
        Response {
            head: Message::with_status(status),
            body: ResponseBody::Body(body),
        }
    }

    #[inline]
    /// Returns the response head.
    pub fn head(&self) -> &ResponseHead {
        &self.head
    }

    #[inline]
    /// Returns mutable access to the response head.
    pub fn head_mut(&mut self) -> &mut ResponseHead {
        &mut self.head
    }

    /// Returns the response status code.
    #[inline]
    pub fn status(&self) -> StatusCode {
        self.head.status
    }

    /// Returns mutable access to the response status code.
    #[inline]
    pub fn status_mut(&mut self) -> &mut StatusCode {
        &mut self.head.status
    }

    /// Returns the response headers.
    #[inline]
    pub fn headers(&self) -> &HeaderMap {
        &self.head.headers
    }

    /// Returns mutable access to the response headers.
    #[inline]
    pub fn headers_mut(&mut self) -> &mut HeaderMap {
        &mut self.head.headers
    }

    #[cfg(feature = "cookie")]
    /// Get an iterator for the cookies set by this response.
    ///
    /// `Set-Cookie` headers that are not valid UTF-8 or cannot be parsed are
    /// skipped.
    #[inline]
    pub fn cookies(&self) -> CookieIter<'_> {
        CookieIter {
            iter: self.head.headers.get_all(header::SET_COOKIE),
        }
    }

    #[cfg(feature = "cookie")]
    /// Add a cookie to this response.
    #[inline]
    pub fn add_cookie<'a, C>(&mut self, cookie: C) -> Result<(), HttpError>
    where
        C: Into<Cookie<'a>>,
    {
        let h = &mut self.head.headers;
        let c = cookie.into();
        HeaderValue::try_from(c.to_string())
            .map(|c| {
                h.append(header::SET_COOKIE, c);
            })
            .map_err(Into::into)
    }

    #[cfg(feature = "cookie")]
    /// Remove all cookies with the given name from this response.
    ///
    /// Returns the number of cookies removed.
    #[inline]
    pub fn del_cookie(&mut self, name: &str) -> usize {
        let h = &mut self.head.headers;
        let vals: Vec<HeaderValue> = h
            .get_all(header::SET_COOKIE)
            .map(ToOwned::to_owned)
            .collect();
        h.remove(header::SET_COOKIE);

        let mut count: usize = 0;
        for v in vals {
            if let Ok(s) = v.to_str()
                && let Ok(c) = Cookie::parse_encoded(s)
                && c.name() == name
            {
                count += 1;
                continue;
            }
            h.append(header::SET_COOKIE, v);
        }
        count
    }

    /// Connection upgrade status.
    #[inline]
    pub fn upgrade(&self) -> bool {
        self.head.upgrade()
    }

    /// Keep-alive status for this connection.
    pub fn keep_alive(&self) -> bool {
        self.head.keep_alive()
    }

    /// Returns the response extensions.
    #[inline]
    pub fn extensions(&self) -> Ref<'_, Extensions> {
        self.head.extensions.borrow()
    }

    /// Returns mutable access to the response extensions.
    #[inline]
    pub fn extensions_mut(&self) -> RefMut<'_, Extensions> {
        self.head.extensions.borrow_mut()
    }

    /// Returns the response body.
    #[inline]
    pub fn body(&self) -> &ResponseBody<B> {
        &self.body
    }

    /// Replaces the response body with a different body type.
    pub fn set_body<B2>(self, body: B2) -> Response<B2> {
        Response {
            head: self.head,
            body: ResponseBody::Body(body),
        }
    }

    /// Splits the response into its metadata and body.
    pub fn into_parts(self) -> (Response<()>, ResponseBody<B>) {
        (
            Response {
                head: self.head,
                body: ResponseBody::Body(()),
            },
            self.body,
        )
    }

    /// Drops the response body while preserving the response head.
    pub fn drop_body(self) -> Response<()> {
        Response {
            head: self.head,
            body: ResponseBody::Body(()),
        }
    }

    /// Transforms the response body and allows its metadata to be updated.
    pub fn map_body<F, B2>(mut self, f: F) -> Response<B2>
    where
        F: FnOnce(&mut ResponseHead, ResponseBody<B>) -> ResponseBody<B2>,
    {
        let body = f(&mut self.head, self.body);

        Response {
            body,
            head: self.head,
        }
    }

    /// Takes the response body, leaving an empty body behind.
    pub fn take_body(&mut self) -> ResponseBody<B> {
        self.body.take_body()
    }
}

#[cfg(test)]
impl Response<Body> {
    pub(crate) fn get_body_ref(&self) -> &[u8] {
        let b = match *self.body() {
            ResponseBody::Body(ref b) | ResponseBody::Other(ref b) => b,
        };
        if let Body::Bytes(bin) = b { bin } else { panic!() }
    }
}

impl Response<Body> {
    #[must_use]
    /// Takes the response body while preserving its metadata.
    ///
    /// The returned response contains the original body and a copy of the
    /// response head without its extensions. This response is left with an
    /// empty body, both responses can be modified independently.
    pub fn take(&mut self) -> Response {
        Response {
            head: self.head.copy(),
            body: self.body.take_body(),
        }
    }
}

impl<B: MessageBody> fmt::Display for Response<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "Response<{:?} {}{}>",
            self.head.version,
            self.head.status,
            self.head.reason.unwrap_or(""),
        )
    }
}

impl<B: MessageBody> fmt::Debug for Response<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let res = writeln!(
            f,
            "\nResponse {:?} {}{}",
            self.head.version,
            self.head.status,
            self.head.reason.unwrap_or(""),
        );
        let _ = fmt_headers(f, &self.head.headers);
        let _ = writeln!(f, "  body: {:?}", self.body.size());
        res
    }
}

#[cfg(feature = "cookie")]
#[derive(Debug)]
/// Iterator over valid `Set-Cookie` header values in a response.
pub struct CookieIter<'a> {
    iter: header::GetAll<'a>,
}

#[cfg(feature = "cookie")]
impl<'a> Iterator for CookieIter<'a> {
    type Item = Cookie<'a>;

    #[inline]
    fn next(&mut self) -> Option<Cookie<'a>> {
        for v in self.iter.by_ref() {
            if let Ok(s) = v.to_str()
                && let Ok(c) = Cookie::parse_encoded(s)
            {
                return Some(c);
            }
        }
        None
    }
}

/// An HTTP response builder
///
/// This type can be used to construct an instance of `Response` through a
/// builder-like pattern.
///
/// Header conversion errors are stored by the builder. A later call to
/// [`ResponseBuilder::body`], [`ResponseBuilder::message_body`],
/// [`ResponseBuilder::streaming`], [`ResponseBuilder::json`], or
/// [`ResponseBuilder::build`] converts the stored error into an error response.
/// After an error is stored, subsequent configuration does not affect the
/// returned response.
pub struct ResponseBuilder {
    head: Option<Message<ResponseHead>>,
    err: Option<HttpError>,
    #[cfg(feature = "cookie")]
    cookies: Vec<Cookie<'static>>,
}

impl ResponseBuilder {
    #[inline]
    #[must_use]
    /// Creates a response builder with the supplied status.
    pub fn new(status: StatusCode) -> Self {
        ResponseBuilder {
            head: Some(Message::with_status(status)),
            err: None,
            #[cfg(feature = "cookie")]
            cookies: Vec::new(),
        }
    }

    /// Sets the response status code.
    #[inline]
    pub fn status(&mut self, status: StatusCode) -> &mut Self {
        if let Some(parts) = parts(&mut self.head, self.err) {
            parts.status = status;
        }
        self
    }

    /// Append a header to existing headers.
    ///
    /// ```rust
    /// use ntex::http::{header, Request, Response};
    ///
    /// fn index(req: Request) -> Response {
    ///     Response::Ok()
    ///         .header("X-TEST", "value")
    ///         .header(header::CONTENT_TYPE, "application/json")
    ///         .build()
    /// }
    /// ```
    pub fn header<K, V>(&mut self, key: K, value: V) -> &mut Self
    where
        HeaderName: TryFrom<K>,
        HeaderValue: TryFrom<V>,
        <HeaderName as TryFrom<K>>::Error: Into<HttpError>,
        <HeaderValue as TryFrom<V>>::Error: Into<HttpError>,
    {
        if let Some(parts) = parts(&mut self.head, self.err) {
            match HeaderName::try_from(key) {
                Ok(key) => match HeaderValue::try_from(value) {
                    Ok(value) => {
                        parts.headers.append(key, value);
                    }
                    Err(e) => self.err = Some(log_error(e)),
                },
                Err(e) => self.err = Some(log_error(e)),
            }
        }
        self
    }

    /// Sets a header, replacing any existing values with the same name.
    ///
    /// ```rust
    /// use ntex::http::{header, Request, Response};
    ///
    /// fn index(req: Request) -> Response {
    ///     Response::Ok()
    ///         .set_header("X-TEST", "value")
    ///         .set_header(header::CONTENT_TYPE, "application/json")
    ///         .build()
    /// }
    /// ```
    pub fn set_header<K, V>(&mut self, key: K, value: V) -> &mut Self
    where
        HeaderName: TryFrom<K>,
        HeaderValue: TryFrom<V>,
        <HeaderName as TryFrom<K>>::Error: Into<HttpError>,
        <HeaderValue as TryFrom<V>>::Error: Into<HttpError>,
    {
        if let Some(parts) = parts(&mut self.head, self.err) {
            match HeaderName::try_from(key) {
                Ok(key) => match HeaderValue::try_from(value) {
                    Ok(value) => {
                        parts.headers.insert(key, value);
                    }
                    Err(e) => self.err = Some(log_error(e)),
                },
                Err(e) => self.err = Some(log_error(e)),
            }
        }
        self
    }

    /// Sets a custom HTTP/1 reason phrase.
    #[inline]
    pub fn reason(&mut self, reason: &'static str) -> &mut Self {
        if let Some(parts) = parts(&mut self.head, self.err) {
            parts.reason = Some(reason);
        }
        self
    }

    /// Marks the response connection as persistent.
    ///
    /// Has no effect if the response connection is already marked to be
    /// closed, see [`ResponseHead::set_connection_type()`].
    #[inline]
    pub fn keep_alive(&mut self) -> &mut Self {
        if let Some(parts) = parts(&mut self.head, self.err) {
            parts.set_connection_type(ConnectionType::KeepAlive);
        }
        self
    }

    /// Marks the connection as upgraded and sets the `Upgrade` header.
    #[inline]
    pub fn upgrade<V>(&mut self, value: V) -> &mut Self
    where
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<HttpError>,
    {
        if let Some(parts) = parts(&mut self.head, self.err) {
            parts.set_connection_type(ConnectionType::Upgrade);
        }
        self.set_header(header::UPGRADE, value)
    }

    /// Forces the connection to close after this response.
    #[inline]
    pub fn force_close(&mut self) -> &mut Self {
        if let Some(parts) = parts(&mut self.head, self.err) {
            parts.set_connection_type(ConnectionType::Close);
        }
        self
    }

    /// Disable chunked transfer encoding for HTTP/1.1 streaming responses.
    #[inline]
    pub fn no_chunking(&mut self) -> &mut Self {
        if let Some(parts) = parts(&mut self.head, self.err) {
            parts.no_chunking(true);
        }
        self
    }

    /// Sets the `Content-Type` header.
    #[inline]
    pub fn content_type<V>(&mut self, value: V) -> &mut Self
    where
        HeaderValue: TryFrom<V>,
        <HeaderValue as TryFrom<V>>::Error: Into<HttpError>,
    {
        if let Some(parts) = parts(&mut self.head, self.err) {
            match HeaderValue::try_from(value) {
                Ok(value) => {
                    parts.headers.insert(header::CONTENT_TYPE, value);
                }
                Err(e) => self.err = Some(log_error(e)),
            }
        }
        self
    }

    /// Appends a `Content-Length` header.
    #[inline]
    pub fn content_length(&mut self, len: u64) -> &mut Self {
        self.header(header::CONTENT_LENGTH, len)
    }

    #[cfg(feature = "cookie")]
    /// Set a cookie.
    ///
    /// A cookie is identified by its name, path, and domain. Setting a cookie
    /// replaces a cookie previously set or deleted by this builder with the
    /// same name, path, and domain; cookies with the same name but a different
    /// path or domain are kept.
    ///
    /// ```rust
    /// use coo_kie as cookie;
    /// use ntex::http::{Request, Response};
    ///
    /// fn index(req: Request) -> Response {
    ///     Response::Ok()
    ///         .cookie(
    ///             cookie::Cookie::build(("name", "value"))
    ///                 .domain("www.rust-lang.org")
    ///                 .path("/")
    ///                 .secure(true)
    ///                 .http_only(true)
    ///         )
    ///         .build()
    /// }
    /// ```
    pub fn cookie<C>(&mut self, cookie: C) -> &mut Self
    where
        C: Into<Cookie<'static>>,
    {
        self.set_cookie(cookie.into());
        self
    }

    #[cfg(feature = "cookie")]
    /// Remove cookie.
    ///
    /// Adds a removal cookie, an empty cookie that has already expired, with
    /// the name, path, and domain of `cookie`. It replaces a cookie previously
    /// set or deleted by this builder with the same name, path, and domain.
    ///
    /// A client removes a stored cookie only if the path and domain match the
    /// ones it was set with. Request cookies carry only a name and a value, so
    /// the path and domain of a cookie set with them must be added before
    /// deletion.
    ///
    /// ```rust
    /// use ntex::http::{Request, Response, HttpMessage};
    ///
    /// fn index(req: Request) -> Response {
    ///     let mut builder = Response::Ok();
    ///
    ///     if let Some(mut cookie) = req.cookie("name") {
    ///         // the cookie was set with `Path=/app`
    ///         cookie.set_path("/app");
    ///         builder.del_cookie(&cookie);
    ///     }
    ///
    ///     builder.build()
    /// }
    /// ```
    pub fn del_cookie(&mut self, cookie: &Cookie<'_>) -> &mut Self {
        let mut cookie = cookie.clone().into_owned();
        cookie.make_removal();
        self.set_cookie(cookie);
        self
    }

    #[cfg(feature = "cookie")]
    fn set_cookie(&mut self, cookie: Cookie<'static>) {
        let same_scope = |c: &Cookie<'_>| {
            c.name() == cookie.name()
                && c.path() == cookie.path()
                && match (c.domain(), cookie.domain()) {
                    (Some(d1), Some(d2)) => d1.eq_ignore_ascii_case(d2),
                    (d1, d2) => d1 == d2,
                }
        };
        if let Some(c) = self.cookies.iter_mut().find(|c| same_scope(c)) {
            *c = cookie;
        } else {
            self.cookies.push(cookie);
        }
    }

    /// Returns the response extensions.
    ///
    /// # Panics
    ///
    /// Panics if the builder has already produced or transferred a response.
    #[inline]
    pub fn extensions(&self) -> Ref<'_, Extensions> {
        let head = self.head.as_ref().expect("cannot reuse response builder");
        head.extensions.borrow()
    }

    /// Returns mutable access to the response extensions.
    ///
    /// # Panics
    ///
    /// Panics if the builder has already produced or transferred a response.
    #[inline]
    pub fn extensions_mut(&self) -> RefMut<'_, Extensions> {
        let head = self.head.as_ref().expect("cannot reuse response builder");
        head.extensions.borrow_mut()
    }

    #[inline]
    /// Sets a body and creates the response.
    ///
    /// # Panics
    ///
    /// Panics if the builder has already produced or transferred a response.
    pub fn body<B: Into<Body>>(&mut self, body: B) -> Response {
        self.message_body(body.into())
    }

    /// Sets a typed body and creates the response.
    ///
    /// # Panics
    ///
    /// Panics if the builder has already produced or transferred a response.
    pub fn message_body<B>(&mut self, body: B) -> Response<B> {
        if let Some(e) = self.err.take() {
            return Response::from(e).into_body();
        }

        #[allow(unused_mut)]
        let mut response = self.head.take().expect("cannot reuse response builder");

        #[cfg(feature = "cookie")]
        for cookie in &self.cookies {
            match HeaderValue::from_str(&cookie.to_string()) {
                Ok(val) => response.headers.append(header::SET_COOKIE, val),
                Err(e) => return Response::from(HttpError::from(e)).into_body(),
            }
        }

        Response {
            head: response,
            body: ResponseBody::Body(body),
        }
    }

    #[inline]
    #[must_use]
    /// Sets a streaming body and creates the response.
    ///
    /// # Panics
    ///
    /// Panics if the builder has already produced or transferred a response.
    pub fn streaming<S, E>(&mut self, stream: S) -> Response
    where
        S: Stream<Item = Result<Bytes, E>> + Unpin + 'static,
        E: Error + 'static,
    {
        self.body(Body::from_message(BodyStream::new(stream)))
    }

    #[must_use]
    /// Serializes `value` as JSON and creates the response.
    ///
    /// Sets `Content-Type: application/json` unless a content type is already
    /// present. If serialization fails, the serialization error is converted
    /// into an HTTP error response.
    ///
    /// # Panics
    ///
    /// Panics if serialization succeeds after the builder has already
    /// produced or transferred a response.
    pub fn json<T: Serialize>(&mut self, value: &T) -> Response {
        match super::json::to_bytes(value) {
            Ok(body) => {
                if let Some(parts) = parts(&mut self.head, self.err)
                    && !parts.headers.contains_key(header::CONTENT_TYPE)
                {
                    parts.headers.append(header::CONTENT_TYPE, APPLICATION_JSON);
                }

                self.body(Body::from(body))
            }
            Err(e) => e.into(),
        }
    }

    #[inline]
    #[must_use]
    /// Creates the response with an empty body.
    ///
    /// # Panics
    ///
    /// Panics if the builder has already produced or transferred a response.
    #[doc(alias = "finish")]
    pub fn build(&mut self) -> Response {
        self.body(Body::Empty)
    }

    #[must_use]
    /// Transfers the builder state into a new builder.
    ///
    /// The current builder is left consumed and cannot produce a response.
    pub fn take(&mut self) -> ResponseBuilder {
        ResponseBuilder {
            head: self.head.take(),
            err: self.err.take(),
            #[cfg(feature = "cookie")]
            cookies: std::mem::take(&mut self.cookies),
        }
    }
}

#[inline]
#[allow(clippy::ref_option)]
fn parts(
    parts: &mut Option<Message<ResponseHead>>,
    err: Option<HttpError>,
) -> Option<&mut ResponseHead> {
    if err.is_some() {
        return None;
    }
    parts.as_mut().map(|r| &mut **r)
}

/// Convert `Response` to a `ResponseBuilder`. Body get dropped.
impl<B> From<Response<B>> for ResponseBuilder {
    fn from(res: Response<B>) -> ResponseBuilder {
        // existing `Set-Cookie` headers are kept in the head
        ResponseBuilder {
            head: Some(res.head),
            err: None,
            #[cfg(feature = "cookie")]
            cookies: Vec::new(),
        }
    }
}

/// Convert `ResponseHead` to a `ResponseBuilder`.
///
/// Status, version, reason, headers, connection type, and chunking policy are
/// copied. Extensions cannot be cloned, so they are moved into the builder and
/// `head` is left with empty extensions.
impl<'a> From<&'a ResponseHead> for ResponseBuilder {
    fn from(head: &'a ResponseHead) -> ResponseBuilder {
        let mut msg = Message::with_status(head.status);
        msg.version = head.version;
        msg.reason = head.reason;
        for (k, v) in &head.headers {
            msg.headers.append(k.clone(), v.clone());
        }
        msg.flags = head.flags;
        *msg.extensions.get_mut() = std::mem::take(&mut *head.extensions.borrow_mut());

        // existing `Set-Cookie` headers are copied into the head
        ResponseBuilder {
            head: Some(msg),
            err: None,
            #[cfg(feature = "cookie")]
            cookies: Vec::new(),
        }
    }
}

impl fmt::Debug for ResponseBuilder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // a builder that produced or transferred its response has no head
        let Some(head) = self.head.as_ref() else {
            return writeln!(f, "\nResponseBuilder (consumed)");
        };

        let res = writeln!(
            f,
            "\nResponseBuilder {:?} {}{}",
            head.version,
            head.status,
            head.reason.unwrap_or(""),
        );
        let _ = fmt_headers(f, &head.headers);
        res
    }
}

fn log_error<T: Into<HttpError>>(err: T) -> HttpError {
    let e = err.into();
    log::error!("Error in ResponseBuilder {e}");
    e
}

/// Helper converters
impl<I: Into<Response>, E> From<Result<I, E>> for Response
where
    E: ResponseError + fmt::Debug,
{
    fn from(res: Result<I, E>) -> Self {
        match res {
            Ok(val) => val.into(),
            Err(err) => err.into(),
        }
    }
}

impl From<ResponseBuilder> for Response {
    fn from(mut builder: ResponseBuilder) -> Self {
        builder.build()
    }
}

#[inline]
fn ok_with_content_type(content_type: HeaderValue, body: impl Into<Body>) -> Response {
    let mut resp = Response::with_body(StatusCode::OK, body.into());
    resp.headers_mut()
        .insert(header::CONTENT_TYPE, content_type);
    resp
}

impl From<&'static str> for Response {
    #[inline]
    fn from(val: &'static str) -> Self {
        ok_with_content_type(TEXT_PLAIN_UTF8, val)
    }
}

impl From<&'static [u8]> for Response {
    #[inline]
    fn from(val: &'static [u8]) -> Self {
        ok_with_content_type(APPLICATION_OCTET_STREAM, val)
    }
}

impl From<String> for Response {
    #[inline]
    fn from(val: String) -> Self {
        ok_with_content_type(TEXT_PLAIN_UTF8, val)
    }
}

impl<'a> From<&'a String> for Response {
    #[inline]
    fn from(val: &'a String) -> Self {
        ok_with_content_type(TEXT_PLAIN_UTF8, val)
    }
}

impl From<Bytes> for Response {
    #[inline]
    fn from(val: Bytes) -> Self {
        ok_with_content_type(APPLICATION_OCTET_STREAM, val)
    }
}

impl From<BytesMut> for Response {
    #[inline]
    fn from(val: BytesMut) -> Self {
        ok_with_content_type(APPLICATION_OCTET_STREAM, val)
    }
}

impl<B: MessageBody> Error for Response<B> {}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::header::{CONTENT_TYPE, COOKIE, SET_COOKIE};

    /// STATEMENT: Taking a response transfers its body into an independent head without copying extensions.
    ///
    /// HOW:
    /// - Take a response with custom status, reason, headers, body, and extension, then mutate both results.
    /// - Check copied metadata, transferred body, independent headers/status, and original-only extensions.
    #[test]
    fn test_take_copies_head() {
        let mut resp = Response::NotFound()
            .header(CONTENT_TYPE, "text/plain")
            .reason("Nope")
            .body("body");
        resp.extensions_mut().insert(1u8);

        let mut taken = resp.take();
        assert_eq!(taken.status(), StatusCode::NOT_FOUND);
        assert_eq!(taken.head().reason, Some("Nope"));
        assert_eq!(taken.headers().get(CONTENT_TYPE).unwrap(), "text/plain");
        assert_eq!(taken.get_body_ref(), b"body");
        assert!(taken.extensions().get::<u8>().is_none());

        // both responses can be modified
        *taken.status_mut() = StatusCode::OK;
        taken.headers_mut().remove(CONTENT_TYPE);
        resp.headers_mut()
            .insert(COOKIE, HeaderValue::from_static("a=b"));
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        assert!(resp.headers().contains_key(CONTENT_TYPE));
        assert!(!taken.headers().contains_key(COOKIE));
        assert_eq!(resp.extensions().get::<u8>(), Some(&1));
    }

    /// STATEMENT: Response, head, and builder debug output identify their respective types,
    /// and the response and the builder redact cookies.
    ///
    /// HOW:
    /// - Format a response, its head and a builder with repeated `Set-Cookie` headers and check
    ///   the type labels.
    /// - Check the response and the builder print no cookie value.
    #[test]
    fn test_debug() {
        let resp = Response::Ok()
            .header(SET_COOKIE, HeaderValue::from_static("cookie1=value1; "))
            .header(SET_COOKIE, HeaderValue::from_static("cookie2=value2; "))
            .build();
        let dbg = format!("{resp:?}");
        assert!(dbg.contains("Response"));
        assert_eq!(dbg.matches("\"set-cookie\": <REDACTED>").count(), 2);
        assert!(!dbg.contains("value"), "{dbg}");
        let dbg = format!("{:?}", resp.head());
        assert!(dbg.contains("ResponseHead"));

        let mut resp = Response::Ok();
        resp.header(SET_COOKIE, HeaderValue::from_static("cookie1=value1; "));
        resp.header(SET_COOKIE, HeaderValue::from_static("cookie2=value2; "));
        let dbg = format!("{resp:?}");
        assert!(dbg.contains("ResponseBuilder"));
        assert_eq!(dbg.matches("\"set-cookie\": <REDACTED>").count(), 2);
        assert!(!dbg.contains("value"), "{dbg}");
    }

    /// STATEMENT: Builder debug output does not panic after the builder produced or
    /// transferred its response.
    ///
    /// HOW:
    /// - Format a builder after `build()` and after `take()`, and check both are reported as
    ///   consumed.
    /// - Format the builder returned by `take()` and check it still shows its status.
    #[test]
    fn test_debug_consumed_builder() {
        let mut builder = Response::Ok();
        let _ = builder.build();
        assert!(format!("{builder:?}").contains("ResponseBuilder (consumed)"));

        let mut builder = Response::NotFound();
        let taken = builder.take();
        assert!(format!("{builder:?}").contains("ResponseBuilder (consumed)"));
        assert!(format!("{taken:?}").contains("404 Not Found"));
    }

    /// STATEMENT: Response cookie builders preserve attributes and encode deletion as an expired empty cookie.
    ///
    /// HOW:
    /// - Parse request cookies, delete one, add a fully attributed response cookie, and compare emitted headers.
    #[cfg(feature = "cookie")]
    #[test]
    fn test_response_cookies() {
        use crate::http::header::{COOKIE, SET_COOKIE};
        use crate::http::httpmessage::HttpMessage;

        let req = crate::http::test::TestRequest::default()
            .header(COOKIE, "cookie1=value1")
            .header(COOKIE, "cookie2=value2")
            .build();
        let cookies = req.cookies().unwrap();

        let resp = Response::Ok()
            .cookie(
                coo_kie::Cookie::build(("name", "value"))
                    .domain("www.rust-lang.org")
                    .path("/test")
                    .http_only(true)
                    .max_age(time::Duration::days(1)),
            )
            .del_cookie(&cookies[0])
            .build();

        let mut val: Vec<_> = resp
            .headers()
            .get_all(SET_COOKIE)
            .map(|v| v.to_str().unwrap().to_owned())
            .collect();
        val.sort();
        assert!(val[0].starts_with("cookie1=; Max-Age=0;"));
        assert_eq!(
            val[1],
            "name=value; HttpOnly; Path=/test; Domain=www.rust-lang.org; Max-Age=86400"
        );
    }

    /// STATEMENT: Builder cookies are identified by name, path, and domain, so cookies that
    /// share a name but differ in scope are all emitted and a same-scope cookie is replaced.
    ///
    /// HOW:
    /// - Set `sid` for paths `/` and `/admin`, `sid` for domain `a.example`, then `sid` for
    ///   `/` again, `sid` for `A.EXAMPLE`, and `sid` without path or domain.
    /// - Confirm the `Set-Cookie` headers hold, in insertion order, the replaced `/` cookie,
    ///   the `/admin` cookie, the replaced domain cookie, and the unscoped cookie.
    /// - Delete `sid` for `/admin` and confirm only that cookie becomes an expired empty
    ///   cookie which keeps `Path=/admin`.
    #[cfg(feature = "cookie")]
    #[test]
    fn test_builder_cookie_scope() {
        let resp = Response::Ok()
            .cookie(Cookie::build(("sid", "1")).path("/"))
            .cookie(Cookie::build(("sid", "2")).path("/admin"))
            .cookie(Cookie::build(("sid", "3")).domain("a.example"))
            .cookie(Cookie::build(("sid", "4")).path("/"))
            .cookie(Cookie::build(("sid", "5")).domain("A.EXAMPLE"))
            .cookie(Cookie::new("sid", "6"))
            .build();
        assert_eq!(
            set_cookies(&resp),
            [
                "sid=4; Path=/",
                "sid=2; Path=/admin",
                "sid=5; Domain=A.EXAMPLE",
                "sid=6"
            ]
        );

        let resp = Response::Ok()
            .cookie(Cookie::build(("sid", "1")).path("/"))
            .cookie(Cookie::build(("sid", "2")).path("/admin"))
            .del_cookie(&Cookie::build("sid").path("/admin").build())
            .build();
        let vals = set_cookies(&resp);
        assert_eq!(vals.len(), 2);
        assert_eq!(vals[0], "sid=1; Path=/");
        assert!(
            vals[1].starts_with("sid=; Path=/admin; Max-Age=0; Expires="),
            "{}",
            vals[1]
        );
    }

    #[cfg(feature = "cookie")]
    fn set_cookies<B>(resp: &Response<B>) -> Vec<String> {
        resp.headers()
            .get_all(header::SET_COOKIE)
            .map(|v| v.to_str().unwrap().to_owned())
            .collect()
    }

    /// STATEMENT: Deleting a response cookie removes every matching name while retaining unrelated cookies.
    ///
    /// HOW:
    /// - Append repeated cookie names, verify their count, delete the repeated name, and inspect remaining cookies.
    #[cfg(feature = "cookie")]
    #[test]
    fn test_update_response_cookies() {
        let mut r = Response::Ok()
            .cookie(coo_kie::Cookie::new("original", "val100"))
            .build();

        r.add_cookie(coo_kie::Cookie::new("cookie2", "val200"))
            .unwrap();
        r.add_cookie(coo_kie::Cookie::new("cookie2", "val250"))
            .unwrap();
        r.add_cookie(coo_kie::Cookie::new("cookie3", "val300"))
            .unwrap();

        assert_eq!(r.cookies().count(), 4);
        r.del_cookie("cookie2");

        let mut iter = r.cookies();
        let v = iter.next().unwrap();
        assert_eq!((v.name(), v.value()), ("original", "val100"));
        let v = iter.next().unwrap();
        assert_eq!((v.name(), v.value()), ("cookie3", "val300"));
    }

    /// STATEMENT: A malformed `Set-Cookie` header is skipped without hiding the valid cookies
    /// around it.
    ///
    /// HOW:
    /// - Build a response with the `Set-Cookie` headers `a=1`, a non-UTF-8 value, `garbage` and
    ///   `b=2`.
    /// - Confirm `cookies` returns `a` and `b` in order.
    #[cfg(feature = "cookie")]
    #[test]
    fn test_cookies_malformed_header() {
        let resp = Response::Ok()
            .header(SET_COOKIE, "a=1")
            .header(SET_COOKIE, HeaderValue::from_bytes(b"c=\xff").unwrap())
            .header(SET_COOKIE, "garbage")
            .header(SET_COOKIE, "b=2")
            .build();
        let cookies: Vec<_> = resp.cookies().map(|c| c.to_string()).collect();
        assert_eq!(cookies, ["a=1", "b=2"]);
    }

    /// STATEMENT: A response builder keeps the selected status and the custom header it was given.
    ///
    /// HOW:
    /// - Build an OK response with an `X-TEST` header.
    /// - Check the status is `OK` and the header value is `value`.
    #[test]
    fn test_basic_builder() {
        let resp = Response::Ok().header("X-TEST", "value").build();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.headers().get("X-TEST").unwrap(), "value");
    }

    /// STATEMENT: Response upgrade configuration records both upgrade state and protocol header.
    ///
    /// HOW:
    /// - Build a WebSocket upgrade response and verify its upgrade predicate and header value.
    #[test]
    fn test_upgrade() {
        let resp = Response::builder(StatusCode::OK)
            .upgrade("websocket")
            .build();
        assert!(resp.upgrade());
        assert_eq!(
            resp.headers().get(header::UPGRADE).unwrap(),
            HeaderValue::from_static("websocket")
        );
    }

    /// STATEMENT: A force-close response does not advertise keepalive.
    ///
    /// HOW:
    /// - Apply force-close to a response builder and verify its persistence predicate is false.
    #[test]
    fn test_force_close() {
        let resp = Response::builder(StatusCode::OK).force_close().build();
        assert!(!resp.keep_alive());
    }

    /// STATEMENT: Response content-type configuration survives body construction.
    ///
    /// HOW:
    /// - Set a plain-text media type, build an empty body, and inspect the resulting header.
    #[test]
    fn test_content_type() {
        let resp = Response::builder(StatusCode::OK)
            .content_type("text/plain")
            .body(Body::Empty);
        assert_eq!(resp.headers().get(CONTENT_TYPE).unwrap(), "text/plain");
    }

    /// STATEMENT: JSON responses serialize their body and supply the default JSON media type.
    ///
    /// HOW:
    /// - Build a response from a string vector and compare its content type and serialized bytes.
    #[test]
    fn test_json() {
        let resp = Response::builder(StatusCode::OK).json(&vec!["v1", "v2", "v3"]);
        let ct = resp.headers().get(CONTENT_TYPE).unwrap();
        assert_eq!(ct, HeaderValue::from_static("application/json"));
        assert_eq!(resp.get_body_ref(), b"[\"v1\",\"v2\",\"v3\"]");
    }

    /// STATEMENT: JSON response construction preserves an explicitly supplied content type.
    ///
    /// HOW:
    /// - Set a nondefault JSON media type, serialize a vector, and compare header and body.
    #[test]
    fn test_json_ct() {
        let resp = Response::builder(StatusCode::OK)
            .header(CONTENT_TYPE, "text/json")
            .json(&vec!["v1", "v2", "v3"]);
        let ct = resp.headers().get(CONTENT_TYPE).unwrap();
        assert_eq!(ct, HeaderValue::from_static("text/json"));
        assert_eq!(resp.get_body_ref(), b"[\"v1\",\"v2\",\"v3\"]");
    }

    /// STATEMENT: String and byte conversions select appropriate response media types and preserve body data.
    ///
    /// HOW:
    /// - Convert borrowed/owned strings and byte buffers, checking OK status, media type, and bytes.
    /// - Convert a taken keepalive builder into a response and verify its status.
    #[test]
    fn test_into_response() {
        let resp: Response = "test".into();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            HeaderValue::from_static("text/plain; charset=utf-8")
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.get_body_ref(), b"test");

        let resp: Response = b"test".as_ref().into();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            HeaderValue::from_static("application/octet-stream")
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.get_body_ref(), b"test");

        let resp: Response = "test".to_owned().into();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            HeaderValue::from_static("text/plain; charset=utf-8")
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.get_body_ref(), b"test");

        let resp: Response = (&"test".to_owned()).into();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            HeaderValue::from_static("text/plain; charset=utf-8")
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.get_body_ref(), b"test");

        let b = Bytes::from_static(b"test");
        let resp: Response = b.into();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            HeaderValue::from_static("application/octet-stream")
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.get_body_ref(), b"test");

        let b = Bytes::from_static(b"test");
        let resp: Response = b.into();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            HeaderValue::from_static("application/octet-stream")
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.get_body_ref(), b"test");

        let b = BytesMut::from("test");
        let resp: Response = b.into();
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(CONTENT_TYPE).unwrap(),
            HeaderValue::from_static("application/octet-stream")
        );

        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(resp.get_body_ref(), b"test");

        let builder = Response::builder_from(ResponseBuilder::new(StatusCode::OK))
            .keep_alive()
            .take();
        let _ = builder.extensions();
        let resp: Response = builder.into();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// STATEMENT: Converting response heads or whole responses into builders preserves cookies while allowing status changes.
    ///
    /// HOW:
    /// - Convert a response through both builder forms, replace its status, and inspect status and optional cookie values.
    #[test]
    fn test_into_builder() {
        #[allow(unused_mut)]
        let mut resp: Response = "test".into();
        assert_eq!(resp.status(), StatusCode::OK);

        #[cfg(feature = "cookie")]
        resp.add_cookie(coo_kie::Cookie::new("cookie1", "val100"))
            .unwrap();
        let (resp, _) = resp.into_parts();

        let mut builder: ResponseBuilder = resp.head().into();
        let resp = builder.status(StatusCode::BAD_REQUEST).build();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        #[cfg(feature = "cookie")]
        {
            let cookie = resp.cookies().next().unwrap();
            assert_eq!((cookie.name(), cookie.value()), ("cookie1", "val100"));
        }

        let mut builder: ResponseBuilder = resp.into();
        let resp = builder.status(StatusCode::BAD_REQUEST).build();
        assert_eq!(resp.status(), StatusCode::BAD_REQUEST);

        #[cfg(feature = "cookie")]
        {
            let cookie = resp.cookies().next().unwrap();
            assert_eq!((cookie.name(), cookie.value()), ("cookie1", "val100"));
        }
    }

    /// STATEMENT: Response display includes version, status, canonical text, and a custom reason.
    ///
    /// HOW:
    /// - Format a not-found response with a custom reason and compare the complete display string.
    #[test]
    fn test_display() {
        let resp = Response::NotFound().reason(" Nope").build();
        assert_eq!(resp.to_string(), "Response<HTTP/1.1 404 Not Found Nope>\n");
    }

    /// STATEMENT: Invalid response header names or values produce server errors, including when JSON is added afterward.
    ///
    /// HOW:
    /// - Exercise append, replace, and content-type setters with malformed input and inspect final statuses.
    /// - Add JSON after an invalid header and verify it does not hide the builder error.
    #[test]
    fn test_builder_invalid_headers() {
        let resp = Response::Ok().header("bad name", "value").build();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let resp = Response::Ok().header("x-name", "bad\nvalue").build();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let resp = Response::Ok().set_header("bad name", "value").build();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let resp = Response::Ok().set_header("x-name", "bad\nvalue").build();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
        let resp = Response::Ok().content_type("bad\nvalue").build();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        // json does not replace the error
        let resp = Response::Ok().header("bad name", "value").json(&vec![1, 2]);
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// STATEMENT: JSON serialization failure becomes an internal-server-error response.
    ///
    /// HOW:
    /// - Serialize a map with unsupported vector keys and inspect the response status.
    #[test]
    fn test_json_error() {
        let mut map = std::collections::HashMap::new();
        map.insert(vec![1u8], 1);
        let resp = Response::Ok().json(&map);
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
    }

    /// STATEMENT: Cookie response handling supports deletion and builder conversion while rejecting invalid values.
    ///
    /// HOW:
    /// - Inspect deletion cookies, build a cookie with a newline, and check its server-error response.
    /// - Convert a two-cookie response through head and response builders and verify both cookies remain.
    #[cfg(feature = "cookie")]
    #[test]
    fn test_cookies() {
        let cookie = Cookie::new("name", "value");
        let resp = Response::Ok().del_cookie(&cookie).build();
        let c = resp.cookies().next().unwrap();
        assert_eq!(c.name(), "name");
        assert_eq!(c.value(), "");

        let resp = Response::Ok()
            .cookie(Cookie::new("name", "bad\nvalue"))
            .build();
        assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);

        let resp = Response::Ok()
            .cookie(Cookie::new("c1", "v1"))
            .cookie(Cookie::new("c2", "v2"))
            .build();
        let mut builder = ResponseBuilder::from(resp.head());
        let resp2 = builder.build();
        assert_eq!(resp2.cookies().count(), 2);
        let mut builder = ResponseBuilder::from(resp);
        let resp3 = builder.build();
        assert_eq!(resp3.cookies().count(), 2);
    }

    /// STATEMENT: Building from a `ResponseHead` keeps its connection type and moves its
    /// extensions out of the source head.
    ///
    /// HOW:
    /// - Build a forced-close, non-chunked response with a `u32` extension.
    /// - Create a builder from its head and build a new response.
    /// - Confirm the new response has `ConnectionType::Close`, no chunking, and the
    ///   extension, and the source head no longer has the extension.
    #[test]
    fn test_builder_from_head_keeps_state() {
        let resp = Response::Ok().force_close().no_chunking().build();
        resp.extensions_mut().insert(7u32);
        let resp2 = Response::builder_from(resp.head()).build();
        assert_eq!(resp2.head().connection_type(), ConnectionType::Close);
        assert!(!resp2.head().chunked());
        assert_eq!(resp2.extensions().get::<u32>(), Some(&7));
        assert!(resp.extensions().get::<u32>().is_none());
    }
}
