//! Server-side rustls 0.24 session ownership and filter integration.
use std::{any, cell::RefCell, io, sync::Arc, task::Poll};

use ntex_io::{Filter, FilterBuf, FilterLayer, Io, Layer};
use ntex_util::time::Millis;
use tls_rustls24::{Connection, ServerConfig, ServerSide};

use super::session::Session;
use crate::{Engine, Servername};

/// Encrypts and decrypts a server connection using rustls 0.24.
///
/// Construct through [`accept()`] or [`Self::create`]. In addition to the
/// shared TLS metadata, the filter exposes the client's SNI as [`Servername`].
/// Shutdown exchanges `close_notify`, accepting transport EOF when the peer has
/// already disconnected.
#[derive(Debug)]
pub struct TlsServerFilter {
    /// Single-threaded session; mutable access is scoped to `session` calls.
    session: RefCell<Session<ServerSide>>,
}

/// Installs a server filter and completes the handshake.
///
/// No handshake timeout is applied. The handshake holds a slot of the per-thread
/// limit set by [`crate::max_concurrent_ssl_accept`] until it completes, fails or
/// is dropped; while the limit is reached, the call waits for a free slot before
/// the handshake starts. Existing filters remain below TLS.
///
/// # Errors
///
/// Returns an error from session creation, negotiation, or transport I/O.
/// Premature transport EOF returns [`io::ErrorKind::UnexpectedEof`].
pub async fn accept<F: Filter>(
    io: Io<F>,
    cfg: Arc<ServerConfig>,
) -> io::Result<Io<Layer<TlsServerFilter, F>>> {
    let _slot = crate::utils::accept_slot().await;
    TlsServerFilter::handshake(io, cfg).await
}

impl FilterLayer for TlsServerFilter {
    /// Returns `None` while the session is busy; [`Engine`] is always available.
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        if id == any::TypeId::of::<Engine>() {
            return Some(Box::new(Engine::Rustls));
        }
        let session = self.session.try_borrow().ok()?;
        if id == any::TypeId::of::<Servername>() {
            let name = session.conn.side().server_name()?;
            Some(Box::new(Servername(name.as_ref().to_string())))
        } else {
            session.query(id)
        }
    }

    /// Decrypts input, releasing the session borrow before a peer-close notification can reenter.
    fn process_read_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
        let (result, peer_closed) = self.session(|s| s.process_read_buf(buf));
        if peer_closed {
            buf.io().close();
        }
        result
    }

    fn process_write_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
        self.session(|s| s.process_write_buf(buf))
    }

    fn shutdown(&self, buf: &FilterBuf<'_>) -> io::Result<Poll<()>> {
        self.session(|s| s.shutdown(buf))
    }
}

impl TlsServerFilter {
    /// Installs a server filter and completes the handshake within `timeout`.
    ///
    /// Zero disables the deadline. This constructor does not acquire a slot of
    /// the handshake limit; [`accept()`] does. Existing filters remain below TLS.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::TimedOut`] on expiration, or an error from
    /// session creation, negotiation, or transport I/O. Premature transport EOF
    /// returns [`io::ErrorKind::UnexpectedEof`].
    pub fn create<F: Filter>(
        io: Io<F>,
        cfg: Arc<ServerConfig>,
        timeout: Millis,
    ) -> impl Future<Output = Result<Io<Layer<TlsServerFilter, F>>, io::Error>> {
        crate::utils::with_timeout(timeout, Self::handshake(io, cfg))
    }

    async fn handshake<F: Filter>(
        io: Io<F>,
        cfg: Arc<ServerConfig>,
    ) -> io::Result<Io<Layer<TlsServerFilter, F>>> {
        log::trace!("{}: Initiate rustls 0.24 server connection", io.tag());

        let conn = Connection::<ServerSide, _>::new(cfg).map_err(io::Error::other)?;
        let io = io.add_filter(TlsServerFilter {
            session: RefCell::new(Session::new(conn, Vec::new())),
        });

        crate::utils::handshake(&io, || Ok(io.filter().is_handshaking())).await?;
        log::trace!("{}: TLS Handshake succeeded", io.tag());
        Ok(io)
    }

    fn is_handshaking(&self) -> bool {
        self.session.borrow().conn.is_handshaking()
    }

    /// Gives `f` exclusive access to the session.
    ///
    /// The callback must not reenter this filter or trigger a notification that
    /// does so while the session is borrowed; reentrant I/O operations panic.
    pub(super) fn session<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Session<ServerSide>) -> R,
    {
        #[cfg(test)]
        let _borrow = crate::utils::testing::TlsBorrow::new();

        f(&mut self.session.borrow_mut())
    }
}
