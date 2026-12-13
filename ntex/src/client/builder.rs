use urly::Url;

use crate::connect::{self, Connect as TcpConnect, Connector as TcpConnector};
use crate::service::{Identity, IntoService, Middleware, Pipeline, Service, Stack, apply_fn};
use crate::{SharedCfg, error::Error, io::IoBoxed};

use super::connector::Connector;
use super::error::{ClientError, ConnectError};
use super::pool::ConnectionPool;
use super::service::{ServiceRequest, ServiceResponse};
use super::{Client, ClientConfig, Connect, ConnectorPipeline, sender::Sender};

#[cfg(any(feature = "openssl", feature = "rustls", windows))]
use crate::tls::client::{Backend, TlsClientConfig, TlsClientConnector};
#[cfg(any(feature = "openssl", feature = "rustls", windows))]
use crate::tls::{ALPN_H2, ALPN_HTTP1};

#[cfg(feature = "openssl")]
use tls_openssl::ssl::SslConnector as OpensslConnector;

#[cfg(feature = "rustls")]
use tls_rustls::ClientConfig as RustlsClientConfig;

/// An HTTP client builder.
///
/// This type configures connectors and middleware before constructing a
/// [`Client`].
#[derive(Debug)]
pub struct ClientBuilder<M = Identity> {
    middleware: M,
    svc: ConnectorPipeline,
    secure_svc: Option<ConnectorPipeline>,
}

impl Default for ClientBuilder<Identity> {
    fn default() -> Self {
        Self::new()
    }
}

impl ClientBuilder<Identity> {
    #[must_use]
    /// Creates a client builder with default connectors.
    ///
    /// # TLS defaults
    ///
    /// With the `openssl` feature enabled (it takes precedence over `rustls`),
    /// HTTPS connections verify the peer certificate against OpenSSL's default
    /// trust store (the system roots) and check that it matches the request
    /// host. With only the `rustls` feature, peers are verified against the
    /// bundled `webpki-roots`. Without either feature, HTTPS is unavailable.
    ///
    /// To trust private roots, or to skip verification for testing, pass your
    /// own settings to [`tls`](Self::tls) or your own connector to
    /// [`tls_connector`](Self::tls_connector).
    pub fn new() -> Self {
        let svc = ConnectorPipeline::new(
            apply_fn(TcpConnector::new(), async move |msg: Connect, svc| {
                svc.call(TcpConnect::new(msg.uri).set_addr(msg.addr)).await
            })
            .map(IoBoxed::from)
            .map_err(|e| e.map(ConnectError::from)),
        );

        let builder = ClientBuilder {
            svc,
            secure_svc: None,
            middleware: Identity,
        };

        #[cfg(feature = "openssl")]
        {
            use tls_openssl::ssl::SslMethod;

            let mut ssl = OpensslConnector::builder(SslMethod::tls()).unwrap();
            let _ = ssl
                .set_alpn_protos(b"\x02h2\x08http/1.1")
                .map_err(|e| log::error!("Cannot set ALPN protocol: {e:?}"));

            builder.tls_connector(connect::openssl::SslConnector::new(ssl.build()))
        }
        #[cfg(all(not(feature = "openssl"), feature = "rustls"))]
        {
            use tls_rustls::RootCertStore;

            let protos = vec![ALPN_H2.as_bytes().to_vec(), ALPN_HTTP1.as_bytes().to_vec()];
            let cert_store = webpki_roots::TLS_SERVER_ROOTS
                .iter()
                .cloned()
                .collect::<RootCertStore>();
            // `builder_with_provider` can't keep this provider choice: the process
            // default, else the one enabled by the rustls crate features
            #[allow(deprecated)]
            let mut config = RustlsClientConfig::builder()
                .with_root_certificates(cert_store)
                .with_no_client_auth();
            config.alpn_protocols = protos;
            builder.tls_connector(connect::rustls::TlsConnector::new(config))
        }
        #[cfg(not(any(feature = "openssl", feature = "rustls")))]
        {
            builder
        }
    }
}

impl<M> ClientBuilder<M> {
    #[cfg(any(feature = "openssl", feature = "rustls", windows))]
    /// Uses TLS `backend` with `cfg` for secure connections.
    ///
    /// When `cfg` offers no ALPN protocols, the client offers
    /// [`ALPN_H2`](crate::tls::ALPN_H2) and [`ALPN_HTTP1`](crate::tls::ALPN_HTTP1),
    /// so HTTP/2 is used when the server supports it. Builds the backend
    /// configuration, which may block (for example, while loading system roots).
    ///
    /// The rustls backend needs a crypto provider: the one set with
    /// [`TlsClientConfig::rustls_provider`], else the process default, else
    /// ring with the `ntex-tls/rustls-ring` feature.
    ///
    /// For settings that [`TlsClientConfig`] does not cover, such as a custom
    /// rustls certificate verifier, use [`tls_connector`](Self::tls_connector).
    ///
    /// ```rust,no_run
    /// use ntex::client::Client;
    /// # #[cfg(feature = "rustls")]
    /// use ntex::tls::client::{Rustls, TlsClientConfig};
    ///
    /// # #[cfg(feature = "rustls")]
    /// #[ntex::main]
    /// async fn main() -> std::io::Result<()> {
    ///     // uses the process default rustls crypto provider
    ///     let client = Client::builder()
    ///         .tls(TlsClientConfig::new(), Rustls)?
    ///         .build(ntex::SharedCfg::default());
    ///
    ///     let response = client.get("https://www.rust-lang.org").send().await;
    ///     println!("{response:?}");
    ///     Ok(())
    /// }
    /// # #[cfg(not(feature = "rustls"))]
    /// # fn main() {}
    /// ```
    ///
    /// # Errors
    ///
    /// Invalid settings and settings the backend can't honor return
    /// [`io::ErrorKind::InvalidInput`](std::io::ErrorKind::InvalidInput).
    pub fn tls<B: Backend>(self, cfg: TlsClientConfig, backend: B) -> std::io::Result<Self> {
        let cfg = if cfg.alpn_protocols().next().is_none() {
            cfg.alpn([ALPN_H2, ALPN_HTTP1])
        } else {
            cfg
        };
        Ok(self.tls_connector(TlsClientConnector::new(&cfg, backend)?))
    }

    #[must_use]
    #[cfg(feature = "openssl")]
    #[deprecated(
        since = "4.13.0",
        note = "use `tls` with `ntex::tls::client::Openssl`, or `tls_connector`"
    )]
    /// Uses an OpenSSL connector for secure connections.
    ///
    /// The connector's verification settings are used as given. Hostname
    /// verification follows the connector's `configure()` defaults, so it is
    /// enabled unless `set_verify(SslVerifyMode::NONE)` disables verification
    /// altogether.
    ///
    /// TLS sessions are not resumed, so each new connection runs a full
    /// handshake. A rustls connector resumes them by default.
    pub fn openssl(self, config: OpensslConnector) -> Self {
        use crate::connect::openssl::SslConnector;

        self.tls_connector(SslConnector::new(config))
    }

    #[must_use]
    #[cfg(feature = "rustls")]
    #[deprecated(
        since = "4.13.0",
        note = "use `tls` with `ntex::tls::client::Rustls`, or `tls_connector`"
    )]
    /// Uses a rustls connector for secure connections.
    pub fn rustls(self, config: RustlsClientConfig) -> Self {
        use crate::connect::rustls::TlsConnector;

        self.tls_connector(TlsConnector::new(config))
    }

    #[must_use]
    /// Uses a custom connector for unsecured connections.
    pub fn connector<T>(mut self, f: impl IntoService<T, SharedCfg, TcpConnect<Url>>) -> Self
    where
        T: Service<SharedCfg, TcpConnect<Url>, Error = Error<connect::ConnectError>> + 'static,
        IoBoxed: From<T::Res>,
    {
        self.svc = ConnectorPipeline::new(
            apply_fn(f.into_service(), async move |msg: Connect, svc| {
                svc.call(TcpConnect::new(msg.uri).set_addr(msg.addr)).await
            })
            .map(IoBoxed::from)
            .map_err(|e| e.map(ConnectError::from)),
        );
        self
    }

    #[must_use]
    /// Uses a custom connector for secure connections.
    pub fn tls_connector<T>(mut self, f: impl IntoService<T, SharedCfg, TcpConnect<Url>>) -> Self
    where
        T: Service<SharedCfg, TcpConnect<Url>, Error = Error<connect::ConnectError>> + 'static,
        IoBoxed: From<T::Res>,
    {
        self.secure_svc = Some(ConnectorPipeline::new(
            apply_fn(f.into_service(), async move |msg: Connect, svc| {
                svc.call(TcpConnect::new(msg.uri).set_addr(msg.addr)).await
            })
            .map(IoBoxed::from)
            .map_err(|e| e.map(ConnectError::from)),
        ));
        self
    }

    #[must_use]
    #[deprecated(since = "4.13.0", note = "use `tls_connector`")]
    /// Uses a custom connector for secure connections.
    pub fn secure_connector<T>(self, f: impl IntoService<T, SharedCfg, TcpConnect<Url>>) -> Self
    where
        T: Service<SharedCfg, TcpConnect<Url>, Error = Error<connect::ConnectError>> + 'static,
        IoBoxed: From<T::Res>,
    {
        self.tls_connector(f)
    }

    #[must_use]
    /// Applies middleware to the client request service.
    ///
    /// Middleware can inspect or modify every request and response.
    ///
    /// ```rust
    /// use ntex::client::{Client, ServiceRequest};
    /// use ntex::service::{fn_layer, cfg::SharedCfg};
    ///
    /// #[ntex::main]
    /// async fn main() {
    ///     let client = Client::builder()
    ///         .middleware(fn_layer(
    ///             async move |mut req: ServiceRequest, svc| {
    ///                 println!("{:?}", req.head().uri);
    ///                 svc.call(req).await
    ///             }
    ///         ))
    ///         .build(SharedCfg::default());
    /// }
    /// ```
    pub fn middleware<U>(self, mw: U) -> ClientBuilder<Stack<U, M>> {
        ClientBuilder {
            middleware: Stack::new(mw, self.middleware),
            svc: self.svc,
            secure_svc: self.secure_svc,
        }
    }

    /// Builds the [`Client`] using the supplied shared configuration.
    ///
    /// Add a [`ClientConfig`] to [`SharedCfg`] to customize client behavior:
    ///
    /// ```rust
    /// use ntex::SharedCfg;
    /// use ntex::client::{Client, ClientConfig};
    /// use ntex::time::Millis;
    ///
    /// #[ntex::main]
    /// async fn main() {
    ///     let cfg = SharedCfg::new("HTTP-CLIENT")
    ///         .add(
    ///             ClientConfig::new()
    ///                 .set_response_timeout(Millis(10_000))
    ///                 .set_response_payload_limit(1024 * 1024),
    ///         )
    ///         .build();
    ///
    ///     let _client = Client::builder().build(cfg);
    /// }
    /// ```
    pub fn build(self, cfg: impl Into<SharedCfg>) -> Client
    where
        M: Middleware<Sender, SharedCfg>,
        M::Service: Service<SharedCfg, ServiceRequest, Res = ServiceResponse, Error = Error<ClientError>>
            + 'static,
    {
        let cfg = cfg.into();
        let config = cfg.get::<ClientConfig>();

        let connector = Connector {
            tcp_pool: ConnectionPool::new(self.svc, config.clone()),
            ssl_pool: self
                .secure_svc
                .map(|svc| ConnectionPool::new(svc, config.clone())),
        };
        let svc = self.middleware.create(&cfg, Sender::new(connector));

        Client::with_service(config, Pipeline::new(cfg, svc))
    }
}
