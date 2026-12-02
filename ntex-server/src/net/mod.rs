//! General-purpose network server.
//!
//! Use [`build()`] or [`ServerBuilder`] to register TCP or Unix domain socket
//! services. Each worker receives its own service instance and processes
//! connections on a single-threaded runtime.
mod accept;
mod builder;
mod config;
mod factory;
mod reuseport;
mod service;
mod socket;
mod test;

pub use crate::{
    Affinity, KeyMetrics, ListenerMetrics, LoadBalancing, NoConfig, RuntimeMetrics,
    ServerAppConfig, ServerMetrics, ServerStatus, WorkerMetrics,
};

pub use self::accept::{AcceptLoop, AcceptNotify, AcceptorCommand};
pub use self::builder::{ServerBuilder, bind_addr, create_tcp_listener};
pub use self::config::{ServiceConfig, ServiceRuntime};
pub use self::service::StreamServer;
pub use self::socket::{Connection, Stream};
pub use self::test::{TestServer, TestServerBuilder, build_test_server, test_server};

/// Controller for a running network server.
pub type Server = crate::Server<Connection>;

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
    /// - Configure one named listener and check its token, backlog and socket name in diagnostics.
    /// - Build the stream server and worker service, checking the factory count, token routing
    ///   and the listener's readiness key.
    /// - Check the `ServiceRuntime` passed to `on_worker_start` lists the listener entry.
    #[ntex::test]
    async fn debug_network_services() {
        use crate::ServerConfiguration;
        use ntex_service::cfg::SharedCfg;

        let runtime_debug = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
        let config = ServiceConfig::<NoConfig>::new(Token(7), 64);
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
        assert!(debug.contains("ServiceConfigInner { token: Token(8), backlog: 64, sockets: ["));
        assert!(debug.contains("name: \"debug-listener\""));
        assert!(debug.contains("Token(7)"));

        let (_, sockets, factory) = config.into_factory();
        let accept = AcceptLoop::new();
        let server = StreamServer::new(
            accept.notify(),
            std::sync::Arc::new(NoConfig),
            vec![factory],
            sockets.iter().map(|sock| sock.0).collect(),
            DEFAULT_MAX_CONNS,
            None,
        );
        assert_eq!(
            format!("{server:?}"),
            "StreamServer { services: 1, max_conns: 25600, reuseport: None }"
        );
        let service = server.create().await.unwrap();
        let debug = format!("{service:?}");
        assert!(debug.starts_with("StreamService { tokens: {Token(7): (0, "));
        assert!(debug.contains("keys: [Some(0)]"), "{debug}");
        assert!(debug.contains("conns: Counter("));
        assert!(debug.contains("count: Cell { value: 0 }"));

        let debug = runtime_debug.lock().unwrap().clone();
        assert!(
            debug.starts_with(
                "ServiceRuntime { names: {\"debug-listener\": Entry { idx: 0, \
                 name: \"debug-listener\", tokens: [(Token(7), "
            ),
            "{debug}"
        );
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
