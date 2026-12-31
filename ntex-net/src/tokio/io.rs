use std::task::{Context, Poll, ready};
use std::{any, cell::Cell, cmp, future::poll_fn, io, mem::ManuallyDrop, pin::Pin, rc::Rc};

use ntex_bytes::{BytePages, BytesMut};
use ntex_io::{Filter, Handle, Io, IoBoxed, IoContext, IoStream, IoTaskStatus, Readiness, types};
use tok_io::io::{AsyncRead, AsyncWrite, ReadBuf};
use tok_io::net::TcpStream;

impl IoStream for super::TcpStream {
    fn start(self, ctx: IoContext) -> Box<dyn Handle> {
        let io = Rc::new(TcpSock {
            io: ManuallyDrop::new(self.0),
            no_linger: Cell::new(self.1),
        });
        tok_io::task::spawn_local(run_rd(io.clone(), ctx.clone()));
        tok_io::task::spawn_local(run_wrt(io.clone(), ctx));
        Box::new(HandleWrapper(io))
    }
}

#[cfg(unix)]
impl IoStream for super::UnixStream {
    fn start(self, ctx: IoContext) -> Box<dyn Handle> {
        let io = Rc::new(self.0);
        tok_io::task::spawn_local(run_rd(io.clone(), ctx.clone()));
        tok_io::task::spawn_local(run_wrt(io.clone(), ctx));
        Box::new(HandleWrapperUnix(io))
    }
}

trait Stream {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;

    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>>;

    /// Waits until the peer closed its sending side, fails if the connection was
    /// reset.
    ///
    /// Input does not end the wait, so it can be used while reads are paused.
    /// Tokio can wait for that on Linux and Android only, elsewhere this never
    /// completes.
    fn closed(&self) -> impl Future<Output = io::Result<()>> {
        std::future::pending()
    }

    /// Closes both directions gracefully, after draining the receive queue.
    fn terminate(&self) -> io::Result<()>;

    /// Arranges for the socket to be reset instead of closed gracefully.
    fn abort(&self);

    fn try_read_buf(&self, buf: &mut BytesMut) -> io::Result<usize>;

    fn try_write(&self, buf: &[u8]) -> io::Result<usize>;

    fn try_write_vectored(&self, buf: &[io::IoSlice<'_>]) -> io::Result<usize>;
}

impl Stream for TcpStream {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        TcpStream::poll_read_ready(self, cx)
    }

    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        TcpStream::poll_write_ready(self, cx)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    async fn closed(&self) -> io::Result<()> {
        // completes for a closed read half too, and for nothing else: the
        // stream is not registered for urgent data
        self.ready(tok_io::io::Interest::PRIORITY).await?;
        self.take_error()?.map_or(Ok(()), Err)
    }

    fn terminate(&self) -> io::Result<()> {
        let sock = socket2::SockRef::from(self);
        crate::helpers::drain_socket(&sock);
        crate::helpers::shutdown_result(sock.shutdown(std::net::Shutdown::Both))
    }

    fn abort(&self) {
        crate::helpers::abort_socket(&socket2::SockRef::from(self));
    }

    fn try_read_buf(&self, buf: &mut BytesMut) -> io::Result<usize> {
        TcpStream::try_read_buf(self, buf)
    }

    fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
        TcpStream::try_write(self, buf)
    }

    fn try_write_vectored(&self, buf: &[io::IoSlice<'_>]) -> io::Result<usize> {
        // tokio writes several buffers with `writev`, which raises `SIGPIPE` on
        // a closed connection; it writes one with `MSG_NOSIGNAL` already
        #[cfg(unix)]
        if let Some(flags) = crate::helpers::MSG_NOSIGNAL {
            return self.try_io(tok_io::io::Interest::WRITABLE, || {
                socket2::SockRef::from(self).send_vectored_with_flags(buf, flags)
            });
        }
        TcpStream::try_write_vectored(self, buf)
    }
}

/// A TCP stream that closes a socket with a linger timeout in the blocking
/// pool, see [`lingers()`](crate::helpers::lingers).
struct TcpSock {
    io: ManuallyDrop<TcpStream>,
    /// The socket has no linger timeout: the reactor opened it, it was
    /// prepared, or it was aborted.
    no_linger: Cell<bool>,
}

impl Stream for TcpSock {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.io.poll_read_ready(cx)
    }

    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.io.poll_write_ready(cx)
    }

    fn closed(&self) -> impl Future<Output = io::Result<()>> {
        Stream::closed(&*self.io)
    }

    fn terminate(&self) -> io::Result<()> {
        Stream::terminate(&*self.io)
    }

    fn abort(&self) {
        if crate::helpers::abort_socket(&socket2::SockRef::from(&*self.io)) {
            self.no_linger.set(true);
        }
    }

    fn try_read_buf(&self, buf: &mut BytesMut) -> io::Result<usize> {
        self.io.try_read_buf(buf)
    }

    fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
        self.io.try_write(buf)
    }

    fn try_write_vectored(&self, buf: &[io::IoSlice<'_>]) -> io::Result<usize> {
        Stream::try_write_vectored(&*self.io, buf)
    }
}

impl Drop for TcpSock {
    fn drop(&mut self) {
        // SAFETY: the field is not used after this
        let io = unsafe { ManuallyDrop::take(&mut self.io) };
        if !self.no_linger.get() && crate::helpers::lingers(&socket2::SockRef::from(&io)) {
            // the stream cannot be deregistered once the runtime is gone, it
            // is closed in place then
            if let Ok(io) = io.into_std() {
                crate::helpers::close_blocking(io.into());
            }
        }
    }
}

#[cfg(unix)]
impl Stream for tok_io::net::UnixStream {
    fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        tok_io::net::UnixStream::poll_read_ready(self, cx)
    }

    fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        tok_io::net::UnixStream::poll_write_ready(self, cx)
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    async fn closed(&self) -> io::Result<()> {
        // see `Stream::closed()` for `TcpStream`
        self.ready(tok_io::io::Interest::PRIORITY).await?;
        self.take_error()?.map_or(Ok(()), Err)
    }

    fn terminate(&self) -> io::Result<()> {
        let sock = socket2::SockRef::from(self);
        crate::helpers::drain_socket(&sock);
        crate::helpers::shutdown_result(sock.shutdown(std::net::Shutdown::Both))
    }

    fn abort(&self) {
        crate::helpers::abort_socket(&socket2::SockRef::from(self));
    }

    fn try_read_buf(&self, buf: &mut BytesMut) -> io::Result<usize> {
        tok_io::net::UnixStream::try_read_buf(self, buf)
    }

    fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
        tok_io::net::UnixStream::try_write(self, buf)
    }

    fn try_write_vectored(&self, buf: &[io::IoSlice<'_>]) -> io::Result<usize> {
        // see `Stream::try_write_vectored()` for `TcpStream`
        if let Some(flags) = crate::helpers::MSG_NOSIGNAL {
            return self.try_io(tok_io::io::Interest::WRITABLE, || {
                socket2::SockRef::from(self).send_vectored_with_flags(buf, flags)
            });
        }
        tok_io::net::UnixStream::try_write_vectored(self, buf)
    }
}

struct HandleWrapper(Rc<TcpSock>);

impl Handle for HandleWrapper {
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        if id == any::TypeId::of::<types::PeerAddr>() {
            let result = self.0.io.peer_addr();
            if let Ok(addr) = result {
                return Some(Box::new(types::PeerAddr(addr)));
            }
        }
        None
    }

    fn write(&self, ctx: &IoContext) {
        let _ = write(self.0.as_ref(), ctx, true);
    }
}

#[cfg(unix)]
struct HandleWrapperUnix(Rc<tok_io::net::UnixStream>);

#[cfg(unix)]
impl Handle for HandleWrapperUnix {
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        None
    }

    fn write(&self, ctx: &IoContext) {
        let _ = write(self.0.as_ref(), ctx, true);
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum RdStatus {
    /// Waits for input.
    Pending,
    /// Does not read: reads are paused, stopped by read backpressure, or ended.
    Paused,
    Stop,
}

async fn run_rd<T>(io: Rc<T>, ctx: IoContext)
where
    T: Stream + Unpin,
{
    // Created by the first pause and kept when reads resume, so a connection
    // that pauses often registers it once. Boxed, most connections never need it.
    let mut closed = None;

    poll_fn(|cx| {
        match poll_rd(io.as_ref(), &ctx, cx) {
            RdStatus::Pending => return Poll::Pending,
            RdStatus::Stop => return Poll::Ready(()),
            RdStatus::Paused => (),
        }
        if !ctx.is_active() || ctx.is_read_closed() {
            return Poll::Pending;
        }

        let res = ready!(
            closed
                .get_or_insert_with(|| Box::pin(io.closed()))
                .as_mut()
                .poll(cx)
        );
        closed = None;
        #[cfg(feature = "trace")]
        log::trace!("{}: Peer closed during a pause: {res:?}", ctx.tag());

        match res {
            Ok(()) => {
                ctx.read_closed();
                Poll::Pending
            }
            Err(err) => {
                ctx.stop(Some(err));
                Poll::Ready(())
            }
        }
    })
    .await;
}

fn poll_rd<T>(io: &T, ctx: &IoContext, cx: &mut Context<'_>) -> RdStatus
where
    T: Stream + Unpin,
{
    loop {
        let ctx_state = ctx.poll_read_ready(cx);
        #[cfg(feature = "trace")]
        log::trace!(
            "{}: Read task, ctx:{ctx_state:?} flags:{:?}",
            ctx.tag(),
            ctx.flags()
        );
        match ctx_state {
            Poll::Pending => return RdStatus::Paused,
            Poll::Ready(Readiness::Ready) => (),
            Poll::Ready(Readiness::Close | Readiness::Terminate) => return RdStatus::Stop,
        }

        let io_state = io.poll_read_ready(cx);
        #[cfg(feature = "trace")]
        log::trace!("{}: Io read ready: {io_state:?}", ctx.tag());

        match io_state {
            Poll::Pending => return RdStatus::Pending,
            Poll::Ready(Ok(())) => (),
            Poll::Ready(Err(err)) => {
                ctx.stop(Some(err));
                return RdStatus::Stop;
            }
        }

        loop {
            match read(io, ctx) {
                Poll::Ready(IoTaskStatus::Io) => (),
                Poll::Ready(IoTaskStatus::Pause) => return RdStatus::Paused,
                Poll::Ready(IoTaskStatus::Stop) => return RdStatus::Stop,
                // the socket is drained, wait for input
                Poll::Pending => break,
            }
        }
    }
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum WrtStatus {
    More,
    Pending,
    Terminate,
}

async fn run_wrt<T>(io: Rc<T>, ctx: IoContext)
where
    T: Stream,
{
    let terminate = poll_fn(|cx| {
        let ctx_state = ctx.poll_write_ready(cx);
        #[cfg(feature = "trace")]
        log::trace!(
            "{}: Write task, ctx {ctx_state:?} flags:{:?}",
            ctx.tag(),
            ctx.flags()
        );

        match ready!(ctx_state) {
            Readiness::Ready => loop {
                let io_state = io.poll_write_ready(cx);
                #[cfg(feature = "trace")]
                log::trace!("{}: Io write ready {io_state:?}", ctx.tag());

                return match ready!(io_state) {
                    Ok(()) => match write(io.as_ref(), &ctx, false) {
                        WrtStatus::More => continue,
                        WrtStatus::Pending => Poll::Pending,
                        // the connection has been aborted already
                        WrtStatus::Terminate => Poll::Ready(true),
                    },
                    Err(err) => {
                        ctx.update_write_status(Err(err));
                        Poll::Ready(true)
                    }
                };
            },
            Readiness::Close => Poll::Ready(false),
            Readiness::Terminate => Poll::Ready(true),
        }
    })
    .await;

    log::trace!("{}: Shutting down io", ctx.tag());

    // A force-closed connection is aborted instead of closed gracefully, so
    // that a truncated stream is not terminated by a clean `FIN`.
    let result = if terminate {
        io.abort();
        Ok(())
    } else {
        io.terminate()
    };

    log::trace!("{}: Shutdown complete {result:?}", ctx.tag());
    ctx.stopped(result.err());
}

const MAX_WRITE_SIZE: usize = 256 * 1024;
const MAX_WRITE_ITEMS: usize = 32;

/// Output written per write attempt at most, see [`write`].
const WRITE_BUDGET: usize = 256 * 1024;

/// Writes buffered output until the socket is full or the write budget is
/// spent.
///
/// A single write is limited to `MAX_WRITE_SIZE`, so writes continue while
/// the socket accepts everything, a large buffer does not wait for a task
/// wakeup per chunk. A short write means the socket is full. `WRITE_BUDGET`
/// keeps one connection from delaying the others.
fn write<T>(io: &T, ctx: &IoContext, direct: bool) -> WrtStatus
where
    T: Stream,
{
    let result = ctx.with_write_dst(|dst| {
        let mut total = 0;
        loop {
            let (written, size) = write_pages(io, ctx, dst, direct)?;
            total += written;
            if written == 0 || written < size || total >= WRITE_BUDGET {
                return Ok(total);
            }
        }
    });

    let st = ctx.update_write_status(result);
    let result = match st {
        IoTaskStatus::Stop => WrtStatus::Terminate,
        IoTaskStatus::Pause => WrtStatus::Pending,
        IoTaskStatus::Io => WrtStatus::More,
    };

    #[cfg(feature = "trace")]
    log::trace!(
        "{}: Write status \"{st:?}({result:?})\" flags:{:?}",
        ctx.tag(),
        ctx.flags()
    );
    result
}

/// Writes up to `MAX_WRITE_ITEMS` pages or `MAX_WRITE_SIZE` bytes of `dst`.
///
/// Returns the written bytes and the size of the attempted write, both are
/// zero if `dst` is empty. A write that would block writes zero bytes.
#[cfg_attr(not(feature = "trace"), allow(unused_variables))]
fn write_pages<T>(
    io: &T,
    ctx: &IoContext,
    dst: &mut BytePages,
    direct: bool,
) -> io::Result<(usize, usize)>
where
    T: Stream,
{
    #[cfg(feature = "trace")]
    log::trace!("{}: Try write buf({})", ctx.tag(), dst.len());

    let (result, size) = if dst.num_pages() <= 1 {
        // a single page is written without building the slice array
        let Some(chunk) = dst.iter().next() else {
            return Ok((0, 0));
        };
        (write_io(ctx, io, &[io::IoSlice::new(chunk)]), chunk.len())
    } else {
        let mut bufs = [io::IoSlice::new(&[]); MAX_WRITE_ITEMS];
        let mut num = 0;
        let mut size = 0;
        for chunk in dst.iter() {
            bufs[num] = io::IoSlice::new(chunk);
            num += 1;
            size += chunk.len();
            if num == MAX_WRITE_ITEMS || size >= MAX_WRITE_SIZE {
                break;
            }
        }
        (write_io(ctx, io, &bufs[..num]), size)
    };

    // remove written bytes
    if let Poll::Ready(Ok(written)) = result {
        dst.advance_to(cmp::min(written, size));
    }

    #[cfg(feature = "trace")]
    log::trace!(
        "{}: Io write (direct:{direct}) result:{result:?} buf:{} flags:{:?}",
        ctx.tag(),
        dst.len(),
        ctx.flags()
    );

    match result? {
        Poll::Ready(val) => {
            if val == 0 {
                ctx.stop(None);
            }
            Ok((val, size))
        }
        Poll::Pending => Ok((0, size)),
    }
}

/// Flush write buffer to underlying I/O stream.
fn write_io<T: Stream>(
    ctx: &IoContext,
    io: &T,
    bufs: &[io::IoSlice<'_>],
) -> Poll<io::Result<usize>> {
    let result = if bufs.len() == 1 {
        io.try_write(&bufs[0])
    } else {
        io.try_write_vectored(bufs)
    };
    match result {
        Ok(0) => Poll::Ready(Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "failed to write frame to transport",
        ))),
        Ok(n) => {
            #[cfg(feature = "trace")]
            log::trace!("{}: Flushed {n} bytes from {} pages", ctx.tag(), bufs.len());
            Poll::Ready(Ok(n))
        }
        Err(e) if e.kind() == io::ErrorKind::WouldBlock => Poll::Pending,
        Err(e) => Poll::Ready(Err(e)),
    }
}

fn read<T: Stream + Unpin>(io: &T, ctx: &IoContext) -> Poll<IoTaskStatus> {
    let mut pending = false;

    let result = ctx.with_read_buf(|buf| {
        #[cfg(feature = "trace")]
        log::trace!(
            "{}: Read attempt, buf len({}) cap({})",
            ctx.tag(),
            buf.len(),
            buf.capacity() - buf.len()
        );

        // read data from socket
        match io.try_read_buf(buf) {
            Ok(n) => Poll::Ready(Ok(n)),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                pending = true;
                Poll::Pending
            }
            Err(e) => Poll::Ready(Err(e)),
        }
    });

    #[cfg(feature = "trace")]
    log::trace!(
        "{}: Read status \"{result:?}\" pending({pending})",
        ctx.tag()
    );

    if result == IoTaskStatus::Io && pending {
        Poll::Pending
    } else {
        Poll::Ready(result)
    }
}

#[doc(hidden)]
#[derive(Debug)]
#[deprecated(
    since = "4.8.0",
    note = "`Io` and `IoBoxed` implement tokio `AsyncRead` and `AsyncWrite` with the `tokio` feature of `ntex-io`"
)]
/// Tokio [`AsyncRead`] and [`AsyncWrite`] wrapper of an [`IoBoxed`].
///
/// Delegates to the tokio implementations of [`IoBoxed`].
pub struct TokioIoBoxed(IoBoxed);

#[allow(deprecated)]
impl std::ops::Deref for TokioIoBoxed {
    type Target = IoBoxed;

    #[inline]
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

#[allow(deprecated)]
impl From<IoBoxed> for TokioIoBoxed {
    fn from(io: IoBoxed) -> TokioIoBoxed {
        TokioIoBoxed(io)
    }
}

#[allow(deprecated)]
impl<F: Filter> From<Io<F>> for TokioIoBoxed {
    fn from(io: Io<F>) -> TokioIoBoxed {
        TokioIoBoxed(IoBoxed::from(io))
    }
}

#[allow(deprecated)]
impl AsyncRead for TokioIoBoxed {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_read(cx, buf)
    }
}

#[allow(deprecated)]
impl AsyncWrite for TokioIoBoxed {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.0).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use std::net;

    use ntex_service::cfg::SharedCfg;
    use ntex_util::time::{Millis, timeout};

    use super::*;

    /// STATEMENT: A graceful `Io::close` on the tokio runtime shuts the socket write half while
    /// the `Io` is still alive.
    ///
    /// HOW:
    /// - Wrap the server side of a TCP pair in an `Io` and close it.
    /// - Read on the client; expect EOF within 1 s.
    /// - Drop the `Io` only after EOF, so dropping it does not cause the shutdown.
    #[ntex::test]
    async fn graceful_shutdown_closes_transport_write_half() {
        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (server, _) = listener.accept().unwrap();
        client.set_nonblocking(true).unwrap();
        server.set_nonblocking(true).unwrap();

        let client = tok_io::net::TcpStream::from_std(client).unwrap();
        let io = Io::new(
            super::super::TcpStream(tok_io::net::TcpStream::from_std(server).unwrap(), false),
            SharedCfg::default(),
        );

        io.close();

        let mut buf = [0; 1];
        let read = timeout(Millis(1000), async {
            loop {
                client.readable().await.unwrap();
                match client.try_read(&mut buf) {
                    Err(err) if err.kind() == io::ErrorKind::WouldBlock => (),
                    result => break result,
                }
            }
        })
        .await
        .expect("transport write half was not shut down")
        .unwrap();
        assert_eq!(read, 0);

        // Keep the Io alive until after EOF is observed. Dropping it must not be
        // what closes the peer-facing write half.
        drop(io);
    }

    struct CaptureCtx(std::rc::Rc<std::cell::Cell<Option<IoContext>>>);

    struct NoHandle;

    impl ntex_io::Handle for NoHandle {}

    impl ntex_io::IoStream for CaptureCtx {
        fn start(self, ctx: IoContext) -> Box<dyn ntex_io::Handle> {
            self.0.set(Some(ctx));
            Box::new(NoHandle)
        }
    }

    /// STATEMENT: A tokio write continues past one `writev` while the socket accepts the data,
    /// and stops at `WRITE_BUDGET`.
    ///
    /// HOW:
    /// - Queue 8 MiB in 4 KiB pages on a socket with buffers of twice the budget.
    /// - Run one write pass.
    /// - Expect more than one `writev` of pages written, and less than `WRITE_BUDGET` plus one
    ///   `writev`.
    #[ntex::test]
    async fn write_continues_until_budget() {
        use ntex_bytes::BytePageSize;
        use ntex_io::IoConfig;

        const LARGE: usize = 8 * 1024 * 1024;
        let page = BytePageSize::Size4;
        let size = 2 * WRITE_BUDGET;

        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        socket2::SockRef::from(&stream)
            .set_send_buffer_size(size)
            .unwrap();
        socket2::SockRef::from(&peer)
            .set_recv_buffer_size(size)
            .unwrap();
        stream.set_nonblocking(true).unwrap();
        let stream = tok_io::net::TcpStream::from_std(stream).unwrap();
        // `try_write` reports `WouldBlock` until readiness has been observed.
        stream.writable().await.unwrap();

        let slot = std::rc::Rc::new(std::cell::Cell::new(None));
        let io = Io::new(
            CaptureCtx(slot.clone()),
            SharedCfg::new("WRITE").add(IoConfig::default().set_write_size(page)),
        );
        let ctx = slot.take().unwrap();
        // Small pages cap a single `writev` at `MAX_WRITE_ITEMS` pages
        let chunk = [b'x'; 1024];
        for _ in 0..LARGE / chunk.len() {
            io.encode_slice(&chunk).unwrap();
        }

        let _ = write(&stream, &ctx, true);

        let written = LARGE - io.with_write_dst(|b| b.len());
        assert!(
            written > MAX_WRITE_ITEMS * page.capacity(),
            "stopped after one writev: {written}"
        );
        // The last `writev` may start just below the budget
        assert!(
            written < WRITE_BUDGET + MAX_WRITE_SIZE,
            "budget exceeded: {written}"
        );
        drop(peer);
    }

    /// STATEMENT: A failed tokio write returns the pages it took to the write buffer.
    ///
    /// HOW:
    /// - Shut the socket's own write half, so the next write fails.
    /// - Queue 5 bytes and run one write pass.
    /// - Expect `WrtStatus::Terminate` and the 5 bytes still in the write buffer.
    #[ntex::test]
    async fn failed_write_returns_pages_to_the_buffer() {
        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _peer = listener.accept().unwrap();
        stream.set_nonblocking(true).unwrap();
        // Our own write half is shut, so the next write fails with `EPIPE`.
        stream.shutdown(net::Shutdown::Write).unwrap();
        let stream = tok_io::net::TcpStream::from_std(stream).unwrap();
        // `try_write` reports `WouldBlock` until readiness has been observed.
        stream.writable().await.unwrap();

        let slot = std::rc::Rc::new(std::cell::Cell::new(None));
        let io = Io::new(CaptureCtx(slot.clone()), SharedCfg::default());
        let ctx = slot.take().unwrap();
        io.encode_slice(b"hello").unwrap();

        let status = write(&stream, &ctx, true);

        assert!(matches!(status, WrtStatus::Terminate));
        assert_eq!(
            io.with_write_dst(|b| b.len()),
            5,
            "failed write dropped its pages"
        );
    }

    /// STATEMENT: A tokio Unix stream sends multi-page output intact and is aborted when
    /// terminated.
    ///
    /// HOW:
    /// - Wrap one end of a Unix socket pair in an `Io` with 4 KiB write pages, queue 16 KiB.
    /// - Check the peer reads the 16 KiB unchanged.
    /// - Terminate the `Io` and wait for `on_disconnect`.
    /// - Check a duplicate of the socket reports the zero `SO_LINGER` set by the abort.
    #[cfg(unix)]
    #[ntex::test]
    async fn unix_stream_writes_pages_and_aborts_on_terminate() {
        use ntex_bytes::BytePageSize;
        use ntex_io::IoConfig;
        use tok_io::io::AsyncReadExt;

        let (sock, peer) = std::os::unix::net::UnixStream::pair().unwrap();
        let dup = sock.try_clone().unwrap();
        sock.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        let mut peer = tok_io::net::UnixStream::from_std(peer).unwrap();
        let io = Io::new(
            super::super::UnixStream(tok_io::net::UnixStream::from_std(sock).unwrap()),
            SharedCfg::new("UNIX").add(IoConfig::default().set_write_size(BytePageSize::Size4)),
        );

        let data: Vec<u8> = (0..=u8::MAX).cycle().take(16 * 1024).collect();
        io.encode_slice(&data).unwrap();
        let mut received = vec![0; data.len()];
        timeout(Millis(1000), peer.read_exact(&mut received))
            .await
            .expect("peer did not receive the output")
            .unwrap();
        assert_eq!(received, data);

        io.terminate();
        timeout(Millis(1000), io.on_disconnect())
            .await
            .expect("transport did not stop");
        assert_eq!(
            socket2::SockRef::from(&dup).linger().unwrap(),
            Some(std::time::Duration::ZERO)
        );
    }

    /// STATEMENT: The deprecated `TokioIoBoxed` reads, writes and shuts down through the
    /// wrapped `IoBoxed`.
    ///
    /// HOW:
    /// - Build one wrapper from an `Io` and one from an `IoBoxed`.
    /// - Check each reads the peer's input and its `Deref` reaches the wrapped stream.
    /// - Write, flush and check the peer receives the bytes.
    /// - Shut down and check both sides observe the close.
    #[allow(deprecated)]
    #[ntex::test]
    async fn tokio_io_boxed_round_trip() {
        use ntex_io::testing::IoTest;
        use tok_io::io::{AsyncReadExt, AsyncWriteExt};

        for boxed in [false, true] {
            let (client, server) = IoTest::create();
            client.remote_buffer_cap(1024);
            let io = Io::new(server, SharedCfg::new("SRV"));
            let mut io = if boxed {
                TokioIoBoxed::from(IoBoxed::from(io))
            } else {
                TokioIoBoxed::from(io)
            };

            client.write(b"request");
            let mut buf = [0; 16];
            let n = io.read(&mut buf).await.unwrap();
            assert_eq!(&buf[..n], b"request");
            assert!(!io.is_closed());

            io.write_all(b"response").await.unwrap();
            io.flush().await.unwrap();
            assert_eq!(client.read_any(), b"response".as_ref());

            io.shutdown().await.unwrap();
            assert!(client.is_closed());
            assert!(io.is_closed());
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod peer_close {
        use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering};
        use std::{io::Write, net::Shutdown, os::unix::net::UnixStream, task::Wake};

        use ntex_bytes::BytePageSize;
        use ntex_io::{IoConfig, IoStatusUpdate};
        use ntex_util::time::sleep;
        use socket2::Socket;

        use super::*;

        #[derive(Default)]
        struct Woken(AtomicBool);

        impl Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        fn tcp_pair() -> (TcpStream, Socket) {
            let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
            let peer = net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (sock, _) = listener.accept().unwrap();
            sock.set_nonblocking(true).unwrap();
            (TcpStream::from_std(sock).unwrap(), peer.into())
        }

        fn start_tcp(cfg: SharedCfg) -> (Io, Socket) {
            let (sock, peer) = tcp_pair();
            (Io::new(crate::tokio::TcpStream(sock, false), cfg), peer)
        }

        fn start_unix(cfg: SharedCfg) -> (Io, Socket) {
            let (sock, peer) = UnixStream::pair().unwrap();
            sock.set_nonblocking(true).unwrap();
            let sock = tok_io::net::UnixStream::from_std(sock).unwrap();
            (Io::new(crate::tokio::UnixStream(sock), cfg), peer.into())
        }

        /// A single read of 4 KiB stops the reads.
        fn small_reads() -> SharedCfg {
            SharedCfg::new("RDHUP")
                .add(
                    IoConfig::default()
                        .set_read_size(BytePageSize::Size4, BytePageSize::Size4)
                        .set_read_backpressure(1024),
                )
                .into()
        }

        /// Pauses reads as a dispatcher does, returns its waker.
        fn pause(io: &Io) -> Arc<Woken> {
            let woken = Arc::new(Woken::default());
            let waker = woken.clone().into();
            assert!(
                io.poll_read_pause(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            woken
        }

        async fn wait_until(what: &str, f: impl Fn() -> bool) {
            for _ in 0..1000 {
                if f() {
                    return;
                }
                sleep(Millis(5)).await;
            }
            panic!("timeout: {what}");
        }

        /// Resumes reads until eof, returns the number of bytes received.
        async fn resume_until_eof(io: &Io) -> usize {
            let mut received = 0;
            while io.read_more().await.unwrap().is_some() {
                received += io.with_read_dst(|buf| buf.take().len());
            }
            received + io.with_read_dst(|buf| buf.take().len())
        }

        /// STATEMENT: A peer that closes while reads are paused is reported and wakes the
        /// dispatcher. The connection stays open, input that is still queued is not read
        /// until reads resume.
        ///
        /// HOW:
        /// - For a TCP and a Unix stream, with a half-close and a close, without input and
        ///   with 5000 bytes: pause reads, let the read task run, then send the input,
        ///   close the peer and wait until `is_read_closed()`.
        /// - Do the same with a peer that closed before the read task ran.
        /// - Expect a woken dispatcher and an active `Io` without input or eof.
        /// - Resume reads and expect the input followed by eof.
        #[ntex::test]
        async fn close_while_paused_is_reported() {
            for start in [start_tcp, start_unix] {
                for (half, size) in [(true, 0), (true, 5000), (false, 0), (false, 5000)] {
                    for closed_before in [false, true] {
                        let (io, mut peer) = start(SharedCfg::default());
                        let woken = pause(&io);
                        if !closed_before {
                            sleep(Millis(10)).await;
                        }
                        assert!(!io.is_read_closed());

                        peer.write_all(&vec![b'x'; size]).unwrap();
                        let peer = if half {
                            peer.shutdown(Shutdown::Write).unwrap();
                            Some(peer)
                        } else {
                            drop(peer);
                            None
                        };
                        wait_until("close was not reported", || io.is_read_closed()).await;

                        assert!(woken.0.load(Ordering::Relaxed), "dispatcher was not woken");
                        assert!(io.is_active(), "close stopped the stream");
                        assert!(!io.is_read_eof(), "read during a pause");
                        assert_eq!(io.read_dst_size(), 0, "read during a pause");

                        assert_eq!(resume_until_eof(&io).await, size);
                        drop(peer);
                    }
                }
            }
        }

        /// STATEMENT: A half-close behind more input than read backpressure admits is
        /// reported once the reads stop.
        ///
        /// HOW:
        /// - With 1 KiB of read backpressure, send 64 KiB from the peer and shut its write
        ///   half.
        /// - Wait until `is_read_closed()`, expect only a part of the input and no eof.
        /// - Resume reads and expect all input followed by eof.
        #[ntex::test]
        async fn half_close_behind_backpressure_is_reported() {
            const SIZE: usize = 64 * 1024;

            for start in [start_tcp, start_unix] {
                let (io, mut peer) = start(small_reads());
                peer.write_all(&vec![b'x'; SIZE]).unwrap();
                peer.shutdown(Shutdown::Write).unwrap();

                wait_until("close was not reported", || io.is_read_closed()).await;
                let received = io.with_read_dst(|buf| buf.take().len());
                assert!(received > 0 && received < SIZE, "{received}");
                assert!(!io.is_read_eof());
                assert_eq!(received + resume_until_eof(&io).await, SIZE);
            }
        }

        /// STATEMENT: A reset while reads are paused, or stopped by read backpressure,
        /// stops the stream with the socket error and is not reported as a close of the
        /// sending side.
        ///
        /// HOW:
        /// - Pause reads of a TCP stream, send 5000 bytes from the peer and reset the
        ///   connection. Expect the peer-gone status with `ECONNRESET`, and
        ///   `is_read_closed()` unset.
        /// - Expect the same for a stream with 1 KiB of read backpressure that is reset
        ///   after 64 KiB of input stopped its reads.
        #[ntex::test]
        async fn reset_while_paused_stops() {
            for backpressure in [false, true] {
                let (io, mut peer) = if backpressure {
                    let (io, mut peer) = start_tcp(small_reads());
                    peer.write_all(&vec![b'x'; 64 * 1024]).unwrap();
                    wait_until("no input", || io.read_dst_size() > 1024).await;
                    (io, peer)
                } else {
                    let (io, peer) = start_tcp(SharedCfg::default());
                    pause(&io);
                    (io, peer)
                };
                sleep(Millis(10)).await;
                if !backpressure {
                    peer.write_all(&[b'x'; 5000]).unwrap();
                }
                assert!(io.is_active());

                peer.set_linger(Some(std::time::Duration::ZERO)).unwrap();
                drop(peer);
                wait_until("reset did not stop the stream", || !io.is_active()).await;

                match poll_fn(|cx| io.poll_status_update(cx)).await {
                    IoStatusUpdate::PeerGone(Some(err)) => {
                        assert_eq!(err.raw_os_error(), Some(libc::ECONNRESET));
                    }
                    st => panic!("unexpected status {st:?}"),
                }
                assert!(!io.is_read_closed(), "reset was reported as a close");
            }
        }

        /// Counts the waits for the peer's close.
        struct Watched(TcpStream, Cell<usize>);

        impl Stream for Watched {
            fn poll_read_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                self.0.poll_read_ready(cx)
            }

            fn poll_write_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                self.0.poll_write_ready(cx)
            }

            fn closed(&self) -> impl Future<Output = io::Result<()>> {
                self.1.set(self.1.get() + 1);
                Stream::closed(&self.0)
            }

            fn terminate(&self) -> io::Result<()> {
                Stream::terminate(&self.0)
            }

            fn abort(&self) {
                Stream::abort(&self.0);
            }

            fn try_read_buf(&self, buf: &mut BytesMut) -> io::Result<usize> {
                self.0.try_read_buf(buf)
            }

            fn try_write(&self, buf: &[u8]) -> io::Result<usize> {
                self.0.try_write(buf)
            }

            fn try_write_vectored(&self, buf: &[io::IoSlice<'_>]) -> io::Result<usize> {
                Stream::try_write_vectored(&self.0, buf)
            }
        }

        /// Runs the read task, returns the stream and the number of its polls.
        fn start_watched() -> (Io, Rc<Watched>, Rc<Cell<usize>>, Socket) {
            let (sock, peer) = tcp_pair();
            let sock = Rc::new(Watched(sock, Cell::new(0)));
            let ctx = Rc::new(Cell::new(None));
            let io = Io::new(CaptureCtx(ctx.clone()), SharedCfg::default());

            let polls = Rc::new(Cell::new(0));
            let polls2 = polls.clone();
            let mut task = Box::pin(run_rd(sock.clone(), ctx.take().unwrap()));
            tok_io::task::spawn_local(poll_fn(move |cx| {
                polls2.set(polls2.get() + 1);
                task.as_mut().poll(cx)
            }));
            (io, sock, polls, peer)
        }

        /// STATEMENT: A connection waits for the peer's close once. The wait stays armed
        /// across pauses, input during a pause does not end it, and it is not started
        /// again after the close was reported, nor for a connection that is closing or
        /// whose input ended. The read task does not spin after the report.
        ///
        /// HOW:
        /// - Run the read task over a stream that counts the waits. Read input without a
        ///   pause and expect no wait.
        /// - Three times: pause reads, send input, expect one wait and no report, then
        ///   resume and expect the input.
        /// - Close the peer during a pause and wait for the report. Expect at most two
        ///   polls of the read task in the next 50 ms, and still one wait after another
        ///   pause.
        /// - Pause reads of a stream after `Io::close()`, and of one that read eof, and
        ///   expect no wait.
        #[ntex::test]
        async fn connection_waits_once() {
            let (io, sock, polls, mut peer) = start_watched();
            let read = async || {
                io.read_more().await.unwrap().unwrap();
                io.with_read_dst(|buf| buf.take().len())
            };
            peer.write_all(b"x").unwrap();
            assert_eq!(read().await, 1);
            assert_eq!(sock.1.get(), 0);

            for _ in 0..3 {
                pause(&io);
                peer.write_all(b"xx").unwrap();
                sleep(Millis(10)).await;
                assert_eq!(sock.1.get(), 1);
                assert!(!io.is_read_closed());
                assert_eq!(read().await, 2);
            }

            pause(&io);
            drop(peer);
            wait_until("close was not reported", || io.is_read_closed()).await;
            let before = polls.get();
            sleep(Millis(50)).await;
            assert!(polls.get() - before <= 2, "the read task spins");
            pause(&io);
            sleep(Millis(10)).await;
            assert_eq!(sock.1.get(), 1);

            let (io, sock, _, _peer) = start_watched();
            io.close();
            pause(&io);
            sleep(Millis(10)).await;
            assert_eq!(sock.1.get(), 0);

            let (io, sock, _, peer) = start_watched();
            drop(peer);
            assert!(io.read_more().await.unwrap().is_none());
            sleep(Millis(10)).await;
            assert_eq!(sock.1.get(), 0);
        }
    }
}
