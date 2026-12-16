use std::any::{Any, TypeId};
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use std::{cell::RefCell, fmt, future::Future, io, marker::PhantomData, pin::Pin, rc::Rc};

use async_channel::{Receiver, Sender, TrySendError, unbounded};
use ntex_service::Service;
use ntex_util::{HashMap, future::Stream};

use crate::manager::{Route, RouteOps};
use crate::server::{Refused, ServerRef};
use crate::wrk::{Runner, RunnerOps};
use crate::{ServerStatus, Worker, metrics::WorkerSlot};

/// A kind of items served by the workers of a
/// [`ServerPool`](crate::ServerPool).
///
/// An endpoint is registered with
/// [`ServerPool::endpoint`](crate::ServerPool::endpoint) before the pool
/// starts. Each worker creates its own service for every endpoint, and passes
/// the items of an endpoint only to that endpoint's service, so an endpoint
/// whose service is not ready does not delay the items of other endpoints.
/// Network servers register one endpoint per
/// [`bind`](crate::net::ServerBuilder::bind),
/// [`listen`](crate::net::ServerBuilder::listen) or
/// [`listeners`](crate::net::ServerBuilder::listeners) call and per service
/// name of [`configure`](crate::net::ServerBuilder::configure), and other
/// endpoints with [`ServerBuilder::endpoint`](crate::net::ServerBuilder::endpoint).
///
/// Items are submitted with [`EndpointHandle::process`], which sends them to
/// a worker ready for the endpoint, see
/// [`LoadBalancing`](crate::LoadBalancing), or produced on the worker thread
/// by the endpoint's [`source`](Self::source).
pub trait Endpoint: Send + Clone + 'static {
    /// Item passed to the endpoint's services.
    type Item: Send + 'static;
    /// Service created independently on each worker.
    type Service: Service<(), Self::Item, Res = (), Error = ()> + 'static;

    /// Returns the endpoint name, used in logs.
    fn name(&self) -> &str {
        std::any::type_name::<Self>()
    }

    /// Creates the endpoint's service on the worker `wrk`.
    ///
    /// Called on the worker thread. A starting worker creates the services
    /// of its endpoints one after another, in registration order, and fails
    /// if one of them cannot be created. A service whose readiness check
    /// fails is re-created; a re-create that fails is retried every second
    /// until it succeeds or the worker stops.
    async fn create(&self, wrk: &WorkerCtx) -> io::Result<Self::Service>;

    /// Returns a source of items the worker produces itself, see [`Source`].
    ///
    /// Called on the worker thread once the services of all its endpoints
    /// are created. The source is kept when the service is re-created, and
    /// dropped when it ends or the worker stops. Network servers use it for
    /// [`LoadBalancing::Reuseport`](crate::LoadBalancing::Reuseport). The
    /// default returns `None`.
    fn source(&self, wrk: &WorkerCtx) -> Option<Box<dyn Source<Self::Item>>> {
        let _ = wrk;
        None
    }

    /// Called once the server has started, with the endpoint's handle.
    ///
    /// Called on the server's thread, before any call of
    /// [`resume`](Self::resume).
    fn start(&self, handle: EndpointHandle<Self::Item>) {
        let _ = handle;
    }

    /// Called when the endpoint stops being open.
    ///
    /// The endpoint is open while the server is not paused or stopping,
    /// some worker is ready for the endpoint, and no item of the endpoint
    /// waits in the server's queue for a worker. Endpoints start closed;
    /// calls of [`resume`](Self::resume) and `pause` alternate, starting
    /// with `resume`.
    ///
    /// Called on the server's thread. Not called when the server stops.
    fn pause(&self) {}

    /// Called when the endpoint becomes open, see [`pause`](Self::pause).
    fn resume(&self) {}

    /// Performs asynchronous cleanup when the server stops.
    ///
    /// Called once, before the workers are stopped. The endpoints are
    /// stopped one after another, in registration order.
    async fn stop(&self) {}

    /// Called when the server's command loop exits.
    ///
    /// This happens after a stop requested through
    /// [`Server::stop`](crate::Server::stop) or a signal, graceful or not,
    /// once [`stop`](Self::stop) has completed.
    fn terminate(&self) {}

    /// Returns the index of the logical CPU that receives the network packets
    /// of the item, if known.
    ///
    /// Used by [`LoadBalancing::IncomingCpu`](crate::LoadBalancing::IncomingCpu)
    /// to send the item to the worker placed on that CPU. CPUs are numbered as
    /// in [`Worker::start`]. Network servers return the receive-side scaling
    /// (RSS) CPU of the connection on Windows, and its `SO_INCOMING_CPU` on
    /// Linux and Android. The default returns `None`.
    ///
    /// Called on the thread that submits the item with
    /// [`EndpointHandle::process`]. Calls are not concurrent. An item
    /// submitted while the method runs, e.g. by the method itself, is sent
    /// without its incoming CPU.
    fn incoming_cpu(&self, item: &Self::Item) -> Option<usize> {
        let _ = item;
        None
    }
}

/// Items an endpoint's worker produces itself, e.g. connections accepted on
/// the worker thread, see [`Endpoint::source`].
pub trait Source<T> {
    /// Polls for the next item.
    ///
    /// `ready` is `true` if the endpoint's service on the worker is ready for
    /// an item. Otherwise the source should not return an item, and may e.g.
    /// pause its socket. An item returned anyway is passed to the service
    /// first once it is ready, the source is not polled until then.
    ///
    /// On `Pending`, the waker of `cx` must be woken when an item may be
    /// available. The worker polls the source again when the service becomes
    /// ready. Returns `Ready(None)` once the source has ended, the worker then
    /// drops it.
    fn poll_item(&mut self, ready: bool, cx: &mut Context<'_>) -> Poll<Option<T>>;
}

/// A [`Source`] of the items of a stream.
///
/// The stream is polled only while the endpoint's service is ready.
#[derive(Debug)]
pub struct StreamSource<S>(pub S);

impl<S: Stream + Unpin> Source<S::Item> for StreamSource<S> {
    fn poll_item(&mut self, ready: bool, cx: &mut Context<'_>) -> Poll<Option<S::Item>> {
        if ready {
            Pin::new(&mut self.0).poll_next(cx)
        } else {
            Poll::Pending
        }
    }
}

/// The worker an endpoint's service is created on.
///
/// Shared by the endpoints of the worker, see [`Endpoint::create`].
pub struct WorkerCtx {
    name: String,
    index: Option<usize>,
    cpu: Option<usize>,
    pub(crate) metrics: Option<Arc<WorkerSlot>>,
    shared: RefCell<HashMap<(TypeId, usize), Rc<dyn Any>>>,
}

impl WorkerCtx {
    pub(crate) fn new(
        name: String,
        index: Option<usize>,
        cpu: Option<usize>,
        metrics: Option<Arc<WorkerSlot>>,
    ) -> Self {
        WorkerCtx {
            name,
            index,
            cpu,
            metrics,
            shared: RefCell::default(),
        }
    }

    /// Returns the worker name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Returns the worker's slot index in the server pool, if pool-managed.
    pub(crate) fn index(&self) -> Option<usize> {
        self.index
    }

    /// Returns the index of the logical CPU the worker is placed on, if any.
    pub fn cpu(&self) -> Option<usize> {
        self.cpu
    }

    /// Returns the value of type `T` and id `id` shared by the endpoints of
    /// the worker, created with `init` on first use.
    ///
    /// Endpoints use it to share state between their services on a worker,
    /// e.g. a connection limit. The value lives as long as the worker.
    pub fn shared<T: 'static>(&self, id: usize, init: impl FnOnce() -> T) -> Rc<T> {
        let key = (TypeId::of::<T>(), id);
        let val = self.shared.borrow().get(&key).cloned();
        let val = val.unwrap_or_else(|| {
            // `init` may use the context itself
            let val: Rc<dyn Any> = Rc::new(init());
            self.shared.borrow_mut().entry(key).or_insert(val).clone()
        });
        Rc::downcast(val).unwrap_or_else(|_| unreachable!())
    }
}

impl fmt::Debug for WorkerCtx {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("WorkerCtx")
            .field("name", &self.name)
            .field("cpu", &self.cpu)
            .field("shared", &self.shared.borrow().len())
            .finish()
    }
}

/// Handle of an endpoint registered with
/// [`ServerPool::endpoint`](crate::ServerPool::endpoint).
///
/// Submits items of the endpoint once the pool has started. Clones refer to
/// the same endpoint.
pub struct EndpointHandle<T> {
    id: usize,
    srv: Arc<OnceLock<ServerRef>>,
    _t: PhantomData<fn(T) -> T>,
}

impl<T: Send + 'static> EndpointHandle<T> {
    /// Submits an item to a worker ready for the endpoint.
    ///
    /// The worker is chosen on the calling thread, see
    /// [`LoadBalancing`](crate::LoadBalancing).
    ///
    /// Returns the item unchanged if the pool has not started, the server
    /// status is not [`Ready`](ServerStatus::Ready), the endpoint is not
    /// open, see [`Endpoint::pause`], or the server is stopping. So items
    /// submitted right after start or while no worker is ready for the
    /// endpoint are rejected.
    pub fn process(&self, item: T) -> Result<(), T> {
        let Some(srv) = self.srv.get() else {
            return Err(item);
        };
        srv.dispatch(self.id, item, |item| srv.router.incoming_cpu(self.id, item))
            .map_err(Refused::into_inner)
    }

    /// Returns `true` if [`process`](Self::process) would currently accept
    /// an item.
    pub fn is_ready(&self) -> bool {
        self.srv.get().is_some_and(|srv| {
            srv.shared.status() == ServerStatus::Ready && srv.router.ready.contains(self.id)
        })
    }

    /// Sends an item to the worker `wrk`.
    ///
    /// The item is queued even if the worker is not ready for the endpoint.
    /// `wrk` must be started from the pool the endpoint is registered with,
    /// see [`Worker::start`], the pool does not need to be started. Returns
    /// the item if the worker has stopped, or if the worker's endpoint with
    /// the index of this one has another item type.
    pub fn send(&self, wrk: &Worker, item: T) -> Result<(), T> {
        wrk.send(self.id, item)
    }
}

impl<T> EndpointHandle<T> {
    /// Returns the endpoint's index in its pool.
    pub(crate) fn id(&self) -> usize {
        self.id
    }

    /// Returns the server, once the pool has started.
    pub(crate) fn server(&self) -> Option<&ServerRef> {
        self.srv.get()
    }
}

impl<T> Clone for EndpointHandle<T> {
    fn clone(&self) -> Self {
        EndpointHandle {
            id: self.id,
            srv: self.srv.clone(),
            _t: PhantomData,
        }
    }
}

impl<T> fmt::Debug for EndpointHandle<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EndpointHandle")
            .field("id", &self.id)
            .field("started", &self.srv.get().is_some())
            .finish()
    }
}

/// See [`Endpoint::incoming_cpu`].
pub(crate) type IncomingCpuFn<T> = Box<dyn Fn(&T) -> Option<usize> + Send>;

/// An endpoint with its item type erased.
pub(crate) trait EndpointOps: Send {
    /// Returns a clone that shares the handles of this endpoint.
    fn clone_box(&self) -> Box<dyn EndpointOps>;
    /// Returns a clone with new handles, for another pool.
    fn fresh(&self) -> Box<dyn EndpointOps>;
    fn name(&self) -> &str;
    /// Creates the item queue of a worker.
    fn queue(&self) -> Box<dyn QueueOps>;
    /// Creates the runner of the endpoint with index `id` on a worker, on the
    /// worker thread.
    fn runner(&self, id: usize, queue: &dyn QueueOps, ctx: Rc<WorkerCtx>) -> Box<dyn RunnerOps>;
    /// Creates the server's queue of the endpoint with index `id`.
    fn route(&self, id: usize) -> Box<dyn RouteOps>;
    /// Returns the endpoint's [`IncomingCpuFn`], boxed.
    fn incoming_cpu(&self) -> Box<dyn Any + Send>;
    /// Makes the handles of the endpoint with index `id` submit to `srv`.
    fn start(&self, id: usize, srv: &ServerRef);
    fn pause(&self);
    fn resume(&self);
    fn stop(&self) -> Pin<Box<dyn Future<Output = ()>>>;
    fn terminate(&self);
}

pub(crate) struct EndpointEntry<E> {
    endpoint: E,
    srv: Arc<OnceLock<ServerRef>>,
}

impl<E: Endpoint> EndpointEntry<E> {
    /// Returns the entry and the handle of the endpoint with index `id`.
    pub(crate) fn new(endpoint: E, id: usize) -> (Self, EndpointHandle<E::Item>) {
        let srv = Arc::new(OnceLock::new());
        let handle = EndpointHandle {
            id,
            srv: srv.clone(),
            _t: PhantomData,
        };
        (EndpointEntry { endpoint, srv }, handle)
    }
}

impl<E: Endpoint> EndpointOps for EndpointEntry<E> {
    fn clone_box(&self) -> Box<dyn EndpointOps> {
        Box::new(EndpointEntry {
            endpoint: self.endpoint.clone(),
            srv: self.srv.clone(),
        })
    }

    fn fresh(&self) -> Box<dyn EndpointOps> {
        Box::new(EndpointEntry {
            endpoint: self.endpoint.clone(),
            srv: Arc::default(),
        })
    }

    fn name(&self) -> &str {
        self.endpoint.name()
    }

    fn queue(&self) -> Box<dyn QueueOps> {
        Box::new(TypedQueue::<E::Item>::new())
    }

    fn runner(&self, id: usize, queue: &dyn QueueOps, ctx: Rc<WorkerCtx>) -> Box<dyn RunnerOps> {
        let rx = queue
            .as_any()
            .downcast_ref::<TypedQueue<E::Item>>()
            .expect("queue of another endpoint")
            .rx
            .clone();
        Box::new(Runner::new(id, self.endpoint.clone(), rx, ctx))
    }

    fn route(&self, id: usize) -> Box<dyn RouteOps> {
        Box::new(Route::<E::Item>::new(id))
    }

    fn incoming_cpu(&self) -> Box<dyn Any + Send> {
        let ep = self.endpoint.clone();
        let f: IncomingCpuFn<E::Item> = Box::new(move |item| ep.incoming_cpu(item));
        Box::new(f)
    }

    fn start(&self, id: usize, srv: &ServerRef) {
        let _ = self.srv.set(srv.clone());
        self.endpoint.start(EndpointHandle {
            id,
            srv: self.srv.clone(),
            _t: PhantomData,
        });
    }

    fn pause(&self) {
        self.endpoint.pause();
    }

    fn resume(&self) {
        self.endpoint.resume();
    }

    fn stop(&self) -> Pin<Box<dyn Future<Output = ()>>> {
        let ep = self.endpoint.clone();
        Box::pin(async move { ep.stop().await })
    }

    fn terminate(&self) {
        self.endpoint.terminate();
    }
}

/// A worker's item queue of one endpoint, with its item type erased.
pub(crate) trait QueueOps: Send + Sync + fmt::Debug {
    fn as_any(&self) -> &dyn Any;
    /// Returns the number of queued items.
    fn len(&self) -> usize;
    fn is_empty(&self) -> bool;
}

/// Unbounded item queue of a worker.
///
/// [`Worker`] handles keep the queue open, the worker closes it when it
/// stops, so later sends fail.
pub(crate) struct TypedQueue<T> {
    tx: Sender<T>,
    /// Takes back items the worker has not received yet.
    pub(crate) rx: Receiver<T>,
}

impl<T> TypedQueue<T> {
    fn new() -> Self {
        let (tx, rx) = unbounded();
        TypedQueue { tx, rx }
    }

    pub(crate) fn send(&self, item: T) -> Result<(), T> {
        self.tx.try_send(item).map_err(TrySendError::into_inner)
    }

    /// Takes the items the worker has not received yet, at most the items
    /// queued when called.
    ///
    /// If `close` is set, the queue is closed first, so every queued item is
    /// taken and later sends fail.
    pub(crate) fn take(&self, close: bool) -> Vec<T> {
        if close {
            self.rx.close();
        }
        (0..self.rx.len())
            .map_while(|_| self.rx.try_recv().ok())
            .collect()
    }
}

impl<T: Send + 'static> QueueOps for TypedQueue<T> {
    fn as_any(&self) -> &dyn Any {
        self
    }

    fn len(&self) -> usize {
        self.tx.len()
    }

    fn is_empty(&self) -> bool {
        self.tx.is_empty()
    }
}

impl<T> fmt::Debug for TypedQueue<T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TypedQueue")
            .field("len", &self.tx.len())
            .field("closed", &self.tx.is_closed())
            .finish()
    }
}
