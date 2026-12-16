//! General-purpose network server.
//!
//! Use [`build()`] or [`ServerBuilder`] to register TCP or Unix domain socket
//! services. Each worker receives its own service instance and processes
//! connections on a single-threaded runtime.
mod accept;
mod builder;
mod cbpf;
mod config;
mod factory;
mod listeners;
mod reuseport;
mod service;
mod socket;
mod test;

pub use crate::{
    Affinity, Endpoint, EndpointHandle, EndpointMetrics, ListenerMetrics, LoadBalancing, NoConfig,
    RuntimeMetrics, Server, ServerAppConfig, ServerMetrics, ServerStatus, Source, StreamSource,
    WorkerCtx, WorkerEndpointMetrics, WorkerMetrics, cpu_count,
};

pub use self::accept::{AcceptLoop, AcceptNotify, AcceptorCommand};
pub use self::builder::{ServerBuilder, bind_addr, create_tcp_listener};
pub use self::config::{ServiceConfig, ServiceRuntime};
pub use self::listeners::Listeners;
pub use self::socket::{Connection, Stream};
pub use self::test::{TestServer, TestServerBuilder, build_test_server, test_server};

/// Identifier assigned to a registered listener.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Token(usize);

impl Token {
    #[must_use]
    #[allow(clippy::should_implement_trait)]
    /// Returns the current token and advances this value to the next token.
    pub fn next(&mut self) -> Token {
        let token = Token(self.0);
        self.0 += 1;
        token
    }
}

/// Creates a server builder with no application configuration.
pub fn build() -> ServerBuilder {
    ServerBuilder::default()
}

/// Creates a server builder with application configuration.
pub fn build_with_config<Cfg>(state: Cfg) -> ServerBuilder<Cfg>
where
    Cfg: ServerAppConfig,
{
    ServerBuilder::new(state)
}

/// Default per-worker connection limit.
const DEFAULT_MAX_CONNS: usize = 25600;

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: Network server diagnostics describe listener configuration and worker services.
    ///
    /// HOW:
    /// - Configure one named listener and check its backlog and name in diagnostics.
    /// - Build the name's endpoint and check its id, name and shared builder state.
    /// - Create the endpoint's worker service and check it has the name's I/O configuration
    ///   and logs the worker shutdown.
    /// - Format the worker context before and after the create; expect its name and no CPU,
    ///   and two shared values only after the create: the builder's per-worker state and the
    ///   configure group's services.
    /// - Check the `ServiceRuntime` passed to `on_worker_start` lists the name.
    #[ntex::test]
    async fn debug_network_services() {
        use std::sync::{Arc, Mutex};

        use ntex_service::cfg::SharedCfg;

        use super::service::{NetEndpoint, NetShared};
        use crate::{Endpoint, WorkerCtx};

        let runtime_debug = Arc::new(Mutex::new(String::new()));
        let config = ServiceConfig::<NoConfig>::new(64);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        config.listen("debug-listener", listener);
        let rt_debug = runtime_debug.clone();
        config.on_worker_start(async move |runtime| {
            *rt_debug.lock().unwrap() = format!("{runtime:?}");
            runtime.service(
                "debug-listener",
                SharedCfg::default(),
                ntex_service::fn_service(async |_: ntex_io::Io| Ok::<_, ()>(())),
            );
            Ok(())
        });
        let debug = format!("{config:?}");
        assert!(
            debug.contains("ServiceConfigInner { backlog: 64, sockets: [(\"debug-listener\", ["),
            "{debug}"
        );

        let mut endpoints = config.into_endpoints();
        assert_eq!(endpoints.len(), 1);
        let (name, _, factory) = endpoints.remove(0);
        let shared = Arc::new(NetShared::new(
            NoConfig,
            AcceptLoop::new().notify(),
            DEFAULT_MAX_CONNS,
            None,
            Vec::new(),
        ));
        let endpoint = NetEndpoint::new(shared, 0, true, &name, factory);
        assert_eq!(
            format!("{endpoint:?}"),
            "NetEndpoint { id: 0, name: \"debug-listener\", shared: NetShared { \
             max_conns: 25600, reuseport: None, open: 0, stopped: false, terminated: false } }"
        );
        let wrk = WorkerCtx::new("test".to_owned(), None, None, None);
        assert_eq!(
            format!("{wrk:?}"),
            "WorkerCtx { name: \"test\", cpu: None, shared: 0 }"
        );
        let service = endpoint.create(&wrk).await.unwrap();
        assert_eq!(
            format!("{wrk:?}"),
            "WorkerCtx { name: \"test\", cpu: None, shared: 2 }"
        );
        let debug = format!("{service:?}");
        assert!(debug.starts_with("ListenerService { cfg: Some("), "{debug}");
        assert!(debug.ends_with("first: true }"), "{debug}");

        let debug = runtime_debug.lock().unwrap().clone();
        assert_eq!(debug, "ServiceRuntime { names: [\"debug-listener\"] }");
    }

    /// STATEMENT: `Token::next` returns the current token and advances to the next one.
    ///
    /// HOW:
    /// - Call `next` twice on `Token(0)`.
    /// - Expect tokens 0 and 1, leaving the value at 2.
    #[test]
    fn token_next() {
        let mut token = Token(0);
        assert_eq!(token.next(), Token(0));
        assert_eq!(token.next(), Token(1));
        assert_eq!(token, Token(2));
    }
}
