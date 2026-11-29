#![allow(clippy::new_without_default)]
use std::marker::PhantomData;

use crate::error::{Failure, IntoFailure};
use crate::http::{Request, Response};
use crate::router::ResourceDef;
use crate::service::{Identity, ServiceChainFactory, map_state_factory};
use crate::{Cfg, IntoServiceFactory, Middleware, Service, ServiceFactory, factory};

use super::app_service::{AppFactory, WebServiceRouter};
use super::config::{ServiceConfig, WebAppConfig};
use super::error::{WebError, WebResponseError};
use super::service::{AppServiceFactory, ServiceFactoryWrapper, WebServiceFactory};
use super::stack::{Filter, WebStack};
use super::{HttpService, Resource, Route, State, WebRequest, WebResponse};

/// The main builder for a web application.
///
/// Start with `App::new()` then add routes, resources,
/// scopes, middleware, filters, application state, and a fallback response.
///
/// Middleware and filters run before routing. ntex then chooses the resource
/// or scope that matches the request. If nothing matches, the application
/// returns `404 Not Found` unless you provide a custom fallback. The built-in
/// fallback answers `OPTIONS *` with `200 OK` and `CONNECT` with
/// `501 Not Implemented`.
///
/// Add application-wide settings, such as middleware, filters,
/// [`App::with_config()`], and case-insensitive routing, before adding the
/// first route or service. After that, the builder becomes [`AppServices`],
/// where you can continue adding routes and services.
///
/// ```rust
/// use ntex::web::{self, middleware, App, HttpResponse};
///
/// App::default()
///     .middleware(middleware::Logger::default())
///     .service(
///         web::resource("/users")
///             .route(web::get().to(async || "users"))
///             .route(web::post().to(async || HttpResponse::Created())),
///     )
///     .default_service(
///         web::to(async || HttpResponse::NotFound().body("Not found")),
///     );
/// ```
#[derive(derive_more::Debug)]
#[debug("App")]
pub struct App<St: State, In = (), Out = In, M = Identity, F = Filter<St, In>> {
    middleware: M,
    filter: ServiceChainFactory<F, St, WebRequest<In>>,
    external: Vec<ResourceDef>,
    config: Option<Cfg<WebAppConfig>>,
    case_insensitive: bool,
    ph: PhantomData<Out>,
}

/// An application builder that already has routing configuration.
///
/// You usually do not need to name this type. It is returned naturally after
/// calling [`App::route()`], [`App::service()`], [`App::configure()`], or
/// [`App::default_service()`].
///
/// From here, you can add more routes and services or set the application
/// fallback. Return the finished builder from the factory passed to
/// [`web::server()`]. The [`AppServices::build()`] and
/// [`AppServices::build_with()`] methods are available when you need to
/// connect the application to a lower-level HTTP service yourself.
///
/// [`web::server()`]: super::server
#[derive(derive_more::Debug)]
#[debug("AppServices")]
pub struct AppServices<St: State, In, Out, M, F> {
    middleware: M,
    filter: ServiceChainFactory<F, St, WebRequest<In>>,
    services: Vec<Box<dyn AppServiceFactory<St, Out>>>,
    default: Option<HttpService<St, Out>>,
    external: Vec<ResourceDef>,
    config: Option<Cfg<WebAppConfig>>,
    case_insensitive: bool,
    ph: PhantomData<In>,
}

impl Default for App<()> {
    fn default() -> Self {
        App {
            middleware: Identity,
            filter: factory(Filter::new()),
            config: None,
            external: Vec::new(),
            case_insensitive: false,
            ph: PhantomData,
        }
    }
}

impl<St: State, In> App<St, In, In> {
    /// Create application builder. Application can be configured with a builder-like pattern.
    #[must_use]
    pub fn new() -> Self {
        App {
            middleware: Identity,
            filter: factory(Filter::new()),
            config: None,
            external: Vec::new(),
            case_insensitive: false,
            ph: PhantomData,
        }
    }
}

impl<St, In, Out, M, F> App<St, In, Out, M, F>
where
    St: State,
    In: 'static,
    Out: 'static,
    F: ServiceFactory<
            St,
            WebRequest<In>,
            Res = WebRequest<Out>,
            Error = WebError<St, St::Error>,
            InitError = Failure,
        >,
{
    /// Run external configuration as part of the application building
    /// process.
    ///
    /// This function is useful for moving parts of configuration to a
    /// different module or even library. For example,
    /// some of the resource's configuration could be moved to different module.
    ///
    /// ```rust,ignore
    /// use ntex::web::{self, middleware, App, HttpResponse};
    ///
    /// // this function could be located in different module
    /// fn config(cfg: &mut web::ServiceConfig) {
    ///     cfg.service(web::resource("/test")
    ///         .route(web::get().to(async || { HttpResponse::Ok() }))
    ///         .route(web::head().to(async || { HttpResponse::MethodNotAllowed() }))
    ///     );
    /// }
    ///
    /// fn main() {
    ///     let app = App::default()
    ///         .middleware(middleware::Logger::default())
    ///         .configure(config)  // <- register resources
    ///         .route("/index.html", web::get().to(async || { HttpResponse::Ok() }));
    /// }
    /// ```
    #[must_use]
    pub fn configure(
        self,
        f: impl FnOnce(&mut ServiceConfig<St, Out>),
    ) -> AppServices<St, In, Out, M, F> {
        let mut cfg = ServiceConfig::new(self.external);
        f(&mut cfg);

        AppServices {
            services: cfg.services,
            default: None,
            filter: self.filter,
            middleware: self.middleware,
            config: self.config,
            external: cfg.external,
            case_insensitive: self.case_insensitive,
            ph: PhantomData,
        }
    }

    /// Register a route for an application path.
    ///
    /// This is shorthand for creating a [`Resource`] with one route and
    /// registering it with [`App::service()`]. The route's method and custom
    /// guards are promoted to resource guards.
    /// A request must match one of the route's methods and every custom guard.
    ///
    /// Each call creates a separate resource, so the same path can be
    /// registered more than once with different guards.
    ///
    /// ```rust
    /// use ntex::web::{self, App, HttpResponse};
    ///
    /// App::default()
    ///     .route("/items", web::get().to(async || "list"))
    ///     .route("/items", web::post().to(async || HttpResponse::Created()));
    /// ```
    #[must_use]
    pub fn route(self, path: &str, mut route: Route<St, Out>) -> AppServices<St, In, Out, M, F> {
        self.service(
            Resource::new(path)
                .add_guards(route.take_guards())
                .route(route),
        )
    }

    /// Registers a web service with the application.
    ///
    /// A service defines its own path and guards through [`WebServiceFactory`].
    /// Common services include [`Resource`], [`Scope`](crate::web::Scope), handlers created with
    /// route attribute macros, and custom services built with `web::service()`.
    ///
    /// Use a resource to group several routes, filters, middleware, or a
    /// fallback under one path. Use a scope to group services under a shared
    /// path prefix.
    ///
    /// If no registered service matches the request path and guards, the
    /// application's default service is used.
    ///
    /// Registered services and the default service are created lazily, on the
    /// first request that reaches them, not when the application starts. If a
    /// factory fails, application startup still succeeds; that request gets
    /// `500 Internal Server Error` and creation is retried on the next one.
    ///
    /// ```rust
    /// use ntex::web::{self, App, HttpResponse};
    ///
    /// App::default()
    ///     .service(
    ///         web::resource("/users")
    ///             .route(web::get().to(async || "users"))
    ///             .route(web::post().to(async || HttpResponse::Created())),
    ///     )
    ///     .service(
    ///         web::scope("/api")
    ///             .route("/health", web::get().to(async || "OK")),
    ///     );
    /// ```
    #[must_use]
    pub fn service<S>(self, factory: S) -> AppServices<St, In, Out, M, F>
    where
        S: WebServiceFactory<St, Out> + 'static,
    {
        AppServices {
            services: vec![Box::new(ServiceFactoryWrapper::new(factory))],
            default: None,
            filter: self.filter,
            middleware: self.middleware,
            config: self.config,
            external: self.external,
            case_insensitive: self.case_insensitive,
            ph: PhantomData,
        }
    }

    /// Set the fallback service for unmatched application requests.
    ///
    /// The fallback is called when no top-level resource or scope matches the
    /// request path and guards. Without a custom fallback, the application
    /// returns `404 Not Found`, `200 OK` with an empty body for `OPTIONS *` and
    /// `501 Not Implemented` for `CONNECT`.
    ///
    /// A matched resource or scope handles its own routing failures, so its
    /// requests do not fall through to this service.
    ///
    /// ```rust
    /// use ntex::web::{self, App, HttpRequest, HttpResponse};
    ///
    /// async fn not_found(req: HttpRequest) -> HttpResponse {
    ///     HttpResponse::NotFound()
    ///         .body(format!("No resource for {}", req.path()))
    /// }
    ///
    /// App::default()
    ///     .route("/health", web::get().to(async || "ready"))
    ///     .default_service(web::to(not_found));
    /// ```
    #[must_use]
    pub fn default_service<U>(
        self,
        f: impl IntoServiceFactory<U, St, WebRequest<Out>>,
    ) -> AppServices<St, In, Out, M, F>
    where
        U: ServiceFactory<St, WebRequest<Out>, Res = WebResponse> + 'static,
        U::Error: WebResponseError<St, St::Error>,
        U::InitError: IntoFailure,
    {
        // create and configure default resource
        let default = Some(HttpService::new(
            f.into_factory()
                .map_err(WebError::from_err)
                .map_init_err(IntoFailure::fail),
        ));

        AppServices {
            default,
            services: Vec::new(),
            filter: self.filter,
            middleware: self.middleware,
            config: self.config,
            external: self.external,
            case_insensitive: self.case_insensitive,
            ph: PhantomData,
        }
    }

    /// Register an external resource.
    ///
    /// External resources are useful for URL generation purposes only
    /// and are never considered for matching at request time. Calls to
    /// `HttpRequest::url_for()` will work as expected. The name must not be
    /// used by another resource of the application.
    ///
    /// ```rust
    /// use ntex::web::{self, App, HttpRequest, HttpResponse, error::UrlGenerationError};
    ///
    /// async fn index(req: HttpRequest) -> Result<HttpResponse, UrlGenerationError> {
    ///     let url = req.url_for("youtube", &["asdlkjqme"])?;
    ///     assert_eq!(url.as_str(), "https://youtube.com/watch/asdlkjqme");
    ///     Ok(HttpResponse::Ok().into())
    /// }
    ///
    /// fn main() {
    ///     let app = App::default()
    ///         .external_resource("youtube", "https://youtube.com/watch/{video_id}")
    ///         .service(web::resource("/index.html").route(
    ///             web::get().to(index)));
    /// }
    /// ```
    #[must_use]
    pub fn external_resource(mut self, name: impl AsRef<str>, url: impl AsRef<str>) -> Self {
        let mut rdef = ResourceDef::new(url.as_ref());
        rdef.set_name(name.as_ref());
        self.external.push(rdef);
        self
    }

    /// Set the application's runtime configuration.
    ///
    /// [`WebAppConfig`] contains connection metadata used by the application,
    /// such as the host, secure-connection flag, local address, and request pool
    /// size. It can also store typed configuration values with
    /// [`WebAppConfig::set_value()`]; those values are available through
    /// [`HttpRequest::app_value()`](crate::web::HttpRequest::app_value) and [`WebRequest::app_value()`].
    ///
    /// Without an explicit configuration, each request uses the
    /// [`WebAppConfig`] from its I/O context, or the default configuration if
    /// the request has no associated I/O object. This method overrides that
    /// selection for every request handled by this application.
    ///
    /// This configuration is separate from the service-level application state
    /// represented by `St`. To register routes and services from an external
    /// function, use [`App::configure()`] instead.
    ///
    /// ```rust
    /// use ntex::web::{self, App, HttpRequest, WebAppConfig};
    ///
    /// async fn index(req: HttpRequest) -> String {
    ///     let value = req.app_value::<usize>().copied().unwrap_or_default();
    ///     format!("Configured value: {value}")
    /// }
    ///
    /// let config = WebAppConfig::new()
    ///     .set_host("www.example.com".to_owned())
    ///     .set_secure()
    ///     .set_value(42usize);
    ///
    /// App::default()
    ///     .with_config(config)
    ///     .route("/", web::get().to(index));
    /// ```
    #[must_use]
    pub fn with_config(mut self, cfg: impl Into<Cfg<WebAppConfig>>) -> Self {
        self.config = Some(cfg.into());
        self
    }

    /// Registers a request filter.
    ///
    /// Application filters run before the application router selects a
    /// resource or scope. Filters are called in registration order, and each
    /// filter receives the [`WebRequest`] returned by the previous one.
    ///
    /// A filter can inspect or modify the request, or use
    /// [`WebRequest::map_state()`] to change its request-local state type. It
    /// must return another `WebRequest` to continue processing. Returning an
    /// error stops the filter chain and prevents routing; the error is handled
    /// through [`WebResponseError`].
    ///
    /// Application middleware wraps the filter and router, so middleware runs
    /// before filters on the inbound path.
    ///
    /// ```rust
    /// use std::convert::Infallible;
    /// use ntex::web::{self, App, WebRequest};
    ///
    /// async fn authenticate(
    ///     req: WebRequest<()>,
    /// ) -> Result<WebRequest<&'static str>, Infallible> {
    ///     Ok(req.map_state(|()| "alice"))
    /// }
    ///
    /// async fn index(_state: &(), user: &'static str) -> String {
    ///     format!("Hello, {user}!")
    /// }
    ///
    /// App::new()
    ///     .filter(authenticate)
    ///     .route("/", web::get().to_with_state(index));
    /// ```
    #[must_use]
    pub fn filter<Sf, R>(
        self,
        filter: impl IntoServiceFactory<Sf, St, WebRequest<Out>>,
    ) -> App<
        St,
        In,
        R,
        M,
        impl ServiceFactory<
            St,
            WebRequest<In>,
            Res = WebRequest<R>,
            Error = WebError<St, St::Error>,
            InitError = Failure,
        >,
    >
    where
        Sf: ServiceFactory<St, WebRequest<Out>, Res = WebRequest<R>>,
        Sf::Error: WebResponseError<St, St::Error>,
        Sf::InitError: IntoFailure,
    {
        App {
            filter: self.filter.and_then(
                filter
                    .into_factory()
                    .map_err(WebError::from_err)
                    .map_init_err(IntoFailure::fail),
            ),
            middleware: self.middleware,
            config: self.config,
            external: self.external,
            case_insensitive: self.case_insensitive,
            ph: PhantomData,
        }
    }

    /// Registers a middleware for this application.
    ///
    /// Use application middleware for work that should apply to every request,
    /// such as logging, response headers, or authentication. It runs before
    /// the application filter and router on the way in, and can inspect or
    /// modify the response on the way back.
    ///
    /// Middleware may also return a response without calling the service it
    /// wraps. In that case, the rest of the application pipeline is skipped.
    ///
    /// Requests pass through middleware in the order it was added. Responses
    /// travel back in the opposite order. In this example, `DefaultHeaders`
    /// sees the request before `Logger`, while `Logger` sees the response
    /// before `DefaultHeaders`.
    ///
    /// Custom middleware should call the wrapped service through
    /// [`Ctx::call()`](crate::Ctx::call) so readiness and lifecycle events are handled
    /// correctly.
    ///
    /// ```rust
    /// use ntex::web::{self, middleware, App};
    ///
    /// App::default()
    ///     .middleware(
    ///         middleware::DefaultHeaders::new()
    ///             .header("x-application", "example"),
    ///     )
    ///     .middleware(middleware::Logger::default())
    ///     .route("/", web::get().to(async || "Hello"));
    /// ```
    #[must_use]
    #[doc(alias = "wrap")]
    pub fn middleware<U>(self, mw: U) -> App<St, In, Out, WebStack<St, U, M>, F> {
        App {
            middleware: WebStack::new(mw, self.middleware),
            filter: self.filter,
            config: self.config,
            external: self.external,
            case_insensitive: self.case_insensitive,
            ph: PhantomData,
        }
    }

    #[must_use]
    /// Use ascii case-insensitive routing.
    ///
    /// Only static segments could be case-insensitive.
    pub fn case_insensitive_routing(mut self) -> Self {
        self.case_insensitive = true;
        self
    }
}

impl<St, In, Out, M, F> AppServices<St, In, Out, M, F>
where
    St: State,
    Out: 'static,
    F: ServiceFactory<
            St,
            WebRequest<In>,
            Res = WebRequest<Out>,
            Error = WebError<St, St::Error>,
            InitError = Failure,
        >,
{
    /// Register a route for an application path.
    ///
    /// This is shorthand for creating a [`Resource`] with one route and
    /// registering it with [`AppServices::service()`]. The route's method and
    /// custom guards are promoted to resource guards.
    /// A request must match one of the route's methods and every custom guard.
    ///
    /// Consequently, if those guards reject a request, the generated resource
    /// does not match and the application router continues searching. If
    /// nothing else matches, the application default service is used. To use a
    /// resource-level fallback such as the built-in `405 Method Not Allowed`,
    /// register an explicit [`Resource`] and add routes with
    /// [`Resource::route()`].
    ///
    /// Each call creates a separate resource, so the same path can be
    /// registered more than once with different guards.
    ///
    /// ```rust
    /// use ntex::web::{self, App, HttpResponse};
    ///
    /// App::default()
    ///     .route("/items", web::get().to(async || "list"))
    ///     .route(
    ///         "/items",
    ///         web::post().to(async || HttpResponse::Created()),
    ///     );
    /// ```
    #[must_use]
    pub fn route(self, path: &str, mut route: Route<St, Out>) -> Self {
        self.service(
            Resource::new(path)
                .add_guards(route.take_guards())
                .route(route),
        )
    }

    /// Registers another web service with the application.
    ///
    /// This has the same behavior as [`App::service()`]. The service supplies
    /// its own path and guards and becomes part of the application's top-level
    /// router.
    ///
    /// If none of the registered services match, the application's default
    /// service is used.
    #[must_use]
    pub fn service<S>(mut self, factory: S) -> Self
    where
        S: WebServiceFactory<St, Out> + 'static,
    {
        self.services
            .push(Box::new(ServiceFactoryWrapper::new(factory)));
        self
    }

    /// Set the fallback service for unmatched application requests.
    ///
    /// The fallback is called when no top-level resource or scope matches the
    /// request path and guards. Without a custom fallback, the application
    /// returns `404 Not Found`, `200 OK` with an empty body for `OPTIONS *` and
    /// `501 Not Implemented` for `CONNECT`.
    ///
    /// A matched resource or scope handles its own routing failures, so its
    /// requests do not fall through to this service.
    ///
    /// ```rust
    /// use ntex::web::{self, App, HttpRequest, HttpResponse};
    ///
    /// async fn not_found(req: HttpRequest) -> HttpResponse {
    ///     HttpResponse::NotFound()
    ///         .body(format!("No resource for {}", req.path()))
    /// }
    ///
    /// App::default()
    ///     .route("/health", web::get().to(async || "ready"))
    ///     .default_service(web::to(not_found));
    /// ```
    #[must_use]
    pub fn default_service<U>(mut self, f: impl IntoServiceFactory<U, St, WebRequest<Out>>) -> Self
    where
        U: ServiceFactory<St, WebRequest<Out>, Res = WebResponse> + 'static,
        U::Error: WebResponseError<St, St::Error>,
        U::InitError: IntoFailure,
    {
        // create and configure default resource
        self.default = Some(HttpService::new(
            f.into_factory()
                .map_err(WebError::from_err)
                .map_init_err(IntoFailure::fail),
        ));

        self
    }
}

impl<St, In, Out, M, F> AppServices<St, In, Out, M, F>
where
    St: State,
    In: 'static,
    Out: 'static,
    F: ServiceFactory<
            St,
            WebRequest<In>,
            Res = WebRequest<Out>,
            Error = WebError<St, St::Error>,
            InitError = Failure,
        > + 'static,
    M: Middleware<WebServiceRouter<St, In, Out, F::Service>, St> + 'static,
    M::Service: Service<St, WebRequest<()>, Res = WebResponse, Error = WebError<St, St::Error>>,
{
    /// Builds the application into a service factory.
    ///
    /// The returned factory accepts [`Request`] values and uses application
    /// state supplied by the surrounding service pipeline. It can be passed to
    /// [`HttpService`] when building an HTTP server manually.
    ///
    /// Applications passed to [`web::server()`] do not normally need an
    /// explicit call to `build()`.
    ///
    /// ```rust
    /// use ntex::web;
    ///
    /// let factory = web::App::default()
    ///     .route("/", web::get().to(async || "Hello"))
    ///     .build();
    /// ```
    ///
    /// [`HttpService`]: crate::http::HttpService
    /// [`web::server()`]: super::server
    pub fn build(
        self,
    ) -> impl ServiceFactory<
        St,
        Request,
        Res = Response,
        Error = WebError<St, St::Error>,
        InitError = Failure,
    > {
        IntoServiceFactory::<AppFactory<St, In, Out, M, F>, St, Request>::into_factory(self)
    }
}

impl<St, In, Out, M, F> AppServices<St, In, Out, M, F>
where
    St: State,
    In: 'static,
    Out: 'static,
    F: ServiceFactory<
            St,
            WebRequest<In>,
            Res = WebRequest<Out>,
            Error = WebError<St, St::Error>,
            InitError = Failure,
        > + 'static,
    M: Middleware<WebServiceRouter<St, In, Out, F::Service>, St> + 'static,
    M::Service: Service<St, WebRequest<()>, Res = WebResponse, Error = WebError<St, St::Error>>,
{
    /// Builds the application with a fixed application state.
    ///
    /// Unlike [`AppServices::build()`], which takes its application state from
    /// the surrounding service pipeline, this method stores `state` in the
    /// returned factory. Web handlers, filters, middleware, and services use
    /// this fixed state even when the outer pipeline uses a different state
    /// type.
    ///
    /// ```rust
    /// use ntex::web;
    ///
    /// #[derive(Clone)]
    /// struct AppState {
    ///     greeting: &'static str,
    /// }
    ///
    /// impl web::State for AppState {
    ///     type Error = web::DefaultError;
    /// }
    ///
    /// async fn index(state: &AppState, _request_state: ()) -> String {
    ///     state.greeting.to_owned()
    /// }
    ///
    /// let app = web::App::<AppState>::new()
    ///     .route("/", web::get().to_with_state(index))
    ///     .build_with::<()>(AppState { greeting: "Hello" });
    /// ```
    pub fn build_with<Outer>(
        self,
        state: St,
    ) -> impl ServiceFactory<
        Outer,
        Request,
        Res = Response,
        Error = WebError<St, St::Error>,
        InitError = Failure,
    >
    where
        St: Clone,
    {
        map_state_factory(
            state,
            IntoServiceFactory::<AppFactory<St, In, Out, M, F>, St, Request>::into_factory(self),
        )
    }
}

impl<St, In, Out, M, F> IntoServiceFactory<AppFactory<St, In, Out, M, F>, St, Request>
    for AppServices<St, In, Out, M, F>
where
    St: State,
    In: 'static,
    Out: 'static,
    F: ServiceFactory<
            St,
            WebRequest<In>,
            Res = WebRequest<Out>,
            Error = WebError<St, St::Error>,
            InitError = Failure,
        > + 'static,
    M: Middleware<WebServiceRouter<St, In, Out, F::Service>, St> + 'static,
    M::Service: Service<St, WebRequest<()>, Res = WebResponse, Error = WebError<St, St::Error>>,
{
    fn into_factory(self) -> AppFactory<St, In, Out, M, F> {
        AppFactory::new(
            self.middleware,
            self.filter,
            self.services,
            self.default,
            self.config,
            self.external,
            self.case_insensitive,
        )
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, convert::Infallible, rc::Rc};

    use super::*;
    use crate::http::{Method, StatusCode, header, header::HeaderValue};
    use crate::web::test::{TestRequest, call_service, init_service, read_body};
    use crate::web::{self, HttpRequest, HttpResponse, middleware::DefaultHeaders};

    /// STATEMENT: Applications route the supplied target without automatically normalizing it.
    ///
    /// HOW:
    /// - Route canonical and literal non-canonical paths through `App::new` and `App::default`.
    /// - Check that dot segments are not collapsed and handlers retain raw path/query spelling.
    /// - Check that the router's existing segment decoding still matches escaped characters.
    #[crate::rt_test]
    async fn test_request_target_preserved() {
        for app in [App::new(), App::default()] {
            let srv = init_service(
                app.route(
                    "/test",
                    web::get().to(async |req: HttpRequest| {
                        assert!(matches!(req.path(), "/test" | "/%74est"));
                        "canonical"
                    }),
                )
                .route(
                    "/a/../test",
                    web::get().to(async |req: HttpRequest| {
                        assert_eq!(req.path(), "/a/../%74est");
                        assert_eq!(req.query_string(), "x=%7e");
                        "raw"
                    }),
                ),
            )
            .await;
            for (path, body) in [
                ("/test", "canonical"),
                ("/%74est", "canonical"),
                ("/a/../%74est?x=%7e", "raw"),
            ] {
                let res = call_service(&srv, TestRequest::with_uri(path).to_request()).await;
                assert_eq!(res.status(), StatusCode::OK);
                assert_eq!(read_body(res).await, body);
            }
            let res = call_service(&srv, TestRequest::with_uri("/x/../%74est").to_request()).await;
            assert_eq!(res.status(), StatusCode::NOT_FOUND);
        }
    }

    /// STATEMENT: Resource fallbacks and application fallbacks handle different routing misses.
    ///
    /// HOW:
    /// - Check a registered path succeeds and an unknown path defaults to 404.
    /// - Configure application and resource defaults, then assert 405 for an unknown path,
    ///   OK for a matching GET, and 201 for a method miss on the configured resource.
    #[crate::rt_test]
    async fn test_default_resource() {
        let srv = App::new()
            .service(web::resource("/test").to(async || HttpResponse::Ok()))
            .build()
            .pipeline(())
            .await
            .unwrap();
        let req = TestRequest::with_uri("/test").to_request();
        let resp = srv.call(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let req = TestRequest::with_uri("/blah").to_request();
        let resp = srv.call(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);

        let srv = App::new()
            .service(web::resource("/test").to(async || HttpResponse::Ok()))
            .service(
                web::resource("/test2")
                    .default_service(async move |r: WebRequest<()>| {
                        Ok::<_, Infallible>(r.into_response(HttpResponse::Created()))
                    })
                    .route(web::get().to(async || HttpResponse::Ok())),
            )
            .default_service(async move |r: WebRequest<()>| {
                Ok::<_, Infallible>(r.into_response(HttpResponse::MethodNotAllowed()))
            })
            .build()
            .pipeline(())
            .await
            .unwrap();

        let req = TestRequest::with_uri("/blah").to_request();
        let resp = srv.call(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);

        let req = TestRequest::with_uri("/test2").to_request();
        let resp = srv.call(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);

        let req = TestRequest::with_uri("/test2")
            .method(Method::POST)
            .to_request();
        let resp = srv.call(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::CREATED);
    }

    /// STATEMENT: The built-in application fallback answers `OPTIONS *` with an empty `200`
    /// and an unmatched `CONNECT` with `501`, the scope fallback answers `CONNECT` with `501`,
    /// and a custom fallback gets both requests.
    ///
    /// HOW:
    /// - Call an application without a fallback with `OPTIONS *` and `CONNECT`; require `200`
    ///   with an empty body and `501`, and `404` for `OPTIONS` and `GET` on unknown paths.
    /// - Add `scope("")` and an application fallback that returns `201`; require `501` for
    ///   `CONNECT` (empty path, matched by the scope) and `201` for `OPTIONS *` (no scope
    ///   matches `*`).
    /// - Install the application fallback without the scope and require `201` for both.
    #[crate::rt_test]
    async fn test_default_options_asterisk_and_connect() {
        let options = || TestRequest::with_uri("*").method(Method::OPTIONS);
        let connect = || TestRequest::with_uri("example.com:443").method(Method::CONNECT);
        let created =
            async |r: WebRequest<()>| Ok::<_, Infallible>(r.into_response(HttpResponse::Created()));

        let srv = init_service(App::new().route("/test", web::get().to(async || "test"))).await;
        let resp = call_service(&srv, options().to_request()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(read_body(resp).await.is_empty());
        let resp = call_service(&srv, connect().to_request()).await;
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
        for method in [Method::OPTIONS, Method::GET] {
            let req = TestRequest::with_uri("/blah").method(method).to_request();
            let resp = call_service(&srv, req).await;
            assert_eq!(resp.status(), StatusCode::NOT_FOUND);
        }

        let srv = init_service(
            App::new()
                .service(web::scope("").route("/test", web::get().to(async || "test")))
                .default_service(created),
        )
        .await;
        let resp = call_service(&srv, connect().to_request()).await;
        assert_eq!(resp.status(), StatusCode::NOT_IMPLEMENTED);
        let resp = call_service(&srv, options().to_request()).await;
        assert_eq!(resp.status(), StatusCode::CREATED);

        let srv = init_service(App::new().default_service(created)).await;
        for req in [options(), connect()] {
            let resp = call_service(&srv, req.to_request()).await;
            assert_eq!(resp.status(), StatusCode::CREATED);
        }
    }

    /// STATEMENT: Application filters execute before successful route handling.
    ///
    /// HOW:
    /// - Install a filter that sets a shared flag and forwards the request.
    /// - Call `/test` and assert an OK response and the flag being set.
    #[crate::rt_test]
    async fn test_filter() {
        let filter = Rc::new(Cell::new(false));
        let filter2 = filter.clone();
        let srv = init_service(
            App::new()
                .filter(async move |req: WebRequest<()>| {
                    filter2.set(true);
                    Ok::<_, Infallible>(req)
                })
                .route("/test", web::get().to(async || HttpResponse::Ok())),
        )
        .await;
        let req = TestRequest::with_uri("/test").to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert!(filter.get());
    }

    /// STATEMENT: Application middleware adds configured default response headers.
    ///
    /// HOW:
    /// - Wrap an application route with `DefaultHeaders` specifying content type `0001`.
    /// - Request the route and assert OK and the configured header value.
    #[crate::rt_test]
    async fn test_wrap() {
        let srv = init_service(
            App::new()
                .middleware(
                    DefaultHeaders::new()
                        .header(header::CONTENT_TYPE, HeaderValue::from_static("0001")),
                )
                .route("/test", web::get().to(async || HttpResponse::Ok())),
        )
        .await;
        let req = TestRequest::with_uri("/test").to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            HeaderValue::from_static("0001")
        );
    }

    /// STATEMENT: An async closure installed with `fn_layer` works as application middleware.
    ///
    /// HOW:
    /// - Install `fn_layer` with the annotations shown in the web guide; it adds a header
    ///   to the inner response.
    /// - Call the route and assert OK and the header set by the closure.
    #[crate::rt_test]
    async fn test_fn_layer_wrap() {
        let srv = init_service(
            App::new()
                .middleware(crate::service::fn_layer(
                    async |req: WebRequest<()>, ctx| {
                        let mut res: WebResponse = ctx.call(req).await?;
                        res.headers_mut()
                            .insert(header::CONTENT_TYPE, HeaderValue::from_static("0002"));
                        Ok::<_, WebError>(res)
                    },
                ))
                .route("/test", web::get().to(async || HttpResponse::Ok())),
        )
        .await;
        let resp = call_service(&srv, TestRequest::with_uri("/test").to_request()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers().get(header::CONTENT_TYPE).unwrap(),
            HeaderValue::from_static("0002")
        );
    }

    /// STATEMENT: Case-insensitive routing accepts paths differing only in letter case.
    ///
    /// HOW:
    /// - Enable `case_insensitive_routing` and register `/test`.
    /// - Request `/test` and `/Test` and assert both responses are OK.
    #[crate::rt_test]
    async fn test_case_insensitive_router() {
        let srv = init_service(
            App::new()
                .case_insensitive_routing()
                .route("/test", web::get().to(async || HttpResponse::Ok())),
        )
        .await;
        let req = TestRequest::with_uri("/test").to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);

        let req = TestRequest::with_uri("/Test").to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// STATEMENT: Application configuration state is available to filters and handlers.
    ///
    /// HOW:
    /// - Store `10usize` through `WebAppConfig` and read it in a filter and HTTP handler.
    /// - Assert both reads return 10 and the request completes with OK.
    #[crate::rt_test]
    async fn test_extension() {
        let cfg = WebAppConfig::new().set_value(10usize);

        let srv = init_service(
            App::new()
                .with_config(cfg)
                .filter(async move |req: WebRequest<()>| {
                    assert_eq!(*req.app_value::<usize>().unwrap(), 10);
                    Ok::<_, Infallible>(req)
                })
                .service(web::resource("/").to(async move |req: HttpRequest| {
                    assert_eq!(*req.app_value::<usize>().unwrap(), 10);
                    HttpResponse::Ok()
                })),
        )
        .await;

        let req = TestRequest::default().to_request();
        let resp = srv.call(req).await.unwrap();
        assert_eq!(resp.status(), StatusCode::OK);
    }

    /// STATEMENT: Application external resources generate URLs inside request handlers.
    ///
    /// HOW:
    /// - Register a `youtube` external resource and return `url_for` from `/test`.
    /// - Assert OK and the complete URL containing the supplied video ID.
    #[crate::rt_test]
    async fn test_external_resource() {
        use crate::util::Bytes;

        let srv = init_service(
            App::new()
                .external_resource("youtube", "https://youtube.com/watch/{video_id}")
                .route(
                    "/test",
                    web::get().to(async move |req: HttpRequest| {
                        HttpResponse::Ok()
                            .body(format!("{}", req.url_for("youtube", ["12345"]).unwrap()))
                    }),
                ),
        )
        .await;
        let req = TestRequest::with_uri("/test").to_request();
        let resp = call_service(&srv, req).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let body = read_body(resp).await;
        assert_eq!(body, Bytes::from_static(b"https://youtube.com/watch/12345"));
    }

    /// STATEMENT: Reused requests retain the resource map of the application currently serving them.
    ///
    /// HOW:
    /// - Initialize two applications with the same resource name but different external origins.
    /// - Alternate repeated calls and assert every generated URL uses that application's origin.
    #[crate::rt_test]
    async fn test_pooled_request_resource_map() {
        use crate::util::Bytes;

        async fn url(req: HttpRequest) -> HttpResponse {
            HttpResponse::Ok().body(format!("{}", req.url_for("docs", ["1"]).unwrap()))
        }

        let srv1 = init_service(
            App::new()
                .external_resource("docs", "https://one.example.com/{page}")
                .route("/test", web::get().to(url)),
        )
        .await;
        let srv2 = init_service(
            App::new()
                .external_resource("docs", "https://two.example.com/{page}")
                .route("/test", web::get().to(url)),
        )
        .await;

        for _ in 0..2 {
            for (srv, expected) in [
                (&srv1, &b"https://one.example.com/1"[..]),
                (&srv2, &b"https://two.example.com/1"[..]),
            ] {
                let req = TestRequest::with_uri("/test").to_request();
                let resp = call_service(srv, req).await;
                assert_eq!(read_body(resp).await, Bytes::from_static(expected));
            }
        }
    }

    /// STATEMENT: `App::default` dispatches unmatched requests to its custom default service.
    ///
    /// HOW:
    /// - Configure a default service returning `Created` and request `/any`.
    /// - Assert status 201 and shut down the service.
    #[crate::rt_test]
    async fn test_app_default_service() {
        let srv =
            init_service(App::default().default_service(web::to(async || HttpResponse::Created())))
                .await;
        let resp = call_service(&srv, TestRequest::with_uri("/any").to_request()).await;
        assert_eq!(resp.status(), StatusCode::CREATED);
        srv.shutdown().await;
    }

    /// STATEMENT: Failed lazy service initialization is retried and successful instances are cached.
    ///
    /// HOW:
    /// - Register route and default factories that alternate initialization failure and success.
    /// - Call each path three times and assert statuses 500, OK, and OK.
    /// - Assert only four total factory attempts occurred.
    #[crate::rt_test]
    async fn test_app_service_init_errors() {
        use crate::service::{fn_factory, fn_service};

        let attempts = Rc::new(Cell::new(0));
        let attempts2 = attempts.clone();
        let failing = move || {
            let attempts = attempts2.clone();
            fn_factory(async move |(): &()| {
                attempts.set(attempts.get() + 1);
                if attempts.get() % 2 == 1 {
                    Err(std::io::Error::other("init error"))
                } else {
                    Ok(fn_service(async |req: WebRequest<()>| {
                        Ok::<_, Infallible>(req.into_response(HttpResponse::Ok()))
                    }))
                }
            })
        };

        let srv = init_service(
            App::new()
                .service(web::service("/test").build(failing()))
                .default_service(failing()),
        )
        .await;

        // failed services are not cached, next request creates them again
        for path in ["/test", "/unknown"] {
            let resp = call_service(&srv, TestRequest::with_uri(path).to_request()).await;
            assert_eq!(resp.status(), StatusCode::INTERNAL_SERVER_ERROR);
            let resp = call_service(&srv, TestRequest::with_uri(path).to_request()).await;
            assert_eq!(resp.status(), StatusCode::OK);
            let resp = call_service(&srv, TestRequest::with_uri(path).to_request()).await;
            assert_eq!(resp.status(), StatusCode::OK);
        }
        assert_eq!(attempts.get(), 4);
    }

    /// STATEMENT: Lazily created routes bind before dispatch and participate in aggregate readiness.
    ///
    /// HOW:
    /// - Register raw gated services as a route and fallback, then verify lazy binding and waiting.
    /// - Invalidate the cached route and verify app readiness and calls to either route wait.
    /// - Restore the route, verify the filter and fallback retain their caches, then shut down.
    #[crate::rt_test]
    async fn lazy_routes_bind_current_scope_before_dispatch() {
        use std::{future::Future, task::Context, task::Waker};

        use crate::service::{BindCtx, Ctx, ReadyNotifier, fn_factory};

        #[derive(Default)]
        struct Gate {
            changed: ReadyNotifier,
            available: Cell<bool>,
            binds: Cell<usize>,
            checks: Cell<usize>,
            calls: Cell<usize>,
            shutdowns: Cell<usize>,
        }

        struct Gated(Rc<Gate>);

        impl Service<(), WebRequest<()>> for Gated {
            type Res = WebResponse;
            type Error = Infallible;

            fn bind(&self, ctx: BindCtx<'_>) {
                self.0.binds.set(self.0.binds.get() + 1);
                ctx.subscribe(&self.0.changed);
            }

            async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Infallible> {
                self.0.checks.set(self.0.checks.get() + 1);
                if !self.0.available.get() {
                    std::future::pending::<()>().await;
                }
                Ok(())
            }

            async fn call(
                &self,
                req: WebRequest<()>,
                _: Ctx<'_, Self>,
            ) -> Result<WebResponse, Infallible> {
                self.0.calls.set(self.0.calls.get() + 1);
                Ok(req.into_response(HttpResponse::Ok()))
            }

            async fn shutdown(&self, _: Ctx<'_, Self>) {
                self.0.shutdowns.set(self.0.shutdowns.get() + 1);
            }
        }

        let route = Rc::new(Gate::default());
        let default = Rc::new(Gate::default());
        let filter_checks = Rc::new(Cell::new(0));
        let checks = filter_checks.clone();
        let factory = |gate: Rc<Gate>| {
            fn_factory(async move |(): &()| Ok::<_, Infallible>(Gated(gate.clone())))
        };
        let srv = init_service(
            App::new()
                .filter(
                    crate::factory(async |req: WebRequest<()>| Ok::<_, Infallible>(req)).readiness(
                        async move |(): &()| {
                            checks.set(checks.get() + 1);
                            Ok(())
                        },
                    ),
                )
                .service(web::service("/test").build(factory(route.clone())))
                .default_service(factory(default.clone())),
        )
        .await;
        srv.ready().await.unwrap();
        assert_eq!((route.binds.get(), default.binds.get()), (0, 0));

        for (path, gate) in [("/test", &route), ("/missing", &default)] {
            let mut call = Box::pin(srv.call(TestRequest::with_uri(path).to_request()));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(call.as_mut().poll(&mut cx).is_pending());
            assert_eq!(gate.binds.get(), 1);
            assert_eq!(gate.calls.get(), 0);
            gate.available.set(true);
            gate.changed.notify();
            assert_eq!(call.await.unwrap().status(), StatusCode::OK);
            assert_eq!(gate.checks.get(), 2);
        }

        srv.ready().await.unwrap();
        let before = filter_checks.get();
        route.available.set(false);
        route.changed.notify();
        let mut ready = Box::pin(srv.ready());
        let mut cx = Context::from_waker(Waker::noop());
        assert!(ready.as_mut().poll(&mut cx).is_pending());
        assert_eq!(filter_checks.get(), before);
        let mut call = Box::pin(srv.call(TestRequest::with_uri("/test").to_request()));
        assert!(call.as_mut().poll(&mut cx).is_pending());
        let mut fallback = Box::pin(srv.call(TestRequest::with_uri("/missing").to_request()));
        assert!(fallback.as_mut().poll(&mut cx).is_pending());
        assert_eq!(default.checks.get(), 2);
        assert_eq!(route.calls.get(), 1);
        route.available.set(true);
        route.changed.notify();
        ready.await.unwrap();
        assert_eq!(call.await.unwrap().status(), StatusCode::OK);
        assert_eq!(fallback.await.unwrap().status(), StatusCode::OK);
        assert_eq!(filter_checks.get(), before);
        assert_eq!(default.checks.get(), 2);
        assert_eq!((route.binds.get(), default.binds.get()), (1, 1));
        srv.shutdown().await;
        assert_eq!((route.shutdowns.get(), default.shutdowns.get()), (1, 1));
    }

    /// STATEMENT: Application filter errors become responses instead of reaching the route handler.
    ///
    /// HOW:
    /// - Reject `/denied` in a filter with a permission-denied I/O error and allow other paths.
    /// - Assert `/allowed` returns OK and `/denied` returns `FORBIDDEN`.
    #[crate::rt_test]
    async fn test_app_filter_error() {
        let srv = init_service(
            App::new()
                .filter(async |req: WebRequest<()>| {
                    if req.path() == "/denied" {
                        Err(std::io::Error::from(std::io::ErrorKind::PermissionDenied))
                    } else {
                        Ok(req)
                    }
                })
                .route("/{tail}*", web::to(async || HttpResponse::Ok())),
        )
        .await;
        let resp = call_service(&srv, TestRequest::with_uri("/allowed").to_request()).await;
        assert_eq!(resp.status(), StatusCode::OK);
        let resp = call_service(&srv, TestRequest::with_uri("/denied").to_request()).await;
        assert_eq!(resp.status(), StatusCode::FORBIDDEN);
    }
}
