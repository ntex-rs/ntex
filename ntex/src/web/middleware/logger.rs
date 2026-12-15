//! Request logging middleware
#![allow(clippy::cast_precision_loss)]
use std::task::{Context, Poll};
use std::{env, error::Error, fmt, fmt::Display, rc::Rc, time};

use regex::Regex;

use crate::http::body::{Body, BodySize, MessageBody, ResponseBody};
use crate::http::header::HeaderName;
use crate::service::{Ctx, Middleware, Service};
use crate::util::{Bytes, HashSet};
use crate::web::{HttpResponse, WebRequest, WebResponse};

/// `Middleware` for logging request and response info to the terminal.
///
/// `Logger` middleware uses standard log crate to log information. You should
/// enable logger for `ntex` package to see access log.
/// ([`env_logger`](https://docs.rs/env_logger/*/env_logger/) or similar)
///
/// ## Usage
///
/// Create `Logger` middleware with the specified `format`.
/// Default `Logger` could be created with `default` method, it uses the
/// default format:
///
/// ```ignore
///  %a "%r" %s %b "%{Referer}i" "%{User-Agent}i" %T
/// ```
/// ```rust
/// use ntex::web::App;
/// use ntex::web::middleware::Logger;
///
/// fn main() {
///     let app = App::default()
///         .middleware(Logger::default())
///         .middleware(Logger::new("%a %{User-Agent}i"));
/// }
/// ```
///
/// ## Format
///
/// `%%`  The percent sign
///
/// `%a`  Remote address, see [`ConnectionInfo::remote`](crate::web::dev::ConnectionInfo::remote).
/// Forwarding headers are used only as allowed by
/// [`ForwardedPolicy`](crate::web::ForwardedPolicy); by default this is the peer address.
///
/// `%t`  Time when the request was started to process (in HTTP-date format,
/// e.g. `Thu, 04 Sep 2025 15:33:20 GMT`)
///
/// `%r`  First line of request
///
/// `%s`  Response status code
///
/// `%b`  Size of response in bytes, excluding HTTP headers
///
/// `%T`  Time taken to serve the request, in seconds with six decimal places,
/// measured on a monotonic clock from [`time::now()`](crate::time::now) when
/// the request reaches the middleware
///
/// `%D`  Time taken to serve the request, in milliseconds with six decimal
/// places, measured like `%T`
///
/// `%U`  Request URL path, without the query string
///
/// `%{FOO}i`  `request.headers["FOO"]`
///
/// `%{FOO}o`  `response.headers["FOO"]`
///
/// `%{FOO}e`  `os.environ["FOO"]`
///
#[derive(Debug)]
pub struct Logger {
    inner: Rc<Inner>,
}

#[derive(Debug)]
struct Inner {
    format: Format,
    exclude: HashSet<String>,
}

impl Logger {
    /// Create `Logger` middleware with the specified `format`.
    pub fn new(format: &str) -> Logger {
        Logger {
            inner: Rc::new(Inner {
                format: Format::new(format),
                exclude: HashSet::default(),
            }),
        }
    }

    #[must_use]
    /// Ignore and do not log access info for specified path.
    pub fn exclude<T: Into<String>>(mut self, path: T) -> Self {
        Rc::get_mut(&mut self.inner)
            .unwrap()
            .exclude
            .insert(path.into());
        self
    }
}

impl Default for Logger {
    /// Create `Logger` middleware with format:
    ///
    /// ```ignore
    /// %a "%r" %s %b "%{Referer}i" "%{User-Agent}i" %T
    /// ```
    fn default() -> Self {
        Logger {
            inner: Rc::new(Inner {
                format: Format::default(),
                exclude: HashSet::default(),
            }),
        }
    }
}

impl<S, St> Middleware<S, St> for Logger {
    type Service = LoggerMiddleware<S>;

    fn create(&self, _: &St, service: S) -> Self::Service {
        LoggerMiddleware {
            service,
            inner: self.inner.clone(),
        }
    }
}

#[derive(Debug)]
/// Logger middleware
pub struct LoggerMiddleware<S> {
    inner: Rc<Inner>,
    service: S,
}

impl<S, St, In> Service<St, WebRequest<In>> for LoggerMiddleware<S>
where
    S: Service<St, WebRequest<In>, Res = WebResponse>,
{
    type Res = WebResponse;
    type Error = S::Error;

    crate::forward!(St, service);

    async fn call(
        &self,
        req: WebRequest<In>,
        ctx: Ctx<'_, Self, St>,
    ) -> Result<Self::Res, S::Error> {
        if self.inner.exclude.contains(req.path()) {
            ctx.call(&self.service, req).await
        } else {
            let time = crate::time::now();
            let mut values = self
                .inner
                .format
                .render_request(time::SystemTime::now(), &req);

            let res = ctx.call(&self.service, req).await?;
            self.inner
                .format
                .render_response(res.response(), &mut values);

            let inner = self.inner.clone();
            Ok(res.map_body(move |_, body| {
                ResponseBody::Other(Body::from_message(StreamLog {
                    body,
                    time,
                    inner,
                    values,
                    size: 0,
                }))
            }))
        }
    }
}

struct StreamLog {
    body: ResponseBody<Body>,
    inner: Rc<Inner>,
    values: Vec<Option<String>>,
    size: usize,
    time: time::Instant,
}

impl Drop for StreamLog {
    fn drop(&mut self) {
        let render = |fmt: &mut fmt::Formatter<'_>| {
            self.inner
                .format
                .render(fmt, &self.values, self.size, self.time)
        };
        log::info!("{}", FormatDisplay(&render));
    }
}

impl MessageBody for StreamLog {
    fn size(&self) -> BodySize {
        self.body.size()
    }

    fn poll_next_chunk(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Bytes, Rc<dyn Error>>>> {
        match self.body.poll_next_chunk(cx) {
            Poll::Ready(Some(Ok(chunk))) => {
                self.size += chunk.len();
                Poll::Ready(Some(Ok(chunk)))
            }
            val => val,
        }
    }
}

/// A formatting style for the `Logger`, consisting of multiple
/// `FormatText`s concatenated into one line.
#[derive(Debug)]
#[doc(hidden)]
struct Format(Vec<FormatText>);

impl Default for Format {
    /// Return the default formatting style for the `Logger`:
    fn default() -> Format {
        Format::new(r#"%a "%r" %s %b "%{Referer}i" "%{User-Agent}i" %T"#)
    }
}

impl Format {
    /// Create a `Format` from a format string.
    ///
    /// Text that is not a recognized format specifier is logged verbatim.
    fn new(s: &str) -> Format {
        log::trace!("Access log format: {s}");
        let fmt = Regex::new(r"%(\{([A-Za-z0-9\-_]+)\}([ioe])|[%atrUsbTD]?)").unwrap();

        let mut idx = 0;
        let mut results = Vec::new();
        for cap in fmt.captures_iter(s) {
            let m = cap.get(0).unwrap();
            let pos = m.start();
            if idx != pos {
                results.push(FormatText::Str(s[idx..pos].to_owned()));
            }
            idx = m.end();

            if let Some(key) = cap.get(2) {
                results.push(match cap.get(3).unwrap().as_str() {
                    "i" => FormatText::RequestHeader(HeaderName::try_from(key.as_str()).unwrap()),
                    "o" => FormatText::ResponseHeader(HeaderName::try_from(key.as_str()).unwrap()),
                    "e" => FormatText::EnvironHeader(key.as_str().to_owned()),
                    _ => unreachable!(),
                });
            } else {
                let m = cap.get(1).unwrap();
                results.push(match m.as_str() {
                    "%" => FormatText::Percent,
                    "a" => FormatText::RemoteAddr,
                    "t" => FormatText::RequestTime,
                    "r" => FormatText::RequestLine,
                    "s" => FormatText::ResponseStatus,
                    "b" => FormatText::ResponseSize,
                    "U" => FormatText::UrlPath,
                    "T" => FormatText::Time,
                    "D" => FormatText::TimeMillis,
                    _ => FormatText::Str(m.as_str().to_owned()),
                });
            }
        }
        if idx != s.len() {
            results.push(FormatText::Str(s[idx..].to_owned()));
        }

        Format(results)
    }

    /// Renders the request fields, one entry per unit.
    fn render_request<R>(&self, now: time::SystemTime, req: &WebRequest<R>) -> Vec<Option<String>> {
        self.0
            .iter()
            .map(|unit| unit.render_request(now, req))
            .collect()
    }

    /// Renders the response fields into the entries of `values`.
    fn render_response<B>(&self, res: &HttpResponse<B>, values: &mut [Option<String>]) {
        for (unit, value) in self.0.iter().zip(values) {
            if let Some(s) = unit.render_response(res) {
                *value = Some(s);
            }
        }
    }

    fn render(
        &self,
        fmt: &mut fmt::Formatter<'_>,
        values: &[Option<String>],
        size: usize,
        entry_time: time::Instant,
    ) -> Result<(), fmt::Error> {
        for (idx, unit) in self.0.iter().enumerate() {
            if let Some(Some(value)) = values.get(idx) {
                fmt.write_str(value)?;
            } else {
                unit.render(fmt, size, entry_time)?;
            }
        }
        Ok(())
    }
}

/// A string of text to be logged. This is either one of the data
/// fields supported by the `Logger`, or a custom `String`.
#[doc(hidden)]
#[derive(Debug)]
enum FormatText {
    Str(String),
    Percent,
    RequestLine,
    RequestTime,
    ResponseStatus,
    ResponseSize,
    Time,
    TimeMillis,
    RemoteAddr,
    UrlPath,
    RequestHeader(HeaderName),
    ResponseHeader(HeaderName),
    EnvironHeader(String),
}

impl FormatText {
    fn render(
        &self,
        fmt: &mut fmt::Formatter<'_>,
        size: usize,
        entry_time: time::Instant,
    ) -> Result<(), fmt::Error> {
        match *self {
            FormatText::Str(ref string) => fmt.write_str(string),
            FormatText::Percent => "%".fmt(fmt),
            FormatText::ResponseSize => size.fmt(fmt),
            FormatText::Time => {
                let rt = entry_time.elapsed();
                let rt = rt.as_secs_f64();
                fmt.write_fmt(format_args!("{rt:.6}"))
            }
            FormatText::TimeMillis => {
                let rt = entry_time.elapsed();
                let rt = (rt.as_nanos() as f64) / 1_000_000.0;
                fmt.write_fmt(format_args!("{rt:.6}"))
            }
            FormatText::EnvironHeader(ref name) => {
                if let Ok(val) = env::var(name) {
                    fmt.write_fmt(format_args!("{val}"))
                } else {
                    "-".fmt(fmt)
                }
            }
            _ => Ok(()),
        }
    }

    fn render_response<B>(&self, res: &HttpResponse<B>) -> Option<String> {
        match *self {
            FormatText::ResponseStatus => Some(res.status().as_u16().to_string()),
            FormatText::ResponseHeader(ref name) => {
                let s = if let Some(val) = res.headers().get(name) {
                    val.to_str().unwrap_or("-")
                } else {
                    "-"
                };
                Some(s.to_string())
            }
            _ => None,
        }
    }

    fn render_request<R>(&self, now: time::SystemTime, req: &WebRequest<R>) -> Option<String> {
        match *self {
            FormatText::RequestLine => {
                let q = req.query_string();
                Some(if q.is_empty() {
                    format!("{} {} {:?}", req.method(), req.path(), req.version())
                } else {
                    format!("{} {}?{} {:?}", req.method(), req.path(), q, req.version())
                })
            }
            FormatText::UrlPath => Some(req.path().to_string()),
            FormatText::RequestTime => Some(httpdate::HttpDate::from(now).to_string()),
            FormatText::RequestHeader(ref name) => {
                let s = if let Some(val) = req.headers().get(name) {
                    val.to_str().unwrap_or("-")
                } else {
                    "-"
                };
                Some(s.to_string())
            }
            FormatText::RemoteAddr => Some(
                req.connection_info()
                    .remote()
                    .map_or_else(|| "-".to_string(), ToString::to_string),
            ),
            _ => None,
        }
    }
}

pub(crate) struct FormatDisplay<'a>(&'a dyn Fn(&mut fmt::Formatter<'_>) -> Result<(), fmt::Error>);

impl fmt::Display for FormatDisplay<'_> {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> Result<(), fmt::Error> {
        (self.0)(fmt)
    }
}

#[cfg(test)]
mod tests {
    use std::convert::Infallible;

    use super::*;
    use crate::http::{StatusCode, header};
    use crate::web::{test, test::TestRequest};
    use crate::{fn_service, service::Pipeline, util::lazy};

    /// STATEMENT: Logging middleware preserves response bodies for logged and excluded paths.
    ///
    /// HOW:
    /// - Configure header/environment/timing placeholders and exclude `/test`.
    /// - Check readiness/shutdown, then read ordinary and excluded responses and assert `TEST` bytes.
    /// - Assert the ordinary response body's reported size is four bytes.
    #[crate::rt_test]
    async fn test_logger() {
        let srv = fn_service(async move |req: WebRequest<()>| {
            Ok::<_, Infallible>(
                req.into_response(
                    HttpResponse::builder(StatusCode::OK)
                        .header("X-Test", "ttt")
                        .body("TEST"),
                ),
            )
        });
        let _logger = Logger::default();
        let logger =
            Logger::new("%% %{User-Agent}i %{X-Test}o %{HOME}e %D %% test").exclude("/test");

        let srv = Pipeline::new((), Middleware::create(&logger, &(), srv));
        assert!(lazy(|cx| srv.poll_ready(cx).is_ready()).await);
        assert!(lazy(|cx| srv.poll_shutdown(cx).is_ready()).await);

        let req =
            TestRequest::with_header(header::USER_AGENT, header::HeaderValue::from_static("NTEX"))
                .to_srv_request();
        let res = srv.call(req).await.unwrap();
        let body = test::read_body(res).await;
        assert_eq!(body, Bytes::from_static(b"TEST"));
        assert_eq!(body.size(), BodySize::Sized(4));
        drop(body);

        let req = TestRequest::with_uri("/test").to_srv_request();
        let res = srv.call(req).await.unwrap();
        let body = test::read_body(res).await;
        assert_eq!(body, Bytes::from_static(b"TEST"));
    }

    /// STATEMENT: The request-line log placeholder includes method, query-bearing target, and version.
    ///
    /// HOW:
    /// - Render `%r` for a GET request with a path and query after adding response values.
    /// - Assert the exact `GET /test/route/yeah?q=test HTTP/1.1` text.
    #[crate::rt_test]
    async fn test_request_line() {
        let format = Format::new("%r");
        let req =
            TestRequest::with_header(header::USER_AGENT, header::HeaderValue::from_static("NTEX"))
                .uri("/test/route/yeah?q=test")
                .to_srv_request();

        let now = time::SystemTime::now();
        let start = crate::time::now();
        let mut values = format.render_request(now, &req);

        let resp = HttpResponse::builder(StatusCode::OK).force_close().build();
        format.render_response(&resp, &mut values);

        let render = |fmt: &mut fmt::Formatter<'_>| format.render(fmt, &values, 1024, start);
        let s = format!("{}", FormatDisplay(&render));
        assert_eq!(s, "GET /test/route/yeah?q=test HTTP/1.1");
    }

    /// STATEMENT: URL-path log formatting includes the requested path alongside timing output.
    ///
    /// HOW:
    /// - Render `%T %U` for a request with a path and query.
    /// - Assert the formatted output contains `/test/route/yeah`.
    #[crate::rt_test]
    async fn test_url_path() {
        let format = Format::new("%T %U");
        let req =
            TestRequest::with_header(header::USER_AGENT, header::HeaderValue::from_static("NTEX"))
                .uri("/test/route/yeah?q=test")
                .to_srv_request();

        let now = time::SystemTime::now();
        let start = crate::time::now();
        let mut values = format.render_request(now, &req);

        let resp = HttpResponse::builder(StatusCode::OK).force_close().build();
        format.render_response(&resp, &mut values);

        let render = |fmt: &mut fmt::Formatter<'_>| format.render(fmt, &values, 1024, start);
        let s = format!("{}", FormatDisplay(&render));
        assert!(s.contains("/test/route/yeah"));
    }

    /// STATEMENT: Escaped percent signs render literally in log format strings.
    ///
    /// HOW:
    /// - Render `100%% %U` for a request to `/test`.
    /// - Assert the exact output is `100% /test`.
    #[crate::rt_test]
    async fn test_percent_format() {
        let format = Format::new("100%% %U");
        let req = TestRequest::default().uri("/test").to_srv_request();

        let now = time::SystemTime::now();
        let start = crate::time::now();
        let values = format.render_request(now, &req);

        let render = |fmt: &mut fmt::Formatter<'_>| format.render(fmt, &values, 1024, start);
        let s = format!("{}", FormatDisplay(&render));
        assert_eq!(s, "100% /test");
    }

    /// STATEMENT: Default log formatting includes request, response status/size, and user agent.
    ///
    /// HOW:
    /// - Render the default format for a root request with user agent `NTEX` and an OK response.
    /// - Assert the output includes the request line, `200 1024`, and the user agent.
    #[crate::rt_test]
    async fn test_default_format() {
        let format = Format::default();

        let req =
            TestRequest::with_header(header::USER_AGENT, header::HeaderValue::from_static("NTEX"))
                .to_srv_request();

        let now = time::SystemTime::now();
        let mut values = format.render_request(now, &req);

        let resp = HttpResponse::builder(StatusCode::OK).force_close().build();
        format.render_response(&resp, &mut values);

        let entry_time = crate::time::now();
        let render = |fmt: &mut fmt::Formatter<'_>| format.render(fmt, &values, 1024, entry_time);
        let s = format!("{}", FormatDisplay(&render));
        assert!(s.contains("GET / HTTP/1.1"));
        assert!(s.contains("200 1024"));
        assert!(s.contains("NTEX"));
    }

    /// STATEMENT: Request-time log formatting uses the supplied request timestamp.
    ///
    /// HOW:
    /// - Render `%t` using the same captured `SystemTime` for request and final formatting.
    /// - Assert the output contains that timestamp formatted as an HTTP date.
    #[crate::rt_test]
    async fn test_request_time_format() {
        let format = Format::new("%t");
        let req = TestRequest::default().to_srv_request();

        let now = time::SystemTime::now();
        let start = crate::time::now();
        let mut values = format.render_request(now, &req);

        let resp = HttpResponse::builder(StatusCode::OK).force_close().build();
        format.render_response(&resp, &mut values);

        let render = |fmt: &mut fmt::Formatter<'_>| format.render(fmt, &values, 1024, start);
        let s = format!("{}", FormatDisplay(&render));
        assert!(s.contains(&httpdate::HttpDate::from(now).to_string()));
    }

    /// STATEMENT: Missing environment and header log values render as dashes without losing body size.
    ///
    /// HOW:
    /// - Render absent environment, response-header, and request-header placeholders with `%b`.
    /// - Supply size 12 and assert the exact output is `- - - 12`.
    #[crate::rt_test]
    async fn test_missing_values() {
        let format = Format::new("%{NTEX_LOGGER_MISSING_VAR}e %{X-Missing}o %{X-Missing}i %b");
        let req = TestRequest::default().to_srv_request();

        let now = time::SystemTime::now();
        let start = crate::time::now();
        let mut values = format.render_request(now, &req);
        let resp = HttpResponse::builder(StatusCode::OK).build();
        format.render_response(&resp, &mut values);

        let render = |fmt: &mut fmt::Formatter<'_>| format.render(fmt, &values, 12, start);
        assert_eq!(format!("{}", FormatDisplay(&render)), "- - - 12");
    }

    /// STATEMENT: Elapsed-time log values render zero instead of panicking when the entry time
    /// is later than the current time.
    ///
    /// HOW:
    /// - Render `%T %D` with an entry time one second after `crate::time::now()`.
    /// - Assert the exact output is `0.000000 0.000000`.
    #[crate::rt_test]
    async fn test_elapsed_time_future_entry() {
        let format = Format::new("%T %D");
        let req = TestRequest::default().to_srv_request();
        let values = format.render_request(time::SystemTime::now(), &req);

        let entry_time = crate::time::now() + time::Duration::from_secs(1);
        let render = |fmt: &mut fmt::Formatter<'_>| format.render(fmt, &values, 0, entry_time);
        assert_eq!(format!("{}", FormatDisplay(&render)), "0.000000 0.000000");
    }

    /// STATEMENT: Logged response bodies retain their size metadata and readable bytes.
    ///
    /// HOW:
    /// - Wrap a service returning `TEST` with a status/body-size logger.
    /// - Assert `BodySize::Sized(4)` and read back the unchanged body.
    #[crate::rt_test]
    async fn test_body_size() {
        let srv = fn_service(async move |req: WebRequest<()>| {
            Ok::<_, Infallible>(req.into_response(HttpResponse::Ok().body("TEST")))
        });
        let logger = Logger::new("%s %b");
        let srv = Pipeline::new((), Middleware::create(&logger, &(), srv));

        let mut res = srv
            .call(TestRequest::default().to_srv_request())
            .await
            .unwrap();
        assert_eq!(res.response_mut().body().size(), BodySize::Sized(4));
        let body = test::read_body(res).await;
        assert_eq!(body, Bytes::from_static(b"TEST"));
    }
}
