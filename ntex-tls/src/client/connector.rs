//! Client service that composes transport establishment with a backend handshake.
use std::{fmt, io};

use ntex_error::Error;
use ntex_io::{Filter, Io, Layer};
use ntex_net::connect::{Address, Connect, ConnectError, Connector};
use ntex_service::{Ctx, IntoService, Service, cfg::SharedCfg};

use super::{Backend, DefaultBackend, TlsClientConfig};
use crate::TlsConfig;

/// Opens a transport and upgrades it to client-side TLS with backend `B`.
///
/// Accepts [`Connect`] requests with [`SharedCfg`] service state. Binding,
/// readiness, and shutdown are forwarded to the underlying transport connector.
/// The [`TlsConfig`] timeout covers only TLS negotiation after the transport is
/// established. It does not cover DNS resolution or TCP connection setup.
///
/// The result keeps the backend filter type: `Io<Layer<B::Filter, F>>`, where
/// `Io<F>` is the transport's I/O.
pub struct TlsClientConnector<B: Backend, S> {
    svc: S,
    config: B::Config,
}

impl<A: Address> TlsClientConnector<DefaultBackend, Connector<A>> {
    /// Creates a connector with [`DefaultBackend`] and the default network connector.
    ///
    /// Same as [`new`](Self::new) with `DefaultBackend::default()`.
    ///
    /// # Errors
    ///
    /// Invalid settings and settings the backend can't honor return
    /// [`io::ErrorKind::InvalidInput`].
    pub fn with_default(cfg: &TlsClientConfig) -> io::Result<Self> {
        Self::new(cfg, DefaultBackend::default())
    }
}

impl<B: Backend, A: Address> TlsClientConnector<B, Connector<A>> {
    /// Creates a connector with `backend` and the default network connector.
    ///
    /// Builds the backend configuration, which may block.
    ///
    /// # Errors
    ///
    /// Invalid settings and settings the backend can't honor return
    /// [`io::ErrorKind::InvalidInput`].
    pub fn new(cfg: &TlsClientConfig, backend: B) -> io::Result<Self> {
        let _ = backend;
        Ok(TlsClientConnector {
            svc: Connector::default(),
            config: B::build(cfg)?,
        })
    }

    /// Replaces the default transport connector without changing the TLS settings.
    ///
    /// The replacement receives the original request and shared service state.
    /// Any filters on its returned I/O remain below TLS.
    pub fn connector<F, S>(
        self,
        f: impl IntoService<S, SharedCfg, Connect<A>>,
    ) -> TlsClientConnector<B, S>
    where
        S: Service<SharedCfg, Connect<A>, Res = Io<F>, Error = Error<ConnectError>>,
    {
        TlsClientConnector {
            svc: f.into_service(),
            config: self.config,
        }
    }
}

impl<B: Backend, S> TlsClientConnector<B, S> {
    /// Completes a client handshake over existing I/O.
    ///
    /// The underlying transport service is not called. `host` is the server
    /// name used for SNI and verification. It is a DNS name or IP address
    /// without a port or IPv6 brackets. Existing filters are preserved. The
    /// handshake timeout comes from the [`TlsConfig`] in `cfg`.
    ///
    /// # Errors
    ///
    /// Configuration, handshake, timeout, and transport failures are wrapped as
    /// [`ConnectError`] and tagged with the TLS configuration's service identity.
    pub async fn connect<F: Filter>(
        &self,
        io: Io<F>,
        host: &str,
        cfg: &SharedCfg,
    ) -> Result<Io<Layer<B::Filter, F>>, Error<ConnectError>> {
        let cfg = cfg.get::<TlsConfig>();
        crate::utils::connect(&cfg, host, B::connect(&self.config, io, host)).await
    }
}

impl<B: Backend, S: Clone> Clone for TlsClientConnector<B, S> {
    fn clone(&self) -> Self {
        TlsClientConnector {
            svc: self.svc.clone(),
            config: self.config.clone(),
        }
    }
}

impl<B: Backend, S: fmt::Debug> fmt::Debug for TlsClientConnector<B, S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsClientConnector")
            .field("backend", &B::NAME)
            .field("svc", &self.svc)
            .finish()
    }
}

impl<B: Backend, F: Filter, A: Address, S> Service<SharedCfg, Connect<A>>
    for TlsClientConnector<B, S>
where
    S: Service<SharedCfg, Connect<A>, Res = Io<F>, Error = Error<ConnectError>>,
{
    type Res = Io<Layer<B::Filter, F>>;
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
