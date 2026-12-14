//! Client-side rustls 0.24 session ownership and filter integration.
use std::{any, cell::RefCell, io, sync::Arc, task::Poll};

use ntex_io::{Filter, FilterBuf, FilterLayer, Io, Layer};
use tls_rustls24::{ClientConfig, ClientSide, pki_types::ServerName};

use super::session::Session;
use crate::Engine;

/// Encrypts and decrypts a client connection using rustls 0.24.
///
/// Construct through [`Self::create`]. Shutdown exchanges `close_notify`,
/// accepting transport EOF when the peer has already disconnected.
#[derive(Debug)]
pub struct TlsClientFilter {
    /// Single-threaded session; mutable access is scoped to `session` calls.
    session: RefCell<Session<ClientSide>>,
}

impl FilterLayer for TlsClientFilter {
    /// Returns `None` while the session is busy; [`Engine`] is always available.
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        if id == any::TypeId::of::<Engine>() {
            return Some(Box::new(Engine::Rustls));
        }
        self.session.try_borrow().ok()?.query(id)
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

impl TlsClientFilter {
    /// Installs a client filter and completes the handshake for `domain`.
    ///
    /// No handshake timeout is applied. ALPN protocols, verification and the
    /// crypto provider follow `cfg`. Existing filters remain below TLS.
    ///
    /// # Errors
    ///
    /// Returns an error from session creation, negotiation, or transport I/O.
    /// Premature transport EOF returns [`io::ErrorKind::UnexpectedEof`].
    pub async fn create<F: Filter>(
        io: Io<F>,
        cfg: Arc<ClientConfig>,
        domain: ServerName<'static>,
    ) -> Result<Io<Layer<TlsClientFilter, F>>, io::Error> {
        log::trace!("{}: Initiate rustls 0.24 client connection", io.tag());

        // the client hello is queued until the first write pass
        let mut hello = Vec::new();
        let conn = cfg
            .connect(domain)
            .build(&mut hello)
            .map_err(io::Error::other)?;
        let io = io.add_filter(TlsClientFilter {
            session: RefCell::new(Session::new(conn, hello)),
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
        F: FnOnce(&mut Session<ClientSide>) -> R,
    {
        #[cfg(test)]
        let _borrow = crate::utils::testing::TlsBorrow::new();

        f(&mut self.session.borrow_mut())
    }
}
