use std::{io, marker::PhantomData, net, sync::Arc, sync::Mutex};

#[cfg(feature = "openssl")]
use tls_openssl::ssl::{AlpnError, SslAcceptor, SslAcceptorBuilder};
#[cfg(feature = "rustls")]
use tls_rustls::ServerConfig as RustlsServerConfig;

use crate::error::IntoFailure;
use crate::http::{self, Request, Response, ResponseError};
#[cfg(any(feature = "openssl", feature = "rustls", windows))]
use crate::io::{Filter, Io};
use crate::server::{
    Affinity, Listeners, LoadBalancing, NoConfig, Server, ServerAppConfig, ServerBuilder,
};
use crate::service::{IntoServiceFactory, Service, ServiceFactory, State, fn_service};
#[cfg(any(feature = "openssl", feature = "rustls", windows))]
use crate::tls::server::{Backend, TlsServerAcceptor, TlsServerConfig};
use crate::{SharedCfg, time::Seconds};

struct Config {
    host: Option<String>,
}

/// An HTTP Server.
///
/// Create new http server with application factory.
///
/// The plain HTTP listeners, added with [`bind`](Self::bind),
/// [`listen`](Self::listen), `bind_uds` and `listen_uds`, are one endpoint of
/// the server: each worker serves them with one application, and they share
/// its readiness. Each call of a TLS method, such as
/// [`bind_tls`](Self::bind_tls) or [`listen_tls`](Self::listen_tls),
/// adds an endpoint of its own. An endpoint is named
/// `ntex-web-{tag}` after the tag of its I/O configuration, or `ntex-web`
/// with the default configuration; the plain endpoint after the
/// configuration of its first listener.
///
/// ```rust,no_run
/// use ntex::web::{self, App, HttpResponse, HttpServer};
///
/// #[ntex::main]
/// async fn main() -> std::io::Result<()> {
///     HttpServer::new(
///         async |_| App::new()
///             .service(web::resource("/").to(async || { HttpResponse::Ok() })))
///         .bind("127.0.0.1:59090", ntex::SharedCfg::default())?
///         .run()
///         .await
/// }
/// ```
#[derive(derive_more::Debug)]
#[debug("HttpServer")]
pub struct HttpServer<Cfg, F, I, Sf>
where
    Cfg: ServerAppConfig,
    Cfg::State: Clone,
    F: AsyncFn(&Cfg::State) -> I + Send + Clone + 'static,
    I: IntoServiceFactory<Sf, Cfg::State, Request>,
    Sf: ServiceFactory<Cfg::State, Request>,
    Sf::Res: Into<Response>,
    Sf::Error: ResponseError,
    Sf::InitError: IntoFailure,
{
    factory: F,
    config: Arc<Mutex<Config>>,
    backlog: i32,
    /// Plain HTTP listeners and their endpoint name, registered by `run()`.
    plain: Option<(String, Listeners)>,
    builder: ServerBuilder<Cfg>,
    _t: PhantomData<Sf>,
}

impl<F, I, Sf> HttpServer<NoConfig, F, I, Sf>
where
    F: AsyncFn(&()) -> I + Send + Clone + 'static,
    I: IntoServiceFactory<Sf, (), Request>,
    Sf: ServiceFactory<(), Request> + 'static,
    Sf::Res: Into<Response>,
    Sf::Error: ResponseError,
    Sf::InitError: IntoFailure,
{
    #[must_use]
    /// Create new http server with application factory
    pub fn new(factory: F) -> Self {
        HttpServer {
            factory,
            config: Arc::new(Mutex::new(Config { host: None })),
            backlog: 1024,
            plain: None,
            builder: ServerBuilder::default(),
            _t: PhantomData,
        }
    }
}

impl<Cfg, F, I, Sf> HttpServer<Cfg, F, I, Sf>
where
    Cfg: ServerAppConfig,
    Cfg::State: Clone,
    F: AsyncFn(&Cfg::State) -> I + Send + Clone + 'static,
    I: IntoServiceFactory<Sf, Cfg::State, Request>,
    Sf: ServiceFactory<Cfg::State, Request> + 'static,
    Sf::Res: Into<Response>,
    Sf::Error: ResponseError,
    Sf::InitError: IntoFailure,
{
    #[must_use]
    /// Create new http server with application factory and state mapping
    pub fn with_config(cfg: Cfg, factory: F) -> Self
    where
        Cfg: ServerAppConfig,
    {
        HttpServer {
            factory,
            config: Arc::new(Mutex::new(Config { host: None })),
            backlog: 1024,
            plain: None,
            builder: ServerBuilder::new(cfg),
            _t: PhantomData,
        }
    }

    #[must_use]
    /// Set number of workers to start.
    ///
    /// By default http server uses number of available logical cpu as threads
    /// count.
    ///
    /// # Panics
    ///
    /// Panics if `num` is zero.
    pub fn workers(mut self, num: usize) -> Self {
        self.builder = self.builder.workers(num);
        self
    }

    #[must_use]
    /// Set the maximum number of pending connections.
    ///
    /// This refers to the number of clients that can be waiting to be served.
    /// Exceeding this number results in the client getting an error when
    /// attempting to connect. It should only affect servers under significant
    /// load.
    ///
    /// Generally set in the 64-2048 range. Default value is 1024.
    ///
    /// This method should be called before `bind()` and, on Windows,
    /// `bind_uds()` calls.
    pub fn backlog(mut self, backlog: i32) -> Self {
        self.backlog = backlog;
        self.builder = self.builder.backlog(backlog);
        self
    }

    #[must_use]
    /// Sets the number of accept threads.
    ///
    /// Each accept thread has its own `SO_REUSEPORT` copy of every TCP
    /// listener, and the kernel spreads incoming connections between them.
    /// This raises the connection rate the server can accept. Unix domain
    /// listeners are served by a single accept thread.
    ///
    /// Multiple accept threads are supported on Linux and Android. On other
    /// platforms, a single thread is used.
    ///
    /// By default, the server uses a single accept thread. One thread is
    /// usually enough, add more only if the accept thread is saturated.
    pub fn acceptors(mut self, num: usize) -> Self {
        self.builder = self.builder.acceptors(num);
        self
    }

    #[must_use]
    /// Sets the maximum per-worker number of concurrent connections.
    ///
    /// All socket listeners of this server stop accepting connections when
    /// every worker reaches this limit. The limit applies only to this server.
    ///
    /// By default max connections is set to a 25k.
    pub fn max_connections(mut self, num: usize) -> Self {
        self.builder = self.builder.max_connections(num);
        self
    }

    #[must_use]
    /// Sets the per-worker soft limit on concurrent TLS handshakes.
    ///
    /// This limit applies only to TLS acceptors (OpenSSL and rustls), which apply
    /// readiness backpressure when it is reached. Independent listener or service
    /// pipelines with cached readiness can still start handshakes and exceed the
    /// limit; it is not a strict admission limit. Plain TCP listeners are not
    /// affected.
    ///
    /// By default the limit is 256.
    pub fn max_tls_handshakes(self, num: usize) -> Self {
        ntex_tls::max_concurrent_ssl_accept(num);
        self
    }

    #[must_use]
    /// Set server host name.
    ///
    /// Host name is used by application router as a hostname for url generation.
    /// Check [`ConnectionInfo::host()`](crate::web::dev::ConnectionInfo::host)
    /// documentation for more information.
    ///
    /// By default host name is set to a "localhost:8080" value.
    pub fn server_hostname<T: AsRef<str>>(self, val: T) -> Self {
        self.config.lock().unwrap().host = Some(val.as_ref().to_owned());
        self
    }

    #[must_use]
    /// Stop ntex runtime when server get dropped.
    ///
    /// By default "stop runtime" is disabled.
    pub fn stop_runtime(mut self) -> Self {
        self.builder = self.builder.stop_runtime();
        self
    }

    #[must_use]
    /// Stops the server when one of the workers panics.
    ///
    /// By default, "stop on panic" is disabled.
    pub fn stop_on_panic(mut self) -> Self {
        self.builder = self.builder.stop_on_panic();
        self
    }

    #[must_use]
    /// Disable signal handling.
    ///
    /// By default, signal handling is enabled.
    pub fn disable_signals(mut self) -> Self {
        self.builder = self.builder.disable_signals();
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
    pub fn graceful_shutdown_timeout(mut self, sec: Seconds) -> Self {
        self.builder = self.builder.graceful_shutdown_timeout(sec);
        self
    }

    #[must_use]
    #[deprecated(
        since = "4.4.0",
        note = "affinity is enabled by default, use `affinity()` to change it"
    )]
    /// Does nothing, affinity is enabled by default.
    pub fn enable_affinity(self) -> Self {
        self
    }

    #[must_use]
    /// Sets the CPU affinity of worker threads.
    ///
    /// Workers are spread over physical cores first, see [`Affinity`].
    ///
    /// By default, [`Affinity::Soft`] is used on Windows and
    /// [`Affinity::Core`] on other platforms.
    pub fn affinity(mut self, affinity: Affinity) -> Self {
        self.builder = self.builder.affinity(affinity);
        self
    }

    #[must_use]
    /// Sets how new connections are distributed between workers.
    ///
    /// By default, [`LoadBalancing::IncomingCpu`] sends new connections to idle
    /// workers, which helps when connections are long-lived or their load is
    /// uneven, and prefers the worker on the CPU that receives a connection's
    /// network packets. [`LoadBalancing::RoundRobin`] sends them to the
    /// workers in turn. [`LoadBalancing::Reuseport`] lets each worker accept
    /// TCP connections on its own `SO_REUSEPORT` socket on Linux.
    pub fn load_balancing(mut self, balancing: LoadBalancing) -> Self {
        self.builder = self.builder.load_balancing(balancing);
        self
    }

    #[must_use]
    /// Graceful shutdown.
    ///
    /// When enabled, SIGQUIT, SIGSEGV, SIGABRT, and application panics stop the
    /// server gracefully. SIGTERM always stops the server gracefully, and SIGINT
    /// always stops it immediately. SIGSEGV and SIGABRT require runtime fatal
    /// signal handling, application panics require runtime panic handling.
    ///
    /// By default, these events stop the server immediately.
    pub fn graceful_shutdown(mut self) -> Self {
        self.builder = self.builder.graceful_shutdown();
        self
    }

    /// Use listener for accepting incoming connection requests
    ///
    /// `HttpServer` does not change any configuration for `TcpListener`,
    /// it needs to be configured before passing it to `listen()` method.
    ///
    /// The listener is served with the other plain HTTP listeners, see
    /// [`bind`](Self::bind).
    pub fn listen(self, lst: net::TcpListener, cfg: impl Into<SharedCfg>) -> io::Result<Self> {
        self.add_plain(cfg.into(), |set, cfg| Ok(set.listen_cfg(lst, cfg)))
    }

    /// Adds a listener with the I/O configuration `cfg` to the plain HTTP set.
    fn add_plain(
        mut self,
        cfg: SharedCfg,
        add: impl FnOnce(Listeners, SharedCfg) -> io::Result<Listeners>,
    ) -> io::Result<Self> {
        let (name, set) = self
            .plain
            .take()
            .unwrap_or_else(|| (endpoint_name(&cfg), Listeners::new()));
        self.plain = Some((name, add(set, cfg)?));
        Ok(self)
    }

    #[cfg(any(feature = "openssl", feature = "rustls", windows))]
    /// Use listener for accepting incoming TLS connections with TLS `backend`.
    ///
    /// Like [`bind_tls`](Self::bind_tls), for an existing listener.
    /// `HttpServer` does not change any configuration for `TcpListener`.
    ///
    /// # Errors
    ///
    /// Invalid settings and settings the backend can't honor return
    /// [`io::ErrorKind::InvalidInput`].
    pub fn listen_tls<B: Backend>(
        self,
        lst: net::TcpListener,
        tls: &TlsServerConfig,
        backend: B,
        cfg: impl Into<SharedCfg>,
    ) -> io::Result<Self> {
        let acceptor = tls_acceptor(tls, backend)?;
        self.tls_set(vec![lst], cfg.into(), move || acceptor.clone())
    }

    #[cfg(feature = "openssl")]
    #[deprecated(since = "4.13.0", note = "use `listen_tls` with `ntex::tls::Openssl`")]
    /// Use listener for accepting incoming tls connection requests.
    ///
    /// This method sets alpn protocols to "h2" and "http/1.1"
    pub fn listen_openssl(
        self,
        lst: net::TcpListener,
        cfg: impl Into<SharedCfg>,
        builder: SslAcceptorBuilder,
    ) -> io::Result<Self> {
        let acceptor = openssl_acceptor(builder)?;
        self.tls_set(vec![lst], cfg.into(), move || {
            crate::server::openssl::SslAcceptor::new(acceptor.clone())
        })
    }

    #[cfg(feature = "rustls")]
    #[deprecated(since = "4.13.0", note = "use `listen_tls` with `ntex::tls::Rustls`")]
    /// Use listener for accepting incoming tls connection requests.
    ///
    /// This method sets alpn protocols to "h2" and "http/1.1"
    pub fn listen_rustls(
        self,
        lst: net::TcpListener,
        cfg: impl Into<SharedCfg>,
        config: RustlsServerConfig,
    ) -> io::Result<Self> {
        let config = rustls_config(config);
        self.tls_set(vec![lst], cfg.into(), move || {
            crate::server::rustls::TlsAcceptor::new(config.clone())
        })
    }

    #[cfg(any(feature = "openssl", feature = "rustls", windows))]
    /// Registers `lsts` as one TLS endpoint.
    ///
    /// Each worker creates its acceptor with `make`; the engine-specific
    /// acceptors capture the handshake counter of the thread that creates them.
    fn tls_set<M, A, T>(
        mut self,
        lsts: Vec<net::TcpListener>,
        cfg: SharedCfg,
        make: M,
    ) -> io::Result<Self>
    where
        M: Fn() -> A + Send + Clone + 'static,
        A: Service<Cfg::State, Io, Res = Io<T>, Error = io::Error> + 'static,
        T: Filter,
    {
        let factory = self.factory.clone();
        let name = endpoint_name(&cfg);
        let set = lsts
            .into_iter()
            .fold(Listeners::with_cfg(cfg), Listeners::listen);

        self.builder = self.builder.listeners(name, set, async move |st| {
            let state = st.clone();
            http::over_tls(
                make(),
                fn_service(async move |req| {
                    Ok(State {
                        req,
                        state: state.clone(),
                    })
                })
                .and_then(http::HttpService::new(factory(st).await)),
            )
        })?;
        Ok(self)
    }

    /// The socket address to bind.
    ///
    /// To bind multiple addresses this method can be called multiple times.
    /// The listeners are created now. They are served with the other plain
    /// HTTP listeners, and their connections use the I/O configuration `cfg`.
    pub fn bind<A: net::ToSocketAddrs>(
        mut self,
        addr: A,
        cfg: impl Into<SharedCfg>,
    ) -> io::Result<Self> {
        let cfg = cfg.into();
        for lst in self.bind2(addr)? {
            self = self.listen(lst, cfg.clone())?;
        }

        Ok(self)
    }

    fn bind2<A: net::ToSocketAddrs>(&self, addr: A) -> io::Result<Vec<net::TcpListener>> {
        let mut err = None;
        let mut succ = false;
        let mut sockets = Vec::new();
        for addr in addr.to_socket_addrs()? {
            match crate::server::create_tcp_listener(addr, self.backlog) {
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

    #[cfg(any(feature = "openssl", feature = "rustls", windows))]
    /// Start listening for incoming TLS connections with TLS `backend`.
    ///
    /// When `tls` has no ALPN protocols, the server offers
    /// [`ALPN_H2`](crate::tls::ALPN_H2) and [`ALPN_HTTP1`](crate::tls::ALPN_HTTP1),
    /// so clients that support HTTP/2 use it. Clients without ALPN get
    /// HTTP/1.1. The other settings are used as given; by default, a client
    /// that offers ALPN but none of the server's protocols is rejected, see
    /// `TlsServerConfig::alpn_mismatch`.
    ///
    /// The acceptor is built once, before binding, which may block (for
    /// example, while loading keys). Each call adds an endpoint of its own,
    /// see [`HttpServer`].
    ///
    /// ```rust,no_run
    /// use ntex::web::{self, App, HttpResponse, HttpServer};
    /// # #[cfg(feature = "rustls")]
    /// use ntex::tls::{Rustls, server::TlsServerConfig, x509::Identity};
    ///
    /// # #[cfg(feature = "rustls")]
    /// #[ntex::main]
    /// async fn main() -> Result<(), Box<dyn std::error::Error>> {
    ///     let identity = Identity::from_pem(
    ///         &std::fs::read("certs/server.pem")?,
    ///         &std::fs::read("certs/server.key")?,
    ///     )?;
    ///     let tls = TlsServerConfig::new(identity);
    ///
    ///     // `ntex::tls::Openssl` or `ntex::tls::Schannel` switch the TLS engine
    ///     HttpServer::new(
    ///         async |_| App::new().service(web::resource("/").to(async || { HttpResponse::Ok() })))
    ///         .bind_tls("127.0.0.1:8443", &tls, Rustls, ntex::SharedCfg::default())?
    ///         .run()
    ///         .await?;
    ///     Ok(())
    /// }
    /// # #[cfg(not(feature = "rustls"))]
    /// # fn main() {}
    /// ```
    ///
    /// # Errors
    ///
    /// Invalid settings and settings the backend can't honor return
    /// [`io::ErrorKind::InvalidInput`] before any listener is created.
    pub fn bind_tls<A, B>(
        self,
        addr: A,
        tls: &TlsServerConfig,
        backend: B,
        cfg: impl Into<SharedCfg>,
    ) -> io::Result<Self>
    where
        A: net::ToSocketAddrs,
        B: Backend,
    {
        let acceptor = tls_acceptor(tls, backend)?;
        let sockets = self.bind2(addr)?;
        self.tls_set(sockets, cfg.into(), move || acceptor.clone())
    }

    #[cfg(feature = "openssl")]
    #[deprecated(since = "4.13.0", note = "use `bind_tls` with `ntex::tls::Openssl`")]
    /// Start listening for incoming tls connections.
    ///
    /// This method sets alpn protocols to "h2" and "http/1.1"
    pub fn bind_openssl<A>(
        self,
        addr: A,
        builder: SslAcceptorBuilder,
        cfg: impl Into<SharedCfg>,
    ) -> io::Result<Self>
    where
        A: net::ToSocketAddrs,
    {
        let cfg = cfg.into();
        let sockets = self.bind2(addr)?;
        let acceptor = openssl_acceptor(builder)?;
        self.tls_set(sockets, cfg, move || {
            crate::server::openssl::SslAcceptor::new(acceptor.clone())
        })
    }

    #[cfg(feature = "rustls")]
    #[deprecated(since = "4.13.0", note = "use `bind_tls` with `ntex::tls::Rustls`")]
    /// Start listening for incoming tls connections.
    ///
    /// This method sets alpn protocols to "h2" and "http/1.1"
    pub fn bind_rustls<A: net::ToSocketAddrs>(
        self,
        addr: A,
        config: &RustlsServerConfig,
        cfg: impl Into<SharedCfg>,
    ) -> io::Result<Self> {
        let cfg = cfg.into();
        let sockets = self.bind2(addr)?;
        let config = rustls_config(config.clone());
        self.tls_set(sockets, cfg, move || {
            crate::server::rustls::TlsAcceptor::new(config.clone())
        })
    }

    #[cfg(unix)]
    /// Start listening for unix domain connections on existing listener.
    ///
    /// The listener is served with the other plain HTTP listeners, see
    /// [`bind`](Self::bind). This method is available only on Unix.
    pub fn listen_uds(
        self,
        lst: std::os::unix::net::UnixListener,
        cfg: impl Into<SharedCfg>,
    ) -> io::Result<Self> {
        self.add_plain(cfg.into(), |set, cfg| Ok(set.listen_uds_cfg(lst, cfg)))
    }

    #[cfg(any(unix, windows))]
    /// Start listening for incoming unix domain connections.
    ///
    /// Any existing file at `addr` is removed before binding. The listener is
    /// created now and served with the other plain HTTP listeners, see
    /// [`bind`](Self::bind).
    ///
    /// On Windows, Unix domain sockets need Windows 10 1803 or later and the
    /// neon runtime. With another runtime, this fails with
    /// [`io::ErrorKind::Unsupported`] before `addr` is touched. The socket
    /// uses the server's [`backlog`](Self::backlog). See
    /// [`Listeners::bind_uds`] for the other Windows limits.
    pub fn bind_uds<A>(self, addr: A, cfg: impl Into<SharedCfg>) -> io::Result<Self>
    where
        A: AsRef<std::path::Path>,
    {
        #[cfg(unix)]
        {
            let path = addr.as_ref();
            // the path must not exist when binding, NotFound is expected
            if let Err(e) = std::fs::remove_file(path)
                && e.kind() != io::ErrorKind::NotFound
            {
                return Err(e);
            }
            let lst = std::os::unix::net::UnixListener::bind(path)?;
            self.listen_uds(lst, cfg)
        }
        // bound now, `run()` expects the plain set to hold created listeners
        #[cfg(windows)]
        {
            let backlog = self.backlog;
            self.add_plain(cfg.into(), |set, cfg| {
                set.bind_uds_now_cfg(addr, backlog, cfg)
            })
        }
    }
}

impl<Cfg, F, I, Sf> HttpServer<Cfg, F, I, Sf>
where
    Cfg: ServerAppConfig,
    Cfg::State: Clone,
    F: AsyncFn(&Cfg::State) -> I + Send + Clone + 'static,
    I: IntoServiceFactory<Sf, Cfg::State, Request>,
    Sf: ServiceFactory<Cfg::State, Request> + 'static,
    Sf::Res: Into<Response>,
    Sf::Error: ResponseError,
    Sf::InitError: IntoFailure,
{
    /// Start listening for incoming connections.
    ///
    /// This method starts number of http workers in separate threads and
    /// registers the plain HTTP listeners as one endpoint.
    ///
    /// # Panics
    ///
    /// Panics if no listener was registered before calling this method.
    ///
    /// ```rust,no_run
    /// use ntex::web::{self, App, HttpResponse, HttpServer};
    ///
    /// #[ntex::main]
    /// async fn main() -> std::io::Result<()> {
    ///     HttpServer::new(
    ///         async |_| App::new().service(web::resource("/").to(async || { HttpResponse::Ok() }))
    ///     )
    ///         .bind("127.0.0.1:0", ntex::SharedCfg::default())?
    ///         .run()
    ///         .await
    /// }
    /// ```
    pub fn run(mut self) -> Server {
        if let Some((name, set)) = self.plain.take() {
            let factory = self.factory.clone();
            self.builder = self
                .builder
                .listeners(name, set, async move |st| {
                    let state = st.clone();
                    fn_service(async move |req| {
                        Ok(State {
                            req,
                            state: state.clone(),
                        })
                    })
                    .and_then(http::HttpService::new(factory(st).await))
                })
                // the set holds created listeners only
                .expect("Cannot register plain HTTP listeners");
        }
        self.builder.run()
    }
}

/// Endpoint name for listeners with the I/O configuration `cfg`.
fn endpoint_name(cfg: &SharedCfg) -> String {
    let tag = cfg.tag();
    if tag == SharedCfg::default().tag() {
        "ntex-web".to_string()
    } else {
        format!("ntex-web-{tag}")
    }
}

#[cfg(any(feature = "openssl", feature = "rustls", windows))]
/// Builds the acceptor of `bind_tls` and `listen_tls`, with HTTP ALPN
/// unless `tls` sets its own protocols.
fn tls_acceptor<B: Backend>(tls: &TlsServerConfig, backend: B) -> io::Result<TlsServerAcceptor<B>> {
    if tls.alpn_protocols().next().is_none() {
        let tls = tls
            .clone()
            .alpn([crate::tls::ALPN_H2, crate::tls::ALPN_HTTP1]);
        TlsServerAcceptor::new(&tls, backend)
    } else {
        TlsServerAcceptor::new(tls, backend)
    }
}

#[cfg(feature = "rustls")]
/// Shares `config`, with HTTP ALPN unless it sets its own protocols.
fn rustls_config(mut config: RustlsServerConfig) -> Arc<RustlsServerConfig> {
    if config.alpn_protocols.is_empty() {
        config.alpn_protocols = http::ALPN_PROTOS
            .iter()
            .map(|proto| proto.as_bytes().to_vec())
            .collect();
    }
    Arc::new(config)
}

#[cfg(feature = "openssl")]
/// Configure `SslAcceptorBuilder` with custom server flags.
fn openssl_acceptor(mut builder: SslAcceptorBuilder) -> io::Result<SslAcceptor> {
    builder.set_alpn_select_callback(|_, protos| {
        const H2: &[u8] = b"\x02h2";
        const H11: &[u8] = b"\x08http/1.1";
        if protos.windows(3).any(|window| window == H2) {
            Ok(b"h2")
        } else if protos.windows(9).any(|window| window == H11) {
            Ok(b"http/1.1")
        } else {
            Err(AlpnError::NOACK)
        }
    });
    builder.set_alpn_protos(b"\x08http/1.1\x02h2")?;

    Ok(builder.build())
}
