//! Handshake driving, timeout mapping, and metadata normalization shared by TLS backends.
#![allow(dead_code)]
use std::{future::Future, io, pin::Pin, task::Context, task::Poll};

use ntex_error::Error;
use ntex_io::{Io, types::HttpProtocol};
use ntex_net::connect::ConnectError;
use ntex_service::cfg::Cfg;
use ntex_util::{services::CounterGuard, time::Millis, time::Sleep};

use crate::TlsConfig;

/// Runs a handshake with a deadline, preserving its original result.
///
/// Zero disables the deadline. The deadline starts on the first poll.
/// Expiration returns `TimedOut`. Dropping the returned future drops the
/// handshake, so no separate background handshake is left running.
pub(crate) fn with_timeout<F, R>(timeout: Millis, fut: F) -> WithTimeout<F>
where
    F: Future<Output = io::Result<R>>,
{
    WithTimeout {
        fut,
        timeout,
        delay: None,
    }
}

pin_project_lite::pin_project! {
    /// Future returned by [`with_timeout`].
    pub(crate) struct WithTimeout<F> {
        #[pin]
        fut: F,
        timeout: Millis,
        delay: Option<Sleep>,
    }
}

impl<F, R> Future for WithTimeout<F>
where
    F: Future<Output = io::Result<R>>,
{
    type Output = io::Result<R>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        if this.delay.is_none() && !this.timeout.is_zero() {
            *this.delay = Some(Sleep::new(*this.timeout));
        }

        if let Poll::Ready(res) = this.fut.poll(cx) {
            return Poll::Ready(res);
        }

        match this.delay {
            Some(delay) if delay.poll_elapsed(cx).is_ready() => Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "TLS Handshake timeout",
            ))),
            _ => Poll::Pending,
        }
    }
}

/// Runs a client handshake with timeout and configuration-scoped diagnostics.
///
/// Maps TLS and timeout errors into `ConnectError` and attaches the TLS service
/// identity. The transport must already be established.
pub(crate) fn connect<'a, F, R>(cfg: &Cfg<TlsConfig>, host: &'a str, fut: F) -> TlsConnect<'a, F>
where
    F: Future<Output = io::Result<R>>,
{
    log::trace!("{}: TLS Handshake start for: {host:?}", cfg.tag());
    TlsConnect {
        fut: with_timeout(cfg.handshake_timeout(), fut),
        tag: cfg.tag(),
        service: cfg.service(),
        host,
    }
}

pin_project_lite::pin_project! {
    /// Future returned by [`connect`].
    pub(crate) struct TlsConnect<'a, F> {
        #[pin]
        fut: WithTimeout<F>,
        tag: &'static str,
        service: &'static str,
        host: &'a str,
    }
}

impl<F, R> Future for TlsConnect<'_, F>
where
    F: Future<Output = io::Result<R>>,
{
    type Output = Result<R, Error<ConnectError>>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let this = self.project();
        match this.fut.poll(cx) {
            Poll::Ready(Ok(io)) => {
                log::trace!("{}: TLS Handshake success: {:?}", this.tag, this.host);
                Poll::Ready(Ok(io))
            }
            Poll::Ready(Err(e)) => {
                log::trace!("{}: TLS Handshake error: {e:?}", this.tag);
                Poll::Ready(Err(
                    Error::from(ConnectError::from(e)).with_service(this.service)
                ))
            }
            Poll::Pending => Poll::Pending,
        }
    }
}

/// Drives a handshake performed by the filter.
///
/// The filter processes handshake records as they are read and written. The
/// `state` callback returns `true` while negotiation is in progress and `false`
/// on success. It must release backend state borrows before returning.
///
/// Pending output is flushed before each state check. Before returning a
/// handshake error reported by `state`, the helper tries to flush the whole
/// alert. A read carrying EOF gets one final state check, because it may also
/// contain the last handshake flight.
///
/// This helper applies neither a timeout nor a handshake-capacity limit. See
/// [`accept_slot`] for the limit.
pub(crate) async fn handshake<F>(
    io: &Io<F>,
    state: impl Fn() -> io::Result<bool>,
) -> io::Result<()> {
    let mut eof = false;
    loop {
        if let Err(err) = io.flush(false).await {
            if err.kind() == io::ErrorKind::UnexpectedEof {
                match state() {
                    Ok(false) => return Ok(()),
                    Err(hs_err) => {
                        let _ = io.flush(true).await;
                        return Err(hs_err);
                    }
                    Ok(true) => {}
                }
            }
            return Err(err);
        }
        match state() {
            Ok(true) => {}
            Ok(false) => return Ok(()),
            Err(err) => {
                // make sure the alert reaches the peer before the io is dropped
                let _ = io.flush(true).await;
                return Err(err);
            }
        }
        if eof {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "disconnected"));
        }
        // The read that reports eof may also carry the peer's last handshake
        // flight, so check the handshake state once more before treating the
        // eof as a failure. If `process_read_buf` completed the handshake and
        // then reported an unauthenticated transport EOF, the handshake itself
        // succeeded, and the error surfaces on later reads.
        match io.read_notify().await {
            Ok(Some(())) => {}
            Ok(None) => eof = true,
            Err(err) if err.kind() == io::ErrorKind::UnexpectedEof => match state() {
                Ok(false) => return Ok(()),
                Err(hs_err) => {
                    let _ = io.flush(true).await;
                    return Err(hs_err);
                }
                Ok(true) => return Err(err),
            },
            Err(err) => return Err(err),
        }
    }
}

/// Takes a slot of the per-thread handshake limit, waiting while it is full.
///
/// Used by the server handshake functions, which acceptor services call too.
/// The slot is taken in the poll that observes free capacity. Cancelling the
/// wait takes nothing.
pub(crate) async fn accept_slot() -> CounterGuard {
    match crate::MAX_SSL_ACCEPT_COUNTER.with(|c| c.try_get().ok_or_else(|| c.clone())) {
        Ok(guard) => guard,
        // the clone registers its own waker, so concurrent waiters don't overwrite each other
        Err(conns) => conns.acquire().await,
    }
}

/// Maps exactly `h2` to HTTP/2. Other ALPN values, or no value, fall back to HTTP/1.
pub(crate) fn http_protocol(alpn: Option<&[u8]>) -> HttpProtocol {
    if alpn == Some(crate::ALPN_H2.as_bytes()) {
        HttpProtocol::Http2
    } else {
        HttpProtocol::Http1
    }
}

/// Encodes ALPN protocols in wire format (length-prefixed).
///
/// Each protocol must be 1 to 255 bytes long, and the encoded list at most
/// 65535 bytes. Otherwise this fails with `InvalidInput`.
pub(crate) fn alpn_wire(protocols: &[Vec<u8>]) -> io::Result<Vec<u8>> {
    let mut wire = Vec::new();
    for proto in protocols {
        let len = u8::try_from(proto.len())
            .ok()
            .filter(|len| *len > 0)
            .ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("ALPN protocol length must be 1..=255, got {}", proto.len()),
                )
            })?;
        wire.push(len);
        wire.extend_from_slice(proto);
    }
    if wire.len() > usize::from(u16::MAX) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "ALPN protocol list is too long",
        ));
    }
    Ok(wire)
}

/// Strips the port and IPv6 brackets from a connect host.
///
/// Accepts `host`, `host:port`, `[v6]`, `[v6]:port` and a bare `v6` address.
/// This only normalizes the syntax. It does not validate the host name, port,
/// or certificate.
pub(crate) fn server_name(host: &str) -> &str {
    if let Some(rest) = host.strip_prefix('[') {
        rest.split_once(']').map_or(host, |(ip, _)| ip)
    } else {
        match host.split_once(':') {
            Some((name, port)) if !port.contains(':') => name,
            _ => host,
        }
    }
}

#[cfg(test)]
pub(crate) mod testing {
    use std::{
        cell::{Cell, RefCell},
        pin::pin,
        rc::Rc,
        sync::Arc,
        task::{Context, Poll, Wake, Waker},
    };

    use ntex::codec::BytesCodec;
    use ntex_bytes::Bytes;
    use ntex_io::{Filter, Handle, IoContext, IoRef, IoStream, Readiness, types::HttpProtocol};
    use ntex_service::cfg::SharedCfg;

    use super::*;

    thread_local! {
        static TLS_BORROWS: Cell<usize> = const { Cell::new(0) };
        static ON_WAKE: RefCell<Option<Box<dyn FnOnce()>>> = RefCell::default();
        static CALLBACK_IO: RefCell<Vec<IoRef>> = RefCell::default();
        static CALLBACK_QUERIES: RefCell<Vec<(usize, bool)>> = RefCell::default();
    }

    /// Calls the inner service without checking its readiness, as a pipeline
    /// with cached readiness can.
    pub(crate) struct NoReady<S>(pub(crate) S);

    impl<S: ntex_service::Service<(), ntex_io::Io>> ntex_service::Service<(), ntex_io::Io>
        for NoReady<S>
    {
        type Res = S::Res;
        type Error = S::Error;

        async fn call(
            &self,
            io: ntex_io::Io,
            ctx: ntex_service::Ctx<'_, Self>,
        ) -> Result<S::Res, S::Error> {
            ctx.call(&self.0, io).await
        }
    }

    /// Registers an io for handshake callbacks and returns its index. The
    /// callbacks must be `Send + Sync`, so they refer to the io by this index.
    pub(crate) fn callback_io(io: IoRef) -> usize {
        CALLBACK_IO.with_borrow_mut(|ios| {
            ios.push(io);
            ios.len() - 1
        })
    }

    /// Queries a registered io from a handshake callback and records whether
    /// the always-available `HttpProtocol` item was answered.
    pub(crate) fn query_from_callback(idx: usize) {
        let io = CALLBACK_IO.with_borrow(|ios| ios[idx].clone());
        let answered = io.query::<HttpProtocol>().as_ref().is_some();
        CALLBACK_QUERIES.with_borrow_mut(|queries| queries.push((idx, answered)));
    }

    /// Returns the recorded callback queries and clears the registry.
    pub(crate) fn callback_queries() -> Vec<(usize, bool)> {
        CALLBACK_IO.with_borrow_mut(Vec::clear);
        CALLBACK_QUERIES.take()
    }

    /// Tracks TLS reference scopes, so a regression fails the test before a
    /// reentrant shutdown could create an aliased mutable reference.
    pub(crate) struct TlsBorrow;

    impl TlsBorrow {
        pub(crate) fn new() -> Self {
            TLS_BORROWS.set(TLS_BORROWS.get() + 1);
            Self
        }
    }

    impl Drop for TlsBorrow {
        fn drop(&mut self) {
            TLS_BORROWS.set(TLS_BORROWS.get() - 1);
        }
    }

    struct InlineWake;

    impl Wake for InlineWake {
        fn wake(self: Arc<Self>) {
            let hook = ON_WAKE.with_borrow_mut(Option::take);
            if let Some(hook) = hook {
                hook();
            }
        }
    }

    struct Transport(Rc<RefCell<Option<IoContext>>>);

    impl IoStream for Transport {
        fn start(self, ctx: IoContext) -> Box<dyn Handle> {
            self.0.replace(Some(ctx));
            Box::new(self)
        }
    }

    impl Handle for Transport {}

    pub(crate) fn io(tag: &'static str) -> (Io, Rc<IoContext>) {
        let slot = Rc::new(RefCell::new(None));
        let io = Io::new(Transport(slot.clone()), SharedCfg::new(tag));
        let ctx = Rc::new(slot.take().unwrap());
        (io, ctx)
    }

    pub(crate) fn transfer(from: &IoContext, to: &IoContext) -> usize {
        let data = from.with_write_dst(|buf| {
            let mut data = Vec::new();
            while let Some(page) = buf.take() {
                data.extend_from_slice(&page);
            }
            data
        });
        if !data.is_empty() {
            from.update_write_status(Ok(data.len()));
            to.with_read_buf(|buf| {
                buf.extend_from_slice(&data);
                Poll::Ready(Ok(data.len()))
            });
        }
        data.len()
    }

    pub(crate) fn handshake<R>(
        future: impl Future<Output = R>,
        client: &IoContext,
        server: &IoContext,
    ) -> R {
        let mut future = pin!(future);
        let mut cx = Context::from_waker(Waker::noop());
        for _ in 0..32 {
            let result = future.as_mut().poll(&mut cx);
            transfer(client, server);
            transfer(server, client);
            if let Poll::Ready(result) = result {
                return result;
            }
        }
        panic!("TLS handshake stalled");
    }

    pub(crate) async fn peer_close<F: Filter, G: Filter>(
        sender: &Io<F>,
        sender_ctx: &IoContext,
        receiver: &Io<G>,
        receiver_ctx: &Rc<IoContext>,
    ) {
        let data = Bytes::from(vec![b'x'; 32 * 1024]);
        sender.encode(data.clone(), &BytesCodec).unwrap();
        receiver
            .encode(Bytes::from_static(b"pending reply"), &BytesCodec)
            .unwrap();
        sender.close();
        let mut cx = Context::from_waker(Waker::noop());
        let _ = sender_ctx.poll_read_ready(&mut cx);

        let waker = Waker::from(Arc::new(InlineWake));
        assert!(matches!(
            receiver_ctx.poll_read_ready(&mut Context::from_waker(&waker)),
            Poll::Ready(Readiness::Ready)
        ));
        let called = Rc::new(Cell::new(false));
        let called2 = called.clone();
        let ctx = receiver_ctx.clone();
        ON_WAKE.with_borrow_mut(|hook| {
            assert!(hook.is_none());
            *hook = Some(Box::new(move || {
                assert_eq!(
                    TLS_BORROWS.get(),
                    0,
                    "shutdown woke with TLS state borrowed"
                );
                let _ = ctx.poll_read_ready(&mut Context::from_waker(Waker::noop()));
                called2.set(true);
            }));
        });
        assert!(transfer(sender_ctx, receiver_ctx) > 0);
        ON_WAKE.with_borrow_mut(Option::take);
        assert!(called.get(), "peer close did not wake the read task");
        assert_eq!(receiver.decode(&BytesCodec).unwrap(), Some(data));

        // Shutdown must flush both queued application data and close_notify.
        assert!(transfer(receiver_ctx, sender_ctx) > 0);
        let _ = sender_ctx.poll_read_ready(&mut cx);
        assert_eq!(
            sender.decode(&BytesCodec).unwrap(),
            Some(Bytes::from_static(b"pending reply"))
        );
        // Let the runtime retire deferred write notifications after the drain.
        ntex_util::time::sleep(Millis(1)).await;
        for ctx in [sender_ctx, receiver_ctx.as_ref()] {
            ctx.update_write_status(Ok(0));
            let _ = ctx.poll_read_ready(&mut cx);
            let ready = ctx.poll_write_ready(&mut cx);
            assert!(
                matches!(ready, Poll::Ready(Readiness::Close)),
                "{}: {ready:?}, {:?}",
                ctx.tag(),
                ctx.flags()
            );
            ctx.stopped(None);
        }
        assert!(matches!(
            sender.poll_status_update(&mut cx),
            Poll::Ready(ntex_io::IoStatusUpdate::PeerGone(None))
        ));
        assert!(matches!(
            receiver.poll_status_update(&mut cx),
            Poll::Ready(ntex_io::IoStatusUpdate::PeerGone(None))
        ));
    }

    /// Certificates imported into the current user's stores. They are removed on drop,
    /// identities with their keys.
    #[cfg(windows)]
    pub(crate) struct UserCerts {
        imports: Vec<Import>,
        dir: std::path::PathBuf,
    }

    #[cfg(windows)]
    struct Import {
        store: &'static str,
        sha1: [u8; 20],
    }

    #[cfg(windows)]
    impl UserCerts {
        /// Imports identities with their keys into `My`, and certificates without keys into
        /// the named stores, for example `CA`.
        pub(crate) fn install(
            identities: &[(&crate::x509::Certificate, &crate::x509::testgen::Key)],
            certs: &[(&'static str, &crate::x509::Certificate)],
        ) -> Self {
            use std::fmt::Write;
            use std::sync::atomic::{AtomicUsize, Ordering};

            // tests run in parallel, so each install gets its own directory
            static NEXT: AtomicUsize = AtomicUsize::new(0);
            let dir = std::env::temp_dir().join(format!(
                "ntex-tls-{}-store-{}",
                std::process::id(),
                NEXT.fetch_add(1, Ordering::Relaxed)
            ));
            std::fs::create_dir_all(&dir).unwrap();
            let mut installed = UserCerts {
                imports: Vec::new(),
                dir,
            };
            let mut script = String::new();
            for (i, (cert, key)) in identities.iter().enumerate() {
                let path = installed.dir.join(format!("{i}.pfx"));
                let pfx = crate::x509::testgen::pkcs12(cert, key, &[], "pw");
                std::fs::write(&path, pfx).unwrap();
                installed.imports.push(Import {
                    store: "My",
                    sha1: *cert.sha1(),
                });
                write!(
                    script,
                    "Import-PfxCertificate -FilePath '{}' -CertStoreLocation Cert:\\CurrentUser\\My \
                     -Password (ConvertTo-SecureString pw -AsPlainText -Force) | Out-Null;",
                    path.display()
                )
                .unwrap();
            }
            for (i, (store, cert)) in certs.iter().enumerate() {
                let path = installed.dir.join(format!("{i}.cer"));
                std::fs::write(&path, cert.der()).unwrap();
                installed.imports.push(Import {
                    store,
                    sha1: *cert.sha1(),
                });
                write!(
                    script,
                    "Import-Certificate -FilePath '{}' -CertStoreLocation Cert:\\CurrentUser\\{store} \
                     | Out-Null;",
                    path.display()
                )
                .unwrap();
            }
            assert!(powershell(&script));
            installed
        }
    }

    #[cfg(windows)]
    impl Import {
        /// Deletes the certificate and its key. Returns `true` if the store doesn't have the
        /// certificate, so only a second call confirms the deletion.
        fn remove(&self) -> bool {
            use windows_sys::Win32::Security::Cryptography::{
                CERT_SYSTEM_STORE_CURRENT_USER, CertDeleteCertificateFromStore,
                CertDuplicateCertificateContext,
            };

            let store =
                crate::win::CertStore::system(CERT_SYSTEM_STORE_CURRENT_USER, self.store).unwrap();
            let Some(cert) = store.find_sha1(&self.sha1) else {
                return true;
            };
            delete_key(&cert);
            // SAFETY: the context is live, and the call releases the duplicate.
            unsafe {
                CertDeleteCertificateFromStore(CertDuplicateCertificateContext(cert.as_ptr()))
            };
            false
        }
    }

    /// Deletes the private key of a certificate in a user store. The key provider info stays
    /// on the certificate. Returns `false` if there is no key.
    #[cfg(windows)]
    pub(crate) fn delete_key(cert: &crate::win::Cert) -> bool {
        use windows_sys::Win32::Security::Cryptography::{
            CRYPT_ACQUIRE_ONLY_NCRYPT_KEY_FLAG, CRYPT_ACQUIRE_SILENT_FLAG,
            CryptAcquireCertificatePrivateKey, NCryptDeleteKey,
        };

        let (mut key, mut spec, mut free) = (0, 0, 0);
        // SAFETY: the context is live and the out pointers are valid.
        let ok = unsafe {
            CryptAcquireCertificatePrivateKey(
                cert.as_ptr(),
                CRYPT_ACQUIRE_ONLY_NCRYPT_KEY_FLAG | CRYPT_ACQUIRE_SILENT_FLAG,
                std::ptr::null(),
                &raw mut key,
                &raw mut spec,
                &raw mut free,
            )
        };
        if ok == 0 {
            return false;
        }
        assert!(free != 0);
        // SAFETY: the caller owns the key handle, and deleting the key frees it.
        assert_eq!(unsafe { NCryptDeleteKey(key, 0) }, 0);
        true
    }

    #[cfg(windows)]
    impl Drop for UserCerts {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
            // On CI a certificate was sometimes still in the store after a removal without an
            // error, so repeat until a newly opened store doesn't have it.
            for _ in 0..50 {
                self.imports.retain(|import| !import.remove());
                if self.imports.is_empty() {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            assert!(
                std::thread::panicking(),
                "certificates are still in the user's stores"
            );
        }
    }

    #[cfg(windows)]
    fn powershell(script: &str) -> bool {
        std::process::Command::new("powershell")
            .args(["-NoProfile", "-NonInteractive", "-Command", script])
            .env_remove("PSModulePath")
            .status()
            .is_ok_and(|status| status.success())
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, pin::pin, task::Poll};

    use ntex_util::future::lazy;

    use super::*;

    /// STATEMENT: A clean transport EOF succeeds only if the final handshake state is complete.
    ///
    /// HOW:
    /// - Poll a handshake until it waits for input, then report EOF with a completed or
    ///   pending state.
    /// - Check completed negotiation succeeds and incomplete negotiation returns `UnexpectedEof`.
    #[ntex::test]
    async fn handshake_final_state_at_eof() {
        for complete in [true, false] {
            let (io, ctx) = testing::io("TLS");
            let handshaking = Cell::new(true);
            let mut handshake = pin!(handshake(&io, || Ok(handshaking.get())));
            assert!(lazy(|cx| handshake.as_mut().poll(cx)).await.is_pending());

            handshaking.set(!complete);
            ctx.with_read_buf(|_| Poll::Ready(Ok(0)));
            let Poll::Ready(result) = lazy(|cx| handshake.as_mut().poll(cx)).await else {
                panic!("handshake did not finish after EOF");
            };
            if complete {
                result.unwrap();
            } else {
                assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
            }
        }
    }

    /// STATEMENT: A transport `UnexpectedEof` error is resolved by the final handshake state.
    ///
    /// HOW:
    /// - Fail a read with `UnexpectedEof` before the first poll, where the flush reports it,
    ///   and while the handshake waits for input, where the read reports it.
    /// - Check a completed state succeeds, a pending state returns `UnexpectedEof`, and a
    ///   failed state returns the handshake error.
    #[ntex::test]
    async fn handshake_final_state_at_eof_error() {
        for while_reading in [false, true] {
            for state in [Some(false), Some(true), None] {
                let (io, ctx) = testing::io("TLS");
                let current = Cell::new(Some(true));
                let mut handshake = pin!(handshake(&io, || {
                    current.get().ok_or_else(|| {
                        io::Error::new(io::ErrorKind::InvalidData, "handshake rejected")
                    })
                }));
                if while_reading {
                    assert!(lazy(|cx| handshake.as_mut().poll(cx)).await.is_pending());
                }

                current.set(state);
                ctx.with_read_buf(|_| Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into())));
                let Poll::Ready(result) = lazy(|cx| handshake.as_mut().poll(cx)).await else {
                    panic!("handshake did not finish after EOF error");
                };
                match state {
                    Some(false) => result.unwrap(),
                    Some(true) => {
                        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::UnexpectedEof);
                    }
                    None => assert_eq!(result.unwrap_err().kind(), io::ErrorKind::InvalidData),
                }
            }
        }
    }

    /// STATEMENT: A handshake error waits for its alert to flush, and is kept if the flush fails.
    ///
    /// HOW:
    /// - Queue alert bytes, report a negotiation error, and check the handshake waits for delivery.
    /// - Complete or fail the transport write and check the original handshake error is returned.
    #[ntex::test]
    async fn handshake_error_flushes_alert() {
        for write_fails in [false, true] {
            let (io, ctx) = testing::io("TLS");
            io.encode_slice(b"alert").unwrap();
            let failed = Cell::new(false);
            let mut handshake = pin!(handshake(&io, || {
                failed.set(true);
                Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "handshake rejected",
                ))
            }));
            assert!(lazy(|cx| handshake.as_mut().poll(cx)).await.is_pending());
            assert!(failed.get());

            let alert = ctx.with_write_dst(ntex_bytes::BytePages::freeze);
            assert_eq!(alert.as_ref(), b"alert");
            assert!(lazy(|cx| handshake.as_mut().poll(cx)).await.is_pending());
            if write_fails {
                ctx.update_write_status(Err(io::Error::from(io::ErrorKind::BrokenPipe)));
            } else {
                ctx.update_write_status(Ok(alert.len()));
            }
            let Poll::Ready(result) = lazy(|cx| handshake.as_mut().poll(cx)).await else {
                panic!("handshake did not finish after alert write");
            };
            let err = result.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(err.to_string(), "handshake rejected");
        }
    }

    /// STATEMENT: The handshake deadline starts on the first poll, not when the future is created.
    ///
    /// HOW:
    /// - Create a 50 ms `with_timeout` future around a pending handshake and sleep 150 ms.
    /// - Check the first poll is still pending, then check awaiting it returns `TimedOut`.
    #[ntex::test]
    async fn with_timeout_starts_on_first_poll() {
        let mut fut = pin!(with_timeout(
            Millis(50),
            std::future::pending::<io::Result<()>>()
        ));
        ntex_util::time::sleep(Millis(150)).await;
        assert!(lazy(|cx| fut.as_mut().poll(cx)).await.is_pending());

        let err = fut.await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
    }

    /// STATEMENT: Only the `h2` ALPN value selects HTTP/2. Other values default to HTTP/1.
    ///
    /// HOW:
    /// - Compare `http_protocol` results for `h2`, `http/1.1`, `h2c`, and no ALPN value.
    #[test]
    fn test_http_protocol() {
        assert_eq!(http_protocol(Some(b"h2")), HttpProtocol::Http2);
        assert_eq!(http_protocol(Some(b"http/1.1")), HttpProtocol::Http1);
        assert_eq!(http_protocol(Some(b"h2c")), HttpProtocol::Http1);
        assert_eq!(http_protocol(None), HttpProtocol::Http1);
    }

    /// STATEMENT: Server names drop ports and IPv6 brackets and keep host literals intact.
    ///
    /// HOW:
    /// - Check DNS names, IPv4, bracketed and bare IPv6, a scoped IPv6 address, and empty input.
    /// - Compare each result with the expected host, retaining its IPv6 scope when present.
    #[test]
    fn test_server_name() {
        assert_eq!(server_name("example.com"), "example.com");
        assert_eq!(server_name("example.com:443"), "example.com");
        assert_eq!(server_name("127.0.0.1:8080"), "127.0.0.1");
        assert_eq!(server_name("[::1]"), "::1");
        assert_eq!(server_name("[::1]:443"), "::1");
        assert_eq!(server_name("[fe80::1%25eth0]:443"), "fe80::1%25eth0");
        assert_eq!(server_name("::1"), "::1");
        assert_eq!(server_name("2001:db8::1"), "2001:db8::1");
        assert_eq!(server_name(""), "");
    }
}
