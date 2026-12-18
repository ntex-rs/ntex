//! Buffer and shutdown operations shared by client and server rustls sessions.
use std::io::{self, BufRead, IoSlice, Write};
use std::{any, ops::Deref, ops::DerefMut, task::Poll};

use ntex_bytes::{BytePages, Bytes};
use ntex_io::{FilterBuf, types};
use tls_rustls::{CipherSuite, ConnectionCommon, ProtocolVersion, SideData};

use super::{PeerCert, PeerCertChain};
use crate::{PeerCertChainDer, PeerCertDer, TlsCipher, TlsVersion};

/// Temporary adapter over an exclusively borrowed rustls connection.
///
/// The owning filter must release this adapter before sending notifications
/// that can synchronously reenter the filter.
pub(crate) struct Stream<'a, S> {
    /// The session, borrowed for the duration of one filter operation.
    pub(crate) session: &'a mut S,
}

impl<'a, S> Stream<'a, S> {
    /// Wraps an existing session without allocating or transferring ownership.
    pub(crate) fn new(session: &'a mut S) -> Self {
        Self { session }
    }
}

impl<S, SD> Stream<'_, S>
where
    S: DerefMut + Deref<Target = ConnectionCommon<SD>>,
    SD: SideData,
{
    /// Returns owned metadata shared by both roles. The server filter handles server-only SNI.
    pub(crate) fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        if id == any::TypeId::of::<types::HttpProtocol>() {
            let alpn = self.session.alpn_protocol();
            Some(Box::new(crate::utils::http_protocol(alpn)))
        } else if id == any::TypeId::of::<PeerCert<'_>>() {
            let cert = self.session.peer_certificates()?.first()?;
            Some(Box::new(PeerCert(cert.to_owned())))
        } else if id == any::TypeId::of::<PeerCertChain<'_>>() {
            let chain = self.session.peer_certificates()?;
            Some(Box::new(PeerCertChain(chain.to_vec())))
        } else if id == any::TypeId::of::<PeerCertDer>() {
            let cert = self.session.peer_certificates()?.first()?;
            Some(Box::new(PeerCertDer(Bytes::copy_from_slice(cert))))
        } else if id == any::TypeId::of::<PeerCertChainDer>() {
            let chain = self.session.peer_certificates().filter(|c| !c.is_empty())?;
            Some(Box::new(PeerCertChainDer(
                chain
                    .iter()
                    .map(|cert| Bytes::copy_from_slice(cert))
                    .collect(),
            )))
        } else if id == any::TypeId::of::<TlsVersion>() {
            let version = match self.session.protocol_version()? {
                ProtocolVersion::TLSv1_0 => TlsVersion::Tls10,
                ProtocolVersion::TLSv1_1 => TlsVersion::Tls11,
                ProtocolVersion::TLSv1_2 => TlsVersion::Tls12,
                ProtocolVersion::TLSv1_3 => TlsVersion::Tls13,
                _ => return None,
            };
            Some(Box::new(version))
        } else if id == any::TypeId::of::<TlsCipher>() {
            let suite = self.session.negotiated_cipher_suite()?.suite();
            Some(Box::new(TlsCipher {
                id: u16::from(suite),
                name: cipher_name(suite),
            }))
        } else {
            None
        }
    }

    /// Processes available records and drains their plaintext.
    ///
    /// An empty buffer is not treated as EOF. While the session is borrowed, this sets
    /// `peer_closed` instead of closing I/O. Post-handshake output, including key-update
    /// responses, is queued even when processing fails. In that case the original
    /// processing error takes precedence.
    pub(crate) fn process_read_buf(
        &mut self,
        buf: &FilterBuf<'_>,
        peer_closed: &mut bool,
    ) -> io::Result<()> {
        let mut result = self.read_plaintext(buf, peer_closed);

        // Flush TLS records generated while processing incoming data, such as
        // KeyUpdate responses. The original error takes priority. During the
        // handshake, the handshake helper drives flushing.
        if !self.session.is_handshaking() {
            // rustls keeps KeyUpdate responses outside its sendable TLS buffer
            // until the next plaintext write. An empty write turns the queued
            // responses into TLS records and is otherwise a no-op.
            let _ = self.session.writer().write(&[]);

            if self.session.wants_write() {
                let flushed = self.write_tls_records(buf);
                if result.is_ok() {
                    result = flushed;
                }
            }

            // Transport EOF without `close_notify` on an active post-handshake
            // connection is a TLS truncation.
            if result.is_ok() && !*peer_closed && buf.io().is_read_eof() && buf.io().is_active() {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "peer closed connection without TLS close_notify",
                ));
            }
        }
        result
    }

    fn read_plaintext(&mut self, buf: &FilterBuf<'_>, peer_closed: &mut bool) -> io::Result<()> {
        while let Some(drained) = buf.with_read_src(|src| -> io::Result<_> {
            let Some(src) = src else {
                return Ok(None);
            };
            // rustls treats an empty read as transport EOF
            if !src.is_empty() {
                self.session.read_tls(src)?;
            }
            Ok(Some(src.is_empty()))
        })? {
            let state = self
                .session
                .process_new_packets()
                .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;

            let new_b = state.plaintext_bytes_to_read();
            if new_b > 0 {
                buf.with_read_buffers(|_, dst| -> io::Result<()> {
                    let mut out = dst.spare_writer(new_b);
                    let mut reader = self.session.reader();
                    let mut remaining = new_b;
                    while remaining > 0 {
                        let chunk = reader.fill_buf()?;
                        if chunk.is_empty() {
                            break;
                        }
                        let n = chunk.len().min(remaining);
                        out.extend_from_slice(&chunk[..n]);
                        reader.consume(n);
                        remaining -= n;
                    }
                    Ok(())
                })?;
            }
            if state.peer_has_closed() {
                *peer_closed = true;
                break;
            } else if drained {
                break;
            }
        }
        Ok(())
    }

    /// Encrypts queued plaintext while preserving bytes not yet accepted by the session.
    pub(crate) fn process_write_buf(&mut self, buf: &FilterBuf<'_>) -> io::Result<()> {
        buf.with_write_buffers(|w_src, w_dst| write_buf(&mut **self.session, w_src, w_dst))
    }

    /// Drains pending TLS records into the lower filter's output buffer.
    ///
    /// This queues ciphertext but does not wait for transport delivery.
    fn write_tls_records(&mut self, buf: &FilterBuf<'_>) -> io::Result<()> {
        buf.with_write_buffers(|_, w_dst| {
            while self.session.wants_write() {
                self.session.write_tls(&mut Records(w_dst))?;
            }
            Ok(())
        })
    }

    /// Queues pending application data before `close_notify`, then waits for peer closure.
    ///
    /// Repeated calls are supported. Transport EOF ends the wait even if the
    /// peer never sends its own `close_notify`.
    pub(crate) fn shutdown(&mut self, buf: &FilterBuf<'_>) -> io::Result<Poll<()>> {
        // drain pending application data into tls records first
        self.process_write_buf(buf)?;

        // queue close_notify alert (idempotent, may be called on every poll)
        self.session.send_close_notify();

        // write pending tls records, including close_notify, to the output buffer
        self.write_tls_records(buf)?;

        if self.session.wants_write() {
            return Ok(Poll::Pending);
        }

        // wait for the peer's close_notify, unless the peer has already closed
        // the connection and it will never arrive
        let state = self
            .session
            .process_new_packets()
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
        if state.peer_has_closed() || buf.io().is_read_eof() {
            Ok(Poll::Ready(()))
        } else {
            Ok(Poll::Pending)
        }
    }
}

/// Encrypts plaintext pages and drains generated TLS records into the output buffer.
///
/// Pending records are drained before each plaintext write because rustls counts
/// them against its buffer limit. If the session accepts nothing, for example
/// during a handshake or with a zero buffer limit, the remaining input stays queued
/// for a later call.
pub(super) fn write_buf<SD: SideData>(
    session: &mut ConnectionCommon<SD>,
    w_src: &mut BytePages,
    w_dst: &mut BytePages,
) -> io::Result<()> {
    loop {
        // The session's buffer limit includes pending TLS records. Move them to
        // the output buffer first so that a write can fill a record.
        while session.wants_write() {
            match session.write_tls(&mut Records(w_dst)) {
                Ok(0) => break,
                Ok(_) => {}
                Err(ref err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => return Err(err),
            }
        }

        if write_pages(session, w_src)? == 0 {
            // no input remains, or the session buffer is full
            return Ok(());
        }
        if session.wants_write() && w_src.is_empty() {
            // Only transfer an empty page: unaccepted plaintext must stay in w_src.
            w_dst.try_get_current_from(w_src);
        }
    }
}

/// Writes up to 32 queued pages at once, without copying them into one plaintext buffer.
///
/// Each write produces its own records. Writing pages one at a time would cost a
/// record for each small page, such as response headers in front of a body.
///
/// Returns the number of consumed bytes and advances `src` by exactly that
/// amount. A partial write leaves the remaining page data available for retry.
fn write_pages<SD: SideData>(
    session: &mut ConnectionCommon<SD>,
    src: &mut BytePages,
) -> io::Result<usize> {
    let n = if src.num_pages() <= 1 {
        let Some(page) = src.iter().next() else {
            return Ok(0);
        };
        session.writer().write(page)?
    } else {
        let mut bufs = [IoSlice::new(&[]); 32];
        let mut num = 0;
        for (buf, page) in bufs.iter_mut().zip(src.iter()) {
            *buf = IoSlice::new(page);
            num += 1;
        }
        session.writer().write_vectored(&bufs[..num])?
    };

    src.advance_to(n);
    Ok(n)
}

/// Output pages for [`write_tls`](ConnectionCommon::write_tls).
///
/// rustls passes all queued records, up to 64, to one vectored write.
/// `BytePages` takes only the first slice of a vectored write, so every record
/// would cost a `write_tls` call.
pub(super) struct Records<'a>(pub(super) &'a mut BytePages);

impl Write for Records<'_> {
    fn write(&mut self, src: &[u8]) -> io::Result<usize> {
        self.0.extend_from_slice(src);
        Ok(src.len())
    }

    fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
        let mut out = self.0.writer();
        let mut len = 0;
        for buf in bufs {
            out.extend_from_slice(buf);
            len += buf.len();
        }
        Ok(len)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// Returns the IANA name, normalizing rustls's `TLS13_` names to `TLS_`.
pub(crate) fn cipher_name(suite: CipherSuite) -> Option<&'static str> {
    match suite {
        CipherSuite::TLS13_AES_128_GCM_SHA256 => Some("TLS_AES_128_GCM_SHA256"),
        CipherSuite::TLS13_AES_256_GCM_SHA384 => Some("TLS_AES_256_GCM_SHA384"),
        CipherSuite::TLS13_CHACHA20_POLY1305_SHA256 => Some("TLS_CHACHA20_POLY1305_SHA256"),
        CipherSuite::TLS13_AES_128_CCM_SHA256 => Some("TLS_AES_128_CCM_SHA256"),
        CipherSuite::TLS13_AES_128_CCM_8_SHA256 => Some("TLS_AES_128_CCM_8_SHA256"),
        _ => suite.as_str(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: Cipher names normalize TLS 1.3 spelling, preserve TLS 1.2 names,
    /// and return no name for unknown suites.
    ///
    /// HOW:
    /// - Compare `cipher_name` against the exact IANA names for all five TLS 1.3 suites.
    /// - Check a TLS 1.2 suite retains its name and the unknown suite `0xffff` returns `None`.
    #[test]
    fn cipher_names() {
        for (suite, expected) in [
            (
                CipherSuite::TLS13_AES_128_GCM_SHA256,
                Some("TLS_AES_128_GCM_SHA256"),
            ),
            (
                CipherSuite::TLS13_AES_256_GCM_SHA384,
                Some("TLS_AES_256_GCM_SHA384"),
            ),
            (
                CipherSuite::TLS13_CHACHA20_POLY1305_SHA256,
                Some("TLS_CHACHA20_POLY1305_SHA256"),
            ),
            (
                CipherSuite::TLS13_AES_128_CCM_SHA256,
                Some("TLS_AES_128_CCM_SHA256"),
            ),
            (
                CipherSuite::TLS13_AES_128_CCM_8_SHA256,
                Some("TLS_AES_128_CCM_8_SHA256"),
            ),
            (
                CipherSuite::TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256,
                Some("TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256"),
            ),
            (CipherSuite::from(0xffff), None),
        ] {
            assert_eq!(cipher_name(suite), expected, "{suite:?}");
        }
    }
}
