//! Client service that opens a transport and then runs an OpenSSL handshake over it.
use ntex_error::Error;
use ntex_io::{Filter, Io, Layer};
use ntex_net::connect::{Address, Connect, ConnectError, Connector};
use ntex_service::{Ctx, IntoService, Service, cfg::SharedCfg};
use tls_openssl::ssl::SslConnector as OpensslConnector;

use crate::{TlsConfig, openssl::SslFilter};

#[derive(Clone, Debug)]
/// Opens a transport and upgrades it to client-side TLS using OpenSSL.
///
/// Accepts [`Connect`] requests with [`SharedCfg`] service state. Binding,
/// readiness, and shutdown are forwarded to the underlying transport connector.
/// The [`TlsConfig`] timeout covers TLS negotiation after the transport is
/// established, but not DNS resolution or TCP connection setup.
///
/// The service strips the port and IPv6 brackets from the request host before
/// setting it on the OpenSSL session. Apart from the host, verification, client
/// identity, and ALPN follow the supplied OpenSSL connector.
///
/// TLS sessions are not resumed, so every connection runs a full handshake.
/// Setting a client session cache mode on the OpenSSL connector does not change
/// this, because OpenSSL does not look up client sessions by itself.
pub struct SslConnector<S> {
    /// Service responsible for producing the underlying I/O.
    svc: S,
    /// OpenSSL policy used to configure each client session.
    openssl: OpensslConnector,
}

impl<A: Address> SslConnector<Connector<A>> {
    /// Creates a TLS connector using the default network connector.
    pub fn new(openssl: OpensslConnector) -> Self {
        SslConnector {
            openssl,
            svc: Connector::default(),
        }
    }

    /// Replaces the default transport connector without changing the TLS policy.
    ///
    /// The replacement receives the original request and shared service state.
    /// Any filters on its returned I/O remain below TLS.
    pub fn connector<F, S>(self, f: impl IntoService<S, SharedCfg, Connect<A>>) -> SslConnector<S>
    where
        S: Service<SharedCfg, Connect<A>, Res = Io<F>, Error = Error<ConnectError>>,
    {
        SslConnector {
            svc: f.into_service(),
            openssl: self.openssl,
        }
    }
}

impl<S> SslConnector<S> {
    /// Completes a client handshake over existing I/O using this connector's TLS policy.
    ///
    /// The underlying transport service is not called. Existing filters are
    /// preserved, and the handshake timeout comes from the [`TlsConfig`] in `cfg`.
    ///
    /// `host` is passed directly to OpenSSL to configure the server name and
    /// verification. Supply a DNS name or IP address without a port or IPv6
    /// brackets.
    ///
    /// # Errors
    ///
    /// Returns [`std::io::ErrorKind::InvalidInput`] for a `host` that OpenSSL
    /// rejects: one that is empty, longer than 255 bytes, contains a NUL byte, or
    /// is otherwise invalid. Configuration, handshake, timeout, and transport
    /// failures are wrapped as [`ConnectError`] and tagged with the TLS
    /// configuration's service identity.
    pub async fn connect<F: Filter>(
        &self,
        io: Io<F>,
        host: &str,
        cfg: &SharedCfg,
    ) -> Result<Io<Layer<SslFilter, F>>, Error<ConnectError>> {
        let cfg = cfg.get::<TlsConfig>();
        crate::utils::connect(&cfg, host, async {
            let ssl = super::client_ssl(&self.openssl, host)?;
            super::handshake(io, ssl, false).await
        })
        .await
    }
}

impl<F: Filter, A: Address, S> Service<SharedCfg, Connect<A>> for SslConnector<S>
where
    S: Service<SharedCfg, Connect<A>, Res = Io<F>, Error = Error<ConnectError>>,
{
    type Res = Io<Layer<SslFilter, F>>;
    type Error = Error<ConnectError>;

    /// Establishes the transport, then upgrades it using the normalized request host.
    async fn call(
        &self,
        req: Connect<A>,
        ctx: Ctx<'_, Self, SharedCfg>,
    ) -> Result<Self::Res, Self::Error> {
        let host = crate::utils::server_name(req.host()).to_string();
        let io = ctx.call(&self.svc, req).await?;
        self.connect(io, &host, ctx.st()).await
    }

    ntex_service::forward!(SharedCfg, svc);
}

#[cfg(test)]
mod tests {
    use super::*;

    use ntex_service::Pipeline;
    use tls_openssl::ssl::SslMethod;

    /// STATEMENT: An OpenSSL connector is ready but reports failure against a non-TLS peer.
    ///
    /// HOW:
    /// - Construct and clone the connector and await readiness.
    /// - Connect to a local service that drops the transport and assert the call fails.
    #[ntex::test]
    async fn test_openssl_connect() {
        let server = ntex::server::test_server(async |()| {
            ntex::service::fn_service(async |_| Ok::<_, ()>(()))
        });

        let ssl = OpensslConnector::builder(SslMethod::tls()).unwrap();
        let _: SslConnector<Connector<&'static str>> = SslConnector::new(ssl.build());
        let ssl = OpensslConnector::builder(SslMethod::tls()).unwrap();
        let svc = SslConnector::new(ssl.build()).clone();

        let srv = Pipeline::new(SharedCfg::default(), svc);
        // always ready
        assert!(srv.ready().await.is_ok());
        let result = srv
            .call(Connect::new("").set_addr(Some(server.addr())))
            .await;
        assert!(result.is_err());
    }

    /// STATEMENT: `SslConnector::connect` returns `InvalidInput` for a host that OpenSSL
    /// can't use, instead of panicking.
    ///
    /// HOW:
    /// - Connect an in-memory transport with an empty host and with a host containing
    ///   a NUL byte.
    /// - Check that each call fails with `ConnectError::Io` of kind `InvalidInput`.
    #[ntex::test]
    async fn test_openssl_connect_invalid_host() {
        let ssl = OpensslConnector::builder(SslMethod::tls()).unwrap();
        let connector = SslConnector::<Connector<&'static str>>::new(ssl.build());
        for host in ["", "a\0b"] {
            let (client, _server) = ntex_io::testing::IoTest::create();
            let cfg = SharedCfg::new("CLI").build();
            let err = connector
                .connect(Io::new(client, cfg.clone()), host, &cfg)
                .await
                .unwrap_err();
            let ConnectError::Io(err) = &*err else {
                panic!("unexpected connector error for {host:?}: {err:?}");
            };
            assert_eq!(
                err.kind(),
                std::io::ErrorKind::InvalidInput,
                "host {host:?}"
            );
        }
    }
}
