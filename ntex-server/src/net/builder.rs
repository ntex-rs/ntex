use std::{fmt, io, mem, net, sync::Arc};

use ntex_io::Io;
use ntex_rt::System;
use ntex_service::{IntoService, Service, cfg::SharedCfg};
use ntex_util::time::Millis;
use socket2::{Domain, SockAddr, Socket, Type};

use crate::{
    Affinity, Endpoint, LoadBalancing, NoConfig, Server, ServerAppConfig, ServerPool, affinity,
};

use super::accept::{AcceptLoop, replicate};
use super::config::ServiceConfig;
use super::factory::{self, NetFactory};
use super::listeners::{ListenerCfg, Listeners};
use super::reuseport::{Reuseport, Sockets};
use super::service::{NetEndpoint, NetShared};
use super::socket::Listener;

/// Builder for a network server.
///
/// Register listeners and their service factories, configure the worker pool,
/// and call [`run`](Self::run) to start the server.
pub struct ServerBuilder<Cfg = NoConfig> {
    name: String,
    backlog: i32,
    state: Cfg,
    endpoints: Vec<EndpointDef<Cfg>>,
    accept: AcceptLoop,
    acceptors: usize,
    max_conns: usize,
    pool: ServerPool,
}

/// An endpoint registered on the builder.
enum EndpointDef<Cfg> {
    /// Listeners served by one service.
    Net {
        name: String,
        listeners: Vec<ListenerCfg>,
        factory: Box<dyn NetFactory<Cfg>>,
    },
    /// An endpoint registered with [`ServerBuilder::endpoint`], the closure
    /// registers it with the worker pool and returns its index.
    External {
        name: String,
        register: Box<dyn FnOnce(&mut ServerPool) -> usize + Send>,
    },
}

impl<Cfg> fmt::Debug for EndpointDef<Cfg> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            EndpointDef::Net {
                name, listeners, ..
            } => f.debug_tuple("Net").field(name).field(listeners).finish(),
            EndpointDef::External { name, .. } => f.debug_tuple("External").field(name).finish(),
        }
    }
}

impl Default for ServerBuilder {
    fn default() -> Self {
        Self::new(NoConfig)
    }
}

impl<Cfg> ServerBuilder<Cfg>
where
    Cfg: ServerAppConfig,
{
    #[must_use]
    /// Creates a server builder with the specified application configuration.
    pub fn new(cfg: Cfg) -> ServerBuilder<Cfg> {
        let sys = System::current();
        let mut accept = AcceptLoop::default();
        accept.name(sys.name());
        if sys.testing() {
            accept.testing();
        }

        ServerBuilder {
            accept,
            acceptors: 1,
            max_conns: super::DEFAULT_MAX_CONNS,
            name: sys.name().to_string(),
            state: cfg,
            endpoints: Vec::new(),
            backlog: 2048,
            pool: ServerPool::default().name(sys.name()),
        }
    }

    #[must_use]
    /// Sets the server name.
    ///
    /// The name is also used for the accept and worker thread names. It
    /// defaults to the current system name.
    pub fn name<T: AsRef<str>>(mut self, name: T) -> Self {
        self.name = name.as_ref().to_string();
        self.accept.name(self.name.as_str());
        self.pool = self.pool.name(self.name.as_str());
        self
    }

    #[must_use]
    /// Sets the number of worker threads to start.
    ///
    /// By default, the server uses one worker per logical CPU the process may
    /// use, see [`cpu_count()`](crate::cpu_count).
    ///
    /// # Panics
    ///
    /// Panics if `num` is zero.
    pub fn workers(mut self, num: usize) -> Self {
        self.pool = self.pool.workers(num);
        self
    }

    #[must_use]
    /// Sets the maximum number of pending connections.
    ///
    /// This refers to the number of clients that can be waiting to be served.
    /// Exceeding this number results in the client getting an error when
    /// attempting to connect. It should only affect servers under significant
    /// load.
    ///
    /// Generally set in the 64-2048 range. Default value is 2048.
    ///
    /// It applies to listeners created by later [`bind`](Self::bind) and
    /// [`configure`](Self::configure) calls, and on Windows also to Unix
    /// domain sockets created by later [`bind_uds`](Self::bind_uds) calls. It
    /// does not affect listeners passed to [`listen`](Self::listen) or
    /// `listen_uds`.
    pub fn backlog(mut self, num: i32) -> Self {
        self.backlog = num;
        self.accept.backlog(num);
        self
    }

    #[must_use]
    /// Sets the number of accept threads.
    ///
    /// Each accept thread has its own `SO_REUSEPORT` copy of every TCP
    /// listener, and the kernel spreads incoming connections between them.
    /// This raises the connection rate the server can accept. Listeners
    /// passed to [`listen`](Self::listen) get `SO_REUSEPORT` enabled as well.
    /// Copies use the [`backlog`](Self::backlog) value. Unix domain listeners
    /// are served by a single accept thread.
    ///
    /// Multiple accept threads are supported on Linux and Android. On other
    /// platforms, a single thread is used.
    ///
    /// By default, the server uses a single accept thread. One thread is
    /// usually enough, add more only if the accept thread is saturated.
    pub fn acceptors(mut self, num: usize) -> Self {
        self.acceptors = num;
        self
    }

    #[must_use]
    /// Sets the maximum per-worker number of concurrent connections.
    ///
    /// A worker stops taking new connections while it is at this limit. When
    /// no worker can take a connection, the listeners stop accepting.
    ///
    /// The limit belongs to this server: each of its workers counts only
    /// connections for this server, and other servers in the process are not
    /// affected. Endpoints registered with [`endpoint`](Self::endpoint) are
    /// not limited: their items are not counted, and a worker at the limit
    /// still takes them.
    ///
    /// The default is 25,600 connections per worker.
    pub fn max_connections(mut self, num: usize) -> Self {
        self.max_conns = num;
        self
    }

    #[must_use]
    /// Stops the current ntex runtime after the server has stopped.
    ///
    /// By default, "stop runtime" is disabled.
    pub fn stop_runtime(mut self) -> Self {
        self.pool = self.pool.stop_runtime();
        self
    }

    #[must_use]
    /// Stops the server when one of the workers fails.
    ///
    /// A worker fails when it panics or its service cannot be created. The
    /// stop is graceful only if [`graceful_shutdown`](Self::graceful_shutdown)
    /// is enabled. Without this option, a failed worker is restarted.
    ///
    /// By default, "stop on panic" is disabled.
    pub fn stop_on_panic(mut self) -> Self {
        self.pool = self.pool.stop_on_panic();
        self
    }

    #[must_use]
    /// Disables signal handling.
    ///
    /// By default, the server stops on SIGINT, SIGTERM, and SIGQUIT.
    pub fn disable_signals(mut self) -> Self {
        self.pool = self.pool.disable_signals();
        self
    }

    #[must_use]
    /// Sets the CPU affinity of worker threads.
    ///
    /// See [`ServerPool::affinity`].
    pub fn affinity(mut self, affinity: Affinity) -> Self {
        self.pool = self.pool.affinity(affinity);
        self
    }

    #[must_use]
    /// Sets how new connections are distributed between workers.
    ///
    /// See [`ServerPool::load_balancing`].
    pub fn load_balancing(mut self, balancing: LoadBalancing) -> Self {
        self.pool = self.pool.load_balancing(balancing);
        self
    }

    #[must_use]
    /// Enables graceful shutdown on SIGQUIT, fatal signals, and panics.
    ///
    /// When enabled, SIGQUIT, SIGSEGV, SIGABRT, application panics, and
    /// worker failures with "stop on panic" stop the server gracefully.
    /// SIGTERM always stops gracefully and SIGINT always stops immediately.
    /// SIGSEGV and SIGABRT require runtime fatal signal handling, application
    /// panics require runtime panic handling.
    ///
    /// By default, these events stop the server immediately.
    pub fn graceful_shutdown(mut self) -> Self {
        self.pool = self.pool.graceful_shutdown();
        self
    }

    #[must_use]
    /// Timeout for graceful worker shutdown.
    ///
    /// After receiving a stop signal, workers have this much time to finish
    /// serving requests. Workers that are still alive after the timeout are
    /// forcefully dropped.
    ///
    /// This bounds the worker as a whole, not an individual connection. Each
    /// connection is bound separately by `IoConfig::set_shutdown_timeout`, so
    /// this value should leave room for the connections a worker is still
    /// draining to shut down themselves.
    ///
    /// By default, the timeout is set to 30 seconds.
    pub fn graceful_shutdown_timeout<T: Into<Millis>>(mut self, timeout: T) -> Self {
        self.pool = self.pool.graceful_shutdown_timeout(timeout);
        self
    }

    /// Runs asynchronous configuration as part of the server building
    /// process.
    ///
    /// Listeners registered on the [`ServiceConfig`] are added to the server,
    /// one endpoint per name. Services for them are attached per worker in
    /// [`ServiceConfig::on_worker_start`]. This is useful for moving parts of
    /// the configuration to a different module or library.
    pub async fn configure<F>(mut self, f: F) -> io::Result<Self>
    where
        F: AsyncFnOnce(ServiceConfig<Cfg>) -> io::Result<()>,
    {
        let cfg = ServiceConfig::new(self.backlog);

        f(cfg.clone()).await?;

        for (name, listeners, factory) in cfg.into_endpoints() {
            self.endpoints.push(EndpointDef::Net {
                name,
                listeners,
                factory,
            });
        }

        Ok(self)
    }

    /// Binds TCP listeners and registers a service factory.
    ///
    /// A listener is created for every address resolved from `addr`. Binding
    /// succeeds if at least one of them binds; addresses that fail to bind
    /// are skipped. The listeners are one endpoint of the server, see
    /// [`Endpoint`](crate::Endpoint). Use [`listeners`](Self::listeners) to
    /// serve more listeners with the same service.
    ///
    /// `cfg` is the I/O configuration for accepted connections. `factory` is
    /// called once per worker with that worker's application state and
    /// returns the connection service.
    pub fn bind<F, S, I>(
        self,
        name: impl AsRef<str>,
        addr: impl net::ToSocketAddrs,
        cfg: impl Into<SharedCfg>,
        factory: F,
    ) -> io::Result<Self>
    where
        F: AsyncFn(&Cfg::State) -> I + Send + Clone + 'static,
        S: Service<Cfg::State, Io> + 'static,
        I: IntoService<S, Cfg::State, Io> + 'static,
    {
        self.listeners(name, Listeners::with_cfg(cfg).bind(addr)?, factory)
    }

    #[cfg(any(unix, windows))]
    /// Binds a Unix domain socket and registers a service factory.
    ///
    /// Any existing file at `addr` is removed before binding. The socket file
    /// is removed again when the server stops. See [`bind`](Self::bind) for
    /// `cfg` and `factory`.
    ///
    /// On Windows, Unix domain sockets need Windows 10 1803 or later and the
    /// neon runtime. With another runtime, this fails with
    /// [`io::ErrorKind::Unsupported`] before `addr` is touched. See
    /// [`Listeners::bind_uds`] for the other Windows limits.
    pub fn bind_uds<F, I, S>(
        self,
        name: impl AsRef<str>,
        addr: impl AsRef<std::path::Path>,
        cfg: impl Into<SharedCfg>,
        factory: F,
    ) -> io::Result<Self>
    where
        F: AsyncFn(&Cfg::State) -> I + Send + Clone + 'static,
        I: IntoService<S, Cfg::State, Io> + 'static,
        S: Service<Cfg::State, Io> + 'static,
    {
        self.listeners(name, Listeners::with_cfg(cfg).bind_uds(addr), factory)
    }

    #[cfg(unix)]
    /// Registers a service factory for an existing Unix domain listener.
    ///
    /// This is useful for socket activation, including listeners acquired
    /// through systemd. The listener is switched to non-blocking mode. See
    /// [`bind`](Self::bind) for `cfg` and `factory`.
    pub fn listen_uds<F, I, S>(
        self,
        name: impl AsRef<str>,
        lst: std::os::unix::net::UnixListener,
        cfg: impl Into<SharedCfg>,
        factory: F,
    ) -> io::Result<Self>
    where
        F: AsyncFn(&Cfg::State) -> I + Send + Clone + 'static,
        I: IntoService<S, Cfg::State, Io> + 'static,
        S: Service<Cfg::State, Io> + 'static,
    {
        self.listeners(name, Listeners::with_cfg(cfg).listen_uds(lst), factory)
    }

    /// Registers a service factory for an existing TCP listener.
    ///
    /// The listener is switched to non-blocking mode. See
    /// [`bind`](Self::bind) for `cfg` and `factory`.
    pub fn listen<F, S, I>(
        self,
        name: impl AsRef<str>,
        lst: net::TcpListener,
        cfg: impl Into<SharedCfg>,
        factory: F,
    ) -> io::Result<Self>
    where
        F: AsyncFn(&Cfg::State) -> I + Send + Clone + 'static,
        S: Service<Cfg::State, Io> + 'static,
        I: IntoService<S, Cfg::State, Io> + 'static,
    {
        self.listeners(name, Listeners::with_cfg(cfg).listen(lst), factory)
    }

    /// Registers a service factory for a set of listeners.
    ///
    /// The listeners of the set are created now, in the order they were
    /// added, with the builder's [`backlog`](Self::backlog). They are one
    /// endpoint of the server: each worker serves all of them with one
    /// service, see [`Listeners`]. Each listener's connections use its I/O
    /// configuration from the set. See [`bind`](Self::bind) for `factory`.
    ///
    /// # Errors
    ///
    /// Returns an error if the set is empty or one of its listeners cannot be
    /// created. Nothing is registered then: the set's listeners are closed,
    /// and the socket files created for it are removed.
    pub fn listeners<F, S, I>(
        mut self,
        name: impl AsRef<str>,
        set: Listeners,
        factory: F,
    ) -> io::Result<Self>
    where
        F: AsyncFn(&Cfg::State) -> I + Send + Clone + 'static,
        S: Service<Cfg::State, Io> + 'static,
        I: IntoService<S, Cfg::State, Io> + 'static,
    {
        let (cfg, listeners) = set.create(self.backlog)?;
        self.endpoints.push(EndpointDef::Net {
            name: name.as_ref().to_string(),
            listeners,
            factory: factory::create_factory_service(cfg, factory),
        });
        Ok(self)
    }

    #[must_use]
    /// Registers an endpoint that is served by the server's workers.
    ///
    /// Use it for items that do not come from the server's listeners, e.g.
    /// UDP datagrams or jobs. The endpoint shares the workers, load
    /// balancing, pause, and shutdown of the server, see [`Endpoint`]. Its
    /// handle is passed to [`Endpoint::start`] once the server has started.
    ///
    /// The endpoint does not get the application state, and its items are
    /// neither counted nor held back by
    /// [`max_connections`](Self::max_connections). Endpoints
    /// are registered in the order of the builder calls that add them,
    /// including [`bind`](Self::bind), [`listen`](Self::listen), and
    /// [`configure`](Self::configure).
    ///
    /// # Examples
    ///
    /// ```rust,no_run
    /// use std::{io, thread, time::Duration};
    ///
    /// use ntex::server::{Endpoint, EndpointHandle, WorkerCtx};
    /// use ntex::{Ctx, Service, SharedCfg, fn_service, io::Io};
    ///
    /// /// Ticks once a second, the ticks are served by the server's workers.
    /// #[derive(Clone)]
    /// struct Ticks;
    ///
    /// struct Tick;
    ///
    /// impl Service<(), u64> for Tick {
    ///     type Res = ();
    ///     type Error = ();
    ///
    ///     async fn call(&self, tick: u64, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
    ///         println!("tick {tick}");
    ///         Ok(())
    ///     }
    /// }
    ///
    /// impl Endpoint for Ticks {
    ///     type Item = u64;
    ///     type Service = Tick;
    ///
    ///     async fn create(&self, _: &WorkerCtx) -> io::Result<Tick> {
    ///         Ok(Tick)
    ///     }
    ///
    ///     fn start(&self, handle: EndpointHandle<u64>) {
    ///         thread::spawn(move || {
    ///             for tick in 0.. {
    ///                 // a tick is dropped while no worker is ready for it
    ///                 let _ = handle.process(tick);
    ///                 thread::sleep(Duration::from_secs(1));
    ///             }
    ///         });
    ///     }
    /// }
    ///
    /// #[ntex::main]
    /// async fn main() -> io::Result<()> {
    ///     ntex::server::build()
    ///         .bind("hello", "127.0.0.1:8080", SharedCfg::default(), async |_| {
    ///             fn_service(async |_: Io| Ok::<_, ()>(()))
    ///         })?
    ///         .endpoint(Ticks)
    ///         .run()
    ///         .await
    /// }
    /// ```
    pub fn endpoint<E: Endpoint>(mut self, endpoint: E) -> Self {
        self.endpoints.push(EndpointDef::External {
            name: endpoint.name().to_string(),
            register: Box::new(move |pool| pool.endpoint(endpoint).id()),
        });
        self
    }

    /// Starts processing incoming connections and returns a server controller.
    ///
    /// # Panics
    ///
    /// Panics if no listener or endpoint has been registered.
    pub fn run(mut self) -> Server {
        assert!(
            !self.endpoints.is_empty(),
            "Server should have at least one bound socket or endpoint"
        );
        self.accept.acceptors(self.acceptors);

        let use_reuseport = self.pool.balancing == LoadBalancing::Reuseport && {
            let supported = cfg!(any(target_os = "linux", target_os = "android"))
                && ntex_net::is_tcp_listener_supported();
            if !supported {
                log::warn!("Reuseport load balancing is not supported, using an accept thread");
            }
            supported
        };

        // listeners are numbered across endpoints, endpoints follow the
        // pool's endpoints registered before
        let base = self.pool.endpoints.len();
        let workers = self.pool.num;
        let mut names = Vec::new();
        // own configuration of each listener, by listener index
        let mut cfgs = Vec::new();
        let mut slots: Vec<Sockets> = (0..workers).map(|_| Vec::new()).collect();
        let mut accept_socks = Vec::new();
        for (pos, def) in self.endpoints.iter_mut().enumerate() {
            let EndpointDef::Net {
                name, listeners, ..
            } = def
            else {
                continue;
            };
            let ep = base + pos;
            for (lst, cfg) in mem::take(listeners) {
                let idx = names.len();
                log::info!("Starting \"{name}\" service on {lst}");
                names.push((name.clone(), lst.local_addr().to_string(), ep));
                cfgs.push((ep, cfg));
                if use_reuseport && let Listener::Tcp(_) = lst {
                    let copies = replicate(&lst, workers - 1, self.backlog);
                    if copies.len() == workers - 1
                        && let Listener::Tcp(lst) = lst
                    {
                        slots[0].push((idx, ep, lst));
                        for (n, copy) in copies.into_iter().enumerate() {
                            match copy {
                                Listener::Tcp(copy) => slots[n + 1].push((idx, ep, copy)),
                                // replicate() creates tcp listeners only
                                #[cfg(any(unix, windows))]
                                Listener::Uds { .. } => {}
                            }
                        }
                        continue;
                    }
                    log::warn!("Cannot replicate {lst}, using an accept thread");
                }
                accept_socks.push((idx, ep, lst));
            }
        }
        let plan = affinity::plan(self.pool.affinity);
        let reuseport = (use_reuseport && slots.iter().any(|s| !s.is_empty()))
            .then(|| Arc::new(Reuseport::new(slots, &plan)));

        let shared = Arc::new(NetShared::new(
            self.state,
            self.accept.notify(),
            self.max_conns,
            reuseport.clone(),
            cfgs,
        ));
        let mut first = true;
        for (pos, def) in self.endpoints.into_iter().enumerate() {
            let id = base + pos;
            match def {
                EndpointDef::Net { name, factory, .. } => {
                    let ep = NetEndpoint::new(shared.clone(), id, first, &name, factory);
                    first = false;
                    let handle = self.pool.endpoint(ep);
                    debug_assert_eq!(handle.id(), id);
                }
                EndpointDef::External { register, .. } => {
                    let ep = register(&mut self.pool);
                    debug_assert_eq!(ep, id);
                }
            }
        }
        let svc = self.pool.start_with_plan(&plan);

        svc.metrics_ref().listeners(names);
        if let Some(rp) = reuseport
            && let Some(metrics) = svc.metrics_ref().accept_slot()
        {
            rp.set_metrics(metrics);
        }
        if !accept_socks.is_empty() {
            self.accept.start_with(accept_socks, svc.server_ref());
        }

        svc
    }
}

impl<Cfg> fmt::Debug for ServerBuilder<Cfg> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerBuilder")
            .field("name", &self.name)
            .field("backlog", &self.backlog)
            .field("endpoints", &self.endpoints)
            .field("accept", &self.accept)
            .field("acceptors", &self.acceptors)
            .field("max_conns", &self.max_conns)
            .field("pool", &self.pool)
            .finish()
    }
}

/// Binds TCP listeners for every address resolved from `addr`.
///
/// Succeeds if at least one address binds and returns only the listeners that
/// bound. Otherwise, returns the last bind error.
pub fn bind_addr<S: net::ToSocketAddrs>(
    addr: S,
    backlog: i32,
) -> io::Result<Vec<net::TcpListener>> {
    let mut err = None;
    let mut succ = false;
    let mut sockets = Vec::new();
    for addr in addr.to_socket_addrs()? {
        match create_tcp_listener(addr, backlog) {
            Ok(lst) => {
                succ = true;
                sockets.push(lst);
            }
            Err(e) => err = Some(e),
        }
    }

    if succ {
        Ok(sockets)
    } else if let Some(e) = err.take() {
        Err(e)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "Cannot bind to address.",
        ))
    }
}

/// Creates and binds a TCP listener with the specified listen backlog.
///
/// On Windows, a backlog above 200 is requested with `SOMAXCONN_HINT`, which
/// caps it at 65535.
pub fn create_tcp_listener(addr: net::SocketAddr, backlog: i32) -> io::Result<net::TcpListener> {
    let builder = match addr {
        net::SocketAddr::V4(_) => Socket::new(Domain::IPV4, Type::STREAM, None)?,
        net::SocketAddr::V6(_) => Socket::new(Domain::IPV6, Type::STREAM, None)?,
    };

    // On Windows, this allows rebinding sockets which are actively in use,
    // which allows “socket hijacking”, so we explicitly don't set it here.
    // https://docs.microsoft.com/en-us/windows/win32/winsock/using-so-reuseaddr-and-so-exclusiveaddruse
    #[cfg(not(windows))]
    builder.set_reuse_address(true)?;

    builder.bind(&SockAddr::from(addr))?;
    #[cfg(windows)]
    let backlog = listen_backlog(backlog);
    builder.listen(backlog)?;
    Ok(net::TcpListener::from(builder))
}

/// Returns the `listen` argument for a backlog of `backlog` connections.
///
/// Windows silently limits a plain backlog to 200, for TCP and Unix domain
/// sockets alike. A larger one must be requested with `SOMAXCONN_HINT(n)`,
/// which is `-n`.
#[cfg(windows)]
pub(super) fn listen_backlog(backlog: i32) -> i32 {
    if backlog > 200 { -backlog } else { backlog }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: `bind_addr` fails when there are no addresses.
    ///
    /// HOW:
    /// - Call it with an empty address list.
    /// - Expect an error.
    #[test]
    fn test_bind_addr() {
        let addrs: Vec<net::SocketAddr> = Vec::new();
        assert!(bind_addr(&addrs[..], 10).is_err());
    }

    /// STATEMENT: `ServerBuilder` debug output names the type.
    ///
    /// HOW:
    /// - Format a default builder.
    /// - Expect `ServerBuilder` in the output.
    #[ntex::test]
    async fn test_debug() {
        let builder = ServerBuilder::default();
        assert!(format!("{builder:?}").contains("ServerBuilder"));
    }

    /// STATEMENT: The listeners of a multi-address bind are one endpoint of the
    /// server, numbered after the listeners of earlier endpoints.
    ///
    /// HOW:
    /// - Listen on "first", then bind "multi" to two loopback addresses, each
    ///   with a service that counts its connections.
    /// - Check the builder has two endpoints, the second with both listeners.
    /// - Run the server and check the endpoint metrics name "first" and
    ///   "multi", the listener metrics name "first", "multi", "multi" with
    ///   endpoints 0, 1, 1, and the worker has one entry per endpoint.
    /// - Connect to every listener and check "first" serves one connection and
    ///   "multi" two, and the worker counts the items of each endpoint.
    #[ntex::test]
    async fn test_bind_addresses_are_one_endpoint() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::ServerStatus;
        use ntex_service::fn_service;

        let first = Arc::new(AtomicUsize::new(0));
        let multi = Arc::new(AtomicUsize::new(0));
        let (first2, multi2) = (first.clone(), multi.clone());
        let addrs = ["127.0.0.1:0".parse::<net::SocketAddr>().unwrap(); 2];
        let builder = ServerBuilder::default()
            .workers(1)
            .disable_signals()
            .listen(
                "first",
                net::TcpListener::bind("127.0.0.1:0").unwrap(),
                SharedCfg::default(),
                async move |&()| {
                    let count = first2.clone();
                    fn_service(move |_: Io| {
                        count.fetch_add(1, Ordering::SeqCst);
                        std::future::ready(Ok::<_, ()>(()))
                    })
                },
            )
            .unwrap()
            .bind(
                "multi",
                &addrs[..],
                SharedCfg::default(),
                async move |&()| {
                    let count = multi2.clone();
                    fn_service(move |_: Io| {
                        count.fetch_add(1, Ordering::SeqCst);
                        std::future::ready(Ok::<_, ()>(()))
                    })
                },
            )
            .unwrap();
        let listeners: Vec<_> = builder
            .endpoints
            .iter()
            .map(|ep| match ep {
                EndpointDef::Net { listeners, .. } => listeners.len(),
                EndpointDef::External { .. } => 0,
            })
            .collect();
        assert_eq!(listeners, [1, 2]);

        let srv = builder.run();
        ntex_util::time::timeout(Millis(3000), async {
            while srv.status() != ServerStatus::Ready {
                srv.status_changed().await;
            }
        })
        .await
        .unwrap();
        let metrics = srv.metrics();
        let names: Vec<_> = metrics
            .endpoints
            .iter()
            .map(|ep| ep.name.as_str())
            .collect();
        assert_eq!(names, ["first", "multi"]);
        let names: Vec<_> = metrics
            .listeners
            .iter()
            .map(|l| (l.name.as_str(), l.endpoint))
            .collect();
        assert_eq!(names, [("first", 0), ("multi", 1), ("multi", 1)]);
        assert_eq!(metrics.workers[0].endpoints.len(), 2);

        let _conns: Vec<_> = metrics
            .listeners
            .iter()
            .map(|l| net::TcpStream::connect(&l.addr).unwrap())
            .collect();
        ntex_util::time::timeout(Millis(3000), async {
            while first.load(Ordering::SeqCst) < 1 || multi.load(Ordering::SeqCst) < 2 {
                ntex_util::time::sleep(Millis(10)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(first.load(Ordering::SeqCst), 1);
        assert_eq!(multi.load(Ordering::SeqCst), 2);
        let items: Vec<_> = srv.metrics().workers[0]
            .endpoints
            .iter()
            .map(|ep| ep.items)
            .collect();
        assert_eq!(items, [1, 2]);
        srv.stop(false).await;
    }

    /// STATEMENT: A wakeup of a paused accept loop does not re-register its
    /// listeners, so connections stay in the listen backlog until resume.
    ///
    /// HOW:
    /// - Start a server, wait until it is ready, and pause it.
    /// - Wake the paused accept loop with `AcceptorCommand::Timer`.
    /// - Connect a client and check that the listener metrics count no
    ///   accepted connection after 200ms.
    /// - Resume the server and check that the connection is accepted.
    #[ntex::test]
    async fn test_paused_wakeup_does_not_accept() {
        use crate::ServerStatus;
        use crate::net::AcceptorCommand;
        use ntex_service::{cfg::SharedCfg, fn_service};

        let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = lst.local_addr().unwrap();
        let builder = ServerBuilder::default()
            .workers(1)
            .acceptors(1)
            .disable_signals()
            .listen("test", lst, SharedCfg::default(), async |&()| {
                fn_service(async |_: ntex_io::Io| Ok::<_, ()>(()))
            })
            .unwrap();
        let notify = builder.accept.notify();
        let srv = builder.run();
        ntex_util::time::timeout(Millis(3000), async {
            while srv.status() != ServerStatus::Ready {
                srv.status_changed().await;
            }
        })
        .await
        .unwrap();

        srv.pause().await;
        ntex_util::time::sleep(Millis(100)).await;
        notify.send(AcceptorCommand::Timer);
        ntex_util::time::sleep(Millis(100)).await;

        let _conn = net::TcpStream::connect(addr).unwrap();
        ntex_util::time::sleep(Millis(200)).await;
        assert_eq!(srv.metrics().listeners[0].accepted, 0);

        srv.resume().await;
        ntex_util::time::timeout(Millis(3000), async {
            while srv.metrics().listeners[0].accepted == 0 {
                ntex_util::time::sleep(Millis(10)).await;
            }
        })
        .await
        .unwrap();
        srv.stop(false).await;
    }
}
