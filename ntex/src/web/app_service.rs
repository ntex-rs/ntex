use std::{cell::Cell, cell::RefCell, marker::PhantomData, mem, pin::pin, rc::Rc};

use crate::error::Failure;
use crate::http::{Method, Request, RequestHead, Response};
use crate::router::{Path, ResourceDef, Router};
use crate::service::__private::map_output;
use crate::service::cfg::{Cfg, CfgContext, Configuration};
use crate::service::{
    ReadyBinding, ReadyCallback, ReadyHandler, ReadyNotifier, ServiceChainFactory, boxed,
};
use crate::util::OnDropFn;
use crate::{BindCtx, Ctx, Middleware, Service, ServiceFactory, factory};

use super::config::{WebAppConfig, get_request};
use super::guard::Guard;
use super::handler::HandlerFuture;
use super::rmap::ResourceMap;
use super::service::{AppServiceFactory, WebRoute, WebServiceConfig};
use super::stack::{Filter, passthrough};
use super::{HttpHandler, HttpRequest, HttpService, State, WebError, WebRequest, WebResponse};

/// Response of the built-in application and scope fallbacks.
///
/// `OPTIONS *` addresses the server as a whole and gets `200 OK` with an empty
/// body, see RFC 9110 section 9.3.7. Only the application fallback sees it, no
/// scope prefix matches `*`. A `CONNECT` request that no route handles gets
/// `501 Not Implemented`, see RFC 9110 section 9.1. Other requests get
/// `404 Not Found`.
pub(super) fn fallback_response(head: &RequestHead) -> Response {
    if head.method == Method::OPTIONS && head.uri.path() == "*" {
        Response::Ok().build()
    } else if head.method == Method::CONNECT {
        Response::NotImplemented().build()
    } else {
        Response::NotFound().build()
    }
}

type Guards = Vec<Box<dyn Guard>>;

/// Service factory to convert `Request` to a `WebRequest`.
/// It also executes state factories.
#[derive(derive_more::Debug)]
#[debug("AppFactory")]
pub struct AppFactory<St, In, Out, M, F>
where
    St: State,
    F: ServiceFactory<
            St,
            WebRequest<In>,
            Res = WebRequest<Out>,
            Error = WebError<St, St::Error>,
            InitError = Failure,
        >,
    M: Middleware<WebServiceRouter<St, In, Out, F::Service>, St> + 'static,
    M::Service: Service<St, WebRequest<()>, Res = WebResponse, Error = WebError<St, St::Error>>,
{
    middleware: M,
    filter: ServiceChainFactory<F, St, WebRequest<In>>,
    rmap: Rc<ResourceMap>,
    router: Rc<Router<WebRoute<St, Out>, Guards>>,
    default: HttpService<St, Out>,
    config: Option<Cfg<WebAppConfig>>,
}

impl<St, In, Out, M, F> AppFactory<St, In, Out, M, F>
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
    M: Middleware<WebServiceRouter<St, In, Out, F::Service>, St> + 'static,
    M::Service: Service<St, WebRequest<()>, Res = WebResponse, Error = WebError<St, St::Error>>,
{
    pub(super) fn new(
        middleware: M,
        filter: ServiceChainFactory<F, St, WebRequest<In>>,
        services: Vec<Box<dyn AppServiceFactory<St, Out>>>,
        default: Option<HttpService<St, Out>>,
        config: Option<Cfg<WebAppConfig>>,
        external: Vec<ResourceDef>,
        case_insensitive: bool,
    ) -> Self {
        // Default service
        let default = default.unwrap_or_else(|| {
            boxed::factory(
                factory(async move |req: WebRequest<Out>| {
                    let res = fallback_response(req.head());
                    Ok(req.into_response(res))
                })
                .map_init_err(|_| unreachable!()),
            )
        });

        // Web app config
        let mut cfg = WebServiceConfig::new();

        // register services
        for mut srv in services {
            srv.register(&mut cfg);
        }

        // ResourceMap tree
        let mut rmap = ResourceMap::new(ResourceDef::new(""));
        for mut rdef in external {
            rmap.add(&mut rdef, None);
        }

        // Complete pipeline creation
        let services = cfg.into_services();
        let services: Vec<_> = services
            .into_iter()
            .map(|(mut rdef, srv, guards, nested)| {
                rmap.add(&mut rdef, nested);
                (rdef, srv, RefCell::new(guards))
            })
            .collect();

        // complete ResourceMap tree
        let rmap = Rc::new(rmap);
        rmap.build(&rmap);

        // Create router
        let mut router = Router::builder();
        if case_insensitive {
            router.case_insensitive();
        }
        for (path, factory, guards) in services {
            router
                .resource(path.clone(), factory)
                .set_check_value(guards.borrow_mut().take());
        }

        Self {
            rmap,
            filter,
            default,
            config,
            middleware,
            router: Rc::new(router.build()),
        }
    }
}

impl<St, In, Out, M, F> ServiceFactory<St, Request> for AppFactory<St, In, Out, M, F>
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
    type Res = Response;
    type Error = WebError<St, St::Error>;

    type Service = AppService<St, M::Service>;
    type InitError = Failure;

    async fn create(&self, st: &St) -> Result<Self::Service, Self::InitError> {
        // main service
        let service = WebServiceRouter::new(
            self.filter.create(st).await?,
            Filter::<St, In>::is_identity::<F>(),
            self.router.clone(),
            self.default.clone(),
        );

        Ok(AppService {
            service: self.middleware.create(st, service),
            rmap: self.rmap.clone(),
            config: self.config.clone(),
            _t: PhantomData,
        })
    }
}

/// Service to convert `Request` to a `WebRequest`
#[derive(derive_more::Debug)]
#[debug("AppService")]
pub struct AppService<St, F>
where
    St: State,
    F: Service<St, WebRequest<()>, Res = WebResponse, Error = WebError<St, St::Error>>,
{
    service: F,
    rmap: Rc<ResourceMap>,
    config: Option<Cfg<WebAppConfig>>,
    _t: PhantomData<St>,
}

impl<St, F> Service<St, Request> for AppService<St, F>
where
    St: State,
    F: Service<St, WebRequest<()>, Res = WebResponse, Error = WebError<St, St::Error>>,
{
    type Res = Response;
    type Error = F::Error;

    crate::forward!(St, service);

    // The request is built eagerly and the inner call is mapped without an
    // `async` block, so the future holds only the inner call. It is part of
    // the h1 per-request pipeline allocation.
    fn call(
        &self,
        req: Request,
        ctx: Ctx<'_, Self, St>,
    ) -> impl Future<Output = Result<Self::Res, F::Error>> {
        // Pooled requests keep the config of their shared configuration, so the
        // config handle is created only for new requests. Cloning it touches the
        // shared configuration's atomic ref count, which every worker uses.
        let cfg_id = if let Some(cfg) = &self.config {
            cfg.id()
        } else if let Some(io) = req.io() {
            io.cfg().ctx().id()
        } else {
            CfgContext::default().id()
        };

        let (head, payload) = req.into_parts();

        let req = if let Some(mut req) = get_request(cfg_id) {
            let inner = Rc::get_mut(&mut req.0).unwrap();
            inner.path.set(head.uri.clone());
            // `put_request` cleared the pooled head
            mem::replace(&mut inner.head, head).recycle_cleared();
            // the pool is shared by all applications that use this config
            if !Rc::ptr_eq(&inner.rmap, &self.rmap) {
                inner.rmap = self.rmap.clone();
            }
            req
        } else {
            let config = if let Some(cfg) = &self.config {
                cfg.clone()
            } else if let Some(io) = head.io.as_ref() {
                io.cfg().ctx().get()
            } else {
                Cfg::<WebAppConfig>::default()
            };
            HttpRequest::new(Path::new(head.uri.clone()), head, self.rmap.clone(), config)
        };
        let st = ctx.st();
        map_output(
            ctx.call(&self.service, WebRequest::new(req, payload, ())),
            move |res| match res {
                Ok(r) => Ok(r.into()),
                Err(e) => Ok(e.0.error_response(st)),
            },
        )
    }
}

/// Web app service.
///
/// Routes and the default service are created lazily through [`Ctx::create`],
/// binding their dependencies to the current scope before first use.
/// Readiness requires any custom filter and every cached service to be ready.
/// Uncreated services are excluded. A cached success takes constant time; notifications
/// identify which services need another check without scanning the handler cache.
#[derive(derive_more::Debug)]
#[debug("Router")]
pub struct WebServiceRouter<St: State, In, Out, F> {
    /// The built-in identity filter is always ready and needs no binding.
    filter: Option<ReadyBinding<CachedService<F>>>,
    router: Rc<Router<WebRoute<St, Out>, Guards>>,
    default: HttpService<St, Out>,
    /// Created route services indexed by resource id.
    cache: RefCell<Vec<Option<CachedHandler<St, Out>>>>,
    cache_default: RefCell<Option<CachedHandler<St, Out>>>,
    readiness: Rc<RouterReadiness>,
    ph: PhantomData<In>,
}

type CachedHandler<St, Out> = Rc<ReadyBinding<CachedService<HttpHandler<St, Out>>>>;

impl<St: State, In, Out, F> WebServiceRouter<St, In, Out, F> {
    pub(super) fn new(
        filter: F,
        bypass: bool,
        router: Rc<Router<WebRoute<St, Out>, Guards>>,
        default: HttpService<St, Out>,
    ) -> Self {
        let readiness = RouterReadiness::new();
        let filter = (!bypass).then(|| {
            ReadyBinding::with_data(
                CachedService::new(usize::MAX, filter, &readiness),
                usize::MAX,
            )
        });

        Self {
            filter,
            router,
            default,
            readiness,
            cache: RefCell::new(Vec::new()),
            cache_default: RefCell::new(None),
            ph: PhantomData,
        }
    }
}

impl<St, In, Out, F> Service<St, WebRequest<In>> for WebServiceRouter<St, In, Out, F>
where
    St: State,
    In: 'static,
    Out: 'static,
    F: Service<St, WebRequest<In>, Res = WebRequest<Out>, Error = WebError<St, St::Error>>,
{
    type Res = WebResponse;
    type Error = WebError<St, St::Error>;

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.subscribe(&self.readiness.changed);
        if let Some(filter) = &self.filter {
            ctx.bind(filter);
        }
        for service in self.cache.borrow().iter().flatten() {
            ctx.bind(service);
        }
        if let Some(service) = &*self.cache_default.borrow() {
            ctx.bind(service);
        }
    }

    // A plain fn returning `async move` stores `ctx` once; an `async fn`
    // would keep a second copy.
    #[inline]
    #[allow(clippy::manual_async_fn)]
    fn ready(&self, ctx: Ctx<'_, Self, St>) -> impl Future<Output = Result<(), Self::Error>> {
        async move {
            if self.readiness.ready.get() {
                return Ok(());
            }

            loop {
                let revision = self.readiness.revision.get();

                if let Some(filter) = &self.filter {
                    ctx.ready(filter).await?;
                }
                let default = self.cache_default.borrow().clone();
                if let Some(default) = default {
                    ctx.ready(&default).await?;
                }

                loop {
                    let id = self.readiness.unknown.borrow_mut().pop();
                    if let Some(id) = id {
                        let hnd = self.cache.borrow().get(id).cloned().flatten();
                        if let Some(hnd) = hnd {
                            let pending = OnDropFn::new(|| self.readiness.queue(id));
                            ctx.ready(&hnd).await?;
                            pending.cancel();
                        }
                    } else {
                        break;
                    }
                }

                if self.readiness.revision.get() == revision {
                    self.readiness.ready.set(true);
                    return Ok(());
                }
            }
        }
    }

    // A plain fn returning `async move` stores `req` and `ctx` once, an
    // `async fn` would keep a second copy of its arguments.
    #[allow(clippy::manual_async_fn)]
    fn call(
        &self,
        req: WebRequest<In>,
        ctx: Ctx<'_, Self, St>,
    ) -> impl Future<Output = Result<Self::Res, Self::Error>> {
        async move {
            // `req` is borrowed while routing, so it is scoped here to keep it out
            // of the future across the final call.
            let (req, sf, id) = {
                let mut req = if let Some(filter) = &self.filter {
                    ctx.call(filter, req).await?
                } else {
                    passthrough::<In, Out>(req)
                };
                let res = self.router.recognize_checked(&mut req, |req, guards| {
                    if let Some(guards) = guards {
                        for f in guards {
                            if !f.check(req.head()) {
                                return false;
                            }
                        }
                    }
                    true
                });

                match res {
                    Some((WebRoute::Service(sf), id)) => (req, sf, Some(id)),
                    Some((WebRoute::Routes(routes), _)) => {
                        for route in routes {
                            if route.check(&mut req) {
                                // Built in place, the handler future is too large to move cheaply
                                let mut fut = pin!(HandlerFuture::empty());
                                route.handle(ctx.st(), req, fut.as_mut());
                                return Ok(fut.await);
                            }
                        }
                        return Ok(WebResponse::new(
                            Response::MethodNotAllowed().build(),
                            req.into_parts().0,
                        ));
                    }
                    None => (req, &self.default, None),
                }
            };
            let cached = if let Some(id) = id {
                self.cache
                    .borrow()
                    .get(id.get() as usize)
                    .cloned()
                    .flatten()
            } else {
                self.cache_default.borrow().clone()
            };

            let svc = if let Some(svc) = cached {
                svc
            } else if let Ok(service) = ctx
                .create(&factory(sf.clone()).apply(CachedServiceMiddleware(
                    id.map_or(usize::MAX, |id| id.get() as usize),
                    self.readiness.clone(),
                )))
                .await
            {
                let service = Rc::new(service);
                let svc = if let Some(id) = id {
                    let idx = id.get() as usize;
                    let mut cache = self.cache.borrow_mut();
                    if cache.len() <= idx {
                        cache.resize(idx + 1, None);
                    }
                    cache[idx].get_or_insert_with(|| service.clone()).clone()
                } else {
                    self.cache_default
                        .borrow_mut()
                        .get_or_insert_with(|| service.clone())
                        .clone()
                };
                if !Rc::ptr_eq(&svc, &service) {
                    // A concurrent request cached its service first; this one was never called.
                    ctx.shutdown(&service).await;
                }
                svc
            } else {
                return Ok(req.into_response(Response::InternalServerError().build()));
            };
            ctx.call(&svc, req).await
        }
    }

    async fn shutdown(&self, ctx: Ctx<'_, Self, St>) {
        if let Some(filter) = &self.filter {
            ctx.shutdown(filter).await;
        }
        let svc = self.cache_default.borrow_mut().take();
        if let Some(svc) = svc {
            ctx.shutdown(&svc).await;
        }
        let services = mem::take(&mut *self.cache.borrow_mut());
        for svc in services.into_iter().flatten() {
            ctx.shutdown(&svc).await;
        }
    }
}

struct RouterReadiness {
    ready: Cell<bool>,
    revision: Cell<u64>,
    changed: ReadyNotifier,
    unknown: RefCell<Vec<usize>>,
}

impl RouterReadiness {
    fn new() -> Rc<Self> {
        Rc::new(Self {
            ready: Cell::new(true),
            revision: Cell::new(0),
            unknown: RefCell::new(Vec::new()),
            changed: ReadyNotifier::new(),
        })
    }

    fn set_unknown(&self, id: usize) {
        self.ready.set(false);
        self.revision.set(
            self.revision
                .get()
                .checked_add(1)
                .expect("router readiness revision exhausted"),
        );
        if id != usize::MAX {
            self.queue(id);
        }
    }

    /// Queues a cached handler for a readiness recheck unless it is already queued.
    fn queue(&self, id: usize) {
        let mut unknown = self.unknown.borrow_mut();
        if !unknown.contains(&id) {
            unknown.push(id);
        }
    }
}

impl ReadyHandler for RouterReadiness {
    fn notify(&self, id: usize) {
        self.set_unknown(id);
    }
}

struct CachedServiceMiddleware(usize, Rc<RouterReadiness>);

impl<S, St> Middleware<S, St> for CachedServiceMiddleware {
    type Service = ReadyBinding<CachedService<S>>;

    fn create(&self, _: &St, service: S) -> Self::Service {
        ReadyBinding::with_data(CachedService::new(self.0, service, &self.1), self.0)
    }
}

struct CachedService<S> {
    service: S,
    changed: ReadyCallback,
}

impl<S> CachedService<S> {
    fn new(id: usize, service: S, readiness: &Rc<RouterReadiness>) -> Self {
        readiness.set_unknown(id);
        readiness.changed.notify();
        CachedService {
            service,
            // Scopes retain the callback; `RouterReadiness` must not retain it.
            changed: ReadyCallback::from_rc(readiness.clone()),
        }
    }
}

impl<S: Service<St, Req>, St, Req> Service<St, Req> for CachedService<S> {
    type Res = S::Res;
    type Error = S::Error;

    fn bind(&self, ctx: BindCtx<'_>) {
        ctx.on_notify(&self.changed);
        ctx.bind(&self.service);
    }

    async fn call(&self, req: Req, ctx: Ctx<'_, Self, St>) -> Result<Self::Res, Self::Error> {
        ctx.call(&self.service, req).await
    }

    #[inline]
    fn ready(&self, ctx: Ctx<'_, Self, St>) -> impl Future<Output = Result<(), Self::Error>> {
        ctx.ready(&self.service)
    }

    #[inline]
    async fn shutdown(&self, ctx: Ctx<'_, Self, St>) {
        ctx.shutdown(&self.service).await;
    }
}

#[cfg(test)]
mod tests {
    use std::future::{Future, poll_fn};
    use std::pin::pin;
    use std::task::{Context, Poll, Waker};

    use crate::service::{Pipeline, fn_factory};
    use crate::util::join;
    use crate::web::test::TestRequest;

    use super::*;

    #[derive(Default)]
    struct Gate {
        blocked: Cell<bool>,
        failed: Cell<bool>,
        notify_on_check: Cell<bool>,
        checks: Cell<usize>,
        calls: Cell<usize>,
        shutdowns: Cell<usize>,
        changed: ReadyNotifier,
        waker: RefCell<Option<Waker>>,
    }

    struct Gated(Rc<Gate>);

    impl Service<(), WebRequest<()>> for Gated {
        type Res = WebRequest<()>;
        type Error = WebError;

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.subscribe(&self.0.changed);
        }

        async fn ready(&self, _: Ctx<'_, Self>) -> Result<(), Self::Error> {
            self.0.checks.set(self.0.checks.get() + 1);
            if self.0.notify_on_check.replace(false) {
                self.0.changed.notify();
            }
            poll_fn(|cx| {
                if self.0.failed.get() {
                    Poll::Ready(Err(WebError::from_err(std::io::Error::other("not ready"))))
                } else if self.0.blocked.get() {
                    *self.0.waker.borrow_mut() = Some(cx.waker().clone());
                    Poll::Pending
                } else {
                    Poll::Ready(Ok(()))
                }
            })
            .await
        }

        async fn call(
            &self,
            req: WebRequest<()>,
            _: Ctx<'_, Self>,
        ) -> Result<Self::Res, Self::Error> {
            self.0.calls.set(self.0.calls.get() + 1);
            Ok(req)
        }

        async fn shutdown(&self, _: Ctx<'_, Self>) {
            self.0.shutdowns.set(self.0.shutdowns.get() + 1);
        }
    }

    type TestRouter = WebServiceRouter<(), (), (), Gated>;

    fn handler(gate: Rc<Gate>) -> HttpService<(), ()> {
        boxed::factory(
            factory(fn_factory(async move |(): &()| {
                Ok::<_, Failure>(Gated(gate.clone()))
            }))
            .map(|req: WebRequest<()>| req.into_response(Response::Ok().build())),
        )
    }

    fn router(filter: Rc<Gate>, gates: &[Rc<Gate>], default: Rc<Gate>) -> Rc<TestRouter> {
        let mut routes = Router::builder();
        for (id, gate) in gates.iter().enumerate() {
            routes
                .path(format!("/{id}"), WebRoute::Service(handler(gate.clone())))
                .set_id(id as u16);
        }
        Rc::new(WebServiceRouter::new(
            Gated(filter),
            false,
            Rc::new(routes.build()),
            handler(default),
        ))
    }

    struct CheckRouter(Rc<TestRouter>);

    impl Service<(), Option<WebRequest<()>>> for CheckRouter {
        type Res = ();
        type Error = WebError;

        fn bind(&self, ctx: BindCtx<'_>) {
            ctx.bind(&self.0);
        }

        async fn call(
            &self,
            req: Option<WebRequest<()>>,
            ctx: Ctx<'_, Self>,
        ) -> Result<(), Self::Error> {
            if let Some(req) = req {
                ctx.call(&self.0, req).await.map(|_| ())
            } else {
                // Exercise the router itself, not the pipeline's readiness cache.
                ctx.ready::<_, WebRequest<()>>(&self.0).await
            }
        }
    }

    /// STATEMENT: Only custom app filters need a readiness binding and an initial readiness check.
    ///
    /// HOW:
    /// - Create an app without a filter and verify its router starts ready with no filter binding.
    /// - Add a custom pass-through filter and verify its binding starts out needing a check.
    #[crate::rt_test]
    async fn default_filter_is_bypassed() {
        use crate::service::IntoServiceFactory;
        use crate::web::{self, App, HttpResponse};

        let srv = App::new()
            .route("/", web::get().to(async || HttpResponse::Ok()))
            .into_factory()
            .create(&())
            .await
            .unwrap();
        assert!(srv.service.filter.is_none());
        assert!(srv.service.readiness.ready.get());

        let srv = App::new()
            .filter(async |req: WebRequest<()>| Ok::<_, WebError>(req))
            .route("/", web::get().to(async || HttpResponse::Ok()))
            .into_factory()
            .create(&())
            .await
            .unwrap();
        assert!(srv.service.filter.is_some());
        assert!(!srv.service.readiness.ready.get());
    }

    /// STATEMENT: Resources without middleware, filter, or fallback are dispatched without creating a resource service.
    ///
    /// HOW:
    /// - Register a GET-only resource and a GET resource with a `409` fallback.
    /// - Send GET and POST to the first; assert `200`, then `405`, and that the router cache stays empty.
    /// - Send POST to the second; assert `409` and that exactly one service is cached.
    #[crate::rt_test]
    async fn simple_resource_is_dispatched_directly() {
        use crate::http::{Method, StatusCode};
        use crate::service::IntoServiceFactory;
        use crate::web::{self, App, HttpResponse};

        let srv = Rc::new(
            App::new()
                .service(web::resource("/simple").route(web::get().to(async || HttpResponse::Ok())))
                .service(
                    web::resource("/full")
                        .route(web::get().to(async || HttpResponse::Ok()))
                        .default_service(web::to(async || HttpResponse::Conflict())),
                )
                .into_factory()
                .create(&())
                .await
                .unwrap(),
        );
        let pl = Pipeline::new((), srv.clone());
        let cached = || srv.service.cache.borrow().iter().flatten().count();

        let res = pl
            .call(TestRequest::with_uri("/simple").to_request())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let req = TestRequest::with_uri("/simple")
            .method(Method::POST)
            .to_request();
        let res = pl.call(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(cached(), 0);

        let req = TestRequest::with_uri("/full")
            .method(Method::POST)
            .to_request();
        let res = pl.call(req).await.unwrap();
        assert_eq!(res.status(), StatusCode::CONFLICT);
        assert_eq!(cached(), 1);
    }

    /// STATEMENT: Router readiness is freed with its pipeline although scopes retain its callbacks.
    ///
    /// HOW:
    /// - Build a pipeline over a router, cache two handlers, notify one handler's gate, and
    ///   recheck readiness.
    /// - Drop the pipeline, which owns the only router handle, and verify that a weak handle
    ///   to the router readiness no longer upgrades.
    #[crate::rt_test]
    async fn router_readiness_is_freed_with_the_pipeline() {
        let gates = [Rc::new(Gate::default()), Rc::new(Gate::default())];
        let router = router(Rc::default(), &gates, Rc::default());
        let readiness = Rc::downgrade(&router.readiness);
        let srv = Pipeline::new((), CheckRouter(router));
        for id in 0..2 {
            srv.call(Some(
                TestRequest::with_uri(&format!("/{id}")).to_srv_request(),
            ))
            .await
            .unwrap();
        }
        gates[0].changed.notify();
        srv.call(None).await.unwrap();
        assert_eq!(gates[0].checks.get(), 2);

        drop(srv);
        assert!(readiness.upgrade().is_none());
    }

    /// STATEMENT: Cached aggregate readiness visits no handlers and invalidation targets one entry.
    ///
    /// HOW:
    /// - Cache many routes and a default, leaving one unavailable route uncreated.
    /// - Probe raw readiness through the same pipeline with both caches mutably borrowed.
    /// - Notify resource zero and another route repeatedly, checking each is queued once and
    ///   rechecked once.
    /// - Invalidate the default and filter independently and verify unaffected entries stay cached.
    #[crate::rt_test]
    async fn cached_readiness_targets_changed_entries() {
        let filter = Rc::new(Gate::default());
        let default = Rc::new(Gate::default());
        let gates: Vec<_> = (0..17).map(|_| Rc::new(Gate::default())).collect();
        gates[16].blocked.set(true);
        let router = router(filter.clone(), &gates, default.clone());
        let srv = Pipeline::new((), CheckRouter(router.clone()));
        for id in 0..16 {
            srv.call(Some(
                TestRequest::with_uri(&format!("/{id}")).to_srv_request(),
            ))
            .await
            .unwrap();
        }
        srv.call(Some(TestRequest::with_uri("/missing").to_srv_request()))
            .await
            .unwrap();
        srv.call(None).await.unwrap();
        assert_eq!(gates[16].checks.get(), 0);

        let probe = srv.bind();
        for _ in 0..3 {
            let mut check = pin!(probe.call(None));
            let _routes = router.cache.borrow_mut();
            let _default = router.cache_default.borrow_mut();
            assert!(matches!(
                check.as_mut().poll(&mut Context::from_waker(Waker::noop())),
                Poll::Ready(Ok(()))
            ));
        }
        for id in [0, 3] {
            for _ in 0..3 {
                gates[id].changed.notify();
            }
            assert_eq!(*router.readiness.unknown.borrow(), [id]);
            probe.call(None).await.unwrap();
            assert!(router.readiness.unknown.borrow().is_empty());
        }
        for (id, gate) in gates[..16].iter().enumerate() {
            assert_eq!(gate.checks.get(), 1 + usize::from(id == 0 || id == 3));
        }
        assert_eq!(filter.checks.get(), 1);
        assert_eq!(default.checks.get(), 1);

        default.changed.notify();
        probe.call(None).await.unwrap();
        assert_eq!(default.checks.get(), 2);
        filter.changed.notify();
        let mut check = pin!(probe.call(None));
        assert!(matches!(
            check.as_mut().poll(&mut Context::from_waker(Waker::noop())),
            Poll::Ready(Ok(()))
        ));
        assert_eq!(filter.checks.get(), 2);
    }

    /// STATEMENT: Pending aggregate checks survive cancellation and ordinary task wakes.
    ///
    /// HOW:
    /// - Block two cached handlers and start raw checks through independent handles of one pipeline.
    /// - Cancel the first checker, then release one handler through its ordinary task waker.
    /// - Verify readiness still waits for the handler whose original check was cancelled.
    /// - Recover the remaining handler and verify all dirty work is eventually cleared.
    #[crate::rt_test]
    async fn readiness_cancellation_and_recovery() {
        let filter = Rc::new(Gate::default());
        let default = Rc::new(Gate::default());
        let gates = [Rc::new(Gate::default()), Rc::new(Gate::default())];
        let router = router(filter.clone(), &gates, default.clone());
        let srv = Pipeline::new((), CheckRouter(router.clone()));
        for path in ["/0", "/1", "/missing"] {
            srv.call(Some(TestRequest::with_uri(path).to_srv_request()))
                .await
                .unwrap();
        }
        srv.call(None).await.unwrap();
        let other = srv.bind();
        for gate in &gates {
            gate.blocked.set(true);
            gate.changed.notify();
        }
        let mut cx = Context::from_waker(Waker::noop());
        let mut first = Box::pin(srv.call(None));
        assert!(first.as_mut().poll(&mut cx).is_pending());
        let mut second = Box::pin(other.call(None));
        assert!(second.as_mut().poll(&mut cx).is_pending());
        assert_eq!((gates[0].checks.get(), gates[1].checks.get()), (2, 2));
        drop(first);
        assert!(second.as_mut().poll(&mut cx).is_pending());

        gates[0].blocked.set(false);
        gates[0].waker.borrow_mut().take().unwrap().wake();
        assert!(second.as_mut().poll(&mut cx).is_pending());
        let checks = gates[0].checks.get();

        gates[1].blocked.set(false);
        gates[1].changed.notify();
        second.await.unwrap();
        srv.call(None).await.unwrap();
        assert!(router.readiness.unknown.borrow().is_empty());
        assert_eq!(gates[0].checks.get(), checks);
        assert_eq!(filter.checks.get(), 1);
    }

    /// STATEMENT: A cancelled aggregate check does not queue its handler a second time.
    ///
    /// HOW:
    /// - Block a cached handler and start a raw check that waits for it.
    /// - Notify the handler again, so it is queued while the check is pending, then cancel the check.
    /// - Verify the handler is queued once and readiness recovers once it is released.
    #[crate::rt_test]
    async fn cancelled_check_does_not_requeue_queued_handler() {
        let gate = Rc::new(Gate::default());
        let router = router(
            Rc::new(Gate::default()),
            std::slice::from_ref(&gate),
            Rc::new(Gate::default()),
        );
        let srv = Pipeline::new((), CheckRouter(router.clone()));
        srv.call(Some(TestRequest::with_uri("/0").to_srv_request()))
            .await
            .unwrap();
        srv.call(None).await.unwrap();

        gate.blocked.set(true);
        gate.changed.notify();
        let mut check = Box::pin(srv.call(None));
        assert!(
            check
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()))
                .is_pending()
        );
        assert!(router.readiness.unknown.borrow().is_empty());
        gate.changed.notify();
        drop(check);
        assert_eq!(*router.readiness.unknown.borrow(), [0]);

        gate.blocked.set(false);
        gate.changed.notify();
        srv.call(None).await.unwrap();
        assert!(router.readiness.unknown.borrow().is_empty());
    }

    /// STATEMENT: Failed cached handlers are retried until their readiness recovers.
    ///
    /// HOW:
    /// - Cache a route, make its readiness fail, and notify once.
    /// - Require consecutive aggregate checks to return the error without another notification.
    /// - Recover the route with a notification during its next check and verify readiness succeeds.
    #[crate::rt_test]
    async fn readiness_errors_are_retried_until_recovery() {
        let filter = Rc::new(Gate::default());
        let gate = Rc::new(Gate::default());
        let router = router(
            filter.clone(),
            std::slice::from_ref(&gate),
            Rc::new(Gate::default()),
        );
        let srv = Pipeline::new((), router.clone());
        srv.call(TestRequest::with_uri("/0").to_srv_request())
            .await
            .unwrap();
        srv.ready().await.unwrap();

        gate.failed.set(true);
        gate.changed.notify();
        for _ in 0..2 {
            assert!(srv.ready().await.is_err());
        }

        gate.failed.set(false);
        gate.notify_on_check.set(true);
        gate.changed.notify();
        srv.ready().await.unwrap();
        assert!(router.readiness.unknown.borrow().is_empty());
        assert_eq!(filter.checks.get(), 1);
    }

    /// STATEMENT: Nested lazy creation invalidates the enclosing cached handler's aggregate readiness.
    ///
    /// HOW:
    /// - Cache a nested router and one ready endpoint, leaving another blocked endpoint uncreated.
    /// - Start a call that creates the blocked endpoint and verify the outer handler becomes unknown.
    /// - Verify outer readiness waits, then release the new endpoint and complete both futures.
    #[crate::rt_test]
    async fn nested_creation_marks_parent_unknown() {
        let filter = Rc::new(Gate::default());
        let first = Rc::new(Gate::default());
        let second = Rc::new(Gate::default());
        second.blocked.set(true);
        let inner = router(
            Rc::new(Gate::default()),
            &[first.clone(), second.clone()],
            Rc::new(Gate::default()),
        );
        let nested = inner.clone();
        let mut routes = Router::builder();
        routes.prefix(
            "/nested",
            WebRoute::Service(boxed::factory(fn_factory(async move |(): &()| {
                Ok::<_, Failure>(nested.clone())
            }))),
        );
        let outer = Rc::new(WebServiceRouter::new(
            Gated(filter.clone()),
            false,
            Rc::new(routes.build()),
            handler(Rc::new(Gate::default())),
        ));
        let srv = Pipeline::new((), outer.clone());
        srv.call(TestRequest::with_uri("/nested/0").to_srv_request())
            .await
            .unwrap();
        srv.ready().await.unwrap();
        assert!(outer.readiness.unknown.borrow().is_empty());
        assert_eq!(second.checks.get(), 0);

        let mut call = Box::pin(srv.call(TestRequest::with_uri("/nested/1").to_srv_request()));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(call.as_mut().poll(&mut cx).is_pending());
        assert!(!srv.is_ready());
        assert_eq!(outer.readiness.unknown.borrow().len(), 1);
        assert_eq!(inner.readiness.unknown.borrow().len(), 1);
        let mut ready = Box::pin(srv.ready());
        assert!(ready.as_mut().poll(&mut cx).is_pending());
        second.blocked.set(false);
        second.changed.notify();
        let (res, ready) = join(call, ready).await;
        res.unwrap();
        ready.unwrap();
        assert!(outer.readiness.unknown.borrow().is_empty());
        assert!(inner.readiness.unknown.borrow().is_empty());
        assert_eq!(first.checks.get(), 1);
        assert_eq!(filter.checks.get(), 1);
    }

    /// STATEMENT: Concurrent lazy creation keeps the first cached service and shuts down later duplicates.
    ///
    /// HOW:
    /// - With the identity filter, start three lazy creations for a route or default and cancel
    ///   one before publication.
    /// - Publish the first service, then block it and start aggregate readiness.
    /// - Publish the second creation and verify its request waits for the cached first service
    ///   while the duplicate is shut down without a readiness check or call.
    /// - Release the first service and verify both futures complete and router shutdown reaches
    ///   each service once.
    #[crate::rt_test]
    async fn concurrent_creation_keeps_first_entry() {
        for is_default in [false, true] {
            let gates = [Rc::new(Gate::default()), Rc::new(Gate::default())];
            let releases = Rc::new(RefCell::new(Vec::new()));
            let senders = releases.clone();
            let services = gates.clone();
            let creates = Rc::new(Cell::new(0));
            let attempts = creates.clone();
            let sf = boxed::factory(
                factory(fn_factory(async move |(): &()| {
                    let idx = attempts.get();
                    attempts.set(idx + 1);
                    let (tx, rx) = crate::channel::oneshot::channel();
                    senders.borrow_mut().push(tx);
                    rx.await.unwrap();
                    Ok::<_, Failure>(Gated(services[idx].clone()))
                }))
                .map(|req: WebRequest<()>| req.into_response(Response::Ok().build())),
            );
            let mut routes = Router::builder();
            routes.path("/route", WebRoute::Service(sf.clone()));
            let default = if is_default {
                sf
            } else {
                handler(Rc::new(Gate::default()))
            };
            let router = Rc::new(WebServiceRouter::new(
                Filter::new(),
                true,
                Rc::new(routes.build()),
                default,
            ));
            let cached = || {
                if is_default {
                    router.cache_default.borrow().clone().unwrap()
                } else {
                    router
                        .cache
                        .borrow()
                        .iter()
                        .flatten()
                        .next()
                        .unwrap()
                        .clone()
                }
            };
            let srv = Pipeline::new((), router.clone());
            let path = if is_default { "/missing" } else { "/route" };
            let mut first = Box::pin(srv.call(TestRequest::with_uri(path).to_srv_request()));
            let mut second = Box::pin(srv.call(TestRequest::with_uri(path).to_srv_request()));
            let mut cancelled = Box::pin(srv.call(TestRequest::with_uri(path).to_srv_request()));
            let mut cx = Context::from_waker(Waker::noop());
            assert!(first.as_mut().poll(&mut cx).is_pending());
            assert!(second.as_mut().poll(&mut cx).is_pending());
            assert!(cancelled.as_mut().poll(&mut cx).is_pending());
            assert_eq!(creates.get(), 3);
            drop(cancelled);
            let mut releases = mem::take(&mut *releases.borrow_mut()).into_iter();
            releases.next().unwrap().send(()).unwrap();
            first.await.unwrap();
            srv.ready().await.unwrap();
            let previous = cached();

            gates[0].blocked.set(true);
            gates[0].changed.notify();
            let mut ready = Box::pin(srv.ready());
            assert!(ready.as_mut().poll(&mut cx).is_pending());
            releases.next().unwrap().send(()).unwrap();
            assert!(second.as_mut().poll(&mut cx).is_pending());
            assert!(Rc::ptr_eq(&previous, &cached()));
            assert_eq!(gates[1].shutdowns.get(), 1);
            assert_eq!((gates[1].checks.get(), gates[1].calls.get()), (0, 0));

            gates[0].blocked.set(false);
            gates[0].changed.notify();
            let (res, ready) = join(second, ready).await;
            res.unwrap();
            ready.unwrap();
            assert!(releases.next().unwrap().send(()).is_err());
            assert_eq!((gates[0].calls.get(), gates[1].calls.get()), (2, 0));
            assert_eq!(gates[1].checks.get(), 0);
            assert!(router.readiness.unknown.borrow().is_empty());
            srv.shutdown().await;
            assert_eq!((gates[0].shutdowns.get(), gates[1].shutdowns.get()), (1, 1));
            assert!(router.readiness.unknown.borrow().is_empty());
        }
    }
}
