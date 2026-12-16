use std::cell::{OnceCell, RefCell};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, OnceLock};
use std::{fmt, future::poll_fn, io, rc::Rc};

use ntex_io::{IoConfig, IoMetricsGroup};
use ntex_service::{BindCtx, Ctx, Service, cfg::SharedCfg};
use ntex_util::services::{Counter, counter::CounterGuard};

use crate::endpoint::{Endpoint, EndpointHandle, Source, WorkerCtx};
use crate::{ServerAppConfig, ServerStatus, metrics::WorkerSlot, server::ServerShared};

use super::accept::{AcceptNotify, AcceptorCommand};
use super::factory::{Created, NetFactory};
use super::reuseport::{LocalSlot, Reuseport};
use super::socket::Connection;

/// Endpoint id and own I/O configuration of each listener of a builder, by
/// listener index.
pub(crate) type ListenerCfgs = Arc<[(usize, Option<SharedCfg>)]>;

/// State shared by the endpoints of a [`ServerBuilder`](super::ServerBuilder).
pub(crate) struct NetShared<Cfg> {
    state: Cfg,
    cfgs: ListenerCfgs,
    accept: AcceptNotify,
    /// Maximum number of connections per worker.
    max_conns: usize,
    reuseport: Option<Arc<Reuseport>>,
    /// Number of open endpoints.
    open: AtomicUsize,
    server: OnceLock<Arc<ServerShared>>,
    stopped: AtomicBool,
    terminated: AtomicBool,
}

impl<Cfg> NetShared<Cfg> {
    pub(crate) fn new(
        state: Cfg,
        accept: AcceptNotify,
        max_conns: usize,
        reuseport: Option<Arc<Reuseport>>,
        cfgs: Vec<(usize, Option<SharedCfg>)>,
    ) -> Self {
        NetShared {
            state,
            cfgs: cfgs.into(),
            accept,
            max_conns,
            reuseport,
            open: AtomicUsize::new(0),
            server: OnceLock::new(),
            stopped: AtomicBool::new(false),
            terminated: AtomicBool::new(false),
        }
    }
}

impl<Cfg> fmt::Debug for NetShared<Cfg> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetShared")
            .field("max_conns", &self.max_conns)
            .field("reuseport", &self.reuseport)
            .field("open", &self.open)
            .field("stopped", &self.stopped)
            .field("terminated", &self.terminated)
            .finish()
    }
}

/// Endpoint of a network service, registered for each
/// [`bind`](super::ServerBuilder::bind), `listen` or configured name.
///
/// The endpoints of a builder share the application state and the connection
/// limit of each worker.
pub(crate) struct NetEndpoint<Cfg: ServerAppConfig> {
    shared: Arc<NetShared<Cfg>>,
    /// Index of the endpoint in the worker pool.
    id: usize,
    /// The endpoint logs the worker's shutdown.
    first: bool,
    name: Arc<str>,
    factory: Box<dyn NetFactory<Cfg>>,
}

impl<Cfg: ServerAppConfig> NetEndpoint<Cfg> {
    pub(crate) fn new(
        shared: Arc<NetShared<Cfg>>,
        id: usize,
        first: bool,
        name: &str,
        factory: Box<dyn NetFactory<Cfg>>,
    ) -> Self {
        NetEndpoint {
            shared,
            id,
            first,
            name: Arc::from(name),
            factory,
        }
    }

    /// Returns the state of the builder's endpoints on the worker.
    fn worker(&self, wrk: &WorkerCtx) -> Rc<WorkerState<Cfg::State>> {
        // the shared state identifies the builder
        wrk.shared(Arc::as_ptr(&self.shared) as usize, || WorkerState {
            conns: Counter::new(self.shared.max_conns),
            state: RefCell::new(None),
            slot: OnceCell::new(),
        })
    }

    fn server_paused(&self) -> bool {
        self.shared
            .server
            .get()
            .is_some_and(|srv| srv.status() == ServerStatus::Paused)
    }
}

impl<Cfg: ServerAppConfig> Clone for NetEndpoint<Cfg> {
    fn clone(&self) -> Self {
        NetEndpoint {
            shared: self.shared.clone(),
            id: self.id,
            first: self.first,
            name: self.name.clone(),
            factory: self.factory.clo(),
        }
    }
}

impl<Cfg: ServerAppConfig> fmt::Debug for NetEndpoint<Cfg> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("NetEndpoint")
            .field("id", &self.id)
            .field("name", &self.name)
            .field("shared", &self.shared)
            .finish()
    }
}

impl<Cfg: ServerAppConfig> Endpoint for NetEndpoint<Cfg> {
    type Item = Connection;
    type Service = ListenerService;

    fn name(&self) -> &str {
        &self.name
    }

    /// Creates the endpoint's service, and the application state on the
    /// worker's first endpoint.
    async fn create(&self, wrk: &WorkerCtx) -> io::Result<ListenerService> {
        let worker = self.worker(wrk);
        // a re-created service keeps the worker's application state
        let st = worker.state.borrow().clone();
        let st = if let Some(st) = st {
            st
        } else {
            let st = self.shared.state.create().await?;
            *worker.state.borrow_mut() = Some(st.clone());
            st
        };
        let svc = self.factory.create(st, wrk).await?;
        if let Some((_, ref cfg)) = svc {
            // listener connections have their own metrics
            let group = IoMetricsGroup::current();
            group.register(&cfg.get::<IoConfig>());
            for (_, cfg) in self.shared.cfgs.iter().filter(|(ep, _)| *ep == self.id) {
                if let Some(cfg) = cfg {
                    group.register(&cfg.get::<IoConfig>());
                }
            }
        }
        Ok(ListenerService {
            svc,
            cfgs: self.shared.cfgs.clone(),
            conns: worker.conns.clone(),
            metrics: wrk.metrics.clone(),
            first: self.first,
        })
    }

    /// Accepts connections on the worker's own listeners.
    fn source(&self, wrk: &WorkerCtx) -> Option<Box<dyn Source<Connection>>> {
        let rp = self.shared.reuseport.as_ref()?;
        let worker = self.worker(wrk);
        let slot = worker
            .slot
            .get_or_init(|| rp.local(wrk.index(), wrk.cpu()).map(Rc::new));
        Some(Box::new(LocalSlot::source(slot.as_ref()?, self.id)?))
    }

    fn start(&self, handle: EndpointHandle<Connection>) {
        if let Some(srv) = handle.server() {
            let _ = self.shared.server.set(srv.shared.clone());
        }
    }

    /// Pauses the endpoint's listeners on the accept threads, and every
    /// listener once no endpoint of the builder is open.
    fn pause(&self) {
        // a paused server is not counted as a listener pause
        if !self.server_paused() {
            self.shared.accept.pause_key(self.id);
        }
        if self.shared.open.fetch_sub(1, Ordering::AcqRel) == 1 {
            if let Some(ref rp) = self.shared.reuseport {
                rp.pause();
            }
            self.shared.accept.send(AcceptorCommand::Pause);
        }
    }

    /// Resumes the endpoint's listeners on the accept threads, and every
    /// listener that is not paused once the first endpoint is open.
    fn resume(&self) {
        self.shared.accept.resume_key(self.id);
        if self.shared.open.fetch_add(1, Ordering::AcqRel) == 0 {
            if let Some(ref rp) = self.shared.reuseport {
                rp.resume();
            }
            self.shared.accept.send(AcceptorCommand::Resume);
        }
    }

    /// Stops accepting on every listener, once for the builder.
    async fn stop(&self) {
        if self.shared.stopped.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(ref rp) = self.shared.reuseport {
            rp.stop();
        }
        let (tx, rx) = oneshot::channel();
        self.shared.accept.send(AcceptorCommand::Stop(tx));
        let _ = rx.await;
    }

    /// Closes every listener, once for the builder.
    fn terminate(&self) {
        if self.shared.terminated.swap(true, Ordering::AcqRel) {
            return;
        }
        if let Some(ref rp) = self.shared.reuseport {
            rp.stop();
        }
        self.shared.accept.send(AcceptorCommand::Terminate);
    }

    fn incoming_cpu(&self, con: &Connection) -> Option<usize> {
        con.incoming_cpu()
    }
}

/// State of a builder's endpoints on a worker.
struct WorkerState<St> {
    /// Open connections of the worker.
    conns: Counter,
    /// The application state, created by the first endpoint.
    state: RefCell<Option<St>>,
    /// The worker's reuseport listeners, taken on first use.
    slot: OnceCell<Option<Rc<LocalSlot>>>,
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

/// Service of a network endpoint on a worker.
///
/// Ready while the worker has fewer than the maximum number of connections
/// and the endpoint's service is ready. An endpoint without a service is
/// always ready, its connections are dropped.
pub(crate) struct ListenerService {
    svc: Created,
    /// Listeners with their own I/O configuration use it instead of the
    /// service's.
    cfgs: ListenerCfgs,
    /// The worker's connections, a clone with its own waker.
    conns: Counter,
    metrics: Option<Arc<WorkerSlot>>,
    /// The service logs the worker's shutdown.
    first: bool,
}

impl fmt::Debug for ListenerService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ListenerService")
            .field("cfg", &self.svc.as_ref().map(|(_, cfg)| cfg))
            .field("conns", &self.conns)
            .field("first", &self.first)
            .finish()
    }
}

impl Service<(), Connection> for ListenerService {
    type Res = ();
    type Error = ();

    fn bind(&self, ctx: BindCtx<'_>) {
        self.conns.bind(&ctx);
        if let Some((ref svc, _)) = self.svc {
            svc.bind(&ctx);
        }
    }

    async fn ready(&self, _: Ctx<'_, Self, ()>) -> Result<(), Self::Error> {
        if !self.conns.is_available() {
            self.conns.available().await;
        }
        if let Some((ref svc, ref cfg)) = self.svc {
            poll_fn(|cx| svc.poll_ready(cx)).await.inspect_err(|()| {
                log::error!("{}: Service readiness has failed", cfg.tag());
            })
        } else {
            Ok(())
        }
    }

    async fn shutdown(&self, _: Ctx<'_, Self, ()>) {
        if let Some((ref svc, _)) = self.svc {
            svc.shutdown().await;
        }
        if self.first {
            log::info!(
                "Worker service shutdown, {} connections",
                self.conns.total()
            );
        }
    }

    #[allow(clippy::unused_async_trait_impl)]
    async fn call(&self, con: Connection, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
        let Some((ref svc, ref cfg)) = self.svc else {
            log::error!("Cannot get handler service for connection: {con:?}");
            return Err(());
        };
        let cfg = self
            .cfgs
            .get(con.listener)
            .and_then(|(_, own)| own.as_ref())
            .unwrap_or(cfg);
        let stream = con
            .io
            .convert(con.nodelay, con.prepared, con.addr, cfg.clone())
            .map_err(|e| {
                log::error!("Cannot convert to an async io stream: {e}");
            })?;
        svc.call(
            stream,
            ConnGuard::new(self.conns.get(), self.metrics.clone()),
        );
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unused_async_trait_impl)]
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Wake, Waker};

    use ntex_io::Io;
    use ntex_service::{Pipeline, cfg::SharedCfg, fn_service};
    use parking_lot::Mutex;

    use super::*;
    use crate::NoConfig;
    use crate::net::{AcceptLoop, DEFAULT_MAX_CONNS, ServiceConfig};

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

    /// Application state that counts its creations.
    struct Counted(Arc<AtomicUsize>);

    impl ServerAppConfig for Counted {
        type State = ();

        async fn create(&self) -> io::Result<()> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// Returns the endpoints of the names of `config`, in registration order.
    fn endpoints<Cfg: ServerAppConfig>(
        config: ServiceConfig<Cfg>,
        state: Cfg,
    ) -> Vec<NetEndpoint<Cfg>> {
        let shared = Arc::new(NetShared::new(
            state,
            AcceptLoop::new().notify(),
            DEFAULT_MAX_CONNS,
            None,
            Vec::new(),
        ));
        config
            .into_endpoints()
            .into_iter()
            .enumerate()
            .map(|(id, (name, _, factory))| {
                NetEndpoint::new(shared.clone(), id, id == 0, &name, factory)
            })
            .collect()
    }

    /// STATEMENT: The readiness of a configured name's endpoint on a worker is that of
    /// the name's service, a name without a service is always ready, and a failed
    /// readiness fails only that endpoint.
    ///
    /// HOW:
    /// - Configure names "a" with a closed gated service, "b" with a ready service,
    ///   "c" without a service and "d" whose readiness fails.
    /// - Create the four endpoints on a worker and check only "c" has no service.
    /// - Check "a" is pending, "b" and "c" are ready, and "d" fails.
    /// - Open the gate of "a" and check the waker passed for "a" is woken and "a"
    ///   becomes ready.
    #[ntex::test]
    async fn endpoint_readiness_follows_its_service() {
        let gate: Gate = Arc::default();
        let failed: Gate = Arc::new(Mutex::new((Some(Err(())), None)));
        let config = ServiceConfig::<NoConfig>::new(64);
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

        let wrk = WorkerCtx::new("test".to_owned(), None, None, None);
        let mut svcs = Vec::new();
        for ep in endpoints(config, NoConfig) {
            let svc = ep.create(&wrk).await.unwrap();
            assert_eq!(svc.svc.is_none(), ep.name() == "c", "{}", ep.name());
            svcs.push(Pipeline::new((), svc));
        }

        let flag = Arc::new(Flag::default());
        let waker = Waker::from(flag.clone());
        let mut cx = Context::from_waker(&waker);
        assert!(svcs[0].poll_ready(&mut cx).is_pending());
        let mut other = Context::from_waker(Waker::noop());
        assert_eq!(svcs[1].poll_ready(&mut other), Poll::Ready(Ok(())));
        assert_eq!(svcs[2].poll_ready(&mut other), Poll::Ready(Ok(())));
        assert_eq!(svcs[3].poll_ready(&mut other), Poll::Ready(Err(())));
        assert!(!flag.0.load(Ordering::SeqCst));

        let pending = {
            let mut gate = gate.lock();
            gate.0 = Some(Ok(()));
            gate.1.take().unwrap()
        };
        pending.wake();
        assert!(flag.0.load(Ordering::SeqCst));
        assert_eq!(svcs[0].poll_ready(&mut cx), Poll::Ready(Ok(())));
    }

    /// STATEMENT: The endpoints of a builder create one application state per worker,
    /// the configure callbacks run once per worker for all names, and a re-created
    /// name runs them again and keeps only its own service.
    ///
    /// HOW:
    /// - Configure names "a" and "b" with a callback that counts its runs and attaches
    ///   both names, and a state that counts its creations.
    /// - Create both endpoints on a worker and check one state and one run.
    /// - Re-create "b", then "a", and check the state is kept and each re-create runs
    ///   the callbacks again, so the run for "b" left no service of "a" behind.
    /// - Create both endpoints on a second worker and check a second state and one
    ///   more run.
    #[ntex::test]
    async fn configured_names_share_state_and_run() {
        let states = Arc::new(AtomicUsize::new(0));
        let runs = Arc::new(AtomicUsize::new(0));
        let config = ServiceConfig::<Counted>::new(64);
        for name in ["a", "b"] {
            config.listen(name, std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        }
        let runs2 = runs.clone();
        config.on_worker_start(async move |rt| {
            runs2.fetch_add(1, Ordering::SeqCst);
            for name in ["a", "b"] {
                rt.service(
                    name,
                    SharedCfg::default(),
                    fn_service(async |_: Io| Ok::<_, ()>(())),
                );
            }
            Ok(())
        });
        let eps = endpoints(config, Counted(states.clone()));
        let count = || (states.load(Ordering::SeqCst), runs.load(Ordering::SeqCst));

        let wrk = WorkerCtx::new("w1".to_owned(), None, None, None);
        for ep in &eps {
            assert!(ep.create(&wrk).await.unwrap().svc.is_some());
        }
        assert_eq!(count(), (1, 1));

        assert!(eps[1].create(&wrk).await.unwrap().svc.is_some());
        assert_eq!(count(), (1, 2));
        assert!(eps[0].create(&wrk).await.unwrap().svc.is_some());
        assert_eq!(count(), (1, 3));

        let wrk = WorkerCtx::new("w2".to_owned(), None, None, None);
        for ep in &eps {
            assert!(ep.create(&wrk).await.unwrap().svc.is_some());
        }
        assert_eq!(count(), (2, 4));
    }

    /// STATEMENT: The reuseport source of a worker placed on a CPU sets that
    /// CPU as the incoming CPU of the worker's listeners.
    ///
    /// HOW:
    /// - Create a reuseport slot with a listener of endpoint 0, keep a clone
    ///   of the listener and check its `SO_INCOMING_CPU` is not 1.
    /// - Take the source of endpoint 0 on a worker placed on CPU 1.
    /// - Check the listener's `SO_INCOMING_CPU` is 1.
    #[cfg(target_os = "linux")]
    #[ntex::test]
    async fn reuseport_source_sets_worker_cpu() {
        if !ntex_net::is_tcp_listener_supported() {
            return;
        }
        let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        lst.set_nonblocking(true).unwrap();
        let sock = lst.try_clone().unwrap();
        let incoming_cpu = || socket2::SockRef::from(&sock).cpu_affinity().unwrap();
        assert_ne!(incoming_cpu(), 1);

        let config = ServiceConfig::<NoConfig>::new(64);
        config.listen("a", std::net::TcpListener::bind("127.0.0.1:0").unwrap());
        let (name, _, factory) = config.into_endpoints().pop().unwrap();
        let shared = Arc::new(NetShared::new(
            NoConfig,
            AcceptLoop::new().notify(),
            DEFAULT_MAX_CONNS,
            Some(Arc::new(Reuseport::new(vec![vec![(0, 0, lst)]], &[]))),
            Vec::new(),
        ));
        let ep = NetEndpoint::new(shared, 0, true, &name, factory);

        let wrk = WorkerCtx::new("w".to_owned(), Some(0), Some(1), None);
        assert!(ep.source(&wrk).is_some());
        assert_eq!(incoming_cpu(), 1);
    }
}
