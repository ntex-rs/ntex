//! Worker-based server infrastructure for ntex.
//!
//! [`ServerPool`] runs the services of its [`Endpoint`]s across one or more
//! worker threads. The [`net`] module builds TCP and Unix domain socket
//! servers on top of that pool, with one endpoint per bind, listen or
//! listeners call and per configured service name. [`Server`] is the
//! controller used to pause, resume, stop, or await a running server.

#![deny(clippy::pedantic)]
#![allow(
    async_fn_in_trait,
    clippy::clone_on_copy,
    clippy::must_use_candidate,
    clippy::missing_fields_in_debug,
    clippy::missing_errors_doc,
    clippy::missing_panics_doc,
    clippy::unused_async
)]

mod affinity;
mod balance;
mod endpoint;
mod manager;
mod metrics;
pub mod net;
mod pool;
mod server;
mod state;
mod status;
mod wrk;

pub use self::affinity::{Affinity, cpu_count};
pub use self::balance::LoadBalancing;
pub use self::endpoint::{Endpoint, EndpointHandle, Source, StreamSource, WorkerCtx};
pub use self::metrics::{
    EndpointMetrics, ListenerMetrics, RuntimeMetrics, ServerMetrics, WorkerEndpointMetrics,
    WorkerMetrics,
};
pub use self::pool::ServerPool;
pub use self::server::Server;
pub use self::state::{NoConfig, ServerAppConfig};
pub use self::status::ServerStatus;
pub use self::wrk::{Worker, WorkerStatus, WorkerStop};

/// Identifier assigned to a server worker.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct WorkerId(pub(crate) usize);

impl WorkerId {
    pub(self) fn next(&mut self) -> WorkerId {
        let id = WorkerId(self.0);
        self.0 += 1;
        id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: `WorkerId::next` returns the current id and advances to the next one.
    ///
    /// HOW:
    /// - Call `next` twice on a default id.
    /// - Expect ids 0 and 1, leaving the value at 2.
    #[test]
    fn worker_id_next() {
        let mut id = WorkerId::default();
        assert_eq!(id.next(), WorkerId(0));
        assert_eq!(id.next(), WorkerId(1));
        assert_eq!(id, WorkerId(2));
    }
}
