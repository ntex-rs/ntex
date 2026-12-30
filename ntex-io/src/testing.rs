//! In-memory I/O transport and helpers for tests.
use std::sync::{Arc, Mutex, PoisonError};
use std::task::{Context, Poll, Waker};
use std::{any, cmp, future::poll_fn, io, mem, net, rc::Rc};

use ntex_bytes::{BufMut, BytePages, Bytes, BytesMut};
use ntex_util::time::{Millis, sleep};

use crate::{Handle, IoContext, IoStream, IoTaskStatus, Readiness, types};

/// One endpoint of an in-memory asynchronous byte stream.
///
/// Use [`IoTest::pair`] or [`IoTest::create`] to construct connected client and
/// server endpoints. Bytes written by one endpoint become readable from the
/// other.
///
/// A clone is another handle to the same endpoint, for example to observe an
/// endpoint that was turned into an `Io`. Dropping a clone changes nothing. The
/// endpoint closes when the original handle is dropped, or when an `Io` started
/// from any of its handles shuts down.
#[derive(Debug)]
pub struct IoTest {
    side: Side,
    is_clone: bool,
    watch_close: bool,
    peer_addr: Option<net::SocketAddr>,
    /// Carries the bytes this endpoint reads.
    local: Pipe,
    /// Carries the bytes the peer reads.
    remote: Pipe,
}

#[derive(Copy, Clone, PartialEq, Eq, Debug)]
enum Side {
    Client,
    Server,
}

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, Default, Eq, PartialEq)]
    struct Flags: u8 {
        /// The writing endpoint closed, input ends after the buffered bytes.
        const EOF     = 0b0000_0001;
        /// The `Io` of the reading endpoint has shut down.
        const STOPPED = 0b0000_0010;
        /// The `Io` of the reading endpoint aborted the connection.
        const ABORTED = 0b0000_0100;
        /// The original handle of the reading endpoint was dropped.
        const DROPPED = 0b0000_1000;
    }
}

/// What a task waits for, an index into [`Channel::waiters`].
#[derive(Copy, Clone, Debug)]
enum Wait {
    /// Input or its end.
    Read,
    /// Write capacity.
    Write,
    /// Progress of the reading endpoint.
    Reader,
}

/// Bytes on their way from one endpoint to the other.
#[derive(Default, Debug)]
struct Channel {
    buf: BytesMut,
    /// How many more bytes a transport may write, `usize::MAX` is unlimited.
    capacity: usize,
    flags: Flags,
    read_error: Option<io::Error>,
    write_fault: Option<WriteFault>,
    waiters: [Vec<Waker>; 3],
}

#[derive(Debug)]
enum WriteFault {
    Zero,
    Err(io::Error),
}

impl Channel {
    fn wait(&mut self, wait: Wait, cx: &Context<'_>) {
        let waiters = &mut self.waiters[wait as usize];
        if !waiters.iter().any(|w| w.will_wake(cx.waker())) {
            waiters.push(cx.waker().clone());
        }
    }

    /// Returns how the input ends once the buffer is empty, `None` if more
    /// input can arrive.
    fn take_end(&mut self) -> Option<io::Result<()>> {
        if let Some(err) = self.read_error.take() {
            Some(Err(err))
        } else if self.flags.intersects(Flags::EOF | Flags::STOPPED) {
            Some(Ok(()))
        } else {
            None
        }
    }

    /// Checks whether the reading endpoint is gone.
    fn is_reader_gone(&self) -> bool {
        self.flags.intersects(Flags::STOPPED | Flags::DROPPED)
    }

    /// Writes as much of `buf` as the capacity allows, `None` if that is nothing.
    fn write(&mut self, buf: &[u8]) -> Option<io::Result<usize>> {
        if self.flags.contains(Flags::ABORTED) {
            return Some(Err(io::ErrorKind::ConnectionReset.into()));
        }
        match self.write_fault.take() {
            Some(WriteFault::Zero) => return Some(Ok(0)),
            Some(WriteFault::Err(err)) => return Some(Err(err)),
            None => (),
        }

        let size = cmp::min(buf.len(), self.capacity);
        if size == 0 {
            return None;
        }
        self.buf.extend_from_slice(&buf[..size]);
        if self.capacity != usize::MAX {
            self.capacity -= size;
        }
        Some(Ok(size))
    }
}

/// Shared [`Channel`].
///
/// Only one channel is locked at a time, and never while a waker or test code
/// runs, so both can use the endpoints.
#[derive(Clone, Default, Debug)]
struct Pipe(Arc<Mutex<Channel>>);

impl Pipe {
    fn with<R>(&self, f: impl FnOnce(&mut Channel) -> R) -> R {
        f(&mut self.0.lock().unwrap_or_else(PoisonError::into_inner))
    }

    fn wake(&self, wait: Wait) {
        for waker in self.with(|ch| mem::take(&mut ch.waiters[wait as usize])) {
            waker.wake();
        }
    }

    /// Runs `f` with the buffer detached from the channel.
    fn with_buf<R>(&self, f: impl FnOnce(&mut BytesMut) -> R) -> R {
        let mut buf = self.with(|ch| mem::take(&mut ch.buf));
        let result = f(&mut buf);

        let is_empty = self.with(|ch| {
            // keep what was written in the meantime
            buf.extend_from_slice(&ch.buf);
            ch.buf = buf;
            ch.buf.is_empty()
        });
        self.wake(if is_empty { Wait::Reader } else { Wait::Read });
        result
    }

    /// Waits until the state of the reading endpoint satisfies `f`.
    async fn reader_state(&self, f: impl Fn(&Channel) -> bool) {
        poll_fn(|cx| {
            self.with(|ch| {
                if f(ch) {
                    Poll::Ready(())
                } else {
                    ch.wait(Wait::Reader, cx);
                    Poll::Pending
                }
            })
        })
        .await;
    }
}

impl IoTest {
    /// Creates connected client and server endpoints.
    ///
    /// Neither transport can write until its peer calls
    /// [`remote_buffer_cap`](Self::remote_buffer_cap). Use [`pair`](Self::pair)
    /// if the test does not depend on write capacity.
    pub fn create() -> (IoTest, IoTest) {
        let local = Pipe::default();
        let remote = Pipe::default();

        (
            IoTest {
                side: Side::Client,
                is_clone: false,
                watch_close: false,
                peer_addr: None,
                local: local.clone(),
                remote: remote.clone(),
            },
            IoTest {
                side: Side::Server,
                is_clone: false,
                watch_close: false,
                peer_addr: None,
                local: remote,
                remote: local,
            },
        )
    }

    /// Creates connected client and server endpoints with unlimited write
    /// capacity in both directions.
    pub fn pair() -> (IoTest, IoTest) {
        let (client, server) = Self::create();
        client.remote_buffer_cap(usize::MAX);
        server.remote_buffer_cap(usize::MAX);
        (client, server)
    }

    /// Returns `true` after the original client endpoint has been dropped.
    pub fn is_client_dropped(&self) -> bool {
        self.is_dropped(Side::Client)
    }

    /// Returns `true` after the original server endpoint has been dropped.
    pub fn is_server_dropped(&self) -> bool {
        self.is_dropped(Side::Server)
    }

    fn is_dropped(&self, side: Side) -> bool {
        let pipe = if self.side == side {
            &self.local
        } else {
            &self.remote
        };
        pipe.with(|ch| ch.flags.contains(Flags::DROPPED))
    }

    /// Returns `true` after the peer endpoint, started as an `Io`, has shut
    /// down.
    pub fn is_closed(&self) -> bool {
        self.remote.with(|ch| ch.flags.contains(Flags::STOPPED))
    }

    /// Waits until the peer endpoint, started as an `Io`, has shut down, or
    /// until its original handle is dropped.
    pub async fn closed(&self) {
        self.remote.reader_state(Channel::is_reader_gone).await;
    }

    /// Waits until the peer endpoint took all bytes written to it, or is gone
    /// as described for [`closed`](Self::closed).
    ///
    /// For a peer started as an `Io`, this means that its transport read the
    /// bytes. The application may not have processed them yet.
    pub async fn consumed(&self) {
        self.remote
            .reader_state(|ch| ch.buf.is_empty() || ch.is_reader_gone())
            .await;
    }

    /// Sets the address returned for [`types::PeerAddr`] queries.
    #[must_use]
    pub fn set_peer_addr(mut self, addr: net::SocketAddr) -> Self {
        self.peer_addr = Some(addr);
        self
    }

    /// Makes the transport of this endpoint detect at once that the peer closed
    /// or failed, even while reads are paused.
    ///
    /// By default the transport only finds out when it reads. With this, a
    /// closed peer is reported through [`IoContext::read_closed`] and buffered
    /// data stays readable. An error set with [`read_error`](Self::read_error),
    /// or a peer that aborts the connection, terminates the connection without
    /// reading the rest.
    #[must_use]
    pub fn watch_close(mut self) -> Self {
        self.watch_close = true;
        self
    }

    /// Resets the peer endpoint's read state, so its reads wait for data.
    ///
    /// This clears a simulated close or error that was not read yet. Buffered
    /// data is still returned.
    pub fn read_pending(&self) {
        self.remote.with(|ch| {
            ch.flags.remove(Flags::EOF);
            ch.read_error = None;
        });
    }

    /// Makes the peer endpoint's next read fail with `err` once its buffered
    /// data is consumed.
    pub fn read_error(&self, err: io::Error) {
        self.remote.with(|ch| ch.read_error = Some(err));
        self.remote.wake(Wait::Read);
    }

    /// Makes the peer endpoint's next transport write fail with `err`.
    pub fn write_error(&self, err: io::Error) {
        self.set_write_fault(WriteFault::Err(err));
    }

    /// Makes the peer endpoint's next transport write return zero bytes.
    pub fn write_zero(&self) {
        self.set_write_fault(WriteFault::Zero);
    }

    fn set_write_fault(&self, fault: WriteFault) {
        self.local.with(|ch| ch.write_fault = Some(fault));
        self.local.wake(Wait::Write);
    }

    /// Provides mutable access to bytes readable by this endpoint.
    ///
    /// The buffer is detached while `f` runs. Endpoint methods called from `f`
    /// see an empty buffer, and bytes they write are appended afterwards.
    pub fn local_buffer<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut BytesMut) -> R,
    {
        self.local.with_buf(f)
    }

    /// Provides mutable access to bytes readable by the peer endpoint, and
    /// wakes its reader if there are any.
    ///
    /// The buffer is detached while `f` runs, see
    /// [`local_buffer`](Self::local_buffer).
    pub fn remote_buffer<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut BytesMut) -> R,
    {
        self.remote.with_buf(f)
    }

    /// Simulates this endpoint closing its write side.
    ///
    /// The peer reads EOF after its buffered data. Waits briefly so
    /// asynchronous test code can observe the close.
    pub async fn close(&self) {
        self.close_write();
        sleep(Millis(35)).await;
    }

    fn close_write(&self) {
        self.remote.with(|ch| ch.flags.insert(Flags::EOF));
        self.remote.wake(Wait::Read);
    }

    /// Writes bytes for the peer endpoint to read and wakes its reader.
    ///
    /// Write capacity does not limit it.
    pub fn write<T: AsRef<[u8]>>(&self, data: T) {
        self.remote
            .with(|ch| ch.buf.extend_from_slice(data.as_ref()));
        self.remote.wake(Wait::Read);
    }

    /// Sets how many more bytes the peer's transport may write before it
    /// blocks, and wakes the peer's pending writer.
    ///
    /// Reading does not restore used capacity. `usize::MAX` removes the limit.
    /// Endpoints from [`create`](Self::create) start at zero, so the peer cannot
    /// write until this is called.
    pub fn remote_buffer_cap(&self, cap: usize) {
        self.local.with(|ch| ch.capacity = cap);
        self.local.wake(Wait::Write);
    }

    /// Takes all bytes currently readable by this endpoint without waiting.
    pub fn read_any(&self) -> Bytes {
        let buf = self.local.with(|ch| ch.buf.take());
        self.local.wake(Wait::Reader);
        buf
    }

    /// Waits for readable data, then takes all available bytes.
    ///
    /// Returns empty bytes once the peer closed. A reply can arrive in several
    /// parts, use [`read_exact`](Self::read_exact) or
    /// [`read_until`](Self::read_until) to wait for all of it.
    ///
    /// # Errors
    ///
    /// Returns `ConnectionReset` if the peer aborted the connection, for example
    /// with [`IoRef::terminate`](crate::IoRef::terminate), or the error set with
    /// [`read_error`](Self::read_error).
    pub async fn read(&self) -> io::Result<Bytes> {
        let data = self
            .take_input(|buf| (!buf.is_empty()).then_some(buf.len()))
            .await?;
        Ok(data.unwrap_or_default())
    }

    /// Waits for `size` bytes and takes them. Further bytes stay readable.
    ///
    /// # Errors
    ///
    /// Returns `UnexpectedEof` if the peer closes earlier, or an error described
    /// for [`read`](Self::read). The bytes received so far stay readable.
    pub async fn read_exact(&self, size: usize) -> io::Result<Bytes> {
        self.take_input(|buf| (buf.len() >= size).then_some(size))
            .await?
            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    }

    /// Waits for `pattern` and takes all bytes up to and including its first
    /// occurrence. Further bytes stay readable.
    ///
    /// # Errors
    ///
    /// Same as for [`read_exact`](Self::read_exact).
    ///
    /// # Panics
    ///
    /// Panics if `pattern` is empty.
    pub async fn read_until<T: AsRef<[u8]>>(&self, pattern: T) -> io::Result<Bytes> {
        let pattern = pattern.as_ref();
        assert!(!pattern.is_empty(), "Pattern is empty");

        self.take_input(|buf| {
            buf.windows(pattern.len())
                .position(|part| part == pattern)
                .map(|pos| pos + pattern.len())
        })
        .await?
        .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    }

    /// Waits until `size` returns how many buffered bytes to take.
    ///
    /// Returns `None` if the input ended before that.
    async fn take_input<F>(&self, size: F) -> io::Result<Option<Bytes>>
    where
        F: Fn(&[u8]) -> Option<usize>,
    {
        let result = poll_fn(|cx| {
            self.local.with(|ch| {
                if let Some(size) = size(&ch.buf) {
                    Poll::Ready(Ok(Some(ch.buf.split_to(size))))
                } else if let Some(end) = ch.take_end() {
                    Poll::Ready(end.map(|()| None))
                } else {
                    ch.wait(Wait::Read, cx);
                    Poll::Pending
                }
            })
        })
        .await;
        self.local.wake(Wait::Reader);
        result
    }

    /// Polls a transport read into `buf`.
    ///
    /// Returns the number of bytes copied, zero after the peer closed, or
    /// `Pending` when no input is available.
    ///
    /// # Panics
    ///
    /// Panics if data is available but `buf` has no remaining capacity.
    pub fn poll_read_buf(
        &self,
        cx: &mut Context<'_>,
        buf: &mut BytesMut,
    ) -> Poll<io::Result<usize>> {
        let result = self.local.with(|ch| {
            if !ch.buf.is_empty() {
                let size = cmp::min(ch.buf.len(), buf.remaining_mut());
                assert!(size > 0, "Supplied buffer is zero sized");
                buf.put_slice(&ch.buf[..size]);
                ch.buf.advance_to(size);
                Poll::Ready(Ok(size))
            } else if let Some(end) = ch.take_end() {
                Poll::Ready(end.map(|()| 0))
            } else {
                ch.wait(Wait::Read, cx);
                Poll::Pending
            }
        });
        if result.is_ready() {
            self.local.wake(Wait::Reader);
        }
        result
    }

    /// Polls a transport write from `buf`.
    ///
    /// The write is limited by the capacity the peer endpoint set with
    /// [`remote_buffer_cap`](Self::remote_buffer_cap). It fails with
    /// `ConnectionReset` after the peer aborted the connection.
    pub fn poll_write_buf(&self, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        self.write_buf(Some(cx), buf)
    }

    /// Without `cx`, a blocked write does not wait for capacity.
    fn write_buf(&self, cx: Option<&Context<'_>>, buf: &[u8]) -> Poll<io::Result<usize>> {
        let result = self.remote.with(|ch| {
            let result = ch.write(buf);
            if result.is_none()
                && let Some(cx) = cx
            {
                ch.wait(Wait::Write, cx);
            }
            result
        });
        match result {
            Some(result) => {
                self.remote.wake(Wait::Read);
                Poll::Ready(result)
            }
            None => Poll::Pending,
        }
    }

    /// Closes both directions after the `Io` of this endpoint has shut down.
    fn release(&self, abort: bool) {
        self.local.with(|ch| {
            ch.flags.insert(Flags::STOPPED);
            ch.flags.set(Flags::ABORTED, abort);
        });
        self.local.wake(Wait::Reader);
        self.local.wake(Wait::Write);

        if abort {
            self.remote
                .with(|ch| ch.read_error = Some(io::ErrorKind::ConnectionReset.into()));
        }
        self.close_write();
    }
}

impl Clone for IoTest {
    fn clone(&self) -> Self {
        IoTest {
            side: self.side,
            is_clone: true,
            watch_close: self.watch_close,
            peer_addr: self.peer_addr,
            local: self.local.clone(),
            remote: self.remote.clone(),
        }
    }
}

impl Drop for IoTest {
    fn drop(&mut self) {
        if !self.is_clone {
            log::debug!("{:?} endpoint is dropped", self.side);
            self.local.with(|ch| ch.flags.insert(Flags::DROPPED));
            self.local.wake(Wait::Reader);
            self.close_write();
        }
    }
}

impl IoStream for IoTest {
    fn start(self, ctx: IoContext) -> Box<dyn Handle> {
        let io = Rc::new(self);
        ntex_util::spawn_detached(run(io.clone(), ctx));
        Box::new(io)
    }
}

impl Handle for Rc<IoTest> {
    fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
        if id == any::TypeId::of::<types::PeerAddr>()
            && let Some(addr) = self.peer_addr
        {
            return Some(Box::new(types::PeerAddr(addr)));
        }
        None
    }

    fn write(&self, ctx: &IoContext) {
        // the connection wakes the write task if output is left
        let _ = write(self, ctx, None);
    }
}

async fn run(io: Rc<IoTest>, ctx: IoContext) {
    poll_fn(|cx| turn(&io, &ctx, cx)).await;

    let abort = poll_fn(|cx| {
        let state = ctx.poll_write_ready(cx);
        Poll::Ready(state == Poll::Ready(Readiness::Terminate))
    })
    .await;

    log::debug!("{}: Shutting down io, abort: {abort}", ctx.tag());
    io.release(abort);
    ctx.stopped(None);
}

fn turn(io: &IoTest, ctx: &IoContext, cx: &mut Context<'_>) -> Poll<()> {
    if io.watch_close {
        let end = io.local.with(|ch| {
            ch.wait(Wait::Read, cx);
            ch.take_end()
        });
        match end {
            Some(Ok(())) => ctx.read_closed(),
            Some(Err(err)) => ctx.stop(Some(err)),
            None => (),
        }
    }

    let read = match ctx.poll_read_ready(cx) {
        Poll::Ready(Readiness::Ready) => read(io, ctx, cx),
        Poll::Ready(Readiness::Close | Readiness::Terminate) => Poll::Ready(()),
        Poll::Pending => Poll::Pending,
    };

    let write = match ctx.poll_write_ready(cx) {
        Poll::Ready(Readiness::Ready) => write(io, ctx, Some(cx)),
        Poll::Ready(Readiness::Close | Readiness::Terminate) => Poll::Ready(()),
        Poll::Pending => Poll::Pending,
    };

    if read.is_pending() && write.is_pending() {
        Poll::Pending
    } else {
        Poll::Ready(())
    }
}

fn write(io: &IoTest, ctx: &IoContext, cx: Option<&Context<'_>>) -> Poll<()> {
    let result = ctx.with_write_dst(|buf| write_io(io, buf, cx, ctx));
    if ctx.update_write_status(result) == IoTaskStatus::Stop {
        Poll::Ready(())
    } else {
        Poll::Pending
    }
}

fn read(io: &IoTest, ctx: &IoContext, cx: &mut Context<'_>) -> Poll<()> {
    loop {
        let mut pending = false;
        let result = ctx.with_read_buf(|buf| {
            let result = io.poll_read_buf(cx, buf);
            pending = result.is_pending();
            result
        });
        return match result {
            IoTaskStatus::Io => {
                if pending {
                    Poll::Pending
                } else {
                    continue;
                }
            }
            IoTaskStatus::Stop => Poll::Ready(()),
            IoTaskStatus::Pause => Poll::Pending,
        };
    }
}

/// Writes buffered pages to the endpoint until it blocks.
fn write_io(
    io: &IoTest,
    buf: &mut BytePages,
    cx: Option<&Context<'_>>,
    ctx: &IoContext,
) -> io::Result<usize> {
    let tag = ctx.tag();
    let mut written = 0;

    while let Some(mut page) = buf.take() {
        log::debug!("{tag}: flushing framed transport: {}", page.len());

        match io.write_buf(cx, &page) {
            Poll::Ready(Ok(0)) => {
                log::trace!("{tag}: disconnected during flush, written {written}");
                buf.prepend(page);
                return Err(io::Error::new(
                    io::ErrorKind::WriteZero,
                    "failed to write frame to transport",
                ));
            }
            Poll::Ready(Ok(n)) => {
                written += n;
                page.advance_to(n);
                buf.prepend(page);
            }
            Poll::Ready(Err(err)) => {
                buf.prepend(page);
                return Err(err);
            }
            Poll::Pending => {
                buf.prepend(page);
                break;
            }
        }
    }

    log::debug!("{tag}: flushed {written} bytes, remaining: {}", buf.len());
    Ok(written)
}

#[cfg(test)]
mod tests {
    use std::{sync::mpsc, task::Wake, thread, time::Duration};

    use ntex_bytes::BytesMut;
    use ntex_codec::BytesCodec;
    use ntex_util::{future::join, future::lazy, spawn, time::timeout};

    use super::*;
    use crate::{Io, IoStatusUpdate};

    /// Fails the test instead of hanging it if a wakeup is lost.
    async fn wait<F: Future>(fut: F) -> F::Output {
        timeout(Millis(5_000), fut).await.expect("Timed out")
    }

    /// Runs `f` on its own thread and fails the test if it deadlocks.
    fn no_deadlock(f: impl FnOnce() + Send + 'static) {
        let (tx, rx) = mpsc::channel();
        let handle = thread::spawn(move || {
            f();
            let _ = tx.send(());
        });
        match rx.recv_timeout(Duration::from_secs(10)) {
            Err(mpsc::RecvTimeoutError::Timeout) => panic!("Deadlock"),
            _ => handle.join().unwrap(),
        }
    }

    fn kind<T>(result: io::Result<T>) -> Option<io::ErrorKind> {
        result.err().map(|e| e.kind())
    }

    /// STATEMENT: Only the original handle closes an endpoint, dropping a clone changes nothing.
    ///
    /// HOW:
    /// - Drop a client clone, assert the client is not dropped, the server's read waits, and data still arrives.
    /// - Drop the original client while its clone lives, and assert the drop indicators and the server's EOF.
    #[ntex::test]
    async fn clone_drop() {
        let (client, server) = IoTest::create();
        let client2 = client.clone();

        drop(client.clone());
        assert!(!server.is_client_dropped());
        let mut buf = BytesMut::new();
        assert!(
            lazy(|cx| server.poll_read_buf(cx, &mut buf))
                .await
                .is_pending()
        );
        client2.write("123");
        assert_eq!(wait(server.read()).await.unwrap(), "123");

        drop(client);
        assert!(server.is_client_dropped());
        assert!(client2.is_client_dropped());
        assert!(!server.is_server_dropped());
        assert_eq!(wait(server.read()).await.unwrap(), "");
        wait(server.closed()).await;
    }

    /// STATEMENT: A transport started from a clone closes its endpoint at shutdown.
    ///
    /// HOW:
    /// - Start an `Io` from a server clone while the original server handle lives, and shut it down.
    /// - Assert the client sees the shutdown and reads EOF, although the server handle is not dropped.
    #[ntex::test]
    async fn clone_transport_shutdown() {
        let (client, server) = IoTest::pair();
        let io = Io::from(server.clone());

        assert!(!client.is_closed());
        let (res, ()) = wait(join(io.shutdown(), client.closed())).await;
        res.unwrap();
        assert!(client.is_closed());
        assert!(!client.is_server_dropped());
        assert_eq!(wait(client.read()).await.unwrap(), "");
    }

    /// STATEMENT: With `watch_close()`, a peer that aborts ends the connection while reads are paused.
    ///
    /// HOW:
    /// - Start both endpoints as `Io`, pause reads of a clone of the watching one, and terminate the peer.
    /// - Assert `poll_read_pause()` reports `PeerGone` with `ConnectionReset`.
    #[ntex::test]
    async fn watch_close_abort() {
        let (client, server) = IoTest::pair();
        let client = Io::from(client);
        let server = server.watch_close();
        let io = Io::from(server.clone());

        assert!(lazy(|cx| io.poll_read_pause(cx)).await.is_pending());
        client.terminate();
        let status = wait(poll_fn(|cx| io.poll_read_pause(cx))).await;
        let IoStatusUpdate::PeerGone(Some(err)) = status else {
            panic!("Unexpected status: {status:?}")
        };
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
    }

    /// STATEMENT: `read()` returns buffered data, then reports how the peer ended its input.
    ///
    /// HOW:
    /// - For both sides, buffer data, inject a read error, and assert the data, the error, and then waiting for input.
    /// - Block a reader, close the peer, and assert empty bytes; `read_pending()` makes reads wait again.
    #[ntex::test]
    async fn read_end() {
        let (client, server) = IoTest::create();

        for (a, b) in [(&client, &server), (&server, &client)] {
            a.write("123");
            a.read_error(io::ErrorKind::TimedOut.into());
            assert_eq!(wait(b.read()).await.unwrap(), "123");
            assert_eq!(kind(wait(b.read()).await), Some(io::ErrorKind::TimedOut));
            assert!(timeout(Millis(10), b.read()).await.is_err());

            let (res, ()) = wait(join(b.read(), a.close())).await;
            assert_eq!(res.unwrap(), "");
            assert_eq!(wait(b.read()).await.unwrap(), "");

            a.read_pending();
            assert!(timeout(Millis(10), b.read()).await.is_err());
        }
    }

    /// STATEMENT: The peer can tell an aborted connection from a normal close.
    ///
    /// HOW:
    /// - Send a reply and terminate the `Io`; assert the reply, then `ConnectionReset` for reads and writes.
    /// - Send a reply and shut the `Io` down; assert the reply, then EOF.
    /// - Drop an `Io` with output it could not write and assert `ConnectionReset`.
    #[ntex::test]
    async fn abort() {
        let (client, server) = IoTest::pair();
        let io = Io::from(server);
        io.encode_slice(b"reply").unwrap();
        assert_eq!(wait(client.read()).await.unwrap(), "reply");
        io.encode_slice(b"last").unwrap();
        io.send_buf().unwrap();
        io.terminate();
        wait(client.closed()).await;
        assert_eq!(wait(client.read()).await.unwrap(), "last");
        assert_eq!(
            kind(wait(client.read()).await),
            Some(io::ErrorKind::ConnectionReset)
        );
        let res = lazy(|cx| client.poll_write_buf(cx, b"123")).await;
        assert!(matches!(res, Poll::Ready(Err(e)) if e.kind() == io::ErrorKind::ConnectionReset));

        let (client, server) = IoTest::pair();
        let io = Io::from(server);
        io.encode_slice(b"reply").unwrap();
        wait(io.shutdown()).await.unwrap();
        assert_eq!(wait(client.read()).await.unwrap(), "reply");
        assert_eq!(wait(client.read()).await.unwrap(), "");

        let (client, server) = IoTest::create();
        let io = Io::from(server);
        io.encode_slice(b"lost").unwrap();
        drop(io);
        assert_eq!(
            kind(wait(client.read()).await),
            Some(io::ErrorKind::ConnectionReset)
        );
    }

    /// STATEMENT: An `Io` over `IoTest` writes output at once, like a socket, as far as the capacity allows.
    ///
    /// HOW:
    /// - Send output with some capacity and assert, without yielding, that only that much arrived.
    /// - Grant more capacity and assert that the write task sends the rest.
    /// - Inject a write error and a zero-size write, and assert that `send_buf()` reports each.
    #[ntex::test]
    async fn immediate_write() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(3);
        let io = Io::from(server);
        // the transport can write once its task runs
        sleep(Millis(5)).await;

        io.encode_slice(b"12345").unwrap();
        io.send_buf().unwrap();
        assert_eq!(client.read_any(), "123");
        assert_eq!(client.read_any(), "");
        client.remote_buffer_cap(1024);
        assert_eq!(wait(client.read_exact(2)).await.unwrap(), "45");

        client.write_error(io::ErrorKind::TimedOut.into());
        io.encode_slice(b"12345").unwrap();
        assert_eq!(kind(io.send_buf()), Some(io::ErrorKind::TimedOut));
        wait(client.closed()).await;
        // a failed transport is closed, not aborted
        assert_eq!(wait(client.read()).await.unwrap(), "");

        let (client, server) = IoTest::pair();
        let io = Io::from(server);
        sleep(Millis(5)).await;
        client.write_zero();
        io.encode_slice(b"12345").unwrap();
        assert_eq!(kind(io.send_buf()), Some(io::ErrorKind::WriteZero));
    }

    /// STATEMENT: Tasks waiting on the same endpoint do not replace each other's wakers.
    ///
    /// HOW:
    /// - Block two readers and a writer on one endpoint, then grant capacity and assert only the writer completes.
    /// - Close the peer and assert that both readers complete.
    #[ntex::test]
    async fn waiters() {
        let (client, server) = IoTest::create();

        let read1 = spawn({
            let server = server.clone();
            async move { server.read().await }
        });
        let read2 = spawn({
            let server = server.clone();
            async move { server.read().await }
        });
        let write = spawn({
            let server = server.clone();
            async move { poll_fn(|cx| server.poll_write_buf(cx, b"123")).await }
        });
        sleep(Millis(5)).await;
        assert!(!read1.is_finished() && !read2.is_finished() && !write.is_finished());

        client.remote_buffer_cap(2);
        assert_eq!(wait(write).await.unwrap().unwrap(), 2);
        assert!(!read1.is_finished() && !read2.is_finished());

        client.close().await;
        assert_eq!(wait(read1).await.unwrap().unwrap(), "");
        assert_eq!(wait(read2).await.unwrap().unwrap(), "");
    }

    /// STATEMENT: Input added through `remote_buffer()` wakes the peer's reader.
    ///
    /// HOW:
    /// - Block an `Io` on receive, append a frame through `remote_buffer()`, and assert the `Io` receives it.
    #[ntex::test]
    async fn remote_buffer_wakes_reader() {
        let (client, server) = IoTest::create();
        let io = Io::from(server);
        let (item, ()) = wait(join(io.recv(&BytesCodec), async {
            sleep(Millis(5)).await;
            client.remote_buffer(|buf| buf.extend_from_slice(b"123"));
        }))
        .await;
        assert_eq!(item.unwrap().unwrap(), "123");
    }

    /// STATEMENT: `read_exact()` and `read_until()` wait for all requested bytes and leave the rest readable.
    ///
    /// HOW:
    /// - Deliver input in parts that split the requested size and the pattern, and assert the result and the leftovers.
    /// - Close and reset the input early, and assert the error and that the received bytes stay readable.
    #[ntex::test]
    async fn read_parts() {
        let (client, server) = IoTest::create();

        client.write("12");
        let (res, ()) = wait(join(server.read_exact(3), async {
            client.write("345");
        }))
        .await;
        assert_eq!(res.unwrap(), "123");
        assert_eq!(server.read_any(), "45");
        assert_eq!(wait(server.read_exact(0)).await.unwrap(), "");

        client.write("head\r\n\r");
        let (res, ()) = wait(join(server.read_until("\r\n\r\n"), async {
            client.write("\nbody\r\n\r\n");
        }))
        .await;
        assert_eq!(res.unwrap(), "head\r\n\r\n");
        assert_eq!(
            wait(server.read_until("\r\n\r\n")).await.unwrap(),
            "body\r\n\r\n"
        );

        client.write("12");
        client.read_error(io::ErrorKind::ConnectionReset.into());
        assert_eq!(
            kind(wait(server.read_exact(3)).await),
            Some(io::ErrorKind::ConnectionReset)
        );
        client.close().await;
        assert_eq!(
            kind(wait(server.read_exact(3)).await),
            Some(io::ErrorKind::UnexpectedEof)
        );
        assert_eq!(
            kind(wait(server.read_until("3")).await),
            Some(io::ErrorKind::UnexpectedEof)
        );
        assert_eq!(server.read_any(), "12");
    }

    /// STATEMENT: `consumed()` and `closed()` wait for the peer endpoint.
    ///
    /// HOW:
    /// - Wait for raw peer input to be taken in parts, and assert the wait lasts until the last part.
    /// - Wait for the peer to go away with input left, and assert both waits complete.
    #[ntex::test]
    async fn consumed_and_closed() {
        let (client, server) = IoTest::create();
        wait(client.consumed()).await;

        client.write("123");
        let task = spawn({
            let client = client.clone();
            async move { client.consumed().await }
        });
        assert_eq!(wait(server.read_exact(2)).await.unwrap(), "12");
        sleep(Millis(5)).await;
        assert!(!task.is_finished());
        assert_eq!(server.read_any(), "3");
        wait(task).await.unwrap();

        client.write("123");
        assert!(timeout(Millis(10), client.closed()).await.is_err());
        let (_, ()) = wait(join(join(client.consumed(), client.closed()), async {
            drop(server);
        }))
        .await;
    }

    /// STATEMENT: `create()` starts without write capacity, `pair()` never blocks a writer.
    ///
    /// HOW:
    /// - Assert a write over `create()` waits, uses granted capacity once, and waits again after the peer read.
    /// - Assert repeated large writes in both directions of `pair()` complete.
    #[ntex::test]
    async fn capacity() {
        let (client, server) = IoTest::create();
        assert!(
            lazy(|cx| server.poll_write_buf(cx, b"123"))
                .await
                .is_pending()
        );
        client.remote_buffer_cap(2);
        let res = lazy(|cx| server.poll_write_buf(cx, b"123")).await;
        assert!(matches!(res, Poll::Ready(Ok(2))));
        assert_eq!(client.read_any(), "12");
        assert!(
            lazy(|cx| server.poll_write_buf(cx, b"3"))
                .await
                .is_pending()
        );

        let (client, server) = IoTest::pair();
        let data = vec![1; 1024 * 1024];
        for (a, b) in [(&client, &server), (&server, &client)] {
            for _ in 0..3 {
                let res = lazy(|cx| a.poll_write_buf(cx, &data)).await;
                assert!(matches!(res, Poll::Ready(Ok(n)) if n == data.len()));
            }
            assert_eq!(b.read_any().len(), data.len() * 3);
        }
    }

    /// STATEMENT: An `Io` over `IoTest` answers peer address queries.
    ///
    /// HOW:
    /// - Set an address, start an `Io`, and assert the query result.
    #[ntex::test]
    async fn peer_addr() {
        let (client, _server) = IoTest::create();
        let addr: net::SocketAddr = "127.0.0.1:8080".parse().unwrap();
        let client = Io::from(client.set_peer_addr(addr));
        assert_eq!(
            client.query::<types::PeerAddr>().get(),
            Some(types::PeerAddr(addr))
        );
    }

    /// STATEMENT: No endpoint lock is held while a waker or test code runs, or while another lock is taken.
    ///
    /// HOW:
    /// - Write from both endpoints concurrently on two threads.
    /// - Register a waker that uses the endpoint when woken, and wake it.
    /// - Call endpoint methods inside `local_buffer()` and `remote_buffer()`, and assert no bytes are lost.
    #[test]
    fn deadlocks() {
        struct ReadOnWake(IoTest, Mutex<Vec<Bytes>>);
        impl Wake for ReadOnWake {
            fn wake(self: Arc<Self>) {
                self.1.lock().unwrap().push(self.0.read_any());
            }
        }

        no_deadlock(|| {
            let (client, server) = IoTest::create();
            let writer = |io: IoTest| {
                move || {
                    for _ in 0..20_000 {
                        let mut cx = Context::from_waker(Waker::noop());
                        let _ = io.poll_write_buf(&mut cx, b"1");
                        io.remote_buffer_cap(0);
                    }
                }
            };
            let handle = thread::spawn(writer(client));
            writer(server)();
            handle.join().unwrap();
        });

        no_deadlock(|| {
            let (client, server) = IoTest::create();
            let waker = Arc::new(ReadOnWake(server.clone(), Mutex::default()));
            let mut buf = BytesMut::new();
            let res =
                server.poll_read_buf(&mut Context::from_waker(&waker.clone().into()), &mut buf);
            assert!(res.is_pending());
            client.write("123");
            assert_eq!(*waker.1.lock().unwrap(), ["123"]);
        });

        no_deadlock(|| {
            let (client, server) = IoTest::create();
            client.write("1");
            client.remote_buffer(|buf| {
                client.write("3");
                buf.extend_from_slice(b"2");
            });
            assert_eq!(server.local_buffer(|_| server.read_any()), "");
            assert_eq!(server.read_any(), "123");
        });
    }
}
