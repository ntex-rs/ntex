use std::{cell::Ref, cell::RefMut, convert::Infallible, fmt, future, net, rc::Rc};

use urly::Url;

use crate::http::helpers::fmt_headers;
use crate::http::{HeaderMap, HttpMessage, Message, Method, Payload, RequestHead, Version};
use crate::{Cfg, io::IoRef, io::types, router::Path, util::Extensions};

use super::config::WebAppConfig;
use super::info::ConnectionInfo;
use super::rmap::ResourceMap;
use super::{FromRequest, State};

#[derive(Clone)]
/// An HTTP Request
pub struct HttpRequest(pub(crate) Rc<HttpRequestInner>);

pub(crate) struct HttpRequestInner {
    pub(crate) head: Message<RequestHead>,
    pub(crate) path: Path<Url>,
    pub(crate) config: Cfg<WebAppConfig>,
    pub(crate) rmap: Rc<ResourceMap>,
}

impl HttpRequest {
    #[inline]
    pub(crate) fn new(
        path: Path<Url>,
        head: Message<RequestHead>,
        rmap: Rc<ResourceMap>,
        config: Cfg<WebAppConfig>,
    ) -> HttpRequest {
        HttpRequest(Rc::new(HttpRequestInner {
            head,
            path,
            config,
            rmap,
        }))
    }
}

impl HttpRequest {
    /// This method returns reference to the request head
    #[inline]
    pub fn head(&self) -> &RequestHead {
        &self.0.head
    }

    /// This method returns mutable reference to the request head.
    /// Panics if multiple references of http request exists.
    #[inline]
    pub(crate) fn head_mut(&mut self) -> &mut RequestHead {
        &mut Rc::get_mut(&mut self.0).unwrap().head
    }

    /// Request's uri.
    #[inline]
    pub fn uri(&self) -> &Url {
        &self.head().uri
    }

    /// Read the Request method.
    #[inline]
    pub fn method(&self) -> &Method {
        &self.head().method
    }

    /// Read the Request Version.
    #[inline]
    pub fn version(&self) -> Version {
        self.head().version
    }

    #[inline]
    /// Returns request's headers.
    pub fn headers(&self) -> &HeaderMap {
        &self.head().headers
    }

    /// The target path of this Request.
    #[inline]
    pub fn path(&self) -> &str {
        self.head().uri.path().as_str()
    }

    /// The query string in the URL.
    ///
    /// E.g., id=10
    #[inline]
    pub fn query_string(&self) -> &str {
        self.uri().query().map_or("", urly::Query::as_str)
    }

    /// Io reference for current connection
    #[inline]
    pub fn io(&self) -> Option<&IoRef> {
        self.head().io.as_ref()
    }

    /// Peer socket address
    ///
    /// Peer address is actual socket address, if proxy is used in front of
    /// ntex http server, then peer address would be address of this proxy.
    #[inline]
    pub fn peer_addr(&self) -> Option<net::SocketAddr> {
        self.io()
            .and_then(|io| io.query::<types::PeerAddr>().get().map(|addr| addr.0))
    }

    /// Get a reference to the Path parameters.
    ///
    /// Params is a container for url parameters.
    /// A variable segment is specified in the form `{identifier}`,
    /// where the identifier can be used later in a request handler to
    /// access the matched value for that segment.
    #[inline]
    pub fn match_info(&self) -> &Path<Url> {
        &self.0.path
    }

    #[inline]
    pub(crate) fn match_info_mut(&mut self) -> &mut Path<Url> {
        &mut Rc::get_mut(&mut self.0).unwrap().path
    }

    /// Request extensions
    #[inline]
    pub fn extensions(&self) -> Ref<'_, Extensions> {
        self.head().extensions()
    }

    /// Mutable reference to a the request's extensions
    #[inline]
    pub fn extensions_mut(&self) -> RefMut<'_, Extensions> {
        self.head().extensions_mut()
    }

    /// Generate url for named resource.
    ///
    /// Each element is percent-encoded as one literal URL component before it
    /// replaces a dynamic segment.
    ///
    /// Elements fill the dynamic segments of the enclosing scopes first, then
    /// of the resource. Each must match the pattern of its segment, for
    /// example `{id:[0-9]+}`; a segment without a custom pattern accepts any
    /// non-empty value without a newline, a remainder segment (`{tail}*`)
    /// accepts any value.
    ///
    /// # Errors
    ///
    /// - [`ResourceNotFound`](crate::web::error::UrlGenerationError::ResourceNotFound) if no resource has this name.
    /// - [`NotEnoughElements`](crate::web::error::UrlGenerationError::NotEnoughElements) or
    ///   [`TooManyElements`](crate::web::error::UrlGenerationError::TooManyElements) if the number of elements
    ///   differs from the number of dynamic segments.
    /// - [`InvalidElement`](crate::web::error::UrlGenerationError::InvalidElement) if an element does not
    ///   match the pattern of its segment.
    /// - [`ParseError`](crate::web::error::UrlGenerationError::ParseError) if the generated URL is invalid.
    ///
    /// ```rust
    /// # use ntex::web::{self, App, HttpRequest, HttpResponse};
    /// #
    /// async fn index(req: HttpRequest) -> HttpResponse {
    ///     let url = req.url_for("foo", &["1", "2", "3"]); // <- generate url for "foo" resource
    ///     HttpResponse::Ok().into()
    /// }
    ///
    /// fn main() {
    ///     let app = App::default()
    ///         .service(web::resource("/test/{one}/{two}/{three}")
    ///              .name("foo")  // <- set resource name, then it could be used in `url_for`
    ///              .route(web::get().to(index))
    ///         );
    /// }
    /// ```
    pub fn url_for<U, I>(
        &self,
        name: &str,
        elements: U,
    ) -> Result<urly::Url, super::error::UrlGenerationError>
    where
        U: IntoIterator<Item = I>,
        I: AsRef<str>,
    {
        self.0.rmap.url_for(self, name, elements)
    }

    /// Generate url for named resource
    ///
    /// This method is similar to `HttpRequest::url_for()` but it can be used
    /// for urls that do not contain variable parts.
    pub fn url_for_static(
        &self,
        name: &str,
    ) -> Result<urly::Url, super::error::UrlGenerationError> {
        const NO_PARAMS: [&str; 0] = [];
        self.url_for(name, NO_PARAMS)
    }

    #[inline]
    /// Get a reference to a `ResourceMap` of current application.
    pub fn resource_map(&self) -> &ResourceMap {
        &self.0.rmap
    }

    /// Get *`ConnectionInfo`* for the current request.
    ///
    /// Forwarding headers are used as configured by
    /// [`WebAppConfig::set_forwarded`](crate::web::WebAppConfig::set_forwarded).
    ///
    /// This method panics if request's extensions container is already
    /// borrowed.
    #[inline]
    pub fn connection_info(&self) -> Ref<'_, ConnectionInfo> {
        ConnectionInfo::get(self.head(), &self.0.config)
    }

    /// App config
    #[inline]
    pub fn app_config(&self) -> &WebAppConfig {
        &self.0.config
    }

    #[inline]
    /// Get a configuration value stored with [`WebAppConfig::set_value()`].
    ///
    /// This does not read the application state `St`, see
    /// [`WebAppConfig::set_value()`].
    pub fn app_value<T: 'static>(&self) -> Option<&T> {
        self.0.config.value::<T>()
    }

    #[inline]
    #[doc(hidden)]
    #[deprecated(since = "4.7.0", note = "use `HttpRequest::app_value()` instead")]
    pub fn app_state<T: 'static>(&self) -> Option<&T> {
        self.app_value()
    }
}

impl HttpMessage for HttpRequest {
    #[inline]
    /// Returns Request's headers.
    fn message_headers(&self) -> &HeaderMap {
        &self.head().headers
    }

    /// Request extensions
    #[inline]
    fn message_extensions(&self) -> Ref<'_, Extensions> {
        self.0.head.extensions()
    }

    /// Mutable reference to a the request's extensions
    #[inline]
    fn message_extensions_mut(&self) -> RefMut<'_, Extensions> {
        self.0.head.extensions_mut()
    }
}

impl Drop for HttpRequest {
    fn drop(&mut self) {
        let id = self.0.config.id();
        let pool_size = self.0.config.pool_size;
        super::config::put_request(id, pool_size, &mut self.0);
    }
}

/// It is possible to get `HttpRequest` as an extractor handler parameter
///
/// ## Example
///
/// ```rust
/// use ntex::web::{self, App, HttpRequest};
///
/// /// extract `HttpRequest` from request
/// async fn index(req: HttpRequest) -> String {
///    format!("Got thing: {req:?}")
/// }
///
/// fn main() {
///     let app = App::default().service(
///         web::resource("/users/{first}").route(
///             web::get().to(index))
///     );
/// }
/// ```
impl<St: State> FromRequest<St> for HttpRequest {
    type Error = Infallible;

    #[inline]
    fn from_request(
        _: &St,
        req: &HttpRequest,
        _: &mut Payload,
    ) -> impl Future<Output = Result<Self, Self::Error>> {
        future::ready(Ok(req.clone()))
    }
}

impl fmt::Debug for HttpRequest {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(
            f,
            "\nHttpRequest {:?} {}:{}",
            self.0.head.version,
            self.0.head.method,
            self.path()
        )?;
        if !self.query_string().is_empty() {
            writeln!(f, "  query: ?{:?}", self.query_string())?;
        }
        if !self.match_info().is_empty() {
            writeln!(f, "  params: {:?}", self.match_info())?;
        }
        fmt_headers(f, self.headers())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http::header;
    use crate::router::ResourceDef;
    use crate::web::test::TestRequest;

    /// STATEMENT: HTTP request debug formatting supports headers and queries without changing defaults.
    ///
    /// HOW:
    /// - Format requests with a content-type header and a query-bearing URI.
    /// - Assert both identify `HttpRequest`, and the latter has no peer and uses GET.
    /// - Format a request with an authorization header and assert its value is redacted.
    #[test]
    fn test_debug() {
        let req = TestRequest::with_header("content-type", "text/plain").to_http_request();
        let dbg = format!("{req:?}");
        assert!(dbg.contains("HttpRequest"));

        let req = TestRequest::with_uri("/index.html?q=?").to_http_request();
        let dbg = format!("{req:?}");
        assert!(dbg.contains("HttpRequest"));
        assert!(req.peer_addr().is_none());
        assert_eq!(req.method(), &Method::GET);

        let req = TestRequest::with_header("authorization", "secret").to_http_request();
        let dbg = format!("{req:?}");
        assert!(dbg.contains("\"authorization\": <REDACTED>"), "{dbg}");
    }

    /// STATEMENT: A request without cookie headers yields an empty cookie collection.
    ///
    /// HOW:
    /// - Build the default request and parse its cookies.
    /// - Assert parsing succeeds and the collection is empty.
    #[cfg(feature = "cookie")]
    #[test]
    fn test_no_request_cookies() {
        let req = TestRequest::default().to_http_request();
        assert!(req.cookies().unwrap().is_empty());
    }

    /// STATEMENT: Multiple cookie headers support ordered parsing and lookup by name.
    ///
    /// HOW:
    /// - Supply two cookie headers and assert both parsed names and values in order.
    /// - Look up the first cookie and an unknown name, asserting a matching cookie and `None`.
    #[cfg(feature = "cookie")]
    #[test]
    fn test_request_cookies() {
        let req = TestRequest::default()
            .header(header::COOKIE, "cookie1=value1")
            .header(header::COOKIE, "cookie2=value2")
            .to_http_request();
        {
            let cookies = req.cookies().unwrap();
            assert_eq!(cookies.len(), 2);
            assert_eq!(cookies[0].name(), "cookie1");
            assert_eq!(cookies[0].value(), "value1");
            assert_eq!(cookies[1].name(), "cookie2");
            assert_eq!(cookies[1].value(), "value2");
        }

        let cookie = req.cookie("cookie1");
        assert!(cookie.is_some());
        let cookie = cookie.unwrap();
        assert_eq!(cookie.name(), "cookie1");
        assert_eq!(cookie.value(), "value1");

        let cookie = req.cookie("cookie-unknown");
        assert!(cookie.is_none());
    }

    /// STATEMENT: `query_string` exposes the URI query without the leading question mark.
    ///
    /// HOW:
    /// - Build a request for `/?id=test`.
    /// - Assert the query string is `id=test`.
    #[test]
    fn test_request_query() {
        let req = TestRequest::with_uri("/?id=test").to_http_request();
        assert_eq!(req.query_string(), "id=test");
    }

    /// STATEMENT: Named URL generation substitutes parameters and reports missing resources or values.
    ///
    /// HOW:
    /// - Register `/user/{name}.{ext}` and build a request with an explicit host.
    /// - Assert unknown names and insufficient elements return their specific errors.
    /// - Supply both elements and assert the complete absolute URL.
    #[test]
    fn test_url_for() {
        let mut res = ResourceDef::new("/user/{name}.{ext}");
        res.set_name("index");

        let mut rmap = ResourceMap::new(ResourceDef::new(""));
        rmap.add(&mut res, None);
        //assert!(rmap.has_resource("/user/test.html"));
        //assert!(!rmap.has_resource("/test/unknown"));

        let req = TestRequest::with_header(header::HOST, "www.rust-lang.org")
            .rmap(rmap)
            .to_http_request();

        assert_eq!(
            req.url_for("unknown", ["test"]),
            Err(crate::web::error::UrlGenerationError::ResourceNotFound)
        );
        assert_eq!(
            req.url_for("index", ["test"]),
            Err(crate::web::error::UrlGenerationError::NotEnoughElements)
        );
        let url = req.url_for("index", ["test", "html"]);
        assert_eq!(
            url.ok().unwrap().as_str(),
            "http://www.rust-lang.org/user/test.html"
        );
    }

    /// STATEMENT: Static named resources generate absolute URLs using the request host.
    ///
    /// HOW:
    /// - Register `/index.html` as `index` and set the request host.
    /// - Call `url_for_static` and assert the generated URL points to that host and resource.
    #[test]
    fn test_url_for_static() {
        let mut rdef = ResourceDef::new("/index.html");
        rdef.set_name("index");

        let mut rmap = ResourceMap::new(ResourceDef::new(""));
        rmap.add(&mut rdef, None);

        // assert!(rmap.has_resource("/index.html"));

        let req = TestRequest::with_uri("/test")
            .header(header::HOST, "www.rust-lang.org")
            .rmap(rmap)
            .to_http_request();
        let url = req.url_for_static("index");
        assert_eq!(
            url.ok().unwrap().as_str(),
            "http://www.rust-lang.org/index.html"
        );
    }

    /// STATEMENT: External named resources retain their own origin during URL generation.
    ///
    /// HOW:
    /// - Register an external URL template and create a request using its resource map.
    /// - Substitute the video ID and assert the complete external HTTPS URL.
    #[test]
    fn test_url_for_external() {
        let mut rdef = ResourceDef::new("https://youtube.com/watch/{video_id}");

        rdef.set_name("youtube");

        let mut rmap = ResourceMap::new(ResourceDef::new(""));
        rmap.add(&mut rdef, None);

        let req = TestRequest::default().rmap(rmap).to_http_request();
        let url = req.url_for("youtube", ["oHg5SJYRHA0"]);
        assert_eq!(
            url.ok().unwrap().as_str(),
            "https://youtube.com/watch/oHg5SJYRHA0"
        );
    }
}
