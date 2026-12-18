//! Owned SSPI context, TLS record processing, and bounded handshake reassembly.
//!
//! The filter drives this context synchronously. SSPI output tokens and peer
//! certificate contexts have different Windows owners, and each is released with
//! its matching API. Ciphertext and plaintext leave this module in ntex buffers.
use std::{borrow::Cow, sync::Arc, time::SystemTime};
use std::{cmp, io, mem, ptr, slice};

use ntex_bytes::{BufMut, Bytes, BytesMut};
use windows_sys::Win32::Foundation::{
    CRYPT_E_REVOKED, SEC_E_CERT_EXPIRED, SEC_E_CERT_UNKNOWN, SEC_E_INCOMPLETE_MESSAGE, SEC_E_OK,
    SEC_E_UNTRUSTED_ROOT, SEC_E_WRONG_PRINCIPAL, SEC_I_CONTEXT_EXPIRED, SEC_I_CONTINUE_NEEDED,
    SEC_I_INCOMPLETE_CREDENTIALS, SEC_I_RENEGOTIATE,
};
use windows_sys::Win32::Security::Authentication::Identity::{
    ASC_REQ_ALLOCATE_MEMORY, ASC_REQ_CONFIDENTIALITY, ASC_REQ_EXTENDED_ERROR, ASC_REQ_MUTUAL_AUTH,
    ASC_REQ_REPLAY_DETECT, ASC_REQ_SEQUENCE_DETECT, ASC_REQ_STREAM, AcceptSecurityContext,
    ApplyControlToken, DecryptMessage, DeleteSecurityContext, EncryptMessage, FreeContextBuffer,
    ISC_REQ_ALLOCATE_MEMORY, ISC_REQ_CONFIDENTIALITY, ISC_REQ_EXTENDED_ERROR,
    ISC_REQ_REPLAY_DETECT, ISC_REQ_SEQUENCE_DETECT, ISC_REQ_STREAM, InitializeSecurityContextW,
    QueryContextAttributesW, SCHANNEL_ALERT, SCHANNEL_ALERT_TOKEN, SCHANNEL_SHUTDOWN,
    SECBUFFER_APPLICATION_PROTOCOLS, SECBUFFER_DATA, SECBUFFER_EMPTY, SECBUFFER_EXTRA,
    SECBUFFER_STREAM_HEADER, SECBUFFER_STREAM_TRAILER, SECBUFFER_TOKEN, SECBUFFER_VERSION,
    SECPKG_ATTR_APPLICATION_PROTOCOL, SECPKG_ATTR_CIPHER_INFO, SECPKG_ATTR_CONNECTION_INFO,
    SECPKG_ATTR_REMOTE_CERT_CONTEXT, SECPKG_ATTR_STREAM_SIZES, SECPKGCONTEXT_CIPHERINFO_V1,
    SECURITY_NATIVE_DREP, SP_PROT_TLS1_0_CLIENT, SP_PROT_TLS1_0_SERVER, SP_PROT_TLS1_1_CLIENT,
    SP_PROT_TLS1_1_SERVER, SP_PROT_TLS1_2_CLIENT, SP_PROT_TLS1_2_SERVER, SP_PROT_TLS1_3_CLIENT,
    SP_PROT_TLS1_3_SERVER, SecApplicationProtocolNegotiationStatus_Success, SecBuffer,
    SecBufferDesc, SecPkgContext_ApplicationProtocol, SecPkgContext_CipherInfo,
    SecPkgContext_ConnectionInfo, SecPkgContext_StreamSizes, SslGetServerIdentity,
    TLS1_ALERT_BAD_CERTIFICATE, TLS1_ALERT_CERTIFICATE_EXPIRED, TLS1_ALERT_CERTIFICATE_REVOKED,
    TLS1_ALERT_FATAL, TLS1_ALERT_HANDSHAKE_FAILURE, TLS1_ALERT_UNKNOWN_CA,
};
use windows_sys::Win32::Security::Credentials::SecHandle;
use windows_sys::Win32::Security::Cryptography::CERT_CONTEXT;

use super::{
    ALPN_BUFFER_HEADER, ClientConfig, ClientVerifier, Credentials, ServerConfig, sspi_error,
};
use crate::win::{CertContext, ServerVerifier};
use crate::x509::TrustError;
use crate::{TlsCipher, TlsVersion};

/// Outcome of decrypting a record, including transitions requiring handshake processing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Decrypted {
    /// Input was consumed or plaintext was produced. Another record may be available.
    Progress,
    /// More input is needed.
    Pending,
    /// The peer sent `close_notify`.
    Closed,
    /// A post-handshake message arrived, and the context must be driven by ISC or ASC.
    Renegotiate,
}

/// SSPI state and negotiated record parameters of one client or server connection.
///
/// The security context is released before its shared credentials are dropped.
/// `have_ctxt` distinguishes an acquired handle from the initial zeroed storage.
#[allow(clippy::struct_excessive_bools)]
pub(super) struct Context {
    /// Keeps the credentials and their certificate and private key alive for this connection.
    cred: Arc<Credentials>,
    /// Validates the server certificate against custom roots, which Schannel does not do.
    verifier: Option<Arc<ServerVerifier>>,
    /// Validates the client certificate. Schannel only requests it.
    client_verifier: Option<Arc<ClientVerifier>>,
    /// Whether the server continues without ALPN when the client offers no
    /// configured protocol. Otherwise the server rejects the client.
    ignore_alpn_mismatch: bool,
    /// Security-context handle, which is owned only once `have_ctxt` is set.
    ctxt: SecHandle,
    /// Whether SSPI has initialized a handle that must be deleted.
    have_ctxt: bool,
    /// Determines the SSPI entry point, target name, and request flags.
    role: Role,
    /// Encoded ALPN configuration retained while SSPI consumes it.
    alpn: Option<Arc<[u8]>>,
    /// Record layout cached after the first successful handshake.
    sizes: Option<SecPkgContext_StreamSizes>,
    /// Whether the server asked for a client certificate.
    cert_requested: bool,
    /// Server name requested by the client.
    pub(super) servername: Option<String>,
    /// Whether the client's handshake records are plaintext. Such records are
    /// repacked before they are passed to the server.
    coalesce: bool,
    /// Protocol negotiated by ALPN.
    negotiated_alpn: Option<Vec<u8>>,
    /// TLS version negotiated by the initial handshake.
    version: Option<TlsVersion>,
    /// Whether the handshake waits for the peer's messages. Schannel must not
    /// be called without input in that state. For example, during a TLS 1.2
    /// renegotiation `DecryptMessage` fails after such a call.
    awaiting_peer: bool,
    /// Plaintext server handshake bytes, buffered while the client's
    /// custom-roots verifier waits for a TLS 1.2 `Certificate` message.
    server_handshake: ServerHandshake,
    /// Server certificate of a client's initial handshake. A TLS 1.2
    /// renegotiation must not change it.
    server_cert: Option<Vec<u8>>,
}

/// Plaintext server handshake stream, buffered until the client's custom-roots
/// verifier validates the TLS 1.2 `Certificate` message before Flight 3 leaves.
#[derive(Default)]
struct ServerHandshake {
    buf: Vec<u8>,
    done: bool,
}

impl ServerHandshake {
    fn feed(&mut self, data: &[u8]) -> io::Result<()> {
        if self.done {
            return Ok(());
        }
        for (content_type, payload) in records(data) {
            if content_type == CONTENT_CHANGE_CIPHER_SPEC {
                self.done = true;
                break;
            }
            if content_type == CONTENT_HANDSHAKE {
                if self.buf.len().saturating_add(payload.len()) > MAX_SERVER_HANDSHAKE {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        "server handshake message exceeds limit",
                    ));
                }
                self.buf.extend_from_slice(payload);
            }
        }
        Ok(())
    }

    fn certificates(&self) -> Option<Vec<&[u8]>> {
        tls12_server_certificates(&self.buf)
    }
}

/// Role-specific parameters retained across initial and post-handshake SSPI calls.
#[derive(Debug)]
enum Role {
    /// Client with a NUL-terminated UTF-16 target name.
    Client(Vec<u16>),
    /// Server with `AcceptSecurityContext` flags.
    Server(u32),
}

impl std::fmt::Debug for Context {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Context")
            .field("have_ctxt", &self.have_ctxt)
            .field("server", &self.is_server())
            .finish()
    }
}

/// Instructions for the filter after one SSPI handshake step.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum HandshakeState {
    /// Negotiation succeeded and record parameters are available.
    Done,
    /// More peer input is required before negotiation can advance.
    NeedRead,
    /// More handshake input is already buffered. Call again without reading.
    Continue,
}

impl Context {
    /// Acquires shared client credentials and keeps the encoded target name.
    ///
    /// No handshake traffic is generated until `handshake_step` is called.
    ///
    /// Server names that are empty, longer than 255 bytes, or contain control or
    /// whitespace characters are rejected with [`io::ErrorKind::InvalidInput`].
    pub(super) fn client(domain: &str, config: &ClientConfig) -> io::Result<Self> {
        if domain.is_empty()
            || domain.len() > 255
            || domain
                .bytes()
                .any(|b| b.is_ascii_control() || b.is_ascii_whitespace())
        {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("invalid server name {domain:?}"),
            ));
        }
        let target = domain.encode_utf16().chain(Some(0)).collect();
        let mut ctx = Self::new(
            config.credentials()?,
            Role::Client(target),
            config.alpn.clone(),
        );
        ctx.verifier = config.verifier()?;
        Ok(ctx)
    }

    /// Retains server credentials and configures optional client-certificate requests.
    pub(super) fn server(config: &ServerConfig) -> Self {
        let mut flags = ASC_FLAGS;
        if config.request_client_cert {
            flags |= ASC_REQ_MUTUAL_AUTH;
        }
        let mut ctx = Self::new(
            config.cred.clone(),
            Role::Server(flags),
            config.alpn.clone(),
        );
        ctx.client_verifier.clone_from(&config.client_verifier);
        ctx.ignore_alpn_mismatch = config.ignore_alpn_mismatch;
        ctx
    }

    /// Creates uninitialized context storage, enabling plaintext coalescing for servers.
    fn new(cred: Arc<Credentials>, role: Role, alpn: Option<Arc<[u8]>>) -> Self {
        Self {
            cred,
            verifier: None,
            client_verifier: None,
            ignore_alpn_mismatch: false,
            ctxt: SecHandle::default(),
            have_ctxt: false,
            coalesce: matches!(role, Role::Server(_)),
            role,
            alpn,
            sizes: None,
            cert_requested: false,
            servername: None,
            negotiated_alpn: None,
            version: None,
            awaiting_peer: false,
            server_handshake: ServerHandshake::default(),
            server_cert: None,
        }
    }

    /// Returns whether this is a server context, which selects server-side SSPI
    /// handling and input requirements.
    fn is_server(&self) -> bool {
        matches!(self.role, Role::Server(_))
    }

    /// Advances negotiation using buffered ciphertext and appends generated tokens.
    ///
    /// Server-side plaintext messages are coalesced before SSPI receives them.
    /// Consumed input is removed, and trailing application data is kept.
    /// Incomplete messages stay buffered. On a fatal failure, the step tries to
    /// generate an alert even when SSPI did not return one.
    ///
    /// Custom-roots server verification runs as soon as SSPI exposes the peer
    /// certificate. The step's output token is held until verification passes,
    /// so a client certificate or `Finished` is never sent to an untrusted
    /// server.
    ///
    /// When the handshake first completes, the step caches the protocol version
    /// and ALPN. It then validates the client certificate with the server's
    /// client verifier before the server's last flight is sent (see
    /// [`verify_client`](Self::verify_client)), and caches the record sizes.
    ///
    /// Later post-handshake exchanges keep the original ALPN result, and the
    /// verifiers don't run again. The server allows only TLS 1.3 ones (see
    /// [`check_renegotiation`](Self::check_renegotiation)). A client fails a
    /// TLS 1.2 renegotiation that changes the server certificate (see
    /// [`check_server_cert`](Self::check_server_cert)).
    pub(super) fn handshake_step(
        &mut self,
        mut input: Option<&mut BytesMut>,
        output: &mut ntex_bytes::BytePages,
    ) -> io::Result<HandshakeState> {
        // input buffered after the records passed to the server
        let mut held = 0;
        let len = match input.as_deref_mut() {
            // a post-handshake exchange must not consume application data
            // that follows its messages
            Some(src) if self.sizes.is_some() => handshake_records_len(src),
            Some(src) if self.coalesce => {
                let Some(len) = coalesce_handshake_records(src)? else {
                    return Ok(HandshakeState::NeedRead);
                };
                if !self.have_ctxt {
                    // the context is created once the ClientHello is complete
                    self.client_hello(&src[..len], output)?;
                }
                held = src.len() - len;
                len
            }
            Some(src) => src.len(),
            None => 0,
        };
        // the server waits for the client's messages
        if len == 0 && (self.is_server() || self.awaiting_peer) {
            return Ok(HandshakeState::NeedRead);
        }

        let mut in_bufs = [EMPTY_BUFFER; 3];
        if let Some(src) = input.as_deref_mut().filter(|_| len != 0) {
            // SSPI may decrypt handshake records in place
            in_bufs[0] = sec_buffer(SECBUFFER_TOKEN, buffer_len(len)?, src.as_mut_ptr().cast());
        }
        // ALPN is negotiated by the ClientHello. The client sends it with the
        // first call. The server needs it until the ClientHello is processed,
        // which may span several records.
        let pass_alpn = if self.is_server() {
            self.sizes.is_none()
        } else {
            !self.have_ctxt
        };
        if pass_alpn && let Some(alpn) = &self.alpn {
            in_bufs[2] = sec_buffer(
                SECBUFFER_APPLICATION_PROTOCOLS,
                buffer_len(alpn.len())?,
                alpn.as_ptr().cast_mut().cast(),
            );
        }
        // in a client's TLS 1.2 renegotiation, the flight is held until the
        // server certificate is checked, as with a verifier
        let renegotiating =
            !self.is_server() && self.sizes.is_some() && self.version != Some(TlsVersion::Tls13);
        // a server's flight is held until the client certificate is checked
        let verifying_client = self.client_verifier.is_some() && self.sizes.is_none();
        let mut held_out = (self.verifier.is_some() || renegotiating || verifying_client)
            .then(ntex_bytes::BytePages::default);
        let in_desc = buffer_desc(&mut in_bufs);
        let (status, has_token) = match &mut held_out {
            Some(buf) => self.step(&raw const in_desc, buf),
            None => self.step(&raw const in_desc, output),
        };
        self.awaiting_peer = status == SEC_I_CONTINUE_NEEDED || status == SEC_E_INCOMPLETE_MESSAGE;

        if status == SEC_I_INCOMPLETE_CREDENTIALS && !mem::replace(&mut self.cert_requested, true) {
            if let Some(mut buf) = held_out {
                buf.move_to(output);
            }
            // The server asks for a client certificate. The same input
            // continues the handshake without one.
            return Ok(HandshakeState::Continue);
        }
        if status == SEC_E_INCOMPLETE_MESSAGE {
            if let Some(mut buf) = held_out {
                buf.move_to(output);
            }
            return Ok(HandshakeState::NeedRead);
        }
        if status != SEC_E_OK && status != SEC_I_CONTINUE_NEEDED {
            if let Some(mut buf) = held_out {
                buf.move_to(output);
            }
            if !has_token {
                // Best effort. Some failures, e.g. of certificate validation,
                // come without an alert.
                let _ = self.fatal_alert(status, output);
            }
            return Err(sspi_error(self.step_name(), status));
        }

        let mut consumed = 0;
        let mut extra = 0;
        if let Some(src) = input {
            extra = extra_len(&in_bufs);
            consumed = len.saturating_sub(extra);
            if consumed != 0 {
                if self.verifier.is_some()
                    && let Err(err) = self.server_handshake.feed(&src[..consumed])
                {
                    output.put_slice(&plaintext_fatal_alert(SEC_E_UNTRUSTED_ROOT));
                    return Err(err);
                }
                // TLS 1.2 encrypts the handshake records after ChangeCipherSpec
                self.coalesce &= !records(&src[..consumed])
                    .any(|(content_type, _)| content_type == CONTENT_CHANGE_CIPHER_SPEC);
                src.advance_to(consumed);
            }
        }

        if status == SEC_E_OK && self.sizes.is_none() {
            self.established();
        }
        if let Some(flight) = held_out {
            self.send_held(flight, renegotiating, status == SEC_E_OK, output)?;
        }

        if status == SEC_E_OK {
            self.query_stream_sizes()?;
            Ok(HandshakeState::Done)
        } else if consumed != 0 && (extra != 0 || held != 0) {
            Ok(HandshakeState::Continue)
        } else {
            Ok(HandshakeState::NeedRead)
        }
    }

    /// Sends a flight held by `handshake_step` once the peer certificate is checked.
    ///
    /// On a client, a failed check drops the flight. The custom-roots verifier
    /// checks the certificate, except in a TLS 1.2 `renegotiation`, where it is
    /// compared with the initial handshake's certificate instead.
    ///
    /// On a server, the client verifier checks the certificate once the
    /// handshake is `done`, see [`verify_client`](Self::verify_client).
    fn send_held(
        &mut self,
        mut flight: ntex_bytes::BytePages,
        renegotiation: bool,
        done: bool,
        output: &mut ntex_bytes::BytePages,
    ) -> io::Result<()> {
        if self.is_server() {
            if done {
                self.verify_client(&mut flight, output)?;
            }
        } else if renegotiation {
            self.check_server_cert(done, &flight, output)?;
        } else if self.verify_server(done, output)? {
            self.verifier = None;
            self.server_handshake = ServerHandshake::default();
        }
        flight.move_to(output);
        Ok(())
    }

    /// Caches the protocol version, ALPN and, on a client, the server
    /// certificate of the completed initial handshake.
    fn established(&mut self) {
        // Schannel does not report the protocol after a post-handshake
        // message, e.g. a TLS 1.3 session ticket
        self.negotiated_alpn = self.query_alpn_protocol();
        self.version = self.protocol_version();
        if !self.is_server() {
            self.server_cert = self.peer_cert();
        }
    }

    /// Fails a client's TLS 1.2 renegotiation that changes the server certificate.
    ///
    /// Runs after every step, before the step's `flight` is sent. It fails once
    /// SSPI reports a certificate other than the initial handshake's. SSPI must
    /// report a certificate once the renegotiation is `done`.
    ///
    /// Schannel reports the new certificate only then, after the client's
    /// flight was sent, including a requested client certificate. In that case
    /// a fatal alert is appended to `output`. A certificate reported earlier
    /// drops the flight without an alert, because the flight switched SSPI to
    /// write keys the peer doesn't have.
    fn check_server_cert(
        &mut self,
        done: bool,
        flight: &ntex_bytes::BytePages,
        output: &mut ntex_bytes::BytePages,
    ) -> io::Result<()> {
        match self.peer_cert() {
            None if !done => return Ok(()),
            cert if cert == self.server_cert => return Ok(()),
            _ => {}
        }
        if flight.is_empty() {
            let _ = self.fatal_alert(SEC_E_CERT_UNKNOWN, output);
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "Server certificate changed during renegotiation",
        ))
    }

    /// Validates the server certificate with the custom-roots verifier, if any.
    ///
    /// Returns `Ok(true)` once the certificate is verified. Returns `Ok(false)`
    /// when SSPI has not exposed a server certificate yet and `require_cert` is
    /// `false`.
    ///
    /// On failure, writes a plaintext fatal alert to `output`. The alert is
    /// plaintext because the client's held flight was not sent, so the peer has
    /// not switched client keys.
    fn verify_server(
        &mut self,
        require_cert: bool,
        output: &mut ntex_bytes::BytePages,
    ) -> io::Result<bool> {
        let (Some(verifier), Role::Client(target)) = (&self.verifier, &self.role) else {
            return Ok(false);
        };
        let res = if let Some(leaf) = self.remote_cert() {
            verifier.verify(&leaf, target, SystemTime::now())
        } else if let Some(certs) = self.server_handshake.certificates() {
            verifier.verify_chain(&certs, target, SystemTime::now())
        } else if !require_cert {
            return Ok(false);
        } else {
            output.put_slice(&plaintext_fatal_alert(SEC_E_UNTRUSTED_ROOT));
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "Server certificate was rejected: no certificate",
            ));
        };
        if let Err((status, err)) = res {
            output.put_slice(&plaintext_fatal_alert(status));
            return Err(err);
        }
        Ok(true)
    }

    /// Validates the client certificate with the server's client verifier, if any.
    ///
    /// Runs once the initial handshake is complete, before the server's last
    /// `flight` is sent. On failure, appends a fatal alert to `output`.
    ///
    /// In TLS 1.2, the alert is plaintext and replaces the server's
    /// `ChangeCipherSpec` and `Finished`, so the client never sees its
    /// handshake complete. Otherwise, the alert follows the flight, best
    /// effort. This is the case in TLS 1.3, for example, where the server's
    /// `Finished` was sent earlier.
    ///
    /// A client verifier comes from a `TlsServerConfig`, which never enables
    /// TLS 1.0 or 1.1.
    fn verify_client(
        &mut self,
        flight: &mut ntex_bytes::BytePages,
        output: &mut ntex_bytes::BytePages,
    ) -> io::Result<()> {
        let Some(verifier) = self.client_verifier.clone() else {
            return Ok(());
        };
        let result = match self.peer_cert_chain() {
            Some(mut chain) => {
                let leaf = chain.remove(0);
                match crate::x509::PeerCerts::from_der(leaf, chain) {
                    Ok(peer) => match verifier.roots.is_trusted(&peer, SystemTime::now()) {
                        Ok(_) => Ok(()),
                        Err(TrustError::Unauthenticated(msg) | TrustError::Internal(msg)) => {
                            Err((SEC_E_UNTRUSTED_ROOT, msg.to_string()))
                        }
                    },
                    Err(e) => Err((
                        SEC_E_CERT_UNKNOWN,
                        format!("Client certificate was rejected: {e}"),
                    )),
                }
            }
            None if verifier.required => Err((
                SEC_I_INCOMPLETE_CREDENTIALS,
                "Client certificate was rejected: no certificate".to_string(),
            )),
            None => Ok(()),
        };
        if let Err((status, msg)) = result {
            if self.version == Some(TlsVersion::Tls12) && !flight.is_empty() {
                // the client has not received the server's `ChangeCipherSpec`
                output.put_slice(&plaintext_fatal_alert(status));
            } else {
                flight.move_to(output);
                let _ = self.fatal_alert(status, output);
            }
            return Err(io::Error::new(io::ErrorKind::InvalidData, msg));
        }
        Ok(())
    }

    /// Refuses a TLS 1.2 or earlier renegotiation on the server, or on any
    /// connection that has already sent `close_notify`.
    ///
    /// On a server, Schannel would complete the renegotiation without the
    /// client verifier, and the client could replace or drop the verified
    /// certificate. After `close_notify`, no further handshake messages may be
    /// sent. TLS 1.3 post-handshake messages, such as key updates, are allowed.
    ///
    /// A refusal fails with `InvalidData`. While streaming, it first appends a
    /// fatal alert to `output`, best effort.
    pub(super) fn check_renegotiation(
        &mut self,
        closed: bool,
        output: &mut ntex_bytes::BytePages,
    ) -> io::Result<()> {
        if self.version == Some(TlsVersion::Tls13) {
            return Ok(());
        }
        if !closed && !self.is_server() {
            return Ok(());
        }
        if !closed {
            // sent as `handshake_failure`, because `no_renegotiation` is only a warning
            let _ = self.fatal_alert(SEC_I_RENEGOTIATE, output);
        }
        Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "TLS renegotiation is not supported",
        ))
    }

    /// Reads the server name and ALPN protocols of the complete `ClientHello`
    /// at the start of `src`.
    ///
    /// This runs before Schannel creates the server context. Only the
    /// `ClientHello` is read, not the handshake data after it. A `ClientHello`
    /// that no record can hold has no server name.
    ///
    /// Without a common ALPN protocol, it either disables ALPN for this
    /// connection, or appends a fatal `no_application_protocol` alert to
    /// `output` and fails. Schannel alone would fail without an alert.
    fn client_hello(&mut self, src: &[u8], output: &mut ntex_bytes::BytePages) -> io::Result<()> {
        let Some(msg) = first_handshake_message(src) else {
            self.servername = None;
            return Ok(());
        };
        self.servername = hello_servername(src, &msg);
        let mismatch = self.alpn.as_deref().is_some_and(|alpn| {
            client_hello_alpn(&msg).is_some_and(|offered| {
                // the configured protocols follow the list headers
                let configured = alpn.get(ALPN_BUFFER_HEADER..).unwrap_or_default();
                !alpn_protocols(offered).any(|p| alpn_protocols(configured).any(|c| c == p))
            })
        });
        if !mismatch {
            Ok(())
        } else if self.ignore_alpn_mismatch {
            self.alpn = None;
            Ok(())
        } else {
            output.put_slice(&NO_APPLICATION_PROTOCOL_ALERT);
            Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "TLS client offered no supported ALPN protocol",
            ))
        }
    }

    /// Calls `InitializeSecurityContextW` or `AcceptSecurityContext` and
    /// appends the output token to `output`.
    ///
    /// Returns the status and whether a token was produced. SSPI-allocated
    /// output is copied and freed before returning.
    ///
    /// `input` must be null or describe buffers that are valid for the
    /// duration of the call.
    fn step(
        &mut self,
        input: *const SecBufferDesc,
        output: &mut ntex_bytes::BytePages,
    ) -> (windows_sys::core::HRESULT, bool) {
        let mut out_buf = sec_buffer(SECBUFFER_TOKEN, 0, ptr::null_mut());
        let mut out_desc = buffer_desc(slice::from_mut(&mut out_buf));
        let mut attrs = 0u32;
        let mut expiry = 0i64;
        let ctxt = if self.have_ctxt {
            &raw const self.ctxt
        } else {
            ptr::null()
        };
        // SAFETY: the credentials handle is kept alive by `cred`, `ctxt` is null
        // or a live context, `input` is null or valid per this method's contract,
        // and the output pointers are locals that outlive the call.
        let status = unsafe {
            match &self.role {
                Role::Client(target) => InitializeSecurityContextW(
                    &raw const self.cred.handle,
                    ctxt,
                    target.as_ptr(),
                    ISC_FLAGS,
                    0,
                    SECURITY_NATIVE_DREP,
                    input,
                    0,
                    &raw mut self.ctxt,
                    &raw mut out_desc,
                    &raw mut attrs,
                    &raw mut expiry,
                ),
                Role::Server(flags) => AcceptSecurityContext(
                    &raw const self.cred.handle,
                    ctxt,
                    input,
                    *flags,
                    SECURITY_NATIVE_DREP,
                    &raw mut self.ctxt,
                    &raw mut out_desc,
                    &raw mut attrs,
                    &raw mut expiry,
                ),
            }
        };
        // the server context is not created until the ClientHello is complete
        self.have_ctxt |= self.ctxt.dwLower != 0 || self.ctxt.dwUpper != 0;
        let has_token = !out_buf.pvBuffer.is_null() && out_buf.cbBuffer != 0;
        // SAFETY: `ISC_FLAGS` and `ASC_FLAGS` request `*_ALLOCATE_MEMORY`, so a
        // non-null `out_buf` token is owned by this call and freed only here.
        unsafe { take_token(&out_buf, output) };
        (status, has_token)
    }

    /// Names the role-specific SSPI operation for error diagnostics.
    fn step_name(&self) -> &'static str {
        if self.is_server() {
            "AcceptSecurityContext"
        } else {
            "InitializeSecurityContextW"
        }
    }

    /// Generates a `close_notify` alert and appends it to `output`.
    pub(super) fn close_notify(&mut self, output: &mut ntex_bytes::BytePages) -> io::Result<()> {
        let mut token = SCHANNEL_SHUTDOWN;
        self.control_token(&mut token, "SCHANNEL_SHUTDOWN", output)
    }

    /// Generates a fatal alert for a failed handshake and appends it to `output`.
    fn fatal_alert(
        &mut self,
        status: windows_sys::core::HRESULT,
        output: &mut ntex_bytes::BytePages,
    ) -> io::Result<()> {
        let mut token = SCHANNEL_ALERT_TOKEN {
            dwTokenType: SCHANNEL_ALERT,
            dwAlertType: TLS1_ALERT_FATAL,
            dwAlertNumber: alert_number(status),
        };
        self.control_token(&mut token, "SCHANNEL_ALERT", output)
    }

    /// Applies a control token and appends the resulting record to `output`.
    ///
    /// `T` must be the Windows-defined token layout that matches its discriminator.
    /// Does nothing before SSPI has created a context, because there is no
    /// session to send the record on yet.
    fn control_token<T>(
        &mut self,
        token: &mut T,
        name: &'static str,
        output: &mut ntex_bytes::BytePages,
    ) -> io::Result<()> {
        if !self.have_ctxt {
            return Ok(());
        }
        let mut in_buf = sec_buffer(
            SECBUFFER_TOKEN,
            u32::try_from(mem::size_of::<T>()).expect("control token size fits u32"),
            ptr::from_mut(token).cast(),
        );
        let in_desc = buffer_desc(slice::from_mut(&mut in_buf));
        // SAFETY: the context is live, the caller guarantees a `T` matching the
        // token layout, and `in_buf` borrows `token` for the duration of the call.
        let status = unsafe { ApplyControlToken(&raw const self.ctxt, &raw const in_desc) };
        if status != SEC_E_OK {
            return Err(sspi_error(name, status));
        }

        let (status, _) = self.step(ptr::null(), output);
        if status == SEC_E_OK || status == SEC_I_CONTEXT_EXPIRED {
            Ok(())
        } else {
            Err(sspi_error(name, status))
        }
    }

    /// Returns cached record overhead and maximum plaintext size, querying SSPI on first use.
    fn query_stream_sizes(&mut self) -> io::Result<SecPkgContext_StreamSizes> {
        if let Some(sizes) = self.sizes {
            return Ok(sizes);
        }

        let mut sizes = SecPkgContext_StreamSizes::default();
        // SAFETY: `sizes` is the structure documented for `SECPKG_ATTR_STREAM_SIZES`,
        // and an invalid handle is reported as an error status.
        let status = unsafe {
            QueryContextAttributesW(
                &raw const self.ctxt,
                SECPKG_ATTR_STREAM_SIZES,
                (&raw mut sizes).cast(),
            )
        };
        if status != SEC_E_OK {
            return Err(sspi_error(
                "QueryContextAttributesW(SECPKG_ATTR_STREAM_SIZES)",
                status,
            ));
        }
        self.sizes = Some(sizes);
        Ok(sizes)
    }

    /// Encrypts all pending plaintext pages from `src` into `dst`.
    pub(super) fn encrypt_pages(
        &mut self,
        src: &mut ntex_bytes::BytePages,
        dst: &mut ntex_bytes::BytePages,
    ) -> io::Result<()> {
        while self.encrypt(src, dst)? {}
        Ok(())
    }

    /// Encrypts one TLS record from the leading pages of `src` into `dst`.
    ///
    /// Returns `false` if `src` is empty. The record is encrypted in place in
    /// the free space of the current destination page and is shrunk to fit.
    /// When the page has almost no room left, the record goes to a separate
    /// frame of at most one page.
    fn encrypt(
        &mut self,
        src: &mut ntex_bytes::BytePages,
        dst: &mut ntex_bytes::BytePages,
    ) -> io::Result<bool> {
        /// Smallest plaintext chunk worth encrypting into the rest of the destination page.
        const MIN_RECORD: usize = 1024;

        let sizes = self.query_stream_sizes()?;
        let len = cmp::min(src.len(), sizes.cbMaximumMessage as usize);
        if len == 0 {
            return Ok(false);
        }
        let overhead = (sizes.cbHeader + sizes.cbTrailer) as usize;

        // encrypt in place into the current page, allocating one if needed;
        // a full page is pushed out by the next write to `dst`
        let chunk = dst.chunk_mut();
        let avail = chunk.len();
        if avail >= overhead + cmp::min(len, MIN_RECORD) {
            let len = cmp::min(len, avail - overhead);
            let tls_len = self.encrypt_into(src, len, chunk.as_mut_ptr(), sizes)?;
            // SAFETY: `encrypt_into` initialized `tls_len` bytes, at most `avail`.
            unsafe { dst.advance_mut(tls_len) };
            return Ok(true);
        }

        let len = cmp::min(
            len,
            dst.page_size().capacity().saturating_sub(overhead).max(1),
        );
        let mut frame = BytesMut::with_capacity(overhead + len);
        let tls_len = self.encrypt_into(src, len, frame.chunk_mut().as_mut_ptr(), sizes)?;
        // SAFETY: `encrypt_into` initialized `tls_len` bytes, at most the capacity.
        unsafe { frame.advance_mut(tls_len) };
        dst.append(frame);
        Ok(true)
    }

    /// Encrypts the first `len` bytes of `src` into a record at `frame` and
    /// returns the record length.
    ///
    /// `frame` must be valid for writes of the header, `len` bytes, and the
    /// trailer. It must not overlap queued source pages, and `src` must contain
    /// at least `len` bytes.
    ///
    /// Input is consumed before encryption, so an SSPI failure is fatal to the
    /// connection and cannot be retried with the original plaintext.
    fn encrypt_into(
        &mut self,
        src: &mut ntex_bytes::BytePages,
        len: usize,
        frame: *mut u8,
        sizes: SecPkgContext_StreamSizes,
    ) -> io::Result<usize> {
        let header_len = sizes.cbHeader as usize;
        // a record spans pages, because a record per page would add a small
        // record for each page that does not fill one
        let mut copied = 0;
        while copied < len {
            let mut page = src.take().expect("src holds len bytes");
            let n = cmp::min(page.len(), len - copied);
            // SAFETY: `header_len + copied + n` is within the frame, which the
            // caller guarantees does not overlap the source pages.
            unsafe {
                ptr::copy_nonoverlapping(page.as_ptr(), frame.add(header_len + copied), n);
            }
            copied += n;
            page.advance_to(n);
            src.prepend(page);
        }

        // SAFETY: both offsets are within the frame, see the method contract.
        let (data, trailer) = unsafe { (frame.add(header_len), frame.add(header_len + len)) };
        let sent = [
            sizes.cbHeader,
            u32::try_from(len).expect("TLS message length fits u32"),
            sizes.cbTrailer,
        ];
        let mut bufs = [
            sec_buffer(SECBUFFER_STREAM_HEADER, sent[0], frame.cast()),
            sec_buffer(SECBUFFER_DATA, sent[1], data.cast()),
            sec_buffer(SECBUFFER_STREAM_TRAILER, sent[2], trailer.cast()),
            EMPTY_BUFFER,
        ];
        let desc = buffer_desc(&mut bufs);
        // SAFETY: the buffers describe the frame, valid for header, data and trailer.
        let status = unsafe { EncryptMessage(&raw const self.ctxt, 0, &raw const desc, 0) };
        if status != SEC_E_OK {
            return Err(sspi_error("EncryptMessage", status));
        }
        encrypted_len(&bufs, sent)
    }

    /// Decrypts one complete record and appends plaintext to `dst`.
    ///
    /// Incomplete input is kept unchanged. A post-handshake message returns
    /// `Renegotiate`, so the filter can resume SSPI negotiation. When the peer
    /// closes the connection, trailing ciphertext is discarded and `Closed` is
    /// returned.
    pub(super) fn decrypt(
        &mut self,
        src: &mut BytesMut,
        dst: &mut BytesMut,
    ) -> io::Result<Decrypted> {
        if src.is_empty() {
            return Ok(Decrypted::Pending);
        }

        // one record at a time: a TLS 1.2 `HelloRequest` followed by more
        // records is not consumed, and application data after it cannot be
        // decrypted during the renegotiation
        let record_len = match src.get(..5) {
            Some(&[_, _, _, hi, lo]) => 5 + usize::from(u16::from_be_bytes([hi, lo])),
            _ => return Ok(Decrypted::Pending),
        };
        if record_len > src.len() {
            // Schannel would report SEC_E_INCOMPLETE_MESSAGE
            return Ok(Decrypted::Pending);
        }
        let mut bufs = [
            sec_buffer(
                SECBUFFER_DATA,
                buffer_len(record_len)?,
                src.as_mut_ptr().cast(),
            ),
            EMPTY_BUFFER,
            EMPTY_BUFFER,
            EMPTY_BUFFER,
        ];
        let desc = buffer_desc(&mut bufs);
        let mut qop = 0u32;
        // SAFETY: the data buffer covers the first `record_len <= src.len()` bytes
        // of `src`, which SSPI decrypts in place.
        let status =
            unsafe { DecryptMessage(&raw const self.ctxt, &raw const desc, 0, &raw mut qop) };

        match status {
            SEC_E_OK => {}
            SEC_I_RENEGOTIATE => self.awaiting_peer = false,
            SEC_E_INCOMPLETE_MESSAGE => return Ok(Decrypted::Pending),
            SEC_I_CONTEXT_EXPIRED => {
                // the peer sent close_notify, and data after it is ignored
                src.clear();
                return Ok(Decrypted::Closed);
            }
            _ => return Err(sspi_error("DecryptMessage", status)),
        }

        let (data, extra) = decrypted_parts(&src[..record_len], &bufs)?;
        if let Some(data) = data {
            dst.put_slice(data);
        }
        let produced = data.is_some();
        let consumed = record_len.saturating_sub(extra);
        if consumed != 0 {
            src.advance_to(consumed);
        }
        Ok(if status == SEC_I_RENEGOTIATE {
            // a post-handshake message (TLS 1.3 session ticket, key update) or a
            // TLS 1.2 renegotiation: the rest of the input goes to ISC or ASC
            Decrypted::Renegotiate
        } else if produced || consumed != 0 {
            Decrypted::Progress
        } else {
            Decrypted::Pending
        })
    }

    /// Acquires an owned peer certificate context, or returns `None` if unavailable.
    fn remote_cert(&self) -> Option<CertContext> {
        let mut cert: *mut CERT_CONTEXT = ptr::null_mut();
        // SAFETY: the context handle is live, `cert` receives an owned context reference.
        let status = unsafe {
            QueryContextAttributesW(
                &raw const self.ctxt,
                SECPKG_ATTR_REMOTE_CERT_CONTEXT,
                (&raw mut cert).cast(),
            )
        };
        if status == SEC_E_OK {
            // SAFETY: on success the caller owns the returned reference.
            unsafe { CertContext::from_raw(cert) }
        } else {
            None
        }
    }

    /// The peer's end-entity certificate in DER encoding.
    pub(super) fn peer_cert(&self) -> Option<Vec<u8>> {
        self.remote_cert().map(|cert| cert.der().to_vec())
    }

    /// Copies the peer's leaf certificate and the certificates in its associated
    /// store as DER.
    ///
    /// Issuers are ordered by matching encoded subject and issuer names, not by
    /// signature or trust validation. Unrelated certificates are kept after the
    /// matched issuer sequence.
    pub(super) fn peer_cert_chain(&self) -> Option<Vec<Bytes>> {
        /// Owned certificate and names used to order the peer's store entries.
        struct Entry {
            /// Complete encoded certificate.
            der: Vec<u8>,
            /// Encoded subject name used to match an issuer.
            subject: Vec<u8>,
            /// Encoded issuer name used to find the next certificate.
            issuer: Vec<u8>,
        }
        let entry = |cert: &crate::win::Cert| Entry {
            der: cert.der().to_vec(),
            subject: cert.subject_name().to_vec(),
            issuer: cert.issuer_name().to_vec(),
        };

        let leaf = self.remote_cert()?;
        let mut chain = vec![entry(&leaf)];

        // the store of the remote certificate holds the certificates sent by the peer
        let mut certs = Vec::new();
        leaf.for_each_in_store(|cert| {
            let cert = entry(cert);
            if cert.der != chain[0].der {
                certs.push(cert);
            }
        });

        // order by issuer, unrelated certificates go last
        while let Some(idx) = certs
            .iter()
            .position(|cert| cert.subject == chain[chain.len() - 1].issuer)
        {
            chain.push(certs.remove(idx));
        }
        chain.extend(certs);
        Some(
            chain
                .into_iter()
                .map(|cert| Bytes::from(cert.der))
                .collect(),
        )
    }

    /// The negotiated protocol version.
    pub(super) fn protocol_version(&self) -> Option<TlsVersion> {
        let mut info = SecPkgContext_ConnectionInfo::default();
        // SAFETY: `info` is the structure documented for `SECPKG_ATTR_CONNECTION_INFO`,
        // and an invalid handle is reported as an error status.
        let status = unsafe {
            QueryContextAttributesW(
                &raw const self.ctxt,
                SECPKG_ATTR_CONNECTION_INFO,
                (&raw mut info).cast(),
            )
        };
        if status == SEC_E_OK {
            tls_version(info.dwProtocol)
        } else {
            None
        }
    }

    /// The negotiated cipher suite.
    pub(super) fn cipher(&self) -> Option<TlsCipher> {
        let mut info = SecPkgContext_CipherInfo {
            dwVersion: SECPKGCONTEXT_CIPHERINFO_V1,
            ..Default::default()
        };
        // SAFETY: `info` is the structure documented for `SECPKG_ATTR_CIPHER_INFO`,
        // and an invalid handle is reported as an error status.
        let status = unsafe {
            QueryContextAttributesW(
                &raw const self.ctxt,
                SECPKG_ATTR_CIPHER_INFO,
                (&raw mut info).cast(),
            )
        };
        if status != SEC_E_OK {
            return None;
        }
        let id = u16::try_from(info.dwCipherSuite).ok()?;
        Some(TlsCipher {
            id,
            name: cipher_name(id),
        })
    }

    /// Returns the ALPN result cached from the initial handshake. The result
    /// stays available after session tickets.
    pub(super) fn alpn_protocol(&self) -> Option<&[u8]> {
        self.negotiated_alpn.as_deref()
    }

    /// Copies a successfully negotiated ALPN identifier from the current SSPI context.
    fn query_alpn_protocol(&self) -> Option<Vec<u8>> {
        let mut proto = SecPkgContext_ApplicationProtocol::default();
        // SAFETY: `proto` is the structure documented for
        // `SECPKG_ATTR_APPLICATION_PROTOCOL`, and an invalid handle is reported as
        // an error status.
        let status = unsafe {
            QueryContextAttributesW(
                &raw const self.ctxt,
                SECPKG_ATTR_APPLICATION_PROTOCOL,
                (&raw mut proto).cast(),
            )
        };
        if status == SEC_E_OK
            && proto.ProtoNegoStatus == SecApplicationProtocolNegotiationStatus_Success
            && proto.ProtocolIdSize != 0
        {
            Some(proto.ProtocolId[..proto.ProtocolIdSize as usize].to_vec())
        } else {
            None
        }
    }
}

impl Drop for Context {
    fn drop(&mut self) {
        if self.have_ctxt {
            // SAFETY: the context is owned and deleted once, before `cred` drops.
            unsafe {
                DeleteSecurityContext(&raw const self.ctxt);
            }
        }
    }
}

/// Client flags requesting stream confidentiality, sequencing, and allocated error tokens.
const ISC_FLAGS: u32 = ISC_REQ_SEQUENCE_DETECT
    | ISC_REQ_REPLAY_DETECT
    | ISC_REQ_CONFIDENTIALITY
    | ISC_REQ_ALLOCATE_MEMORY
    | ISC_REQ_EXTENDED_ERROR
    | ISC_REQ_STREAM;

/// Server stream flags before optional client-certificate authentication is added.
const ASC_FLAGS: u32 = ASC_REQ_SEQUENCE_DETECT
    | ASC_REQ_REPLAY_DETECT
    | ASC_REQ_CONFIDENTIALITY
    | ASC_REQ_ALLOCATE_MEMORY
    | ASC_REQ_EXTENDED_ERROR
    | ASC_REQ_STREAM;

/// TLS change-cipher-spec record content type.
const CONTENT_CHANGE_CIPHER_SPEC: u8 = 20;
/// TLS handshake record content type.
const CONTENT_HANDSHAKE: u8 = 22;
/// TLS `ClientHello` handshake message type.
const HANDSHAKE_CLIENT_HELLO: u8 = 1;
/// TLS `Certificate` handshake message type.
const HANDSHAKE_CERTIFICATE: u8 = 11;
/// The largest plaintext record payload.
const MAX_RECORD: usize = 16 * 1024;
/// The largest handshake data held back until a message is complete.
const MAX_HELD_HANDSHAKE: usize = 64 * 1024;
/// Maximum plaintext server handshake bytes buffered for TLS 1.2 custom-roots verification.
const MAX_SERVER_HANDSHAKE: usize = 256 * 1024;
/// Maximum record count scanned while reassembling one plaintext handshake message.
const MAX_HELD_HANDSHAKE_RECORDS: usize = 1024;

/// Protocol version of `SecPkgContext_ConnectionInfo::dwProtocol`.
fn tls_version(protocol: u32) -> Option<TlsVersion> {
    match protocol {
        SP_PROT_TLS1_0_CLIENT | SP_PROT_TLS1_0_SERVER => Some(TlsVersion::Tls10),
        SP_PROT_TLS1_1_CLIENT | SP_PROT_TLS1_1_SERVER => Some(TlsVersion::Tls11),
        SP_PROT_TLS1_2_CLIENT | SP_PROT_TLS1_2_SERVER => Some(TlsVersion::Tls12),
        SP_PROT_TLS1_3_CLIENT | SP_PROT_TLS1_3_SERVER => Some(TlsVersion::Tls13),
        _ => None,
    }
}

/// IANA name of a cipher suite supported by Schannel.
fn cipher_name(id: u16) -> Option<&'static str> {
    Some(match id {
        0x0001 => "TLS_RSA_WITH_NULL_MD5",
        0x0002 => "TLS_RSA_WITH_NULL_SHA",
        0x0004 => "TLS_RSA_WITH_RC4_128_MD5",
        0x0005 => "TLS_RSA_WITH_RC4_128_SHA",
        0x0009 => "TLS_RSA_WITH_DES_CBC_SHA",
        0x000A => "TLS_RSA_WITH_3DES_EDE_CBC_SHA",
        0x0012 => "TLS_DHE_DSS_WITH_DES_CBC_SHA",
        0x0013 => "TLS_DHE_DSS_WITH_3DES_EDE_CBC_SHA",
        0x002F => "TLS_RSA_WITH_AES_128_CBC_SHA",
        0x0032 => "TLS_DHE_DSS_WITH_AES_128_CBC_SHA",
        0x0033 => "TLS_DHE_RSA_WITH_AES_128_CBC_SHA",
        0x0035 => "TLS_RSA_WITH_AES_256_CBC_SHA",
        0x0038 => "TLS_DHE_DSS_WITH_AES_256_CBC_SHA",
        0x0039 => "TLS_DHE_RSA_WITH_AES_256_CBC_SHA",
        0x003B => "TLS_RSA_WITH_NULL_SHA256",
        0x003C => "TLS_RSA_WITH_AES_128_CBC_SHA256",
        0x003D => "TLS_RSA_WITH_AES_256_CBC_SHA256",
        0x0040 => "TLS_DHE_DSS_WITH_AES_128_CBC_SHA256",
        0x006A => "TLS_DHE_DSS_WITH_AES_256_CBC_SHA256",
        0x009C => "TLS_RSA_WITH_AES_128_GCM_SHA256",
        0x009D => "TLS_RSA_WITH_AES_256_GCM_SHA384",
        0x009E => "TLS_DHE_RSA_WITH_AES_128_GCM_SHA256",
        0x009F => "TLS_DHE_RSA_WITH_AES_256_GCM_SHA384",
        0x00A8 => "TLS_PSK_WITH_AES_128_GCM_SHA256",
        0x00A9 => "TLS_PSK_WITH_AES_256_GCM_SHA384",
        0x00AE => "TLS_PSK_WITH_AES_128_CBC_SHA256",
        0x00AF => "TLS_PSK_WITH_AES_256_CBC_SHA384",
        0x00B0 => "TLS_PSK_WITH_NULL_SHA256",
        0x00B1 => "TLS_PSK_WITH_NULL_SHA384",
        0x1301 => "TLS_AES_128_GCM_SHA256",
        0x1302 => "TLS_AES_256_GCM_SHA384",
        0x1303 => "TLS_CHACHA20_POLY1305_SHA256",
        0xC009 => "TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA",
        0xC00A => "TLS_ECDHE_ECDSA_WITH_AES_256_CBC_SHA",
        0xC013 => "TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA",
        0xC014 => "TLS_ECDHE_RSA_WITH_AES_256_CBC_SHA",
        0xC023 => "TLS_ECDHE_ECDSA_WITH_AES_128_CBC_SHA256",
        0xC024 => "TLS_ECDHE_ECDSA_WITH_AES_256_CBC_SHA384",
        0xC027 => "TLS_ECDHE_RSA_WITH_AES_128_CBC_SHA256",
        0xC028 => "TLS_ECDHE_RSA_WITH_AES_256_CBC_SHA384",
        0xC02B => "TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256",
        0xC02C => "TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384",
        0xC02F => "TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256",
        0xC030 => "TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384",
        0xCCA8 => "TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256",
        0xCCA9 => "TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256",
        _ => return None,
    })
}

/// Alert sent for a failed handshake.
fn alert_number(status: windows_sys::core::HRESULT) -> u32 {
    match status {
        SEC_E_UNTRUSTED_ROOT => TLS1_ALERT_UNKNOWN_CA,
        SEC_E_CERT_EXPIRED => TLS1_ALERT_CERTIFICATE_EXPIRED,
        CRYPT_E_REVOKED => TLS1_ALERT_CERTIFICATE_REVOKED,
        SEC_E_WRONG_PRINCIPAL | SEC_E_CERT_UNKNOWN => TLS1_ALERT_BAD_CERTIFICATE,
        _ => TLS1_ALERT_HANDSHAKE_FAILURE,
    }
}

/// Plaintext fatal TLS 1.2 alert record for a failed handshake before the
/// peer expects encrypted records.
fn plaintext_fatal_alert(status: windows_sys::core::HRESULT) -> [u8; 7] {
    [
        21,
        3,
        3,
        0,
        2,
        2,
        u8::try_from(alert_number(status)).unwrap_or(40),
    ]
}

/// The complete handshake message at the start of the leading handshake
/// records of `src`.
///
/// The message is borrowed when the first record holds it.
fn first_handshake_message(src: &[u8]) -> Option<Cow<'_, [u8]>> {
    let complete = |msg: &[u8]| match *msg {
        [a, b, c, d, ..] => Some(message_size([a, b, c, d])).filter(|size| *size <= msg.len()),
        _ => None,
    };
    let mut payloads = records(src)
        .take_while(|(ty, _)| *ty == CONTENT_HANDSHAKE)
        .map(|(_, payload)| payload);
    let first = payloads.next()?;
    if let Some(size) = complete(first) {
        return Some(Cow::Borrowed(&first[..size]));
    }
    let mut msg = first.to_vec();
    loop {
        msg.extend_from_slice(payloads.next()?);
        if let Some(size) = complete(&msg) {
            msg.truncate(size);
            return Some(Cow::Owned(msg));
        }
    }
}

/// Server name indication of the `ClientHello` message `msg`, which
/// [`first_handshake_message`] read from `src`.
///
/// Returns `None` if no record can hold the message.
fn hello_servername(src: &[u8], msg: &[u8]) -> Option<String> {
    let len = u16::try_from(msg.len()).ok()?.to_be_bytes();
    // the first record is passed as is when it holds just `msg`
    if src.get(3..5) == Some(&len[..]) {
        return record_servername(&src[..5 + msg.len()]);
    }
    let record = [&[CONTENT_HANDSHAKE, 3, 1][..], &len[..], msg].concat();
    record_servername(&record)
}

/// Server name indication of the single handshake `record`.
fn record_servername(record: &[u8]) -> Option<String> {
    let mut name = ptr::null_mut();
    let mut len = 0u32;
    // SAFETY: `record` is valid for its length, the out pointers are locals.
    let status = unsafe {
        SslGetServerIdentity(
            record.as_ptr(),
            u32::try_from(record.len()).ok()?,
            &raw mut name,
            &raw mut len,
            0,
        )
    };
    if status != SEC_E_OK || name.is_null() || len == 0 {
        return None;
    }
    // the name lies within `record`, so it is located by address rather than
    // read through the pointer
    let name = within(record, name, len as usize)?;
    std::str::from_utf8(name).ok().map(str::to_owned)
}

/// Fatal `no_application_protocol` alert record, sent in plaintext before the
/// server's first handshake message.
///
/// The bytes are: content type alert, TLS 1.2 record version, length 2, level
/// fatal, and description 120.
const NO_APPLICATION_PROTOCOL_ALERT: [u8; 7] = [21, 3, 3, 0, 2, 2, 120];

/// ALPN wire list offered by the `ClientHello` message at the start of `msg`.
///
/// Returns `None` if the message offers no ALPN protocols or is malformed.
/// Schannel then handles the message.
fn client_hello_alpn(msg: &[u8]) -> Option<&[u8]> {
    /// `application_layer_protocol_negotiation` extension type.
    const EXT_ALPN: [u8; 2] = [0, 16];

    let mut src = msg;
    if take(&mut src, 1)? != [HANDSHAKE_CLIENT_HELLO] {
        return None;
    }
    let mut body = take_vec(&mut src, 3)?;
    // legacy_version, random, session_id, cipher_suites, compression_methods
    take(&mut body, 2 + 32)?;
    take_vec(&mut body, 1)?;
    take_vec(&mut body, 2)?;
    take_vec(&mut body, 1)?;
    let mut extensions = take_vec(&mut body, 2)?;
    while !extensions.is_empty() {
        let ty = take(&mut extensions, 2)?;
        let mut data = take_vec(&mut extensions, 2)?;
        if ty == EXT_ALPN {
            let list = take_vec(&mut data, 2)?;
            // the list holds one or more non-empty protocols and nothing follows it
            let mut rest = list;
            while !rest.is_empty() {
                if take_vec(&mut rest, 1)?.is_empty() {
                    return None;
                }
            }
            return (data.is_empty() && !list.is_empty()).then_some(list);
        }
    }
    None
}

/// Protocols of an ALPN wire list, up to the first malformed entry.
fn alpn_protocols(mut wire: &[u8]) -> impl Iterator<Item = &[u8]> {
    std::iter::from_fn(move || take_vec(&mut wire, 1))
}

/// Extracts the DER certificate chain from a server's plaintext TLS 1.2
/// handshake stream once a complete `Certificate` message is present.
fn tls12_server_certificates(mut stream: &[u8]) -> Option<Vec<&[u8]>> {
    while let Some(header) = take(&mut stream, 1) {
        let ty = header[0];
        let mut body = take_vec(&mut stream, 3)?;
        if ty == HANDSHAKE_CERTIFICATE {
            let mut list = take_vec(&mut body, 3)?;
            if !body.is_empty() {
                return None;
            }
            let mut certs = Vec::new();
            while !list.is_empty() {
                certs.push(take_vec(&mut list, 3)?);
            }
            return Some(certs);
        }
    }
    None
}

/// Splits `len` bytes off the front of `src`.
fn take<'a>(src: &mut &'a [u8], len: usize) -> Option<&'a [u8]> {
    let (head, rest) = src.split_at_checked(len)?;
    *src = rest;
    Some(head)
}

/// Splits a vector with a big-endian length prefix of `prefix` bytes off the
/// front of `src`.
fn take_vec<'a>(src: &mut &'a [u8], prefix: usize) -> Option<&'a [u8]> {
    let len = take(src, prefix)?
        .iter()
        .fold(0, |len, byte| (len << 8) | usize::from(*byte));
    take(src, len)
}

/// Content type and payload of the complete records at the start of `src`.
fn records(mut src: &[u8]) -> impl Iterator<Item = (u8, &[u8])> {
    std::iter::from_fn(move || {
        let [content_type, _, _, hi, lo, rest @ ..] = src else {
            return None;
        };
        let len = usize::from(u16::from_be_bytes([*hi, *lo]));
        let payload = rest.get(..len)?;
        src = &rest[len..];
        Some((*content_type, payload))
    })
}

/// Length of the leading handshake and change cipher spec records of `src`,
/// including an incomplete one.
pub(super) fn handshake_records_len(src: &[u8]) -> usize {
    let is_handshake = |ty: u8| ty == CONTENT_HANDSHAKE || ty == CONTENT_CHANGE_CIPHER_SPEC;
    let len = records(src)
        .take_while(|(ty, _)| is_handshake(*ty))
        .map(|(_, payload)| 5 + payload.len())
        .sum();
    if src.get(len).is_some_and(|ty| is_handshake(*ty)) {
        src.len()
    } else {
        len
    }
}

/// Repacks the complete handshake messages in the leading plaintext
/// handshake records of `src` into as few records as possible.
///
/// Returns the length of these records, or `None` until a message is complete.
///
/// Windows Server 2025 (build 26100) fails with `SEC_E_UNSUPPORTED_FUNCTION`
/// if a `ClientHello` spread over several records is passed in pieces.
///
/// Reassembly limits apply to the message being held, not to the entire
/// flight. Empty records, and messages that exceed the byte or record limit,
/// return `InvalidData`. Trailing incomplete messages and non-handshake
/// records are kept for later steps.
fn coalesce_handshake_records(src: &mut BytesMut) -> io::Result<Option<usize>> {
    // The records are only scanned until a message is complete. Then they are
    // repacked in place.
    let mut rest = &src[..];
    let mut version = [3, 1];
    let mut count = 0;
    // payload length of the scanned records
    let mut total = 0;
    // header of the first message, which may span records
    let mut header = [0; 4];
    let mut complete = 0;
    while let [CONTENT_HANDSHAKE, major, minor, hi, lo, data @ ..] = rest {
        let len = usize::from(u16::from_be_bytes([*hi, *lo]));
        if len == 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "empty TLS handshake record",
            ));
        }
        if count == MAX_HELD_HANDSHAKE_RECORDS {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "TLS handshake message exceeds 1024 records",
            ));
        }
        if data.len() < len {
            break;
        }
        if count == 0 {
            version = [*major, *minor];
        }
        let payload = &data[..len];
        let start = total;
        rest = &data[len..];
        count += 1;
        total += len;

        if start < header.len() {
            let n = (header.len() - start).min(len);
            header[start..start + n].copy_from_slice(&payload[..n]);
        }
        if total < header.len() {
            continue;
        }
        let size = message_size(header);
        if size > MAX_HELD_HANDSHAKE {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "TLS handshake message exceeds 64 KiB",
            ));
        }
        if total < size {
            continue;
        }
        // The first message ends in this record. Add the complete messages
        // that follow it in the same record.
        complete = size;
        while let Some(&[a, b, c, d]) = payload.get(complete - start..complete - start + 4) {
            let size = message_size([a, b, c, d]);
            if total - complete < size {
                break;
            }
            complete += size;
        }
        // Only bound the message being reassembled, not the rest of the flight.
        break;
    }

    if count == 0 {
        return Ok(Some(src.len()));
    }
    if complete == 0 {
        // Schannel reports anything other than the rest of the message
        let waiting = rest.first().is_none_or(|&ty| ty == CONTENT_HANDSHAKE);
        return Ok(if waiting { None } else { Some(src.len()) });
    }
    if count == 1 && complete == total {
        return Ok(Some(src.len()));
    }

    Ok(Some(repack_handshake_records(
        src, count, version, complete, total,
    )))
}

/// Rewrites the leading `count` handshake records of `src`, which hold
/// `total` payload bytes, in place.
///
/// The first `complete` payload bytes go into new records, followed by records
/// for the rest of the payload. Returns the length of the records that hold
/// the first `complete` bytes.
fn repack_handshake_records(
    src: &mut BytesMut,
    count: usize,
    version: [u8; 2],
    complete: usize,
    total: usize,
) -> usize {
    let partial = total - complete;
    let headers = complete.div_ceil(MAX_RECORD) + partial.div_ceil(MAX_RECORD);
    let old = 5 * count + total;
    let new = 5 * headers + total;
    let rest = src.len() - old;

    // Move the payloads together, after the first header. Each one moves
    // left, so the headers that are still to be read stay in place.
    let mut pos = 0;
    let mut end = 5;
    for _ in 0..count {
        let len = usize::from(u16::from_be_bytes([src[pos + 3], src[pos + 4]]));
        if pos + 5 != end {
            src.copy_within(pos + 5..pos + 5 + len, end);
        }
        pos += 5 + len;
        end += len;
    }

    // Move the records that follow to the end of the new records, which is
    // after the payload.
    if new > old {
        src.resize(new + rest, 0);
    }
    if new != old {
        src.copy_within(old..old + rest, new);
        src.truncate(new + rest);
    }

    // Spread the payload over the new records, from the last one, so it
    // moves right over bytes that are already in place.
    let mut idx = headers;
    let mut end = total;
    for part in [partial, complete] {
        let mut left = part;
        // the last record of a part holds the remainder
        let mut size = match part % MAX_RECORD {
            0 => MAX_RECORD,
            n => n,
        };
        while left != 0 {
            idx -= 1;
            let start = end - size;
            let to = 5 * (idx + 1) + start;
            if to != 5 + start {
                src.copy_within(5 + start..5 + end, to);
            }
            let [hi, lo] = u16::try_from(size).unwrap().to_be_bytes();
            src[to - 5..to].copy_from_slice(&[CONTENT_HANDSHAKE, version[0], version[1], hi, lo]);
            left -= size;
            end = start;
            size = MAX_RECORD;
        }
    }
    5 * complete.div_ceil(MAX_RECORD) + complete
}

/// Size of a handshake message, including its type and 24-bit length.
fn message_size([_, a, b, c]: [u8; 4]) -> usize {
    4 + (usize::from(a) << 16 | usize::from(b) << 8 | usize::from(c))
}

/// Copies an SSPI-allocated token to `output` and frees its Windows allocation.
///
/// # Safety
///
/// `buf.pvBuffer` must be null or an SSPI allocation owned by the caller that
/// holds at least `cbBuffer` initialized bytes. Even a zero-length token is
/// released, so the pointer must not be used or freed again after this call.
unsafe fn take_token(buf: &SecBuffer, output: &mut ntex_bytes::BytePages) {
    if !buf.pvBuffer.is_null() {
        if buf.cbBuffer != 0 {
            // SAFETY: the caller guarantees `cbBuffer` initialized bytes at `pvBuffer`.
            let token =
                unsafe { slice::from_raw_parts(buf.pvBuffer.cast::<u8>(), buf.cbBuffer as usize) };
            output.put_slice(token);
        }
        // SAFETY: the caller transfers ownership of the SSPI allocation.
        unsafe {
            FreeContextBuffer(buf.pvBuffer);
        }
    }
}

/// Locates the decrypted payload and the unprocessed input length by buffer type.
///
/// Buffer types are used because `DecryptMessage` does not guarantee the
/// position of output buffers. Schannel decrypts `record` in place, so the
/// payload is returned as a sub-slice of `record`. A payload outside `record`,
/// or an unprocessed length exceeding it, is rejected rather than trusted.
fn decrypted_parts<'a>(
    record: &'a [u8],
    bufs: &[SecBuffer],
) -> io::Result<(Option<&'a [u8]>, usize)> {
    let data = bufs
        .iter()
        .find(|buf| {
            buf.BufferType == SECBUFFER_DATA && buf.cbBuffer != 0 && !buf.pvBuffer.is_null()
        })
        .map(|buf| {
            within(record, buf.pvBuffer.cast(), buf.cbBuffer as usize)
                .ok_or_else(|| io::Error::other("DecryptMessage returned data outside the record"))
        })
        .transpose()?;
    let extra = extra_len(bufs);
    if extra > record.len() {
        return Err(io::Error::other(
            "DecryptMessage returned extra input beyond the record",
        ));
    }
    Ok((data, extra))
}

/// The `len` bytes at `ptr` as a sub-slice of `outer`, or `None` unless they
/// lie entirely within it.
///
/// SSPI returns pointers into caller buffers. They are located by address
/// rather than dereferenced.
fn within(outer: &[u8], ptr: *const u8, len: usize) -> Option<&[u8]> {
    let start = ptr.addr().checked_sub(outer.as_ptr().addr())?;
    outer.get(start..start.checked_add(len)?)
}

/// Record length written by `EncryptMessage` to the header, data and trailer
/// buffers that were `sent` with those lengths.
///
/// The header and data must keep their lengths, because only then is the
/// record contiguous and fully initialized. The trailer may shrink.
fn encrypted_len(bufs: &[SecBuffer], sent: [u32; 3]) -> io::Result<usize> {
    match bufs {
        [header, data, trailer, ..]
            if header.cbBuffer == sent[0]
                && data.cbBuffer == sent[1]
                && trailer.cbBuffer <= sent[2] =>
        {
            Ok(sent[0] as usize + sent[1] as usize + trailer.cbBuffer as usize)
        }
        _ => Err(io::Error::other(
            "EncryptMessage returned buffers that do not match the record",
        )),
    }
}

/// Unprocessed input length reported by a `SECBUFFER_EXTRA` buffer.
fn extra_len(bufs: &[SecBuffer]) -> usize {
    bufs.iter()
        .find(|buf| buf.BufferType == SECBUFFER_EXTRA)
        .map_or(0, |buf| buf.cbBuffer as usize)
}

/// Empty SSPI slot that may be populated with output-buffer metadata.
const EMPTY_BUFFER: SecBuffer = sec_buffer(SECBUFFER_EMPTY, 0, ptr::null_mut());

/// Describes borrowed storage without transferring ownership or extending its lifetime.
const fn sec_buffer(ty: u32, len: u32, ptr: *mut std::ffi::c_void) -> SecBuffer {
    SecBuffer {
        cbBuffer: len,
        BufferType: ty,
        pvBuffer: ptr,
    }
}

/// Describes `bufs`. The descriptor must not outlive them.
fn buffer_desc(bufs: &mut [SecBuffer]) -> SecBufferDesc {
    SecBufferDesc {
        ulVersion: SECBUFFER_VERSION,
        cBuffers: u32::try_from(bufs.len()).expect("SecBuffer count fits u32"),
        pBuffers: bufs.as_mut_ptr(),
    }
}

/// Converts an ntex buffer length to SSPI's 32-bit length, rejecting overflow.
fn buffer_len(len: usize) -> io::Result<u32> {
    u32::try_from(len).map_err(|_| io::Error::other("TLS buffer is too large"))
}

#[cfg(test)]
mod tests {
    use std::alloc::{GlobalAlloc, Layout, System};
    use std::cell::Cell;

    use super::*;

    struct Counting;

    thread_local! {
        static ALLOCS: Cell<usize> = const { Cell::new(0) };
    }

    // SAFETY: every method forwards to `System` with the caller's arguments.
    unsafe impl GlobalAlloc for Counting {
        unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
            let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
            // SAFETY: forwarded from the caller.
            unsafe { System.alloc(layout) }
        }

        unsafe fn dealloc(&self, ptr: *mut u8, layout: Layout) {
            // SAFETY: forwarded from the caller.
            unsafe { System.dealloc(ptr, layout) }
        }

        unsafe fn realloc(&self, ptr: *mut u8, layout: Layout, size: usize) -> *mut u8 {
            let _ = ALLOCS.try_with(|c| c.set(c.get() + 1));
            // SAFETY: forwarded from the caller.
            unsafe { System.realloc(ptr, layout, size) }
        }
    }

    #[global_allocator]
    static GLOBAL: Counting = Counting;

    fn allocations<R>(f: impl FnOnce() -> R) -> (R, usize) {
        let before = ALLOCS.with(Cell::get);
        let result = f();
        (result, ALLOCS.with(Cell::get) - before)
    }

    const CONTENT_APPLICATION_DATA: u8 = 23;

    /// STATEMENT: Decrypted payload and extra-byte counts are selected by buffer type, not by
    /// position.
    ///
    /// HOW:
    /// - Supply reordered security buffers whose data buffer points into the record, and check
    ///   the extracted `hello` payload and the extra-byte count.
    /// - Supply an empty data buffer without extras, and check there is no payload and no extra
    ///   bytes.
    #[test]
    fn test_decrypted_parts_by_type() {
        let mut record = *b"hdr..hello..trailer";
        let payload = record[5..].as_mut_ptr();
        let buf = |ty, len, ptr: *mut u8| sec_buffer(ty, len, ptr.cast());
        let bufs = [
            buf(SECBUFFER_STREAM_HEADER, 13, ptr::null_mut()),
            buf(SECBUFFER_EXTRA, 7, ptr::null_mut()),
            buf(SECBUFFER_STREAM_TRAILER, 16, ptr::null_mut()),
            buf(SECBUFFER_DATA, 5, payload),
        ];
        let (data, extra) = decrypted_parts(&record, &bufs).unwrap();
        assert_eq!(data, Some(&b"hello"[..]));
        assert_eq!(extra, 7);

        let bufs = [
            buf(SECBUFFER_STREAM_HEADER, 13, ptr::null_mut()),
            buf(SECBUFFER_DATA, 0, payload),
            buf(SECBUFFER_STREAM_TRAILER, 16, ptr::null_mut()),
            buf(SECBUFFER_EMPTY, 0, ptr::null_mut()),
        ];
        assert_eq!(decrypted_parts(&record, &bufs).unwrap(), (None, 0));
    }

    /// STATEMENT: `DecryptMessage` output that does not lie within the input record is rejected.
    ///
    /// HOW:
    /// - Point the data buffer before the record, past its end, and across its end, and check
    ///   that each is an error.
    /// - Report more extra bytes than the record holds, and check that it is an error.
    /// - Check that a data buffer ending at the record end, with extra bytes equal to the record
    ///   length, is accepted.
    #[test]
    fn test_decrypted_parts_rejects_out_of_record() {
        let mut input = [0u8; 16];
        let base = input.as_mut_ptr();
        let record = &input[4..12];
        let parts = |offset: usize, len: u32, extra: u32| {
            let bufs = [
                sec_buffer(SECBUFFER_DATA, len, base.wrapping_add(offset).cast()),
                sec_buffer(SECBUFFER_EXTRA, extra, ptr::null_mut()),
            ];
            decrypted_parts(record, &bufs)
                .map(|(data, extra)| (data.map(|d| (d.as_ptr(), d.len())), extra))
        };

        assert!(parts(0, 4, 0).is_err(), "data before the record");
        assert!(parts(12, 1, 0).is_err(), "data after the record");
        assert!(parts(8, 5, 0).is_err(), "data across the record end");
        assert!(parts(8, 4, 9).is_err(), "extra beyond the record");
        assert_eq!(
            parts(8, 4, 8).unwrap(),
            (Some((record[4..].as_ptr(), 4)), 8)
        );
    }

    /// STATEMENT: `EncryptMessage` output lengths are accepted only for a contiguous record within
    /// the frame.
    ///
    /// HOW:
    /// - Report the lengths passed in, and a shorter trailer, and check the record length.
    /// - Report a longer trailer, and a changed header or data length, and check that each is an
    ///   error.
    #[test]
    fn test_encrypted_len_within_frame() {
        let len = |header, data, trailer| {
            let bufs = [
                sec_buffer(SECBUFFER_STREAM_HEADER, header, ptr::null_mut()),
                sec_buffer(SECBUFFER_DATA, data, ptr::null_mut()),
                sec_buffer(SECBUFFER_STREAM_TRAILER, trailer, ptr::null_mut()),
                EMPTY_BUFFER,
            ];
            encrypted_len(&bufs, [5, 100, 17]).ok()
        };
        assert_eq!(len(5, 100, 17), Some(122));
        assert_eq!(len(5, 100, 16), Some(121));
        assert_eq!(len(5, 100, 18), None, "trailer beyond the frame");
        assert_eq!(len(6, 100, 17), None, "header beyond the frame");
        assert_eq!(len(4, 100, 17), None, "header gap");
        assert_eq!(len(5, 101, 17), None, "data beyond the frame");
    }

    /// STATEMENT: Alerts are not applied to a context SSPI has not created yet.
    ///
    /// HOW:
    /// - Request `close_notify` and a fatal alert from new client and server contexts.
    /// - Check that both succeed without output, rather than calling `ApplyControlToken` on an
    ///   empty handle.
    #[test]
    fn test_control_token_without_context() {
        let config = ClientConfig::new().danger_accept_invalid_certs(true);
        for mut ctx in [
            Context::client("localhost", &config).unwrap(),
            server_context(),
        ] {
            let mut out = ntex_bytes::BytePages::default();
            ctx.close_notify(&mut out).unwrap();
            ctx.fatal_alert(SEC_E_UNTRUSTED_ROOT, &mut out).unwrap();
            assert!(out.is_empty());
            assert!(!ctx.have_ctxt);
        }
    }

    fn record(content_type: u8, payload: &[u8]) -> Vec<u8> {
        let len = u16::try_from(payload.len()).unwrap();
        let mut rec = vec![content_type, 3, 3];
        rec.extend_from_slice(&len.to_be_bytes());
        rec.extend_from_slice(payload);
        rec
    }

    fn message(msg_type: u8, len: usize) -> Vec<u8> {
        let mut msg = vec![msg_type];
        msg.extend_from_slice(&u32::try_from(len).unwrap().to_be_bytes()[1..]);
        msg.extend((0..=u8::MAX).cycle().take(len));
        msg
    }

    /// Records holding `data` split at `cuts`.
    fn fragments(data: &[u8], cuts: &[usize]) -> Vec<u8> {
        let mut out = Vec::new();
        let mut start = 0;
        for &end in cuts.iter().chain(Some(&data.len())) {
            out.extend(record(CONTENT_HANDSHAKE, &data[start..end]));
            start = end;
        }
        out
    }

    fn coalesce(src: &[u8]) -> (Option<usize>, Vec<u8>) {
        let mut buf = BytesMut::copy_from_slice(src);
        let len = coalesce_handshake_records(&mut buf).unwrap();
        (len, buf.to_vec())
    }

    fn client_hello_servername(src: &[u8]) -> Option<String> {
        hello_servername(src, &first_handshake_message(src)?)
    }

    fn server_context() -> Context {
        Context::server(&server_config())
    }

    fn server_config() -> ServerConfig {
        let pfx = include_bytes!("../../examples/identity.pfx");
        let cert = super::super::Certificate::from_pkcs12(pfx, "ntex").unwrap();
        ServerConfig::new(cert).unwrap()
    }

    /// `ClientHello` handshake message with a server name extension.
    fn client_hello_message(name: &str) -> Vec<u8> {
        client_hello_with(name, None)
    }

    /// ALPN extension data offering `protocols`.
    fn alpn_ext(protocols: &[&[u8]]) -> Vec<u8> {
        let wire = alpn_wire(protocols);
        let mut data = u16::try_from(wire.len()).unwrap().to_be_bytes().to_vec();
        data.extend(wire);
        data
    }

    /// ALPN wire list of `protocols`.
    fn alpn_wire(protocols: &[&[u8]]) -> Vec<u8> {
        protocols
            .iter()
            .flat_map(|p| [&[u8::try_from(p.len()).unwrap()][..], p].concat())
            .collect()
    }

    /// `ClientHello` handshake message with a server name extension and, if
    /// `alpn` is set, an ALPN extension carrying that data.
    fn client_hello_with(name: &str, alpn: Option<&[u8]>) -> Vec<u8> {
        let name = name.as_bytes();
        let len = u16::try_from(name.len()).unwrap();
        let mut ext = vec![0, 0];
        ext.extend_from_slice(&(len + 5).to_be_bytes());
        ext.extend_from_slice(&(len + 3).to_be_bytes());
        ext.push(0);
        ext.extend_from_slice(&len.to_be_bytes());
        ext.extend_from_slice(name);
        if let Some(data) = alpn {
            ext.extend([0, 16]);
            ext.extend_from_slice(&u16::try_from(data.len()).unwrap().to_be_bytes());
            ext.extend_from_slice(data);
        }

        let mut body = vec![3, 3];
        body.extend([7; 32]);
        // no session id, one cipher suite, null compression
        body.extend([0, 0, 2, 0xc0, 0x2f, 1, 0]);
        body.extend_from_slice(&u16::try_from(ext.len()).unwrap().to_be_bytes());
        body.extend(ext);

        let mut msg = vec![HANDSHAKE_CLIENT_HELLO];
        msg.extend_from_slice(&u32::try_from(body.len()).unwrap().to_be_bytes()[1..]);
        msg.extend(body);
        msg
    }

    /// `msg`, built by [`client_hello_with`], grown to `size` bytes with a
    /// trailing padding extension.
    fn padded_client_hello(msg: &[u8], size: usize) -> Vec<u8> {
        // type, length, version, random, session id, cipher suites, compression
        const EXTENSIONS: usize = 4 + 2 + 32 + 1 + 4 + 2;
        let grow = size - msg.len();
        let mut msg = msg.to_vec();
        msg.extend([0, 21]);
        msg.extend_from_slice(&u16::try_from(grow - 4).unwrap().to_be_bytes());
        msg.resize(size, 0);
        msg[1..4].copy_from_slice(&u32::try_from(size - 4).unwrap().to_be_bytes()[1..]);
        let ext = u16::from_be_bytes([msg[EXTENSIONS], msg[EXTENSIONS + 1]]);
        let ext = ext + u16::try_from(grow).unwrap();
        msg[EXTENSIONS..EXTENSIONS + 2].copy_from_slice(&ext.to_be_bytes());
        msg
    }

    /// STATEMENT: The offered ALPN list is read only from a well-formed `ClientHello`.
    ///
    /// HOW:
    /// - Parse a `ClientHello` offering `h2` and `http/1.1`. Check the returned
    ///   wire list, its protocols, and that the server name is still parsed.
    /// - Check `None` for a message without the extension, an empty list, an
    ///   empty or truncated protocol, data after the list, a list longer than the
    ///   extension, a truncated message, and another message type.
    #[test]
    fn test_client_hello_alpn() {
        let wire = alpn_wire(&[b"h2", b"http/1.1"]);
        let msg = client_hello_with("example.com", Some(&alpn_ext(&[b"h2", b"http/1.1"])));
        assert_eq!(client_hello_alpn(&msg), Some(&wire[..]));
        assert_eq!(
            alpn_protocols(&wire).collect::<Vec<_>>(),
            [&b"h2"[..], b"http/1.1"]
        );
        let name = client_hello_servername(&record(CONTENT_HANDSHAKE, &msg));
        assert_eq!(name.as_deref(), Some("example.com"));

        let mut other = msg.clone();
        other[0] = 2;
        let trailing = [&alpn_ext(&[b"h2"])[..], &[0]].concat();
        for (case, msg) in [
            ("absent", client_hello_message("example.com")),
            ("empty list", client_hello_with("a", Some(&[0, 0]))),
            (
                "empty protocol",
                client_hello_with("a", Some(&[0, 3, 0, 1, b'a'])),
            ),
            (
                "truncated protocol",
                client_hello_with("a", Some(&[0, 2, 5, b'h'])),
            ),
            ("trailing data", client_hello_with("a", Some(&trailing))),
            (
                "long list",
                client_hello_with("a", Some(&[0, 9, 2, b'h', b'2'])),
            ),
            ("truncated message", msg[..msg.len() - 1].to_vec()),
            ("other message", other),
        ] {
            assert_eq!(client_hello_alpn(&msg), None, "{case}");
        }
    }

    /// STATEMENT: Without a common ALPN protocol, the server sends a fatal
    /// `no_application_protocol` alert, or continues without ALPN when
    /// mismatches are ignored.
    ///
    /// HOW:
    /// - Pass `ClientHello` records offering `foo`, in one record and
    ///   fragmented, to a server configured with `h2`.
    /// - With the default policy, check the step fails with `InvalidData`
    ///   before Schannel runs and writes exactly the plaintext alert record.
    /// - With mismatches ignored, check the connection drops its ALPN buffer
    ///   and the step does not fail with the mismatch error.
    /// - Check offers including `h2`, and a `ClientHello` without ALPN, keep
    ///   the buffer under both policies.
    #[test]
    fn test_client_hello_alpn_mismatch() {
        const MISMATCH: &str = "TLS client offered no supported ALPN protocol";

        let step = |ignore: bool, msg: &[u8], cuts: &[usize]| {
            let mut config = server_config().set_alpn_protocols(&["h2"]);
            if ignore {
                config = config.ignore_alpn_mismatch();
            }
            let mut ctx = Context::server(&config);
            let mut src = BytesMut::copy_from_slice(fragments(msg, cuts));
            let mut out = ntex_bytes::BytePages::default();
            let res = ctx.handshake_step(Some(&mut src), &mut out);
            (ctx, res, out.freeze())
        };

        let foo = client_hello_with("example.com", Some(&alpn_ext(&[b"foo"])));
        for cuts in [&[][..], &[1, 50]] {
            let (ctx, res, out) = step(false, &foo, cuts);
            let err = res.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "{cuts:?}");
            assert_eq!(err.to_string(), MISMATCH);
            assert!(!ctx.have_ctxt, "Schannel must not see the ClientHello");
            assert_eq!(&out[..], NO_APPLICATION_PROTOCOL_ALERT, "{cuts:?}");
            assert_eq!(ctx.servername.as_deref(), Some("example.com"));

            let (ctx, res, _) = step(true, &foo, cuts);
            assert!(ctx.alpn.is_none(), "{cuts:?}");
            assert!(!matches!(res, Err(e) if e.to_string() == MISMATCH));
        }

        for msg in [
            client_hello_with("example.com", Some(&alpn_ext(&[b"foo", b"h2"]))),
            client_hello_message("example.com"),
        ] {
            for ignore in [false, true] {
                let (ctx, res, _) = step(ignore, &msg, &[]);
                assert!(ctx.alpn.is_some(), "ignore {ignore}");
                assert!(!matches!(res, Err(e) if e.to_string() == MISMATCH));
            }
        }
    }

    /// STATEMENT: The ALPN policy applies to a `ClientHello` that does not fit in one record,
    /// alone or together with the handshake data after it. The server name comes from the
    /// `ClientHello` alone.
    ///
    /// HOW:
    /// - Offer `foo` to a server configured with `h2` in three ways: a 65,536-byte `ClientHello`
    ///   in 16 KiB records, a small one followed by a 65,004-byte handshake record, and a
    ///   40,000-byte one whose last record also holds a 30,004-byte message.
    /// - Check that each step fails with `InvalidData` before Schannel runs, and writes exactly
    ///   the plaintext alert record.
    /// - Check that the server name is read in the last two cases and is absent for the
    ///   65,536-byte one, which no record can hold. Check that it is read from a 65,535-byte one,
    ///   which fits.
    #[test]
    fn test_client_hello_beyond_one_record() {
        let foo = client_hello_with("example.com", Some(&alpn_ext(&[b"foo"])));
        let largest = padded_client_hello(&foo, MAX_HELD_HANDSHAKE);
        let large = padded_client_hello(&foo, 40_000);
        let cases = [
            (
                fragments(&largest, &[MAX_RECORD, 2 * MAX_RECORD, 3 * MAX_RECORD]),
                None,
            ),
            (
                [
                    record(CONTENT_HANDSHAKE, &foo),
                    record(CONTENT_HANDSHAKE, &message(14, 65_000)),
                ]
                .concat(),
                Some("example.com"),
            ),
            (
                fragments(&[&large[..], &message(14, 30_000)].concat(), &[20_000]),
                Some("example.com"),
            ),
        ];
        for (case, (src, name)) in cases.into_iter().enumerate() {
            let mut ctx = Context::server(&server_config().set_alpn_protocols(&["h2"]));
            let mut src = BytesMut::copy_from_slice(&src);
            let mut out = ntex_bytes::BytePages::default();
            let err = ctx.handshake_step(Some(&mut src), &mut out).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData, "case {case}");
            assert_eq!(
                err.to_string(),
                "TLS client offered no supported ALPN protocol",
                "case {case}"
            );
            assert!(!ctx.have_ctxt, "case {case}");
            assert_eq!(
                &out.freeze()[..],
                NO_APPLICATION_PROTOCOL_ALERT,
                "case {case}"
            );
            assert_eq!(ctx.servername.as_deref(), name, "case {case}");
        }

        let fits = padded_client_hello(&foo, usize::from(u16::MAX));
        let src = fragments(&fits, &[MAX_RECORD]);
        assert_eq!(
            client_hello_servername(&src).as_deref(),
            Some("example.com")
        );
    }

    /// STATEMENT: SNI parsing accepts a complete leading `ClientHello`, including one in
    /// fragmented records.
    ///
    /// HOW:
    /// - Split a generated `ClientHello` at several boundaries, and check both the parsed name
    ///   and the server name the context stores.
    /// - Check that incomplete, misplaced, wrong-type and oversized messages are rejected.
    /// - Check that trailing records, including another handshake message, do not hide an
    ///   otherwise valid server name.
    #[test]
    fn test_client_hello_servername() {
        let msg = client_hello_message("example.com");
        for cuts in [&[][..], &[1], &[2], &[3], &[1, 2, 3, 4, 50]] {
            let src = fragments(&msg, cuts);
            let name = client_hello_servername(&src);
            assert_eq!(name.as_deref(), Some("example.com"), "{cuts:?}");

            // the server reads it before passing the coalesced records to Schannel
            let mut ctx = server_context();
            let mut src = BytesMut::copy_from_slice(&src);
            let mut out = ntex_bytes::BytePages::default();
            let _ = ctx.handshake_step(Some(&mut src), &mut out);
            assert_eq!(ctx.servername.as_deref(), Some("example.com"), "{cuts:?}");
        }

        let hello = record(CONTENT_HANDSHAKE, &msg);
        let mut other = msg.clone();
        other[0] = 2;
        for src in [
            // incomplete
            &hello[..10],
            // not the first record
            &[&record(CONTENT_CHANGE_CIPHER_SPEC, &[1])[..], &hello].concat(),
            // another message
            &record(CONTENT_HANDSHAKE, &other),
            // too large for a record
            &fragments(&message(HANDSHAKE_CLIENT_HELLO, 70_000), &[30_000, 60_000]),
        ] {
            assert!(client_hello_servername(src).is_none());
        }

        // Only leading complete handshake records contribute to SNI parsing.
        for tail in [
            record(CONTENT_CHANGE_CIPHER_SPEC, &[1]),
            record(CONTENT_APPLICATION_DATA, b"data"),
            vec![CONTENT_HANDSHAKE, 3, 3, 0],
            record(CONTENT_HANDSHAKE, &message(14, 0)),
        ] {
            assert_eq!(
                client_hello_servername(&[&hello[..], &tail].concat()).as_deref(),
                Some("example.com")
            );
        }
    }

    /// STATEMENT: Coalescing a single-record handshake does not copy it. SNI parsing allocates
    /// only the extracted server name, plus one record copy when the record holds more than the
    /// `ClientHello`.
    ///
    /// HOW:
    /// - Vary record versions, message counts, and trailing application data while counting
    ///   allocations.
    /// - Check that coalescing leaves the bytes unchanged with no allocations, and that SNI
    ///   parsing finds the name with one allocation, or two when another message follows in the
    ///   record.
    #[test]
    fn test_single_record_handshake_allocations() {
        let msg = client_hello_message("example.com");
        for minor in 1..=3 {
            for data in [msg.clone(), [&msg[..], &message(14, 0)].concat()] {
                let mut hello = record(CONTENT_HANDSHAKE, &data);
                hello[2] = minor;
                for tail in [Vec::new(), record(CONTENT_APPLICATION_DATA, b"data")] {
                    let src = [&hello[..], &tail].concat();
                    let mut buf = BytesMut::copy_from_slice(&src);
                    let (len, count) =
                        allocations(|| coalesce_handshake_records(&mut buf).unwrap());
                    assert_eq!(len, Some(src.len()));
                    assert_eq!(&buf[..], src);
                    assert_eq!(count, 0, "single-record coalescing must borrow its input");

                    let (name, count) = allocations(|| client_hello_servername(&buf));
                    assert_eq!(name.as_deref(), Some("example.com"), "record minor {minor}");
                    let copies = usize::from(data.len() != msg.len());
                    assert_eq!(
                        count,
                        1 + copies,
                        "only the owned server name and a rebuilt record need allocations"
                    );
                }
            }
        }
    }

    /// STATEMENT: Fragmented handshakes are repacked only once the full message is available, and
    /// in place.
    ///
    /// HOW:
    /// - Check that each incomplete prefix stays unchanged, returns no completed length, and
    ///   allocates nothing.
    /// - Check that the complete fragmented message is repacked into one record without
    ///   allocating.
    #[test]
    fn test_fragmented_handshake_allocations() {
        let msg = message(HANDSHAKE_CLIENT_HELLO, 300);
        let src = fragments(&msg, &[1, 2, 3, 64, 128, 192]);
        let full = record(CONTENT_HANDSHAKE, &msg);
        for end in 5 + 1..src.len() {
            let mut buf = BytesMut::copy_from_slice(&src[..end]);
            let (len, count) = allocations(|| coalesce_handshake_records(&mut buf).unwrap());
            assert_eq!(len, None, "{end}");
            assert_eq!(&buf[..], &src[..end]);
            assert_eq!(count, 0, "an incomplete message must not be copied");
        }

        let mut buf = BytesMut::copy_from_slice(&src);
        let (len, count) = allocations(|| coalesce_handshake_records(&mut buf).unwrap());
        assert_eq!(len, Some(full.len()));
        assert_eq!(&buf[..], full);
        assert_eq!(count, 0, "a complete message is repacked in place");
    }

    /// STATEMENT: Certificate validation statuses map to the appropriate TLS alerts.
    ///
    /// HOW:
    /// - Compare the alerts for untrusted, expired, revoked, wrong-principal, and unknown
    ///   certificates.
    /// - Check that an internal error falls back to the handshake-failure alert.
    #[test]
    fn test_alert_number() {
        for (status, alert) in [
            (SEC_E_UNTRUSTED_ROOT, TLS1_ALERT_UNKNOWN_CA),
            (SEC_E_CERT_EXPIRED, TLS1_ALERT_CERTIFICATE_EXPIRED),
            (CRYPT_E_REVOKED, TLS1_ALERT_CERTIFICATE_REVOKED),
            (SEC_E_WRONG_PRINCIPAL, TLS1_ALERT_BAD_CERTIFICATE),
            (SEC_E_CERT_UNKNOWN, TLS1_ALERT_BAD_CERTIFICATE),
            (
                windows_sys::Win32::Foundation::SEC_E_INTERNAL_ERROR,
                TLS1_ALERT_HANDSHAKE_FAILURE,
            ),
        ] {
            assert_eq!(alert_number(status), alert, "{status:#x}");
        }
    }

    /// STATEMENT: Cipher suite names follow the IANA registry.
    ///
    /// HOW:
    /// - Compare every named identifier with the rustls `CipherSuite` variant, which uses the
    ///   registry names.
    /// - Check that TLS 1.3 suites are named without the rustls `TLS13_` prefix, and that an
    ///   unknown identifier has no name.
    #[test]
    fn test_cipher_name() {
        for id in 0..=u16::MAX {
            if let Some(name) = cipher_name(id) {
                let iana = tls_rustls::CipherSuite::from(id)
                    .as_str()
                    .unwrap_or_default();
                assert_eq!(name, iana.replace("TLS13_", "TLS_"), "{id:#06x}");
            }
        }
        assert_eq!(cipher_name(0x1301), Some("TLS_AES_128_GCM_SHA256"));
        assert_eq!(
            cipher_name(0xC02F),
            Some("TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256")
        );
        assert_eq!(cipher_name(0x00FF), None);
    }

    /// STATEMENT: Negotiated protocol flags map to the same TLS version for either role.
    ///
    /// HOW:
    /// - Map the client and server flags of TLS 1.0 to 1.3 and compare the versions.
    /// - Check that no flags and a combination of flags have no version.
    #[test]
    fn test_tls_version() {
        for (client, server, version) in [
            (
                SP_PROT_TLS1_0_CLIENT,
                SP_PROT_TLS1_0_SERVER,
                TlsVersion::Tls10,
            ),
            (
                SP_PROT_TLS1_1_CLIENT,
                SP_PROT_TLS1_1_SERVER,
                TlsVersion::Tls11,
            ),
            (
                SP_PROT_TLS1_2_CLIENT,
                SP_PROT_TLS1_2_SERVER,
                TlsVersion::Tls12,
            ),
            (
                SP_PROT_TLS1_3_CLIENT,
                SP_PROT_TLS1_3_SERVER,
                TlsVersion::Tls13,
            ),
        ] {
            assert_eq!(tls_version(client), Some(version));
            assert_eq!(tls_version(server), Some(version));
        }
        assert_eq!(tls_version(0), None);
        assert_eq!(
            tls_version(SP_PROT_TLS1_2_CLIENT | SP_PROT_TLS1_3_CLIENT),
            None
        );
    }

    /// STATEMENT: Context debug output shows the role and whether SSPI has created the context.
    ///
    /// HOW:
    /// - Format a new client context and check no SSPI context is reported.
    /// - Format both ends after a handshake and check their roles.
    #[test]
    fn test_debug() {
        let config = ClientConfig::new().danger_accept_invalid_certs(true);
        let ctx = Context::client("localhost", &config).unwrap();
        assert_eq!(
            format!("{ctx:?}"),
            "Context { have_ctxt: false, server: false }"
        );

        let (client, server) = established();
        assert_eq!(
            format!("{client:?}"),
            "Context { have_ctxt: true, server: false }"
        );
        assert_eq!(
            format!("{server:?}"),
            "Context { have_ctxt: true, server: true }"
        );
    }

    /// STATEMENT: The handshake prefix length stops before non-handshake records but includes
    /// partial handshake input.
    ///
    /// HOW:
    /// - Combine handshake, change-cipher-spec, alert, and application records, and compare the
    ///   prefix lengths.
    /// - Check that incomplete handshake headers and payloads stay included in the reported
    ///   prefix.
    #[test]
    fn test_handshake_records_len() {
        let hs = record(CONTENT_HANDSHAKE, b"hello");
        let ccs = record(CONTENT_CHANGE_CIPHER_SPEC, &[1]);
        let alert = record(21, &[2, 40]);
        let app = record(CONTENT_APPLICATION_DATA, b"data");

        assert_eq!(handshake_records_len(&[]), 0);
        assert_eq!(handshake_records_len(&app), 0);
        assert_eq!(handshake_records_len(&alert), 0);
        assert_eq!(handshake_records_len(&[&hs[..], &app].concat()), hs.len());
        assert_eq!(handshake_records_len(&[&hs[..], &alert].concat()), hs.len());
        assert_eq!(
            handshake_records_len(&[&ccs[..], &hs, &app].concat()),
            ccs.len() + hs.len()
        );
        assert_eq!(
            handshake_records_len(&[&hs[..], &app[..3]].concat()),
            hs.len()
        );

        // trailing complete records, incomplete records, and headers
        assert_eq!(handshake_records_len(&hs), hs.len());
        assert_eq!(handshake_records_len(&hs[..7]), 7);
        assert_eq!(handshake_records_len(&hs[..3]), 3);
        let src = [&hs[..], &ccs[..3]].concat();
        assert_eq!(handshake_records_len(&src), src.len());
    }

    /// STATEMENT: Coalescing waits for a complete fragmented message and keeps the records that
    /// follow it.
    ///
    /// HOW:
    /// - Check every prefix. An incomplete first record is passed through, but incomplete
    ///   messages are held.
    /// - Check that complete input becomes one record, and that trailing change-cipher-spec and
    ///   partial-header bytes survive.
    #[test]
    fn test_coalesce_waits_for_complete_message() {
        let hello = message(HANDSHAKE_CLIENT_HELLO, 300);
        let src = fragments(&hello, &[64, 128, 192]);
        let full = record(CONTENT_HANDSHAKE, &hello);

        // an incomplete first record is passed as is, and the rest is held back
        // until the message is complete
        for end in 1..src.len() {
            let (len, buf) = coalesce(&src[..end]);
            let expected = if end < 5 + 64 { Some(end) } else { None };
            assert_eq!(len, expected, "{end}");
            assert_eq!(buf, &src[..end]);
        }
        assert_eq!(coalesce(&src), (Some(full.len()), full.clone()));

        // following records are kept
        let mut src = src;
        let ccs = record(CONTENT_CHANGE_CIPHER_SPEC, &[1]);
        src.extend_from_slice(&ccs);
        src.extend_from_slice(&[22, 3, 3, 0]);
        let mut expected = full.clone();
        expected.extend_from_slice(&ccs);
        expected.extend_from_slice(&[22, 3, 3, 0]);
        assert_eq!(coalesce(&src), (Some(full.len()), expected));
    }

    /// STATEMENT: Coalescing separates a completed message from a partial following message.
    ///
    /// HOW:
    /// - Combine a complete message with the first 20 bytes of the next across several records.
    /// - Check the completed length and the preserved partial record, then repeat with a single
    ///   input record.
    #[test]
    fn test_coalesce_partial_next_message() {
        let mut data = message(HANDSHAKE_CLIENT_HELLO, 100);
        let next = message(16, 50);
        data.extend_from_slice(&next[..20]);
        let (len, buf) = coalesce(&fragments(&data, &[30, 90]));

        let mut expected = record(CONTENT_HANDSHAKE, &data[..104]);
        let first = expected.len();
        expected.extend(record(CONTENT_HANDSHAKE, &next[..20]));
        assert_eq!((len, buf), (Some(first), expected.clone()));

        // a single record holding a message and a partial one is split too
        let src = record(CONTENT_HANDSHAKE, &data);
        assert_eq!(coalesce(&src), (Some(first), expected));
    }

    /// STATEMENT: Repacking in place gives the same records as building them in a new buffer, for
    /// records that shrink, grow, or exceed `MAX_RECORD`, and keeps the bytes that follow.
    ///
    /// HOW:
    /// - Lay out a payload over records of many sizes, from 1,024 one-byte records to two
    ///   65,535-byte records, and follow them with nothing, one record, or 20,000 bytes.
    /// - Repack with several `complete` lengths, including `MAX_RECORD` multiples and `total`.
    /// - Compare the bytes and the returned length with records built from `MAX_RECORD` chunks.
    #[test]
    fn test_repack_in_place() {
        fn expected(payload: &[u8], complete: usize, rest: &[u8]) -> (usize, Vec<u8>) {
            let mut out = Vec::new();
            let mut len = 0;
            for part in [&payload[..complete], &payload[complete..]] {
                for chunk in part.chunks(MAX_RECORD) {
                    out.extend(record(CONTENT_HANDSHAKE, chunk));
                    // `repack_handshake_records` is given version 3.1
                    let minor = out.len() - chunk.len() - 3;
                    out[minor] = 1;
                }
                if len == 0 {
                    len = out.len();
                }
            }
            out.extend_from_slice(rest);
            (len, out)
        }

        let layouts: [&[usize]; 8] = [
            &[1, 1, 1, 300],
            &[300],
            &[40_000],
            &[65_535, 65_535],
            &[MAX_RECORD, MAX_RECORD, 1],
            &[5, MAX_RECORD - 5, 100, MAX_RECORD],
            &[3, 70, 4, 9_000, 2, 30_000],
            &[1; 1024],
        ];
        let tails = [
            Vec::new(),
            record(CONTENT_APPLICATION_DATA, b"data"),
            (0..13).cycle().take(20_000).collect(),
        ];
        for layout in layouts {
            let total: usize = layout.iter().sum();
            let payload: Vec<u8> = (0..251).cycle().take(total).collect();
            let mut cuts: Vec<usize> = layout
                .iter()
                .scan(0, |end, len| {
                    *end += len;
                    Some(*end)
                })
                .collect();
            cuts.pop();
            let records = fragments(&payload, &cuts);
            let completes = [
                1,
                total / 2,
                MAX_RECORD,
                2 * MAX_RECORD + 1,
                total - 1,
                total,
            ];
            for complete in completes.into_iter().filter(|n| (1..=total).contains(n)) {
                for tail in &tails {
                    let mut buf = BytesMut::copy_from_slice([&records[..], tail].concat());
                    let len =
                        repack_handshake_records(&mut buf, layout.len(), [3, 1], complete, total);
                    let what = format!("{layout:?} complete {complete} tail {}", tail.len());
                    let (exp_len, exp) = expected(&payload, complete, tail);
                    assert_eq!(len, exp_len, "{what}");
                    assert!(buf[..] == exp[..], "{what}");
                }
            }
        }
    }

    /// STATEMENT: Large handshake messages are repacked into records bounded by `MAX_RECORD`.
    ///
    /// HOW:
    /// - Fragment a 40,000-byte message at irregular boundaries and coalesce it.
    /// - Compare the returned length and bytes with records split at `MAX_RECORD` boundaries.
    #[test]
    fn test_coalesce_large_message() {
        let msg = message(11, 40_000);
        let src = fragments(&msg, &[100, 20_000, 30_000]);
        let (len, buf) = coalesce(&src);
        let expected = fragments(&msg, &[MAX_RECORD, 2 * MAX_RECORD]);
        assert_eq!((len, buf), (Some(expected.len()), expected));
    }

    /// STATEMENT: Empty handshake records are rejected without modifying the input.
    ///
    /// HOW:
    /// - Try an empty record alone and after a partial handshake message.
    /// - Check that incomplete headers stay unchanged, and that complete empty records yield the
    ///   expected `InvalidData` error.
    #[test]
    fn test_coalesce_empty_record() {
        for prefix in [Vec::new(), record(CONTENT_HANDSHAKE, &[1])] {
            let src = [&prefix[..], &record(CONTENT_HANDSHAKE, &[])].concat();
            for end in prefix.len()..src.len() {
                let (_, buf) = coalesce(&src[..end]);
                assert_eq!(buf, &src[..end]);
            }
            let mut buf = BytesMut::copy_from_slice(&src);
            let err = coalesce_handshake_records(&mut buf).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(err.to_string(), "empty TLS handshake record");
            assert_eq!(&buf[..], src);
        }
    }

    /// STATEMENT: The held handshake size limit is enforced from the message header, and a message
    /// exactly at the limit is accepted.
    ///
    /// HOW:
    /// - Supply oversized message headers, whole and fragmented, and check the error and that the
    ///   input is unchanged.
    /// - Coalesce a message exactly at both the size and record-count limits, and compare the
    ///   resulting records.
    #[test]
    fn test_coalesce_message_limit() {
        let msg = message(11, MAX_HELD_HANDSHAKE - 3);
        for cuts in [&[][..], &[1, 2, 3]] {
            let src = fragments(&msg[..4], cuts);
            let mut buf = BytesMut::copy_from_slice(&src);
            let err = coalesce_handshake_records(&mut buf).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(err.to_string(), "TLS handshake message exceeds 64 KiB");
            assert_eq!(&buf[..], src);
        }

        // Both limits are inclusive.
        let msg = message(11, MAX_HELD_HANDSHAKE - 4);
        let cuts: Vec<_> = (1..MAX_HELD_HANDSHAKE_RECORDS).map(|i| i * 64).collect();
        let src = fragments(&msg, &cuts);
        let expected = fragments(&msg, &[MAX_RECORD, 2 * MAX_RECORD, 3 * MAX_RECORD]);
        assert_eq!(coalesce(&src), (Some(expected.len()), expected));
    }

    /// STATEMENT: Reassembly rejects a handshake requiring more than the allowed number of records.
    ///
    /// HOW:
    /// - Fill the record budget with an incomplete message and check it remains buffered unchanged.
    /// - Add an extra record header or full record and check the 1024-record error preserves input.
    #[test]
    fn test_coalesce_record_limit() {
        let msg = message(11, 2048);
        let cuts: Vec<_> = (1..MAX_HELD_HANDSHAKE_RECORDS).collect();
        let mut src = fragments(&msg[..MAX_HELD_HANDSHAKE_RECORDS], &cuts);
        assert_eq!(coalesce(&src), (None, src.clone()));

        let next = record(CONTENT_HANDSHAKE, &msg[MAX_HELD_HANDSHAKE_RECORDS..]);
        let prefix = src.len();
        src.extend_from_slice(&next);
        for end in [prefix + 5, src.len()] {
            let mut buf = BytesMut::copy_from_slice(&src[..end]);
            let err = coalesce_handshake_records(&mut buf).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(
                err.to_string(),
                "TLS handshake message exceeds 1024 records"
            );
            assert_eq!(&buf[..], &src[..end]);
        }
    }

    /// STATEMENT: Trailing messages and application data do not count toward the size limit of
    /// the current message.
    ///
    /// HOW:
    /// - Follow a limit-sized message with a partial next message, further handshake records,
    ///   and application data.
    /// - Check that coalescing returns only the first message's length and keeps every trailing
    ///   byte.
    #[test]
    fn test_coalesce_limit_preserves_trailing_data() {
        let msg = message(11, MAX_HELD_HANDSHAKE - 4);
        let next = message(16, 100);
        let mut data = msg.clone();
        data.extend_from_slice(&next[..20]);
        let mut src = fragments(&data, &[MAX_RECORD, 2 * MAX_RECORD, 3 * MAX_RECORD]);
        let mut expected = fragments(&msg, &[MAX_RECORD, 2 * MAX_RECORD, 3 * MAX_RECORD]);
        let len = expected.len();
        expected.extend(record(CONTENT_HANDSHAKE, &next[..20]));

        // The last record crosses the payload limit. The records after it do not
        // belong to the message being reassembled either.
        let mut rest = record(CONTENT_HANDSHAKE, &next[20..]);
        rest.extend(fragments(
            &msg,
            &[MAX_RECORD, 2 * MAX_RECORD, 3 * MAX_RECORD],
        ));
        rest.extend(record(CONTENT_APPLICATION_DATA, &vec![0; MAX_RECORD]));
        src.extend_from_slice(&rest);
        expected.extend_from_slice(&rest);
        assert_eq!(coalesce(&src), (Some(len), expected));
    }

    /// STATEMENT: Input that does not require handshake reassembly passes through unchanged.
    ///
    /// HOW:
    /// - Exercise complete single-record messages, non-handshake prefixes, partial headers,
    ///   and an incomplete message followed by an alert.
    /// - Compare the returned length and bytes with the full original input.
    #[test]
    fn test_coalesce_passes_input_unchanged() {
        let hello = record(CONTENT_HANDSHAKE, &message(HANDSHAKE_CLIENT_HELLO, 50));
        let ccs = record(CONTENT_CHANGE_CIPHER_SPEC, &[1]);
        let partial = &fragments(&message(HANDSHAKE_CLIENT_HELLO, 50), &[20])[..25];
        let alert = record(21, &[2, 40]);
        for src in [
            // complete messages in single records
            hello.clone(),
            [&hello[..], &ccs, &[23, 3, 3]].concat(),
            // not a plaintext handshake record first
            [&ccs[..], &hello].concat(),
            [23, 3, 3, 0, 1, 0].to_vec(),
            // an incomplete first record
            hello[..3].to_vec(),
            // an incomplete message followed by something else
            [partial, &alert].concat(),
        ] {
            assert_eq!(coalesce(&src), (Some(src.len()), src.clone()));
        }
    }

    /// Client and server contexts after an in-memory handshake.
    fn established() -> (Context, Context) {
        let mut server = server_context();
        let config = ClientConfig::new().danger_accept_invalid_certs(true);
        let mut client = Context::client("localhost", &config).unwrap();
        let (mut c2s, mut s2c) = (BytesMut::new(), BytesMut::new());
        let (mut client_done, mut server_done) = (false, false);
        while !(client_done && server_done) {
            let mut out = ntex_bytes::BytePages::default();
            let state = client.handshake_step(Some(&mut s2c), &mut out).unwrap();
            client_done |= state == HandshakeState::Done;
            c2s.extend_from_slice(&out.freeze());

            let mut out = ntex_bytes::BytePages::default();
            let state = server.handshake_step(Some(&mut c2s), &mut out).unwrap();
            server_done |= state == HandshakeState::Done;
            s2c.extend_from_slice(&out.freeze());
        }
        (client, server)
    }

    /// STATEMENT: Encryption gathers plaintext pages into records that tolerate fragmented
    /// delivery.
    ///
    /// HOW:
    /// - Encrypt 20,000 bytes held in four pages into a `Size16` buffer, and check that the
    ///   source drains into two records.
    /// - Feed the ciphertext in 1000-byte chunks, and verify that all input is consumed and the
    ///   plaintext is unchanged.
    #[test]
    fn test_encrypt_records_span_pages() {
        let (mut client, mut server) = established();
        let data: Vec<u8> = (0..20_000u32).map(|i| i.to_le_bytes()[0]).collect();
        let mut src = ntex_bytes::BytePages::default();
        for chunk in data.chunks(5000) {
            src.append(ntex_bytes::Bytes::copy_from_slice(chunk));
        }
        assert_eq!(src.num_pages(), 4);

        let mut out = ntex_bytes::BytePages::new(ntex_bytes::BytePageSize::Size16);
        client.encrypt_pages(&mut src, &mut out).unwrap();
        assert!(src.is_empty());
        let wire = out.freeze();
        // a full 16 KiB page and the rest
        assert_eq!(records(&wire).count(), 2);

        // records arrive in pieces
        let (mut input, mut plain) = (BytesMut::new(), BytesMut::new());
        for chunk in wire.chunks(1000) {
            input.extend_from_slice(chunk);
            while server.decrypt(&mut input, &mut plain).unwrap() == Decrypted::Progress {}
        }
        assert!(input.is_empty());
        assert_eq!(plain, &data[..]);
    }

    /// STATEMENT: Record iteration yields only complete records and does not read payload bytes
    /// as headers.
    ///
    /// HOW:
    /// - Parse concatenated records followed by a partial header, and compare their types and
    ///   payload lengths.
    /// - Check that a header-like payload byte stays data, and that an incomplete payload yields
    ///   no record.
    #[test]
    fn test_records() {
        let hello = record(CONTENT_HANDSHAKE, &message(HANDSHAKE_CLIENT_HELLO, 50));
        let ccs = record(CONTENT_CHANGE_CIPHER_SPEC, &[1]);
        let parse = |src: &[u8]| {
            records(src)
                .map(|(ty, p)| (ty, p.len()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            parse(&[&hello[..], &ccs, &[22, 3, 3, 0]].concat()),
            [(CONTENT_HANDSHAKE, 54), (CONTENT_CHANGE_CIPHER_SPEC, 1)]
        );
        // a payload byte is not a record, and an incomplete record is skipped
        assert_eq!(parse(&[22, 3, 3, 0, 1, 20, 3, 3]), [(CONTENT_HANDSHAKE, 1)]);
        assert_eq!(parse(&[22, 3, 3, 0, 2, 20]), []);
    }

    /// STATEMENT: The buffered server handshake is capped at `MAX_SERVER_HANDSHAKE`, holds
    /// only handshake records, and stops growing after `ChangeCipherSpec`.
    ///
    /// HOW:
    /// - Feed handshake records that fill the buffer exactly, mixed with an application data
    ///   record. Check that only the handshake bytes are kept.
    /// - Feed one more handshake byte and check that it fails with `InvalidData`.
    /// - On a new buffer, feed `ChangeCipherSpec` followed by a handshake record, then
    ///   another handshake record in a later call. Check that the buffer stays empty.
    #[test]
    fn test_server_handshake_limit() {
        let full = vec![0; MAX_RECORD];
        let mut hs = ServerHandshake::default();
        hs.feed(&record(CONTENT_APPLICATION_DATA, &[1; 10]))
            .unwrap();
        for _ in 0..MAX_SERVER_HANDSHAKE / MAX_RECORD {
            hs.feed(&record(CONTENT_HANDSHAKE, &full)).unwrap();
        }
        assert_eq!(hs.buf.len(), MAX_SERVER_HANDSHAKE);
        let err = hs.feed(&record(CONTENT_HANDSHAKE, &[0])).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert_eq!(hs.buf.len(), MAX_SERVER_HANDSHAKE);

        let mut hs = ServerHandshake::default();
        let ccs = record(CONTENT_CHANGE_CIPHER_SPEC, &[1]);
        let cert = record(CONTENT_HANDSHAKE, &message(HANDSHAKE_CERTIFICATE, 12));
        hs.feed(&[ccs, cert.clone()].concat()).unwrap();
        hs.feed(&cert).unwrap();
        assert_eq!(hs.buf.len(), 0);
        assert!(hs.certificates().is_none());
    }
}
