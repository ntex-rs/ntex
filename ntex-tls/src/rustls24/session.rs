//! Record processing shared by client and server rustls 0.24 sessions.
use std::{any, cell::RefCell, io, task::Poll};

use ntex_bytes::{BytePages, Bytes, BytesMut};
use ntex_io::{FilterBuf, types};
use tls_rustls24::crypto::cipher::OutboundPlain;
use tls_rustls24::crypto::{CertificateIdentity, Identity};
use tls_rustls24::{Connection, SideData, Tcp, TlsInputBuffer};

use crate::{PeerCertChainDer, PeerCertDer, TlsCipher, TlsVersion};

/// Plaintext batches above this size are encrypted into a buffer that becomes
/// an output page without copying; smaller ones are copied into the current page.
const COPY_LIMIT: usize = 4096;

/// Maximum number of plaintext pages encrypted by one `Connection::write` call.
const MAX_CHUNKS: usize = 32;

thread_local! {
    /// Ciphertext buffer for small writes, reused across connections.
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// A rustls 0.24 connection with the state the filters track around it.
#[derive(Debug)]
pub(super) struct Session<S: SideData> {
    pub(super) conn: Connection<S, Tcp>,
    /// Records produced outside a filter pass, such as the client hello.
    pending: Vec<u8>,
    /// Set once the peer's `close_notify` has been processed.
    peer_closed: bool,
}

impl<S: SideData> Session<S> {
    pub(super) fn new(conn: Connection<S, Tcp>, pending: Vec<u8>) -> Self {
        Self {
            conn,
            pending,
            peer_closed: false,
        }
    }

    /// Produces metadata shared by both roles; server-only SNI is handled by the server filter.
    pub(super) fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        if id == any::TypeId::of::<types::HttpProtocol>() {
            let alpn = self.conn.alpn_protocol().map(AsRef::as_ref);
            Some(Box::new(crate::utils::http_protocol(alpn)))
        } else if id == any::TypeId::of::<PeerCertDer>() {
            let cert = self.peer_certificates()?;
            Some(Box::new(PeerCertDer(Bytes::copy_from_slice(
                &cert.end_entity,
            ))))
        } else if id == any::TypeId::of::<PeerCertChainDer>() {
            let certs = self.peer_certificates()?;
            Some(Box::new(PeerCertChainDer(
                std::iter::once(&certs.end_entity)
                    .chain(&certs.intermediates)
                    .map(|cert| Bytes::copy_from_slice(cert))
                    .collect(),
            )))
        } else if id == any::TypeId::of::<TlsVersion>() {
            let version = match u16::from(self.conn.protocol_version()?) {
                0x0301 => TlsVersion::Tls10,
                0x0302 => TlsVersion::Tls11,
                0x0303 => TlsVersion::Tls12,
                0x0304 => TlsVersion::Tls13,
                _ => return None,
            };
            Some(Box::new(version))
        } else if id == any::TypeId::of::<TlsCipher>() {
            let id = u16::from(self.conn.negotiated_cipher_suite()?.suite());
            Some(Box::new(TlsCipher {
                id,
                name: cipher_name(id),
            }))
        } else {
            None
        }
    }

    fn peer_certificates(&self) -> Option<&CertificateIdentity<'static>> {
        match self.conn.peer_identity()?.identity() {
            Identity::X509(certs) => Some(certs),
            _ => None,
        }
    }

    /// Decrypts complete records from the transport buffer in place.
    ///
    /// Returns `true` when this call processed the peer's `close_notify`; the
    /// caller closes the I/O after releasing the session. Records produced
    /// while reading, such as handshake flights, tickets and alerts, are queued
    /// for the transport even when processing fails.
    pub(super) fn process_read_buf(&mut self, buf: &FilterBuf<'_>) -> (io::Result<()>, bool) {
        let mut tls = Vec::new();
        let was_closed = self.peer_closed;
        let eof = buf.io().is_read_eof();

        let result = buf.with_read_buffers(|src, dst| -> Result<(), tls_rustls24::Error> {
            let Some(src) = src.as_mut().filter(|src| !src.is_empty()) else {
                return Ok(());
            };
            let mut input = Input { buf: src, eof };
            let mut handler = self.conn.read_tls(&mut input, &mut tls);
            while let Some(payload) = handler.next_payload() {
                dst.extend_from_slice(payload?.bytes());
            }
            if handler.state().peer_has_closed() {
                self.peer_closed = true;
            }
            Ok(())
        });

        if !tls.is_empty() {
            buf.with_write_buffers(|_, dst| dst.append(tls));
        }
        let closed = self.peer_closed && !was_closed;

        let result = match result {
            Err(e) => Err(io::Error::new(io::ErrorKind::InvalidData, e)),
            // Transport EOF without `close_notify` on an active post-handshake
            // connection is a TLS truncation.
            Ok(())
                if eof
                    && !self.peer_closed
                    && !self.conn.is_handshaking()
                    && buf.io().is_active() =>
            {
                Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "peer closed connection without TLS close_notify",
                ))
            }
            Ok(()) => Ok(()),
        };
        (result, closed)
    }

    /// Encrypts queued plaintext once the handshake has completed.
    ///
    /// Handshake records produced outside a filter pass are queued first.
    /// While handshaking, plaintext stays queued for a later call.
    pub(super) fn process_write_buf(&mut self, buf: &FilterBuf<'_>) -> io::Result<()> {
        buf.with_write_buffers(|src, dst| {
            if !self.pending.is_empty() {
                dst.append(std::mem::take(&mut self.pending));
            }
            if self.conn.is_handshaking() {
                return Ok(());
            }
            write_pages(&mut self.conn, src, dst)
        })
    }

    /// Queues pending application data before `close_notify`, then waits for peer closure.
    ///
    /// Repeated calls are supported. Transport EOF ends the wait even if the
    /// peer never sends its own `close_notify`.
    pub(super) fn shutdown(&mut self, buf: &FilterBuf<'_>) -> io::Result<Poll<()>> {
        self.process_write_buf(buf)?;

        // idempotent: does nothing once any close_notify or fatal alert was sent
        let mut tls = Vec::new();
        self.conn
            .send_close_notify(&mut tls)
            .map_err(io::Error::other)?;
        if !tls.is_empty() {
            buf.with_write_buffers(|_, dst| dst.append(tls));
        }

        if self.peer_closed || buf.io().is_read_eof() {
            Ok(Poll::Ready(()))
        } else {
            Ok(Poll::Pending)
        }
    }
}

/// Encrypts all queued plaintext, gathering up to [`MAX_CHUNKS`] pages per batch.
///
/// rustls 0.24 copies plaintext into the output buffer and encrypts it there,
/// so the only copy of a large batch is into a buffer that becomes the output
/// page. A write either encrypts the whole batch or fails the connection.
pub(super) fn write_pages<S: SideData>(
    conn: &mut Connection<S, Tcp>,
    src: &mut BytePages,
    dst: &mut BytePages,
) -> io::Result<()> {
    while !src.is_empty() {
        let mut chunks: [&[u8]; MAX_CHUNKS] = [&[]; MAX_CHUNKS];
        let mut num = 0;
        let mut len = 0;
        for (chunk, page) in chunks.iter_mut().zip(src.iter()) {
            *chunk = page;
            num += 1;
            len += page.len();
        }
        let plain = OutboundPlain::new(&chunks[..num]);

        if len > COPY_LIMIT {
            let mut tls = Vec::new();
            conn.write(plain, &mut tls).map_err(io::Error::other)?;
            dst.append(tls);
        } else {
            SCRATCH.with_borrow_mut(|tls| {
                tls.clear();
                let result = conn.write(plain, tls);
                dst.extend_from_slice(tls);
                result.map_err(io::Error::other)
            })?;
        }
        src.advance_to(len);
    }
    Ok(())
}

/// Exposes the transport read buffer to rustls for in-place decryption.
///
/// rustls requires that the buffer only changes by appending; the transport
/// appends received bytes and only rustls removes them, through `discard`.
struct Input<'a> {
    buf: &'a mut BytesMut,
    eof: bool,
}

impl TlsInputBuffer for Input<'_> {
    fn slice_mut(&mut self) -> &mut [u8] {
        &mut self.buf[..]
    }

    fn discard(&mut self, num_bytes: usize) {
        self.buf.advance_to(num_bytes);
    }

    fn received_close_notify(&mut self) {}

    fn has_seen_eof(&self) -> bool {
        self.eof
    }
}

/// Returns the IANA name of the cipher suites rustls implements.
pub(super) fn cipher_name(id: u16) -> Option<&'static str> {
    Some(match id {
        0x1301 => "TLS_AES_128_GCM_SHA256",
        0x1302 => "TLS_AES_256_GCM_SHA384",
        0x1303 => "TLS_CHACHA20_POLY1305_SHA256",
        0xC02B => "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
        0xC02C => "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
        0xC02F => "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
        0xC030 => "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
        0xCCA8 => "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
        0xCCA9 => "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
        _ => return None,
    })
}
