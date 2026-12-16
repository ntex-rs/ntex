use std::fmt;

use ntex_util::time::Millis;

use crate::affinity::{self, Placement};
use crate::endpoint::{EndpointEntry, EndpointOps};
use crate::{Affinity, Endpoint, EndpointHandle, LoadBalancing, Server, manager::ServerManager};

const DEFAULT_SHUTDOWN_TIMEOUT: Millis = Millis::from_secs(30);

#[allow(clippy::struct_excessive_bools)]
/// Builder for a pool of server workers.
///
/// Each worker serves every endpoint registered with
/// [`endpoint`](Self::endpoint). A clone has the same settings and endpoints,
/// with new handles.
pub struct ServerPool {
    pub(crate) num: usize,
    pub(crate) name: String,
    pub(crate) no_signals: bool,
    pub(crate) stop_runtime: bool,
    pub(crate) stop_on_panic: bool,
    pub(crate) graceful_shutdown: bool,
    pub(crate) graceful_shutdown_timeout: Millis,
    pub(crate) affinity: Affinity,
    pub(crate) balancing: LoadBalancing,
    pub(crate) endpoints: Vec<Box<dyn EndpointOps>>,
}

impl Default for ServerPool {
    fn default() -> Self {
        Self::new()
    }
}

impl ServerPool {
    #[must_use]
    /// Creates a server pool with default settings.
    pub fn new() -> Self {
        let num = crate::affinity::cpu_count();

        ServerPool {
            num,
            name: "ntex".to_string(),
            no_signals: false,
            stop_runtime: false,
            stop_on_panic: false,
            graceful_shutdown: false,
            graceful_shutdown_timeout: DEFAULT_SHUTDOWN_TIMEOUT,
            affinity: Affinity::default(),
            balancing: LoadBalancing::IncomingCpu,
            endpoints: Vec::new(),
        }
    }

    #[must_use]
    /// Sets the worker thread name prefix.
    ///
    /// The configured name is used for worker thread names.
    pub fn name<T: AsRef<str>>(mut self, name: T) -> Self {
        self.name = name.as_ref().to_string();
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
    /// Panics if `num` is zero. A server without workers would never become
    /// ready or process anything.
    pub fn workers(mut self, num: usize) -> Self {
        assert!(num > 0, "Server should have at least one worker");
        self.num = num;
        self
    }

    #[must_use]
    /// Stops the current ntex runtime after the server has stopped.
    ///
    /// By default, "stop runtime" is disabled.
    pub fn stop_runtime(mut self) -> Self {
        self.stop_runtime = true;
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
        self.stop_on_panic = true;
        self
    }

    #[must_use]
    /// Disables signal handling.
    ///
    /// By default, the server stops on SIGINT, SIGTERM, and SIGQUIT.
    pub fn disable_signals(mut self) -> Self {
        self.no_signals = true;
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
        self.graceful_shutdown = true;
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
        self.graceful_shutdown_timeout = timeout.into();
        self
    }

    #[must_use]
    #[deprecated(
        since = "4.3.0",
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
        self.affinity = affinity;
        self
    }

    #[must_use]
    /// Sets how items are distributed between workers.
    ///
    /// By default, [`LoadBalancing::IncomingCpu`] sends new items to idle
    /// workers, which helps when connections are long-lived or their load is
    /// uneven, and prefers the worker on the CPU that receives a connection's
    /// network packets. [`LoadBalancing::RoundRobin`] sends them to the
    /// workers in turn. [`LoadBalancing::Reuseport`] lets each worker accept
    /// TCP connections on its own `SO_REUSEPORT` socket on Linux.
    pub fn load_balancing(mut self, balancing: LoadBalancing) -> Self {
        self.balancing = balancing;
        self
    }

    /// Registers an endpoint and returns its handle.
    ///
    /// Every worker of the pool creates a service for the endpoint, see
    /// [`Endpoint`]. The handle submits items once the pool has started.
    pub fn endpoint<E: Endpoint>(&mut self, endpoint: E) -> EndpointHandle<E::Item> {
        let (entry, handle) = EndpointEntry::new(endpoint, self.endpoints.len());
        self.endpoints.push(Box::new(entry));
        handle
    }

    /// Starts the workers and returns a server controller.
    ///
    /// # Panics
    ///
    /// Panics if no endpoint is registered.
    pub fn start(self) -> Server {
        assert!(
            !self.endpoints.is_empty(),
            "ServerPool should have at least one endpoint"
        );
        let plan = affinity::plan(self.affinity);
        self.start_with_plan(&plan)
    }

    pub(crate) fn start_with_plan(self, plan: &[Placement]) -> Server {
        assert!(
            !self.endpoints.is_empty(),
            "ServerPool should have at least one endpoint"
        );
        ServerManager::start(self, plan)
    }
}

impl Clone for ServerPool {
    fn clone(&self) -> Self {
        ServerPool {
            num: self.num,
            name: self.name.clone(),
            no_signals: self.no_signals,
            stop_runtime: self.stop_runtime,
            stop_on_panic: self.stop_on_panic,
            graceful_shutdown: self.graceful_shutdown,
            graceful_shutdown_timeout: self.graceful_shutdown_timeout,
            affinity: self.affinity.clone(),
            balancing: self.balancing,
            endpoints: self.endpoints.iter().map(|ep| ep.fresh()).collect(),
        }
    }
}

impl fmt::Debug for ServerPool {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let endpoints: Vec<_> = self.endpoints.iter().map(|ep| ep.name()).collect();
        f.debug_struct("ServerPool")
            .field("num", &self.num)
            .field("name", &self.name)
            .field("no_signals", &self.no_signals)
            .field("stop_runtime", &self.stop_runtime)
            .field("stop_on_panic", &self.stop_on_panic)
            .field("graceful_shutdown", &self.graceful_shutdown)
            .field("graceful_shutdown_timeout", &self.graceful_shutdown_timeout)
            .field("affinity", &self.affinity)
            .field("balancing", &self.balancing)
            .field("endpoints", &endpoints)
            .finish()
    }
}
