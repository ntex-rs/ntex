use std::{cell::Cell, cell::RefCell, fmt, io, marker::PhantomData, mem, net, rc::Rc, sync::Arc};

use ntex_io::Io;
use ntex_service::{IntoService, Pipeline, Service, cfg::SharedCfg};
use ntex_util::{HashMap, future::BoxFuture};

use super::factory::{Created, NetFactory, ServerService};
use super::listeners::{ListenerCfg, Listeners};
use super::{ServerAppConfig, socket::Listener};
use crate::WorkerCtx;

/// Name, listeners and service factory of a configured endpoint.
pub(super) type NamedEndpoint<Cfg> = (String, Vec<ListenerCfg>, Box<dyn NetFactory<Cfg>>);

/// Listener and worker configuration used by [`ServerBuilder::configure`].
///
/// Listeners are registered by name, each name is a separate endpoint of the
/// server, see [`Endpoint`](crate::Endpoint). Each worker then runs the
/// [`on_worker_start`](Self::on_worker_start) callbacks, which attach a
/// service to each name through [`ServiceRuntime::service`].
///
/// [`ServerBuilder::configure`]: super::ServerBuilder::configure
#[derive(Debug)]
pub struct ServiceConfig<Cfg: ServerAppConfig>(pub(super) Rc<RefCell<ServiceConfigInner<Cfg>>>);

pub(super) struct ServiceConfigInner<Cfg: ServerAppConfig> {
    on_start_set: bool,
    on_start: Vec<Box<dyn OnWorkerStart<Cfg::State>>>,
    /// Listeners of each name, in registration order of the names.
    sockets: Vec<(String, Vec<ListenerCfg>)>,
    backlog: i32,
}

impl<Cfg: ServerAppConfig> fmt::Debug for ServiceConfigInner<Cfg> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServiceConfigInner")
            .field("backlog", &self.backlog)
            .field("sockets", &self.sockets)
            .finish()
    }
}

impl<Cfg: ServerAppConfig> ServiceConfigInner<Cfg> {
    fn add(&mut self, name: &str, listeners: impl IntoIterator<Item = ListenerCfg>) {
        // listeners registered under a name again are served by its endpoint
        if let Some((_, socks)) = self.sockets.iter_mut().find(|(n, _)| n == name) {
            socks.extend(listeners);
        } else {
            self.sockets
                .push((name.to_string(), listeners.into_iter().collect()));
        }
    }
}

impl<Cfg: ServerAppConfig> Clone for ServiceConfig<Cfg> {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl<Cfg: ServerAppConfig> ServiceConfig<Cfg> {
    pub(super) fn new(backlog: i32) -> Self {
        ServiceConfig(Rc::new(RefCell::new(ServiceConfigInner {
            backlog,
            sockets: Vec::new(),
            on_start_set: false,
            on_start: vec![on_worker_start(async |_| {
                not_configured();
                Ok(())
            })],
        })))
    }

    /// Binds TCP listeners under the specified name.
    ///
    /// A listener is created for every address resolved from `addr`, using
    /// the builder's backlog. Binding succeeds if at least one address binds.
    /// The service for `name` is attached later with
    /// [`ServiceRuntime::service`]. Listeners registered under the same name
    /// share its endpoint.
    pub fn bind(&self, name: impl AsRef<str>, addr: impl net::ToSocketAddrs) -> io::Result<&Self> {
        let mut inner = self.0.borrow_mut();
        // without a configuration of their own, the listeners use the service's
        let (_, listeners) = Listeners::new().bind(addr)?.create(inner.backlog)?;
        inner.add(name.as_ref(), listeners);
        Ok(self)
    }

    /// Registers an existing TCP listener under the specified name.
    ///
    /// The listener is switched to non-blocking mode. The service for `name`
    /// is attached later with [`ServiceRuntime::service`]. Listeners
    /// registered under the same name share its endpoint.
    pub fn listen(&self, name: impl AsRef<str>, lst: net::TcpListener) -> &Self {
        self.0
            .borrow_mut()
            .add(name.as_ref(), [(Listener::from_tcp(lst), None)]);
        self
    }

    /// Registers a set of listeners under the specified name.
    ///
    /// The listeners of the set are created now, using the builder's backlog,
    /// see [`ServerBuilder::listeners`](super::ServerBuilder::listeners). The
    /// service for `name` is attached later with [`ServiceRuntime::service`].
    /// Listeners registered under the same name share its endpoint.
    ///
    /// A listener uses its own I/O configuration, or the set's configuration if
    /// it has none, not the one passed to [`ServiceRuntime::service`].
    ///
    /// # Errors
    ///
    /// Returns an error if the set is empty or one of its listeners cannot be
    /// created. Nothing is registered then.
    pub fn listeners(&self, name: impl AsRef<str>, set: Listeners) -> io::Result<&Self> {
        let mut inner = self.0.borrow_mut();
        let (cfg, listeners) = set.create(inner.backlog)?;
        inner.add(
            name.as_ref(),
            listeners
                .into_iter()
                .map(|(lst, own)| (lst, Some(own.unwrap_or_else(|| cfg.clone())))),
        );
        Ok(self)
    }

    /// Registers an asynchronous worker configuration callback.
    ///
    /// The callbacks run on each worker thread, in registration order, when
    /// the worker creates the service of the first name, and they should
    /// attach a service to every registered name. They run again when the
    /// service of a name is re-created after its readiness check failed;
    /// then only that name's new service is used. An error fails the
    /// creation. Names left without a service are logged as errors, and
    /// their connections are dropped.
    pub fn on_worker_start<F>(&self, f: F) -> &Self
    where
        F: AsyncFnOnce(ServiceRuntime<Cfg::State>) -> io::Result<()> + Send + Clone + 'static,
    {
        let mut inner = self.0.borrow_mut();
        if !inner.on_start_set {
            inner.on_start.clear();
            inner.on_start_set = true;
        }
        inner.on_start.push(on_worker_start(f));
        self
    }

    /// Returns the endpoints of the registered names, in registration order,
    /// with their listeners and service factories.
    pub(super) fn into_endpoints(self) -> Vec<NamedEndpoint<Cfg>> {
        let mut inner = self.0.borrow_mut();
        let sockets = mem::take(&mut inner.sockets);
        let group = Group {
            id: Arc::new(()),
            names: sockets.iter().map(|(name, _)| name.clone()).collect(),
            on_start: mem::take(&mut inner.on_start),
        };
        sockets
            .into_iter()
            .enumerate()
            .map(|(idx, (name, listeners))| {
                let factory: Box<dyn NetFactory<Cfg>> = Box::new(ConfiguredName {
                    group: group.clo(),
                    idx,
                });
                (name, listeners, factory)
            })
            .collect()
    }
}

/// Per-worker runtime used to attach services to named listeners.
///
/// Passed to [`ServiceConfig::on_worker_start`] callbacks.
pub struct ServiceRuntime<Cfg>(Cfg, Rc<RefCell<ServiceRuntimeInner>>);

struct ServiceRuntimeInner {
    names: Arc<[String]>,
    /// Services by name index.
    services: Vec<Created>,
}

impl<Cfg> fmt::Debug for ServiceRuntime<Cfg> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.1.borrow();
        f.debug_struct("ServiceRuntime")
            .field("names", &inner.names)
            .finish()
    }
}

impl<Cfg: Clone + 'static> ServiceRuntime<Cfg> {
    fn new(st: Cfg, names: Arc<[String]>) -> Self {
        let services = names.iter().map(|_| None).collect();
        ServiceRuntime(
            st,
            Rc::new(RefCell::new(ServiceRuntimeInner { names, services })),
        )
    }

    /// Returns the application state passed to services.
    pub fn cfg(&self) -> &Cfg {
        &self.0
    }

    /// Attaches a service to the listeners registered under `name`.
    ///
    /// The name must be registered during the configuration stage with
    /// [`ServiceConfig::bind`], [`ServiceConfig::listen`] or
    /// [`ServiceConfig::listeners`]. `cfg` is the I/O configuration for
    /// connections accepted by the listeners registered with
    /// [`ServiceConfig::bind`] and [`ServiceConfig::listen`]; the listeners of
    /// a [`Listeners`] set use their own or the set's configuration. Attaching
    /// a service to the same name again replaces the previous one.
    ///
    /// # Panics
    ///
    /// Panics if no listener is registered under `name`.
    pub fn service<S>(
        &self,
        name: &str,
        cfg: impl Into<SharedCfg>,
        svc: impl IntoService<S, Cfg, Io>,
    ) -> &Self
    where
        S: Service<Cfg, Io> + 'static,
    {
        let shared = cfg.into();
        let mut inner = self.1.borrow_mut();
        let Some(idx) = inner.names.iter().position(|n| n == name) else {
            panic!("Unknown service: {name:?}");
        };
        let pipeline = Pipeline::new(
            self.0.clone(),
            svc.into_service().map(|_| ()).map_err(|_| ()),
        );
        inner.services[idx] = Some((Box::new(ServerService { pipeline }), shared));
        self
    }

    /// Returns a runtime that passes `st` as the state to services.
    ///
    /// Services registered through the returned runtime share the same
    /// listeners as this runtime.
    pub fn map_cfg<T>(&self, st: T) -> ServiceRuntime<T>
    where
        T: Clone + 'static,
    {
        ServiceRuntime(st, self.1.clone())
    }
}

/// The names of a [`ServiceConfig`] and their worker start callbacks.
struct Group<St> {
    /// Identifies the group's services on a worker.
    id: Arc<()>,
    names: Arc<[String]>,
    on_start: Vec<Box<dyn OnWorkerStart<St>>>,
}

impl<St: Clone + 'static> Group<St> {
    fn clo(&self) -> Self {
        Group {
            id: self.id.clone(),
            names: self.names.clone(),
            on_start: self.on_start.iter().map(|cb| cb.clo()).collect(),
        }
    }

    /// Runs the callbacks, returns the services by name index.
    fn run(&self, st: St) -> BoxFuture<'static, io::Result<Vec<Created>>> {
        let rt = ServiceRuntime::new(st.clone(), self.names.clone());
        let on_start: Vec<_> = self
            .on_start
            .iter()
            .map(|cb| cb.run(ServiceRuntime(st.clone(), rt.1.clone())))
            .collect();

        Box::pin(async move {
            for fut in on_start {
                fut.await?;
            }
            Ok(mem::take(&mut rt.1.borrow_mut().services))
        })
    }
}

/// Services of a group created on a worker.
#[derive(Default)]
struct GroupServices {
    /// The callbacks have run on the worker.
    created: Cell<bool>,
    /// Services not taken by their endpoints yet, by name index.
    services: RefCell<HashMap<usize, Created>>,
}

/// Factory of the endpoint of a name registered on a [`ServiceConfig`].
///
/// The first endpoint of the group created on a worker runs the callbacks
/// and leaves the services of the other names to their endpoints.
struct ConfiguredName<Cfg: ServerAppConfig> {
    group: Group<Cfg::State>,
    /// Index of the name in the group.
    idx: usize,
}

impl<Cfg: ServerAppConfig> NetFactory<Cfg> for ConfiguredName<Cfg> {
    fn clo(&self) -> Box<dyn NetFactory<Cfg>> {
        Box::new(ConfiguredName {
            group: self.group.clo(),
            idx: self.idx,
        })
    }

    fn create(&self, st: Cfg::State, wrk: &WorkerCtx) -> BoxFuture<'static, io::Result<Created>> {
        let cache = wrk.shared(Arc::as_ptr(&self.group.id) as usize, GroupServices::default);
        let idx = self.idx;
        if let Some(svc) = cache.services.borrow_mut().remove(&idx) {
            return Box::pin(async move { Ok(svc) });
        }

        // the first service of the group on the worker, or a re-created one
        let names = self.group.names.clone();
        let run = self.group.run(st);
        Box::pin(async move {
            let services = run.await?;
            let first = !cache.created.replace(true);
            let mut svc = None;
            for (n, item) in services.into_iter().enumerate() {
                if first && item.is_none() {
                    log::error!("Service {:?} is not configured", names[n]);
                }
                if n == idx {
                    svc = item;
                } else if first {
                    cache.services.borrow_mut().insert(n, item);
                }
            }
            Ok(svc)
        })
    }
}

fn not_configured() {
    log::error!("Service is not configured");
}

trait OnWorkerStart<Cfg>: Send {
    fn clo(&self) -> Box<dyn OnWorkerStart<Cfg>>;

    fn run(&self, rt: ServiceRuntime<Cfg>) -> BoxFuture<'static, io::Result<()>>;
}

struct OnWorkerStartImpl<F, Cfg> {
    f: F,
    st: PhantomData<fn() -> Cfg>,
}

fn on_worker_start<F, Cfg>(f: F) -> Box<dyn OnWorkerStart<Cfg> + Send>
where
    F: AsyncFnOnce(ServiceRuntime<Cfg>) -> io::Result<()> + Send + Clone + 'static,
    Cfg: 'static,
{
    Box::new(OnWorkerStartImpl { f, st: PhantomData })
}

impl<F, Cfg> OnWorkerStart<Cfg> for OnWorkerStartImpl<F, Cfg>
where
    F: AsyncFnOnce(ServiceRuntime<Cfg>) -> io::Result<()> + Send + Clone + 'static,
    Cfg: 'static,
{
    fn clo(&self) -> Box<dyn OnWorkerStart<Cfg>> {
        Box::new(Self {
            f: self.f.clone(),
            st: PhantomData,
        })
    }

    fn run(&self, rt: ServiceRuntime<Cfg>) -> BoxFuture<'static, io::Result<()>> {
        let f = self.f.clone();
        Box::pin(async move { (f)(rt).await })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::NoConfig;

    /// STATEMENT: Listeners registered under a name again are added to the
    /// name's endpoint.
    ///
    /// HOW:
    /// - Register listeners under "a", "b" and "a" again.
    /// - Check the endpoints are "a" with two listeners and "b" with one, in
    ///   registration order.
    #[test]
    fn repeated_name_is_one_endpoint() {
        let config = ServiceConfig::<NoConfig>::new(64);
        for name in ["a", "b", "a"] {
            config.listen(name, net::TcpListener::bind("127.0.0.1:0").unwrap());
        }
        let endpoints: Vec<_> = config
            .into_endpoints()
            .into_iter()
            .map(|(name, listeners, _)| (name, listeners.len()))
            .collect();
        assert_eq!(endpoints, [("a".to_owned(), 2), ("b".to_owned(), 1)]);
    }

    /// STATEMENT: Attaching a service to a name without a registered
    /// listener panics with the name.
    ///
    /// HOW:
    /// - Create a worker runtime without listeners and attach a service to
    ///   `missing`.
    #[test]
    #[should_panic(expected = "Unknown service: \"missing\"")]
    fn service_unknown_name_panics() {
        let rt = ServiceRuntime::new((), Arc::from([]));
        rt.service(
            "missing",
            SharedCfg::default(),
            ntex_service::fn_service(async |_: Io| Ok::<_, ()>(())),
        );
    }
}
