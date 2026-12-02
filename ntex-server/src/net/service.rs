use std::task::{Context, Poll};
use std::{fmt, io, pin::Pin, sync::Arc};

use ntex_io::{IoConfig, IoMetricsGroup};
use ntex_service::{BindCtx, Ctx, Service, cfg::SharedCfg};
use ntex_util::future::{Stream, join_all};
use ntex_util::{HashMap, services::Counter, services::counter::CounterGuard};

use crate::{ServerAppConfig, ServerConfiguration, metrics::WorkerSlot, wrk::WorkerKeys};

use super::accept::{AcceptNotify, AcceptorCommand};
use super::factory::{FactoryServiceType, NetService};
use super::reuseport::Reuseport;
use super::{Token, socket::Connection};

/// Worker configuration for network servers.
///
/// Created by [`ServerBuilder::run`](super::ServerBuilder::run). Each worker
/// creates its application state and the services for all registered
/// listeners.
pub struct StreamServer<Cfg> {
    accept: AcceptNotify,
    state: Arc<Cfg>,
    services: Vec<FactoryServiceType<Cfg>>,
    /// Token of each listener, indexed by readiness key.
    listeners: Arc<[Token]>,
    max_conns: usize,
    reuseport: Option<Arc<Reuseport>>,
}

impl<Cfg: ServerAppConfig> StreamServer<Cfg> {
    pub(crate) fn new(
        accept: AcceptNotify,
        state: Arc<Cfg>,
        services: Vec<FactoryServiceType<Cfg>>,
        listeners: Arc<[Token]>,
        max_conns: usize,
        reuseport: Option<Arc<Reuseport>>,
    ) -> Self {
        Self {
            accept,
            state,
            services,
            listeners,
            max_conns,
            reuseport,
        }
    }
}

impl<Cfg> fmt::Debug for StreamServer<Cfg> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamServer")
            .field("services", &self.services.len())
            .field("max_conns", &self.max_conns)
            .field("reuseport", &self.reuseport)
            .finish()
    }
}

/// Worker service factory.
impl<Cfg: ServerAppConfig> ServerConfiguration for StreamServer<Cfg> {
    type Item = Connection;
    type Service = StreamService;

    /// Create service for handling connections
    async fn create(&self) -> io::Result<Self::Service> {
        // construct configuration
        let cfg = self.state.create().await?;

        // construct services
        let mut tokens = HashMap::default();
        let mut services = Vec::new();
        let group = IoMetricsGroup::current();

        for info in &self.services {
            for (svc, _, svc_tokens) in info.create(cfg.clone()).await.map_err(io::Error::other)? {
                services.push(svc);
                let idx = services.len() - 1;
                for (token, cfg) in &svc_tokens {
                    // listener connections have their own metrics
                    group.register(&cfg.get::<IoConfig>());
                    tokens.insert(*token, (idx, cfg.clone()));
                }
            }
        }

        let keys = self
            .listeners
            .iter()
            .map(|token| tokens.get(token).map(|(idx, _)| *idx))
            .collect();

        Ok(StreamService {
            services,
            tokens,
            keys,
            conns: Counter::new(self.max_conns),
            metrics: WorkerSlot::current(),
        })
    }

    /// Pause the server.
    fn pause(&self) {
        if let Some(ref rp) = self.reuseport {
            rp.pause();
        }
        self.accept.send(AcceptorCommand::Pause);
    }

    /// Resume the server.
    fn resume(&self) {
        if let Some(ref rp) = self.reuseport {
            rp.resume();
        }
        self.accept.send(AcceptorCommand::Resume);
    }

    /// Terminate the server.
    fn terminate(&self) {
        if let Some(ref rp) = self.reuseport {
            rp.stop();
        }
        self.accept.send(AcceptorCommand::Terminate);
    }

    /// Stop the server.
    async fn stop(&self) {
        if let Some(ref rp) = self.reuseport {
            rp.stop();
        }
        let (tx, rx) = oneshot::channel();
        self.accept.send(AcceptorCommand::Stop(tx));
        let _ = rx.await;
    }

    fn incoming_cpu(&self, con: &Connection) -> Option<usize> {
        con.incoming_cpu()
    }

    /// One readiness key per listener.
    fn keys(&self) -> usize {
        self.listeners.len().max(1)
    }

    fn key(&self, con: &Connection) -> usize {
        con.key
    }

    fn poll_key_ready(
        &self,
        svc: &StreamService,
        key: usize,
        cx: &mut Context<'_>,
    ) -> Poll<Result<(), ()>> {
        svc.poll_listener_ready(key, cx)
    }

    /// Pause the listener on the accept threads.
    fn pause_key(&self, key: usize) {
        self.accept.pause_key(key);
    }

    /// Resume the listener on the accept threads.
    fn resume_key(&self, key: usize) {
        self.accept.resume_key(key);
    }

    /// Accept connections on the worker's own listeners, while their keys
    /// are ready.
    fn local_items(&self) -> Option<Pin<Box<dyn Stream<Item = Connection>>>> {
        let local = self.reuseport.as_ref()?.local(WorkerKeys::take()?)?;
        Some(Box::pin(local))
    }
}

impl<Cfg: ServerAppConfig> Clone for StreamServer<Cfg> {
    fn clone(&self) -> Self {
        Self {
            state: self.state.clone(),
            accept: self.accept.clone(),
            services: self.services.iter().map(|s| s.clo()).collect(),
            listeners: self.listeners.clone(),
            max_conns: self.max_conns,
            reuseport: self.reuseport.clone(),
        }
    }
}

/// Per-worker service that dispatches connections to listener services.
pub struct StreamService {
    tokens: HashMap<Token, (usize, SharedCfg)>,
    services: Vec<Box<dyn NetService>>,
    /// Service of each listener, indexed by readiness key. `None` if the
    /// worker has no service for the listener.
    keys: Vec<Option<usize>>,
    conns: Counter,
    metrics: Option<Arc<WorkerSlot>>,
}

/// Open connection, released on drop.
pub(crate) struct ConnGuard {
    _guard: CounterGuard,
    metrics: Option<Arc<WorkerSlot>>,
}

impl ConnGuard {
    fn new(guard: CounterGuard, metrics: Option<Arc<WorkerSlot>>) -> Self {
        if let Some(ref m) = metrics {
            m.conn_opened();
        }
        Self {
            _guard: guard,
            metrics,
        }
    }
}

impl Drop for ConnGuard {
    fn drop(&mut self) {
        if let Some(ref m) = self.metrics {
            m.conn_closed();
        }
    }
}

impl fmt::Debug for StreamService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("StreamService")
            .field("tokens", &self.tokens)
            .field("keys", &self.keys)
            .field("conns", &self.conns)
            .finish()
    }
}

impl StreamService {
    /// Polls the readiness of the service of the listener with readiness
    /// key `key`.
    ///
    /// A listener without a service on this worker is always ready, `call`
    /// rejects its connections.
    fn poll_listener_ready(&self, key: usize, cx: &mut Context<'_>) -> Poll<Result<(), ()>> {
        let Some(&Some(idx)) = self.keys.get(key) else {
            return Poll::Ready(Ok(()));
        };
        let res = self.services[idx].poll_ready(cx);
        if let Poll::Ready(Err(())) = res
            && let Some((_, cfg)) = self.tokens.values().find(|(idx_, _)| *idx_ == idx)
        {
            log::error!("{}: Service readiness has failed", cfg.tag());
        }
        res
    }
}

impl Service<(), Connection> for StreamService {
    type Res = ();
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        self.conns.bind(&ctx);
        for service in &self.services {
            service.bind(&ctx);
        }
    }

    // the listener services' readiness is intentionally not awaited here: the
    // worker polls it per readiness key with `poll_listener_ready`, so a
    // listener that is not ready does not stop the others
    async fn ready(&self, _: Ctx<'_, Self, ()>) -> Result<(), Self::Error> {
        if !self.conns.is_available() {
            self.conns.available().await;
        }
        Ok(())
    }

    async fn shutdown(&self, _: Ctx<'_, Self, ()>) {
        let _ = join_all(self.services.iter().map(|s| s.shutdown())).await;
        log::info!(
            "Worker service shutdown, {} connections",
            self.conns.total()
        );
    }

    #[allow(clippy::unused_async_trait_impl)]
    async fn call(&self, con: Connection, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
        if let Some((idx, cfg)) = self.tokens.get(&con.token) {
            let stream = con
                .io
                .convert(con.nodelay, con.prepared, con.addr, cfg.clone())
                .map_err(|e| {
                    log::error!("Cannot convert to an async io stream: {e}");
                })?;

            let guard = ConnGuard::new(self.conns.get(), self.metrics.clone());
            self.services[*idx].call(stream, guard);
            Ok(())
        } else {
            log::error!("Cannot get handler service for connection: {con:?}");
            Err(())
        }
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unused_async_trait_impl)]
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Wake, Waker};

    use ntex_io::Io;
    use ntex_service::fn_service;
    use parking_lot::Mutex;

    use super::*;
    use crate::NoConfig;
    use crate::net::{AcceptLoop, DEFAULT_MAX_CONNS, ServiceConfig, Stream};

    /// Readiness result of a [`Gated`] service, `None` while it is closed,
    /// and the waker of the pending readiness check.
    type Gate = Arc<Mutex<(Option<Result<(), ()>>, Option<Waker>)>>;

    /// Service that is ready once its gate has a result.
    struct Gated(Gate);

    impl Service<(), Io> for Gated {
        type Res = ();
        type Error = ();

        async fn ready(&self, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            std::future::poll_fn(|cx| {
                let mut gate = self.0.lock();
                if let Some(res) = gate.0 {
                    Poll::Ready(res)
                } else {
                    gate.1 = Some(cx.waker().clone());
                    Poll::Pending
                }
            })
            .await
        }

        async fn call(&self, _: Io, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
            Ok(())
        }
    }

    /// Waker that records whether it was woken.
    #[derive(Default)]
    struct Flag(AtomicBool);

    impl Wake for Flag {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// STATEMENT: Each listener is a readiness key whose readiness is that
    /// of the listener's service on the worker; a listener without a
    /// service is always ready, and a connection's key is its listener's.
    ///
    /// HOW:
    /// - Configure listeners "a" with a closed gated service, "b" with a
    ///   ready service, "c" without a service and "d" whose readiness fails.
    /// - Create the worker service and check there are four keys, also on a
    ///   clone, and one key for a server without listeners.
    /// - Check key 0 is pending, keys 1 and 2 are ready and key 3 fails.
    /// - Open the gate of "a" and check the waker passed for key 0 is woken
    ///   and key 0 becomes ready.
    /// - Check `key` returns the key a connection carries.
    #[ntex::test]
    async fn listener_keys_follow_their_services() {
        let gate: Gate = Arc::default();
        let failed: Gate = Arc::new(Mutex::new((Some(Err(())), None)));
        let config = ServiceConfig::<NoConfig>::new(Token(0), 64);
        for name in ["a", "b", "c", "d"] {
            config.listen(name, std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        }
        let gate2 = gate.clone();
        config.on_worker_start(async move |rt| {
            rt.service("a", SharedCfg::default(), Gated(gate2));
            rt.service(
                "b",
                SharedCfg::default(),
                fn_service(async |_: Io| Ok::<_, ()>(())),
            );
            rt.service("d", SharedCfg::default(), Gated(failed));
            Ok(())
        });

        let (_, sockets, factory) = config.into_factory();
        let server = StreamServer::new(
            AcceptLoop::new().notify(),
            Arc::new(NoConfig),
            vec![factory],
            sockets.iter().map(|sock| sock.0).collect(),
            DEFAULT_MAX_CONNS,
            None,
        );
        let svc = server.create().await.unwrap();
        assert_eq!(server.keys(), 4);
        assert_eq!(server.clone().keys(), 4);
        let empty = StreamServer::new(
            AcceptLoop::new().notify(),
            Arc::new(NoConfig),
            Vec::new(),
            Arc::from([]),
            DEFAULT_MAX_CONNS,
            None,
        );
        assert_eq!(empty.keys(), 1);

        let flag = Arc::new(Flag::default());
        let waker = Waker::from(flag.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(server.poll_key_ready(&svc, 0, &mut cx).is_pending());
        let mut other = Context::from_waker(Waker::noop());
        assert_eq!(
            server.poll_key_ready(&svc, 1, &mut other),
            Poll::Ready(Ok(()))
        );
        assert_eq!(
            server.poll_key_ready(&svc, 2, &mut other),
            Poll::Ready(Ok(()))
        );
        assert_eq!(
            server.poll_key_ready(&svc, 3, &mut other),
            Poll::Ready(Err(()))
        );
        assert!(!flag.0.load(Ordering::SeqCst));

        let pending = {
            let mut gate = gate.lock();
            gate.0 = Some(Ok(()));
            gate.1.take().unwrap()
        };
        pending.wake();
        assert!(flag.0.load(Ordering::SeqCst));
        assert_eq!(server.poll_key_ready(&svc, 0, &mut cx), Poll::Ready(Ok(())));

        let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let con = Connection {
            io: Stream::Tcp(std::net::TcpStream::connect(lst.local_addr().unwrap()).unwrap()),
            token: Token(0),
            key: 2,
            nodelay: false,
            prepared: false,
            addr: None,
        };
        assert_eq!(server.key(&con), 2);
    }
}
