//! Server handshake service generic over the TLS engine.
use std::{fmt, io};

use ntex_io::{Filter, Io, Layer};
use ntex_service::{BindCtx, Ctx, Service, cfg::Cfg, cfg::Configuration};

use super::{Backend, DefaultBackend, TlsServerConfig};
use crate::{MAX_SSL_ACCEPT_COUNTER, TlsConfig};

/// Upgrades existing I/O connections to server-side TLS with backend `B`.
///
/// Built once from a [`TlsServerConfig`] and cloned into workers; clones share
/// the native configuration, so sessions can be resumed across them. The
/// acceptor is `Send` and `Sync`.
///
/// Reads [`TlsConfig`] from each connection's configuration for the handshake
/// timeout. Readiness waits for spare capacity of the per-thread limit set by
/// [`crate::max_concurrent_ssl_accept`] of the thread that runs the service,
/// without reserving it; each handshake takes a slot, waiting within the
/// handshake timeout if the limit is reached, and holds it until the handshake
/// completes, fails, times out, or is cancelled.
///
/// The result keeps the engine's filter type: `Io<Layer<B::Filter, F>>`.
/// Existing I/O filters remain below TLS.
pub struct TlsServerAcceptor<B: Backend> {
    cfg: B::Config,
}

impl TlsServerAcceptor<DefaultBackend> {
    /// Creates an acceptor with [`DefaultBackend`].
    ///
    /// Same as [`new`](Self::new) with `DefaultBackend::default()`.
    ///
    /// # Errors
    ///
    /// Invalid settings and settings the engine can't honor return
    /// [`io::ErrorKind::InvalidInput`].
    pub fn with_default(cfg: &TlsServerConfig) -> io::Result<Self> {
        Self::new(cfg, DefaultBackend::default())
    }
}

impl<B: Backend> TlsServerAcceptor<B> {
    /// Creates an acceptor with `backend`.
    ///
    /// Builds the engine configuration; this may block, so rebuild it off the
    /// worker threads when reloading certificates.
    ///
    /// # Errors
    ///
    /// Invalid settings and settings the engine can't honor return
    /// [`io::ErrorKind::InvalidInput`]; engine failures return other kinds.
    pub fn new(cfg: &TlsServerConfig, backend: B) -> io::Result<Self> {
        let _ = backend;
        Ok(TlsServerAcceptor {
            cfg: B::build(cfg)?,
        })
    }

    /// Returns the native engine configuration.
    pub fn config(&self) -> &B::Config {
        &self.cfg
    }

    /// Completes a server handshake over existing I/O.
    ///
    /// Takes a slot of the current thread's handshake limit, waiting while it
    /// is reached. The wait and the handshake are bounded by the timeout of the
    /// [`TlsConfig`] in the connection's configuration.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::TimedOut`] when the timeout expires, and
    /// negotiation or transport errors otherwise. Premature transport EOF
    /// returns [`io::ErrorKind::UnexpectedEof`].
    pub async fn accept<F: Filter>(&self, io: Io<F>) -> io::Result<Io<Layer<B::Filter, F>>> {
        let cfg: Cfg<TlsConfig> = io.cfg().ctx().get();
        crate::utils::with_timeout(cfg.handshake_timeout(), B::accept(&self.cfg, io)).await
    }
}

impl<B: Backend> Clone for TlsServerAcceptor<B> {
    fn clone(&self) -> Self {
        TlsServerAcceptor {
            cfg: self.cfg.clone(),
        }
    }
}

impl<B: Backend> fmt::Debug for TlsServerAcceptor<B> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TlsServerAcceptor")
            .field("engine", &B::ENGINE)
            .finish()
    }
}

impl<B: Backend, F: Filter, St> Service<St, Io<F>> for TlsServerAcceptor<B> {
    type Res = Io<Layer<B::Filter, F>>;
    type Error = io::Error;

    /// Registers capacity-change notifications of the current thread's
    /// handshake counter with the service readiness scope.
    fn bind(&self, ctx: BindCtx<'_>) {
        MAX_SSL_ACCEPT_COUNTER.with(|conns| conns.bind(&ctx));
    }

    /// Waits for spare capacity of the current thread's handshake counter
    /// without reserving it.
    async fn ready(&self, _: Ctx<'_, Self, St>) -> Result<(), Self::Error> {
        // the counter is `Rc`-based, so it is cloned only to wait
        let full =
            MAX_SSL_ACCEPT_COUNTER.with(|conns| (!conns.is_available()).then(|| conns.clone()));
        if let Some(conns) = full {
            conns.available().await;
        }
        Ok(())
    }

    /// Takes a slot and runs the handshake, both within the timeout from the
    /// connection's configuration.
    async fn call(&self, io: Io<F>, _: Ctx<'_, Self, St>) -> Result<Self::Res, Self::Error> {
        self.accept(io).await
    }
}
