use std::{any, cell::Cell, cmp, future::poll_fn, io, mem, rc::Rc, task::Poll};

use compio_buf::{BufResult, IoBuf, IoBufMut, IoVectoredBuf, SetLen};
use compio_driver::ToSharedFd;
use compio_io::{AsyncRead, AsyncWrite};
use compio_runtime::{CancelToken, FutureExt, Runtime};
use ntex_bytes::{BufMut, BytePage, BytePages, BytesMut};
use ntex_io::{Handle, IoContext, IoStream, IoTaskStatus, Readiness, types};
use ntex_util::{channel::oneshot, future::Either, future::select, time::timeout};

use super::{TcpStream, UnixStream, map_socket_error};

const MAX_WRITE_SIZE: usize = 64 * 1024;
const MAX_WRITE_ITEMS: usize = 16;

impl IoStream for TcpStream {
    fn start(self, ctx: IoContext) -> Box<dyn Handle> {
        let io = TcpSock(Rc::new(SockInner {
            io: self.0,
            no_linger: Cell::new(self.1),
        }));
        compio_runtime::spawn(run(io.clone(), ctx)).detach();
        Box::new(HandleWrapper(io))
    }
}

impl IoStream for UnixStream {
    fn start(self, ctx: IoContext) -> Box<dyn Handle> {
        compio_runtime::spawn(run(self.0.clone(), ctx)).detach();
        Box::new(HandleUnixWrapper(self.0))
    }
}

/// A TCP stream that closes a socket with a linger timeout in the blocking
/// pool, see [`lingers()`](crate::helpers::lingers).
#[derive(Clone)]
struct TcpSock(Rc<SockInner>);

struct SockInner {
    io: compio_net::TcpStream,
    /// The socket has no linger timeout: the reactor opened it, it was
    /// prepared, or it was aborted.
    no_linger: Cell<bool>,
}

impl Drop for SockInner {
    fn drop(&mut self) {
        // Without a runtime the socket is closed in place.
        if !self.no_linger.get()
            && crate::helpers::lingers(&socket2::SockRef::from(&self.io))
            && Runtime::try_with_current(|_| ()).is_ok()
        {
            // Operations the driver has not completed yet still hold the
            // socket, it is closed once the last of them is done.
            let fd = self.io.to_shared_fd();
            ntex_rt::rt_compio::spawn_detached(async move {
                if let Some(sock) = fd.take().await {
                    crate::helpers::close_blocking(sock);
                }
            });
        }
    }
}

impl AsyncRead for TcpSock {
    async fn read<B: IoBufMut>(&mut self, buf: B) -> BufResult<usize, B> {
        (&self.0.io).read(buf).await
    }
}

impl AsyncWrite for TcpSock {
    async fn write<B: IoBuf>(&mut self, buf: B) -> BufResult<usize, B> {
        (&self.0.io).write(buf).await
    }

    async fn write_vectored<B: IoVectoredBuf>(&mut self, buf: B) -> BufResult<usize, B> {
        (&self.0.io).write_vectored(buf).await
    }

    async fn flush(&mut self) -> io::Result<()> {
        (&self.0.io).flush().await
    }

    async fn shutdown(&mut self) -> io::Result<()> {
        (&self.0.io).shutdown().await
    }
}

struct HandleWrapper(TcpSock);

impl Handle for HandleWrapper {
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        if id == any::TypeId::of::<types::PeerAddr>()
            && let Ok(addr) = self.0.0.io.peer_addr()
        {
            return Some(Box::new(types::PeerAddr(addr)));
        }
        None
    }
}

#[allow(dead_code)]
struct HandleUnixWrapper(compio_net::UnixStream);

impl Handle for HandleUnixWrapper {
    fn query(&self, _: any::TypeId) -> Option<Box<dyn any::Any>> {
        None
    }
}

/// Read view over the spare capacity of a read buffer.
///
/// Compio receives into the whole `as_uninit()` slice and then sets the
/// length it read with `advance_to()`, a no-op unless it exceeds `as_init()`.
/// The buffer may already hold input the filters have not consumed yet, so
/// compio is shown an empty buffer spanning just the spare capacity and the
/// read is appended after that input.
struct CompioBuf(BytesMut);

impl IoBuf for CompioBuf {
    #[inline]
    fn as_init(&self) -> &[u8] {
        &[]
    }
}

impl IoBufMut for CompioBuf {
    fn as_uninit(&mut self) -> &mut [mem::MaybeUninit<u8>] {
        // SAFETY: compio only writes bytes read from the socket
        unsafe { self.0.chunk_mut().as_uninit_slice_mut() }
    }
}

impl SetLen for CompioBuf {
    unsafe fn set_len(&mut self, len: usize) {
        // SAFETY: `SetLen` requires the caller to have initialized `len` bytes of the exposed spare slice.
        unsafe {
            self.0.advance_mut(len);
        }
    }
}

struct CompioPage(BytePage);

impl IoBuf for CompioPage {
    #[inline]
    fn as_init(&self) -> &[u8] {
        &self.0
    }
}

/// Closes both directions of the connection gracefully.
///
/// `AsyncWrite::shutdown()` only shuts down the write direction, but
/// [`Readiness::Close`] must close the read direction as well. This is not used
/// for [`Readiness::Terminate`], which releases the connection without a
/// graceful close.
trait Terminate {
    /// Closes both directions gracefully, after draining the receive queue.
    fn terminate(&self) -> io::Result<()>;

    /// Arranges for the socket to be reset instead of closed gracefully.
    fn abort(&self);
}

impl Terminate for TcpSock {
    fn terminate(&self) -> io::Result<()> {
        let sock = socket2::SockRef::from(&self.0.io);
        crate::helpers::drain_socket(&sock);
        crate::helpers::shutdown_result(sock.shutdown(std::net::Shutdown::Both))
    }

    fn abort(&self) {
        if crate::helpers::abort_socket(&socket2::SockRef::from(&self.0.io)) {
            self.0.no_linger.set(true);
        }
    }
}

impl Terminate for compio_net::UnixStream {
    fn terminate(&self) -> io::Result<()> {
        let sock = socket2::SockRef::from(self);
        crate::helpers::drain_socket(&sock);
        crate::helpers::shutdown_result(sock.shutdown(std::net::Shutdown::Both))
    }

    fn abort(&self) {
        crate::helpers::abort_socket(&socket2::SockRef::from(self));
    }
}

async fn run<T: AsyncRead + AsyncWrite + Clone + Terminate + Unpin + 'static>(
    io: T,
    ctx: IoContext,
) {
    let (closed_tx, closed_rx) = oneshot::channel();
    let rd_io = io.clone();
    let rd_ctx = ctx.clone();
    let rd_task = compio_runtime::spawn(async move {
        read(rd_io, &rd_ctx, closed_rx).await;
        log::debug!("{}: Read task is stopped", rd_ctx.tag());
    });

    let err = write(io, &ctx).await;
    log::debug!("{}: Write task is stopped", ctx.tag());

    // The read task returns unread input before the connection is reported as
    // stopped, nobody waits for that input afterwards.
    drop(closed_tx);
    let _ = rd_task.await;
    ctx.stopped(err);
}

/// Reads until the connection ends or `closed` reports that the transport is
/// closed.
async fn read<T>(io: T, ctx: &IoContext, closed: oneshot::Receiver<()>)
where
    T: AsyncRead + AsyncWrite + Clone + Unpin,
{
    let mut read_fut = None;

    loop {
        if read_ready(ctx, &closed).await {
            break;
        }

        // The read buffer is taken only once reads are allowed: a read issued
        // while paused, e.g. after eof, would hold buffered input the
        // dispatcher still has to see.
        let (fut, _) = read_fut.get_or_insert_with(|| {
            let buf = ctx.take_read_buf();
            let cancel = (!buf.is_empty()).then(CancelToken::new);
            (Box::pin(read_buf(&io, buf, cancel.clone())), cancel)
        });
        match select(fut, not_read_ready(ctx)).await {
            Either::Left(BufResult(result, cbuf)) => {
                read_fut = None;
                let result = result.map_err(map_socket_error);
                if ctx.release_read_buf(cbuf.0, Poll::Ready(result)) == IoTaskStatus::Stop {
                    break;
                }
            }
            Either::Right(true) => break,
            Either::Right(false) => (),
        }
    }

    // The buffer of a pending read may hold input that was buffered before,
    // such as a partial frame. Dropping the read would lose it, so the read is
    // canceled and the buffer is returned without the input of this read. The
    // driver can lose a cancel, the wait is limited for that case.
    if let Some((fut, Some(cancel))) = read_fut {
        cancel.cancel();
        if let Ok(BufResult(result, CompioBuf(mut buf))) =
            timeout(ctx.shutdown_timeout(), fut).await
        {
            buf.truncate(buf.len() - result.unwrap_or(0));
            let _ = ctx.release_read_buf(buf, Poll::Pending);
        }
    }

    log::trace!("{}: Read task shutdown", ctx.tag());
}

/// Reads into `buf`. Once `cancel` is triggered the read completes early and
/// returns the buffer.
async fn read_buf<T>(
    io: &T,
    buf: BytesMut,
    cancel: Option<CancelToken>,
) -> BufResult<usize, CompioBuf>
where
    T: AsyncRead + AsyncWrite + Clone,
{
    let mut io = io.clone();
    let fut = io.read(CompioBuf(buf));
    if let Some(cancel) = cancel {
        fut.with_cancel(cancel).await
    } else {
        fut.await
    }
}

/// Returns `false` once the transport can be read, `true` once it is closed.
async fn read_ready(ctx: &IoContext, closed: &oneshot::Receiver<()>) -> bool {
    poll_fn(|cx| match ctx.poll_read_ready(cx) {
        // reads stay paused while the write task closes the transport
        Poll::Pending => closed.poll_recv(cx).map(|_| true),
        Poll::Ready(Readiness::Ready) => Poll::Ready(false),
        Poll::Ready(_) => Poll::Ready(true),
    })
    .await
}

async fn not_read_ready(ctx: &IoContext) -> bool {
    poll_fn(|cx| match ctx.poll_read_ready(cx) {
        Poll::Pending => Poll::Ready(false),
        Poll::Ready(Readiness::Ready) => Poll::Pending,
        Poll::Ready(_) => Poll::Ready(true),
    })
    .await
}

/// Writes until the connection ends, then closes the transport and returns the
/// error of the close.
async fn write<T>(mut io: T, ctx: &IoContext) -> Option<io::Error>
where
    T: AsyncRead + AsyncWrite + Clone + Terminate,
{
    loop {
        match poll_fn(|cx| ctx.poll_write_ready(cx)).await {
            Readiness::Ready => {
                let bufs = ctx.with_write_dst(build_bufs);

                // The status is not actionable here. `Io` and `Pause` are
                // resolved by the next `poll_write_ready()`, and `Stop` means
                // the connection is already aborted, so that reports `Close`
                // and the transport is torn down there.
                if bufs.is_empty() {
                    ctx.update_write_status(Ok(0));
                } else {
                    write_buf(&mut io, ctx, bufs).await;
                }
            }
            Readiness::Close => return io.terminate().err(),
            Readiness::Terminate => {
                // The connection was force-closed, so the socket is aborted
                // rather than closed gracefully: the peer sees an RST and
                // cannot mistake a truncated stream for a complete one.
                // Dropping the transport releases the descriptor once both
                // tasks are done with it.
                io.abort();
                return None;
            }
        }
    }
}

fn build_bufs(buf: &mut BytePages) -> Vec<CompioPage> {
    let mut bufs = Vec::new();

    let mut num = 0;
    let mut size = 0;
    while let Some(page) = buf.take() {
        num += 1;
        size += page.len();

        bufs.push(CompioPage(page));
        if num == MAX_WRITE_ITEMS || size >= MAX_WRITE_SIZE {
            break;
        }
    }

    bufs
}

async fn write_buf<T>(io: &mut T, ctx: &IoContext, mut bufs: Vec<CompioPage>)
where
    T: AsyncRead + AsyncWrite,
{
    while !bufs.is_empty() {
        let op = async {
            if bufs.len() == 1 {
                let BufResult(result, buf) = io.write(bufs.pop().unwrap()).await;
                (result, vec![buf])
            } else {
                let BufResult(result, bufs) = io.write_vectored(bufs).await;
                (result, bufs)
            }
        };

        // A peer that stops reading keeps the write pending indefinitely, so
        // the connection state is watched as well: the shutdown deadline is
        // only polled from `poll_write_ready()`, and a terminated connection
        // must not wait for the write. Dropping the operation cancels it, the
        // pages are released with it.
        let (result, rest) = match select(op, write_closed(ctx)).await {
            Either::Left(res) => res,
            Either::Right(()) => return,
        };
        bufs = rest;

        let result = match result {
            Ok(0) => Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write frame to transport",
            )),
            Ok(n) => {
                // remove written pages
                let mut written = n;
                while !bufs.is_empty() {
                    let page = &mut bufs[0];
                    let len = cmp::min(page.0.len(), written);
                    if page.0.len() != len {
                        page.0.advance_to(len);
                        break;
                    }
                    bufs.remove(0);
                    written -= len;
                    if written == 0 {
                        break;
                    }
                }
                Ok(n)
            }
            Err(e) => Err(map_socket_error(e)),
        };
        if ctx.update_write_status(result) == IoTaskStatus::Stop {
            // Pages still held here are counted as in-flight output, hand
            // back whatever did not reach the peer.
            return_pages(ctx, bufs);
            return;
        }
    }
}

/// Resolves once the connection no longer accepts output.
async fn write_closed(ctx: &IoContext) {
    poll_fn(|cx| match ctx.poll_write_ready(cx) {
        Poll::Ready(Readiness::Terminate | Readiness::Close) => Poll::Ready(()),
        _ => Poll::Pending,
    })
    .await;
}

fn return_pages(ctx: &IoContext, mut bufs: Vec<CompioPage>) {
    if !bufs.is_empty() {
        ctx.with_write_dst(|dst| {
            while let Some(page) = bufs.pop() {
                dst.prepend(page.0);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Receives `data` the way compio does, into `as_uninit()` then `advance_to()`.
    fn recv(buf: &mut CompioBuf, data: &[u8]) {
        let dst = buf.as_uninit();
        for (d, s) in dst.iter_mut().zip(data) {
            d.write(*s);
        }
        // SAFETY: The test inputs fit the spare slice, and the loop initializes all `data.len()` bytes.
        unsafe { buf.advance_to(data.len()) };
    }

    /// STATEMENT: A compio read appends after the input still in the read buffer.
    ///
    /// HOW:
    /// - Fill a buffer with 108 bytes of unread input.
    /// - Receive 1 byte, then 160 bytes.
    /// - Expect the old input followed by both reads.
    #[test]
    fn read_appends_to_unconsumed_input() {
        let mut bytes = BytesMut::with_capacity(1024);
        bytes.extend_from_slice(&[b'a'; 108]);
        let mut buf = CompioBuf(bytes);

        // shorter and longer than the input already in the buffer
        recv(&mut buf, b"b");
        recv(&mut buf, &[b'c'; 160]);

        let mut expected = vec![b'a'; 108];
        expected.push(b'b');
        expected.extend_from_slice(&[b'c'; 160]);
        assert_eq!(&buf.0[..], &expected[..]);
    }
}
