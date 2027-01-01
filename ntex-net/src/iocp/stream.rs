use std::os::windows::io::AsRawSocket;
use std::{cell::Cell, io, mem, net, pin::pin, rc::Rc};

use ntex_io::IoContext;
use ntex_util::future::{Either, select};
use ntex_util::{channel::pool, time::sleep};
use slab::Slab;
use socket2::Socket;
use windows_sys::Win32::Networking::WinSock;

use super::reactor::{RESUME_READ, RESUME_WRITE};
use super::{Handler, OpPairBox, Overlapped, Reactor, ReactorApi, ops};
use crate::helpers::{Queue, syscall};

/// Releases a socket, gracefully unless the connection was force-closed.
///
/// A graceful close drains the receive queue so that a pending `RST` cannot
/// destroy output that has not reached the peer yet, and shuts both directions
/// down before closing. A force close skips both and resets the connection
/// instead, so that the peer cannot mistake a truncated stream for a complete
/// one.
///
/// What the reads found out about the connection saves system calls:
/// - a read that returned eof left the receive queue empty, there is nothing
///   to drain. A prepared socket, which no other handle refers to, is not shut
///   down either then, `closesocket` sends the FIN.
/// - a connection that was reset or aborted is neither drained nor shut down
///   nor aborted, the connection is gone already.
///
/// The socket is closed even if the graceful shutdown fails. The
/// shutdown error, if any, is reported in preference to a close error.
///
/// This runs on the reactor thread and does not block it: the drain and the
/// shutdown never wait, and neither does `closesocket` on a non-blocking
/// socket. Callers only get here once no send is in flight, or to abort the
/// connection. A recv can be in flight: it is zero-byte, so the drain does not
/// compete with it, and `closesocket` aborts it. The close stays graceful, the
/// socket is shut down for sending first, see [`StreamItem::close_ops()`].
///
/// A blocking socket can wait in `closesocket` for the linger timeout set by
/// the application, so it is closed on the blocking pool instead, see
/// [`Close::Blocking`].
fn close_socket(io: WinSock::SOCKET, terminate: bool, st: SocketState) -> Close {
    let shutdown = if st.reset {
        Ok(())
    } else if terminate {
        // SAFETY: the socket is closed below, after the borrow ends
        unsafe { crate::helpers::with_sock_ref(io as _, crate::helpers::abort_socket) };
        Ok(())
    } else {
        if !st.eof {
            let drain = if st.nonblocking {
                crate::helpers::drain_nonblocking
            } else {
                crate::helpers::drain_socket
            };
            // SAFETY: the socket is closed below, after the borrow ends
            unsafe { crate::helpers::with_sock_ref(io as _, drain) };
        }
        if st.eof && st.prepared {
            Ok(())
        } else {
            #[cfg(test)]
            crate::helpers::close_calls::record(|c| c.shutdown += 1);
            let res = syscall!(
                SOCKET,
                // SAFETY: the socket is open, it is closed below
                unsafe { WinSock::shutdown(io, WinSock::SD_BOTH) }
            );
            crate::helpers::shutdown_result(res.map(|_| ()))
        }
    };
    if st.nonblocking {
        match syscall!(
            SOCKET,
            // SAFETY: The caller hands over the open socket. It is used afterwards only if the call
            // fails with `WSAEWOULDBLOCK`, which leaves it open.
            unsafe { WinSock::closesocket(io) }
        ) {
            Ok(_) => return Close::Done(shutdown),
            // A linger timeout set by the application cannot be waited for
            // on a non-blocking socket; the socket stays open and the close
            // has to be repeated in blocking mode.
            Err(err) if err.raw_os_error() == Some(WinSock::WSAEWOULDBLOCK) => (),
            Err(err) => return Close::Done(shutdown.and(Err(err))),
        }
    }
    Close::Blocking(BlockingClose {
        io: LingeringSocket(io),
        shutdown,
    })
}

/// What the close of a socket needs to know about it, see [`close_socket()`].
#[allow(clippy::struct_excessive_bools)]
#[derive(Copy, Clone, Debug, Default)]
struct SocketState {
    /// The socket is in non-blocking mode.
    nonblocking: bool,
    /// A read returned eof or found the connection gone, the receive queue is
    /// empty.
    eof: bool,
    /// A read found the connection reset or aborted.
    reset: bool,
    /// No other handle refers to the socket, see `Flags::PREPARED`.
    prepared: bool,
}

/// Outcome of [`close_socket()`].
enum Close {
    /// The socket is closed.
    Done(io::Result<()>),
    /// The socket is still open, closing it may block until the linger timeout
    /// expires, so it has to be finished on the blocking pool.
    Blocking(BlockingClose),
}

/// A close that has to wait for the linger timeout of the socket.
struct BlockingClose {
    io: LingeringSocket,
    shutdown: io::Result<()>,
}

/// A socket whose close may wait for its linger timeout.
///
/// Dropping it closes the socket on the dropping thread: the blocking pool
/// drops queued jobs when it cannot start a worker thread, and a dropped close
/// job must not leak its socket. That close can wait for the linger timeout,
/// but only on this failure path.
struct LingeringSocket(WinSock::SOCKET);

impl LingeringSocket {
    /// Closes the socket in blocking mode, waiting for the linger timeout.
    fn close(self) -> io::Result<()> {
        let io = self.0;
        mem::forget(self);
        close_blocking(io)
    }
}

impl Drop for LingeringSocket {
    fn drop(&mut self) {
        if let Err(err) = close_blocking(self.0) {
            log::error!("Cannot close socket ({:?}), {err:?}", self.0);
        }
    }
}

/// Closes a socket in blocking mode, waiting for the linger timeout.
fn close_blocking(io: WinSock::SOCKET) -> io::Result<()> {
    // a non-blocking socket would fail the close with `WSAEWOULDBLOCK` again
    // SAFETY: the caller owns the socket, it is closed below, after the borrow ends
    let _ = unsafe { crate::helpers::with_sock_ref(io as _, |sock| sock.set_nonblocking(false)) };
    syscall!(
        SOCKET,
        // SAFETY: the caller owns the open socket and does not use it afterwards
        unsafe { WinSock::closesocket(io) }
    )
    .map(|_| ())
}

impl Close {
    /// Waits until the socket is closed.
    async fn wait(self) -> io::Result<()> {
        match self {
            Close::Done(res) => res,
            Close::Blocking(close) => close.spawn().await,
        }
    }

    /// Closes the socket on the current thread, waiting for the linger
    /// timeout if needed.
    fn finish(self) -> io::Result<()> {
        match self {
            Close::Done(res) => res,
            Close::Blocking(close) => close.run(),
        }
    }

    /// Lets the close finish on its own, logging failures.
    ///
    /// Used where there is nobody left to report the outcome to.
    fn detach(self, io: WinSock::SOCKET, tag: &'static str) {
        match self {
            Close::Done(Ok(())) => (),
            Close::Done(Err(err)) => {
                log::error!("{tag}: Cannot close socket ({io:?}), {err:?}");
            }
            Close::Blocking(close) => ntex_rt::spawn_blocking(move || {
                if let Err(err) = close.run() {
                    log::error!("{tag}: Cannot close socket ({io:?}), {err:?}");
                }
            })
            .detach(),
        }
    }
}

impl BlockingClose {
    /// Starts the close independently of the future awaiting its result.
    fn spawn(self) -> impl Future<Output = io::Result<()>> {
        let (tx, rx) = oneshot::async_channel();
        // Dropping a BlockingResult cancels queued work. Detach the job itself,
        // and use a separate channel so cancellation cannot discard the socket.
        ntex_rt::spawn_blocking(move || {
            let _ = tx.send(self.run());
        })
        .detach();
        async move {
            rx.await
                .map_err(|_| io::Error::other(ntex_rt::BlockingError))
                .and_then(|res| res)
        }
    }

    /// Closes the socket in blocking mode, waiting for the linger timeout.
    fn run(self) -> io::Result<()> {
        let BlockingClose { io, shutdown } = self;
        let close = io.close();
        shutdown.and(close)
    }
}

#[derive(Clone)]
pub(crate) struct StreamOps(Rc<StreamOpsInner>);

pub(crate) struct StreamCtl {
    id: usize,
    inner: Rc<StreamOpsInner>,
}

pub(crate) struct WeakStreamCtl {
    id: usize,
    inner: Rc<StreamOpsInner>,
}

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
    struct Flags: u8 {
        /// Registered with `from_prepared_tcp_stream`: the socket is
        /// non-blocking and no other handle refers to it
        const PREPARED     = 0b0000_0001;
        /// the connection was force-closed, release it without a graceful close
        const TERMINATE    = 0b0001_0000;
        const CLOSED       = 0b0010_0000;
        const DROPPED_PRI  = 0b0100_0000;
        const DROPPED_SEC  = 0b1000_0000;
    }
}

#[derive(Debug)]
struct StreamItem {
    io: Socket,
    flags: Flags,
    // Peer address, `None` for unix sockets
    addr: Option<net::SocketAddr>,
    // Boxed so that a reference to the item does not cover them: a recv that
    // completes immediately runs the read filters inside `ReadOperation::read()`,
    // and a write they issue borrows the item while the read is in progress.
    // This also keeps their addresses stable while the slab grows and moves
    // items.
    ops: OpPairBox<ops::ReadOperation, ops::WriteOperation>,
    close: Option<pool::Sender<io::Result<()>>>,
}

struct StreamOpsHandler {
    inner: Rc<StreamOpsInner>,
}

enum IdType {
    Stream(u32),
    Weak(u32),
}

#[allow(clippy::box_collection)]
struct StreamOpsInner {
    api: ReactorApi,
    storage: Cell<Option<Box<StreamOpsStorage>>>,
    delayed_feed: Queue<IdType>,
    /// Streams paused with unread input, see `ReadOperation::watch_close()`
    paused: Rc<Queue<usize>>,
    pool: pool::Pool<io::Result<()>>,
    /// The runtime has stopped, completions only finish their operations
    stopped: Cell<bool>,
}

struct StreamOpsStorage {
    streams: Slab<StreamItem>,
}

impl StreamOps {
    /// Get the `StreamOps` of the `reactor`, registered on first use
    pub(crate) fn get(reactor: &Reactor) -> Self {
        reactor
            .stream_ops
            .get_or_init(|| {
                let mut inner = None;
                reactor.register(|api| {
                    let ops = Rc::new(StreamOpsInner {
                        api,
                        pool: pool::new(),
                        storage: Cell::new(Some(Box::new(StreamOpsStorage {
                            streams: Slab::new(),
                        }))),
                        delayed_feed: Queue::new(),
                        paused: Rc::new(Queue::new()),
                        stopped: Cell::new(false),
                    });
                    inner = Some(ops.clone());
                    Box::new(StreamOpsHandler { inner: ops })
                });

                StreamOps(inner.unwrap())
            })
            .clone()
    }

    /// Registers a stream.
    ///
    /// A `prepared` socket is non-blocking already and no other handle refers
    /// to it, see `from_prepared_tcp_stream`.
    pub(crate) fn register(
        self,
        io: Socket,
        addr: Option<net::SocketAddr>,
        prepared: bool,
        ctx: IoContext,
    ) -> (StreamCtl, WeakStreamCtl) {
        self.register_with(io, addr, prepared, ctx, true)
    }

    /// Registers a stream, `notify` allows waiting for input with socket state
    /// notifications instead of zero-byte recvs.
    fn register_with(
        self,
        io: Socket,
        addr: Option<net::SocketAddr>,
        prepared: bool,
        ctx: IoContext,
        notify: bool,
    ) -> (StreamCtl, WeakStreamCtl) {
        let sock = io.as_raw_socket();
        #[cfg(feature = "trace")]
        log::trace!("{}: Registered({:?}) {:?}", ctx.tag(), sock, addr);

        let id = self.0.with(|storage| {
            let entry = storage.streams.vacant_entry();
            let id = entry.key();

            // read op
            //
            // A non-blocking socket is read in place without waiting for the kernel
            // to report it readable first; overlapped operations are not affected
            let nonblocking = prepared
                || match io.set_nonblocking(true) {
                    Ok(()) => true,
                    Err(err) => {
                        log::error!(
                            "{}: Cannot switch socket({sock:?}) to non-blocking mode, {err:?}",
                            ctx.tag()
                        );
                        false
                    }
                };
            let resumer = self.0.api.resumer(id);
            let mut rd_op =
                ops::ReadOperation::new(id, sock, ctx.clone(), nonblocking, resumer.clone());
            // edge-triggered notifications need a non-blocking socket, it is
            // read until drained. Such a read never waits with an overlapped
            // recv, so it needs no kernel header.
            let rd_overlapped =
                if notify && nonblocking && self.0.api.register_notify(sock as _, id) {
                    rd_op.use_notifications(self.0.paused.clone());
                    None
                } else {
                    Some(self.0.api.overlapped(ops::RD_OP))
                };

            let ops = OpPairBox::new(
                rd_overlapped,
                rd_op,
                self.0.api.overlapped(ops::WR_OP),
                ops::WriteOperation::new(id, sock, ctx, resumer),
            );

            entry.insert(StreamItem {
                io,
                ops,
                addr,
                close: None,
                flags: if prepared { Flags::PREPARED } else { Flags::empty() },
            });
            id
        });

        (
            StreamCtl {
                id,
                inner: self.0.clone(),
            },
            WeakStreamCtl {
                id,
                inner: self.0.clone(),
            },
        )
    }
}

impl Handler for StreamOpsHandler {
    fn completed(&mut self, udata: u32, res: io::Result<usize>, optr: *mut Overlapped) {
        if let Some(id) = match udata {
            ops::RD_OP => ops::ReadOperation::completed(res, optr),
            ops::WR_OP => ops::WriteOperation::completed(res, optr),
            _ => {
                log::warn!("Unknown operation: {udata}");
                None
            }
        } {
            if self.inner.stopped.get() {
                // `cleanup()` closes the socket and frees the item
                return;
            }
            self.inner.with(|st| {
                if let Some(item) = st.streams.get_mut(id)
                    && !item.flags.contains(Flags::CLOSED)
                    && item.close_ops()
                    && let Some(tx) = item.close.take()
                {
                    item.flags.insert(Flags::CLOSED);
                    #[cfg(feature = "trace")]
                    let tag = item.ops.read().tag();
                    let io = item.io.as_raw_socket() as _;
                    #[cfg(feature = "trace")]
                    log::trace!("{tag}: CloseWait({io:?})");
                    let terminate = item.flags.contains(Flags::TERMINATE);
                    // `shutdown()` is waiting on `tx`, and reports the result
                    // through `IoContext::stopped`, so it must not resolve
                    // before the socket is actually closed
                    match close_socket(io, terminate, item.socket_state()) {
                        Close::Done(res) => {
                            let _ = tx.send(res);
                        }
                        Close::Blocking(close) => {
                            // Started right away rather than inside the task
                            // below: if the runtime stops before that task
                            // runs, the socket must still be closed, and
                            // `cleanup()` skips `CLOSED` items.
                            let close = close.spawn();
                            ntex_rt::spawn_detached(async move {
                                let res = close.await;
                                #[cfg(feature = "trace")]
                                log::trace!("{tag}: WaitClosed({io:?})");
                                let _ = tx.send(res);
                            });
                        }
                    }
                } else {
                    // a close does not wait for a recv it left to `closesocket`,
                    // nor a forced close for any completion, the item is freed
                    // once the last one arrives
                    st.release_if_done(id);
                }
            });
        }
    }

    fn notified(&mut self, id: usize, events: u32) {
        // Every socket state event reads, or reports the peer's close while
        // reading is paused: input and hangup are subscribed, errors are
        // always reported, and the removal event is never seen, `closesocket`
        // drops the registration without posting one. The `RESUME_*` events
        // are posted by an op that stopped at its budget, see
        // `reactor::Resumer`.
        //
        // The slot can be reused before a `RESUME_*` packet arrives, or a
        // socket event if another handle keeps the closed socket registered.
        // The packet then acts as a spurious `read()` or `write()`, which is
        // harmless: a non-blocking socket is found drained, a blocking one is
        // not read before the kernel reports input, a paused stream is not
        // read at all and checks its own socket for the peer's close, and a
        // write sends only buffered output.
        //
        // A new stream is not paused, input that arrives before its io task
        // first reads is read once notified, as the polling backend does.
        if self.inner.stopped.get() {
            return;
        }
        if events & RESUME_WRITE != 0 {
            self.inner.with(|st| {
                if let Some(item) = st.streams.get(id)
                    && !item.is_closing()
                {
                    // SAFETY: as in `StreamCtl::write()`
                    unsafe {
                        ops::WriteOperation::resumed(
                            item.ops.write_ptr(),
                            item.ops.write_overlapped(),
                        );
                    }
                }
            });
        }
        let read = events & !RESUME_WRITE;
        if read == 0 {
            return;
        }
        let op = self.inner.with(|st| {
            st.streams
                .get_mut(id)
                .filter(|item| !item.is_closing())
                .map(|item| (item.ops.read_ptr(), item.ops.read_overlapped()))
        });
        if let Some((op, overlapped)) = op {
            // SAFETY: as in `StreamCtl::read()`. The item is not closing, so
            // its `StreamCtl` is alive, see `StreamOpsStorage::drop_stream()`.
            unsafe {
                if read & RESUME_READ != 0 {
                    ops::ReadOperation::resumed(op, overlapped);
                } else {
                    ops::ReadOperation::notified(op, overlapped, read);
                }
            }
        }
    }

    fn tick(&mut self) {
        // once stopped, `cleanup()` releases the dropped streams
        if !self.inner.stopped.get() {
            self.inner.check_delayed_feed();
        }
    }

    fn before_wait(&mut self) {
        if !self.inner.paused.is_empty() {
            self.inner.with(|st| {
                // the stream may be closed or gone by now, and its slot reused
                while let Some(id) = self.inner.paused.pop() {
                    if let Some(item) = st.streams.get_mut(id)
                        && !item.is_closing()
                    {
                        item.ops.read_mut().before_wait();
                    }
                }
            });
        }
    }

    fn cancel(&mut self) {
        self.inner.stopped.set(true);
        self.inner.try_with(|storage| {
            for (_, item) in &mut storage.streams {
                // the send of a closed item is already cancelled and its recv
                // left to the close, and its socket handle may belong to
                // another one by now
                if !item.flags.contains(Flags::CLOSED) {
                    item.pause_ops();
                }
            }
        });
    }

    fn in_flight(&self) -> usize {
        self.inner
            .try_with(|storage| {
                storage
                    .streams
                    .iter()
                    .map(|(_, item)| {
                        usize::from(item.ops.read().is_pending())
                            + usize::from(item.ops.write().is_pending())
                    })
                    .sum()
            })
            .unwrap_or(0)
    }

    fn cleanup(&mut self) {
        // The reactor has stopped, so nothing will close the sockets that are
        // still registered: stored `IoContext`s keep `StreamOpsInner` alive
        // through the io handle, and the drop paths never run for them. The
        // completions of the operations cancelled by `cancel()` have been
        // dispatched, unless they did not arrive in time.
        self.inner.try_with(|storage| {
            for item in storage.streams.drain() {
                // a close job owns the socket of a closed item, a forced close
                // may have left operations in flight, and a close a recv, see
                // below
                if !item.flags.contains(Flags::CLOSED) {
                    let io = item.io.as_raw_socket() as _;
                    let tag = item.ops.read().tag();
                    log::trace!("{tag}: Unclosed socket ({io:?}) {:?}", item.addr);
                    // the reactor has stopped, waiting here blocks nothing, while
                    // the blocking pool may never run a close handed to it
                    let res = close_socket(
                        io,
                        item.flags.contains(Flags::TERMINATE),
                        item.socket_state(),
                    )
                    .finish();
                    if let Err(err) = res {
                        log::error!("{tag}: Cannot close socket ({io:?}), {err:?}");
                    }
                }
                let StreamItem { io, ops: pair, .. } = item;
                mem::forget(io);
                if pair.read().is_pending() || pair.write().is_pending() {
                    // Closing the socket cancels the pending operations, but
                    // the kernel still writes their completion into the
                    // `OVERLAPPED`s, and reads the pages of a send, while
                    // nothing dequeues it anymore. Leak that memory so it
                    // stays valid, and release the rest, the io state and the
                    // reactor handle included.
                    let (rd, wr) = pair.leak();
                    // SAFETY: both operations are live in the leaked
                    // allocation, nothing uses them afterwards
                    unsafe {
                        ops::ReadOperation::release_leaked(rd);
                        ops::WriteOperation::release_leaked(wr);
                    }
                }
            }
        });
        self.inner.delayed_feed.clear();
    }
}

impl StreamOpsInner {
    /// Runs `f` with the storage.
    ///
    /// # Panics
    ///
    /// Panics if the storage is already in use, a re-entrant call.
    fn with<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut StreamOpsStorage) -> R,
    {
        self.try_with(f)
            .expect("iocp stream storage is in use, re-entrant call")
    }

    /// Runs `f` with the storage, returns `None` if it is already in use.
    ///
    /// Aborts the process if `f` panics. The storage owns the `OVERLAPPED`s
    /// and buffers of in-flight operations, dropping it while unwinding would
    /// release memory the kernel still writes to.
    fn try_with<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(&mut StreamOpsStorage) -> R,
    {
        let mut storage = self.storage.take()?;
        // declared after `storage`, so it is dropped first while unwinding
        let guard = ntex_rt::AbortOnUnwind("iocp stream operation panicked");
        let result = f(&mut storage);
        guard.disarm();
        self.storage.set(Some(storage));
        Some(result)
    }

    fn check_delayed_feed(&self) {
        if !self.delayed_feed.is_empty() {
            self.try_with(|storage| {
                while let Some(id) = self.delayed_feed.pop() {
                    match id {
                        IdType::Stream(id) => storage.drop_stream(id as usize),
                        IdType::Weak(id) => storage.drop_weak_stream(id as usize),
                    }
                }
            });
        }
    }
}

impl StreamCtl {
    pub(crate) async fn shutdown(&self, terminate: bool) -> io::Result<()> {
        let result = self.inner.with(|st| {
            if let Some(item) = st.streams.get_mut(self.id) {
                if terminate {
                    // the connection was force-closed, so the deferred close
                    // below and the drop paths must skip the graceful close too
                    item.flags.insert(Flags::TERMINATE);
                }
                if item.flags.contains(Flags::CLOSED) {
                    None
                } else if item.close_ops() {
                    // no send in flight, a recv in flight is left to the close
                    item.flags.insert(Flags::CLOSED);
                    #[cfg(feature = "trace")]
                    log::trace!(
                        "{}: Close({:?})",
                        item.ops.read().tag(),
                        item.io.as_raw_socket()
                    );
                    Some(Either::Left((
                        item.io.as_raw_socket() as _,
                        item.socket_state(),
                    )))
                } else {
                    let (tx, rx) = self.inner.pool.channel();
                    item.close = Some(tx);
                    Some(Either::Right((rx, item.ops.read().shutdown_timeout())))
                }
            } else {
                None
            }
        });

        match result {
            Some(Either::Left((io, state))) => close_socket(io, terminate, state).wait().await,
            Some(Either::Right((rx, timeout))) => {
                let mut rx = pin!(rx);
                if let Either::Left(res) = select(rx.as_mut(), sleep(timeout)).await {
                    return res
                        .map_err(|_| io::Error::other("Unexpected"))
                        .and_then(|res| res);
                }
                // A cancelled operation has not completed in time, it may never
                // do. Closing the socket completes it, unless the close has
                // started meanwhile.
                let Some((tag, io, state)) = self.inner.with(|st| st.force_close(self.id)) else {
                    return rx
                        .await
                        .map_err(|_| io::Error::other("Unexpected"))
                        .and_then(|res| res);
                };
                log::warn!(
                    "{tag}: Cancelled operations did not complete in {timeout:?}, closing socket ({io:?})"
                );
                if let Err(err) = close_socket(io, true, state).wait().await {
                    log::error!("{tag}: Cannot close socket ({io:?}), {err:?}");
                }
                Err(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "cancelled operations did not complete",
                ))
            }
            None => Ok(()),
        }
    }

    pub(crate) fn read(&self) {
        let op = self.inner.with(|st| {
            st.streams
                .get_mut(self.id)
                .filter(|item| !item.is_closing())
                .map(|item| (item.ops.read_ptr(), item.ops.read_overlapped()))
        });
        if let Some((op, overlapped)) = op {
            // Issued outside `with()`: a recv that completes immediately runs
            // the read filters, and output they produce may be written right
            // away through `WeakStreamCtl::write`, which needs the storage.
            //
            // SAFETY: the operation is owned by an `OpPairBox`, so its address is
            // stable. It is only freed once this handle is dropped or the
            // reactor stops. A close only starts from `shutdown()`, never from
            // within the read.
            // No borrow of the op is taken here, and the read holds none while
            // it runs filters, wakes tasks or terminates the connection, so the
            // stream's handle and a write issued from within the read can
            // access the item.
            unsafe { ops::ReadOperation::read(op, overlapped) };
        }
    }

    pub(crate) fn write(&self) {
        self.inner.with(|st| {
            if let Some(item) = st.streams.get(self.id)
                && !item.is_closing()
            {
                // SAFETY: the pointer derives from the item's allocation, which
                // stays live while the storage is borrowed, and no borrow of
                // the write op is held
                unsafe {
                    ops::WriteOperation::write(item.ops.write_ptr(), item.ops.write_overlapped());
                }
            }
        });
    }

    pub(crate) fn pause(&self) {
        self.inner.with(|st| {
            if let Some(item) = st.streams.get_mut(self.id)
                && !item.is_closing()
            {
                item.ops.read_mut().pause();
            }
        });
    }
}

impl StreamItem {
    /// Prepares the close of the socket. Returns `true` if it can start now,
    /// with no send in flight.
    ///
    /// A send in flight is cancelled, and its completion starts the close. A
    /// recv in flight is left to the close, which aborts it, see
    /// [`ops::ReadOperation::leave_to_close()`].
    fn close_ops(&mut self) -> bool {
        // Winsock resets a connection closed with a recv in flight unless it
        // was shut down for sending first. `close_socket()` skips the shutdown
        // only after eof, which rarely leaves a recv in flight, it is cancelled
        // then.
        let rd = if self.ops.read().is_eof() {
            let overlapped = self.ops.read_overlapped();
            self.ops.read_mut().cancel(overlapped)
        } else {
            self.ops.read_mut().leave_to_close();
            true
        };
        let overlapped = self.ops.write_overlapped();
        let wr = self.ops.write_mut().pause(overlapped);
        rd && wr
    }

    /// Cancels the operations in flight, and marks them as closing so their
    /// completions start the close. Returns `true` if none is in flight.
    ///
    /// Both are always paused: a send left running would issue the next one
    /// once it completes. Used where nothing closes the socket otherwise, a
    /// close cancels only the send, see [`close_ops()`](Self::close_ops).
    fn pause_ops(&mut self) -> bool {
        let overlapped = self.ops.read_overlapped();
        let rd = self.ops.read_mut().cancel(overlapped);
        let overlapped = self.ops.write_overlapped();
        let wr = self.ops.write_mut().pause(overlapped);
        rd && wr
    }

    /// Whether the close has started. No operation may be started then, and
    /// once the socket is closed its handle value may belong to another one.
    fn is_closing(&self) -> bool {
        self.close.is_some() || self.flags.contains(Flags::CLOSED)
    }

    fn socket_state(&self) -> SocketState {
        let rd = self.ops.read();
        SocketState {
            nonblocking: !rd.is_blocking(),
            eof: rd.is_eof(),
            reset: rd.is_reset(),
            prepared: self.flags.contains(Flags::PREPARED),
        }
    }
}

impl StreamOpsStorage {
    /// Marks the io task's handle dropped. The item is freed once the
    /// `Handle` is dropped too and no operation is in flight.
    ///
    /// The ops are not paused here. A dispatch that reaches the io layer can
    /// drop the `Handle`, so it relies on `StreamCtl` staying alive. Tasks
    /// are not polled from a dispatch, and the io task is dropped only:
    /// - after its `shutdown()` started the close, completions are then
    ///   handled without the io layer and notifications skip the item,
    /// - when its poll panics. ntex-rt does not catch task panics, the
    ///   panic ends the reactor's run loop, and the reactor shuts down
    ///   without dispatching to the io layer again, see `Driver::run()`,
    /// - when the runtime is dropped, after the reactor has shut down.
    ///
    /// A runtime that catches the panics of its tasks would break this.
    fn drop_stream(&mut self, id: usize) {
        // Dropping while `StreamOps` handling event. The item is gone if
        // `cleanup()` already released it.
        let Some(item) = self.streams.get_mut(id) else {
            return;
        };
        #[cfg(feature = "trace")]
        log::trace!(
            "{}: DropStream ({:?}) f:{:?}",
            item.ops.read().tag(),
            item.io.as_raw_socket(),
            item.flags,
        );

        item.flags.insert(Flags::DROPPED_PRI);
        self.release_if_done(id);
    }

    fn drop_weak_stream(&mut self, id: usize) {
        // see `drop_stream`
        let Some(item) = self.streams.get_mut(id) else {
            return;
        };
        #[cfg(feature = "trace")]
        log::trace!(
            "{}: DropStreamSec ({:?}) f:{:?}",
            item.ops.read().tag(),
            item.io.as_raw_socket(),
            item.flags,
        );

        item.flags.insert(Flags::DROPPED_SEC);
        self.release_if_done(id);
    }

    /// Frees an item once both handles are gone and no operation is in flight.
    ///
    /// Operations can still be in flight after a forced close, the completion
    /// of the last one calls this again.
    fn release_if_done(&mut self, id: usize) {
        let Some(item) = self.streams.get_mut(id) else {
            return;
        };
        if !item.flags.contains(Flags::DROPPED_PRI | Flags::DROPPED_SEC) {
            return;
        }
        if item.ops.read().is_pending() || item.ops.write().is_pending() {
            if !item.flags.contains(Flags::CLOSED) {
                // dropped without a shutdown, cancel so that the completions
                // arrive; once closed, the handle value may be reused
                item.pause_ops();
            }
            return;
        }
        Self::release(self.streams.remove(id));
    }

    /// Stops waiting for cancelled operations and takes over the close.
    ///
    /// Returns the socket to close, or `None` if the close has already started
    /// because the operations completed meanwhile.
    fn force_close(&mut self, id: usize) -> Option<(&'static str, WinSock::SOCKET, SocketState)> {
        let item = self.streams.get_mut(id)?;
        item.close.take()?;
        item.flags.insert(Flags::CLOSED | Flags::TERMINATE);
        Some((
            item.ops.read().tag(),
            item.io.as_raw_socket() as _,
            item.socket_state(),
        ))
    }

    /// Frees an item once both handles are gone, closing its socket unless a
    /// close job already owns it.
    fn release(item: StreamItem) {
        // The item holds the `OVERLAPPED` and buffers of its operations, so
        // freeing it while one is in flight lets the kernel complete into freed
        // memory. `release_if_done()` waits for both operations, and
        // `cleanup()` takes the items that are still registered at shutdown.
        debug_assert!(
            !item.ops.read().is_pending() && !item.ops.write().is_pending(),
            "{}: stream released with an operation in flight",
            item.ops.read().tag()
        );
        if !item.flags.contains(Flags::CLOSED) {
            let io = item.io.as_raw_socket() as _;
            let terminate = item.flags.contains(Flags::TERMINATE);
            close_socket(io, terminate, item.socket_state()).detach(io, item.ops.read().tag());
        }
        mem::forget(item.io);
    }
}

impl Drop for StreamCtl {
    fn drop(&mut self) {
        let dropped = self.inner.try_with(|storage| storage.drop_stream(self.id));
        if dropped.is_none() {
            self.inner.delayed_feed.push(IdType::Stream(self.id as u32));
        }
    }
}

impl WeakStreamCtl {
    /// Returns the peer address, or `None` once `cleanup()` released the stream.
    ///
    /// Also returns `None` if called while the storage is in use, from a
    /// filter that processes output for example.
    pub(crate) fn peer_addr(&self) -> Option<net::SocketAddr> {
        self.inner
            .try_with(|st| st.streams.get(self.id).and_then(|item| item.addr))
            .flatten()
    }

    /// Starts a send of buffered output, without the write task.
    ///
    /// Does nothing if called while the storage is in use, from a filter that
    /// processes the output of another stream for example. The write task
    /// sends the output then: the io layer unpauses writes before this call,
    /// and wakes the write task if they are still unpaused after it.
    pub(crate) fn write(&self) {
        let _ = self.inner.try_with(|st| {
            if let Some(item) = st.streams.get(self.id)
                && !item.is_closing()
            {
                // SAFETY: as in `StreamCtl::write`. This also runs nested in a
                // write completion, which holds no borrow of the op while it
                // calls into the io layer.
                unsafe {
                    ops::WriteOperation::write(item.ops.write_ptr(), item.ops.write_overlapped());
                }
            }
        });
    }
}

impl Drop for WeakStreamCtl {
    fn drop(&mut self) {
        let dropped = self
            .inner
            .try_with(|storage| storage.drop_weak_stream(self.id));
        if dropped.is_none() {
            self.inner.delayed_feed.push(IdType::Weak(self.id as u32));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::io::{AsRawHandle, IntoRawSocket};
    use std::time::{Duration, Instant};

    use ntex_bytes::BytesMut;
    use ntex_service::cfg::SharedCfg;
    use socket2::{Domain, Protocol, Type};
    use windows_sys::Win32::System::IO::{GetQueuedCompletionStatusEx, OVERLAPPED_ENTRY};

    use super::*;
    use crate::helpers::close_calls;

    fn is_open(io: WinSock::SOCKET) -> bool {
        let mut val = 0i32;
        let mut len = i32::try_from(mem::size_of::<i32>()).unwrap();
        // SAFETY: `val` and `len` outlive the call and match the option size.
        let res = unsafe {
            WinSock::getsockopt(
                io,
                WinSock::SOL_SOCKET,
                WinSock::SO_TYPE,
                (&raw mut val).cast(),
                &raw mut len,
            )
        };
        res == 0
    }

    /// Whether `io` is still the socket bound to `addr`. Tests run in
    /// parallel, a closed handle value may already belong to another test.
    fn is_ours(io: WinSock::SOCKET, addr: &socket2::SockAddr) -> bool {
        is_open(io) && {
            // SAFETY: the handle is checked to be open, it is not closed while borrowed
            unsafe {
                crate::helpers::with_sock_ref(io as _, |s| s.local_addr().is_ok_and(|a| a == *addr))
            }
        }
    }

    /// STATEMENT: `StreamItem` stays within 72 bytes, since items are stored inline in the slab
    /// and every slot, vacant ones included, pays for their size.
    ///
    /// HOW:
    /// - Expect `size_of::<StreamItem>()` to be at most 72.
    #[test]
    fn stream_item_is_compact() {
        assert!(
            mem::size_of::<StreamItem>() <= 72,
            "StreamItem is {} bytes",
            mem::size_of::<StreamItem>()
        );
    }

    /// STATEMENT: Closing a socket whose connection is gone still closes it and reports no
    /// error when `shutdown` fails with `WSAENOTCONN`, as the other backends do.
    ///
    /// HOW:
    /// - Close a bound, never connected non-blocking socket, so `shutdown` fails with
    ///   `WSAENOTCONN`.
    /// - Expect the close done in place without an error.
    /// - Expect the socket closed.
    #[test]
    fn close_socket_closes_unconnected_socket() {
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        sock.bind(
            &"127.0.0.1:0"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
        )
        .unwrap();
        sock.set_nonblocking(true).unwrap();
        let addr = sock.local_addr().unwrap();
        let io = sock.into_raw_socket() as WinSock::SOCKET;

        let st = SocketState {
            nonblocking: true,
            ..SocketState::default()
        };
        let Close::Done(res) = close_socket(io, false, st) else {
            panic!("close of a non-blocking socket did not complete in place");
        };
        let open = is_ours(io, &addr);
        if open {
            // SAFETY: the test owns `io`, and nothing else closes it.
            unsafe { WinSock::closesocket(io) };
        }

        assert!(!open, "socket leaked after a failed shutdown");
        res.unwrap();
    }

    /// STATEMENT: A linger timeout set by the application does not make the close wait on the
    /// reactor thread, and does not lose the unsent output.
    ///
    /// HOW:
    /// - Set a 5 s linger timeout and fill the send buffer of a non-blocking socket.
    /// - Close it; expect the call to return within 1 s, either done in place or handed to a
    ///   blocking job with the socket still open, since Windows versions differ.
    /// - Expect the peer to read every byte sent, and the socket closed.
    #[test]
    fn lingering_close_does_not_wait() {
        use std::time::{Duration, Instant};

        let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = Socket::from(std::net::TcpStream::connect(lst.local_addr().unwrap()).unwrap());
        let (mut peer, _) = lst.accept().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        client.set_linger(Some(Duration::from_secs(5))).unwrap();
        client.set_nonblocking(true).unwrap();

        // fill the send buffer, the peer does not read yet
        let data = vec![1u8; 64 * 1024];
        let mut sent = 0;
        loop {
            match std::io::Write::write(&mut &client, &data) {
                Ok(n) => sent += n,
                Err(err) if err.kind() == io::ErrorKind::WouldBlock => break,
                Err(err) => panic!("{err:?}"),
            }
        }
        let addr = client.local_addr().unwrap();
        let io = client.into_raw_socket() as WinSock::SOCKET;

        let start = Instant::now();
        let st = SocketState {
            nonblocking: true,
            ..SocketState::default()
        };
        let close = close_socket(io, false, st);
        assert!(start.elapsed() < Duration::from_secs(1), "close waited");
        let job = match close {
            Close::Done(res) => {
                eprintln!("lingering close: done inline, {res:?}");
                res.unwrap();
                None
            }
            Close::Blocking(close) => {
                eprintln!("lingering close: finished in blocking mode");
                assert!(is_ours(io, &addr), "lingering close released the socket");
                Some(std::thread::spawn(move || close.run()))
            }
        };

        let mut buf = vec![0u8; 64 * 1024];
        let mut received = 0;
        loop {
            match std::io::Read::read(&mut peer, &mut buf).unwrap() {
                0 => break,
                n => received += n,
            }
        }
        if let Some(job) = job {
            job.join().unwrap().unwrap();
        }
        assert_eq!(received, sent, "unsent output lost");
        assert!(!is_ours(io, &addr), "socket not closed");
    }

    struct TestStream {
        socket: Socket,
        ops: StreamOps,
        ctl: Rc<Cell<Option<StreamCtl>>>,
        notify: bool,
        prepared: bool,
    }

    struct TestHandle {
        ctl: WeakStreamCtl,
    }

    impl ntex_io::Handle for TestHandle {
        fn query(&self, id: std::any::TypeId) -> Option<Box<dyn std::any::Any>> {
            super::super::io::query(&self.ctl, id)
        }
    }

    impl ntex_io::IoStream for TestStream {
        fn start(self, ctx: IoContext) -> Box<dyn ntex_io::Handle> {
            let addr = self.socket.peer_addr().unwrap().as_socket();
            let (ctl, weak) =
                self.ops
                    .register_with(self.socket, addr, self.prepared, ctx, self.notify);
            self.ctl.set(Some(ctl));
            Box::new(TestHandle { ctl: weak })
        }
    }

    /// Registers the client end of a loopback connection with a private
    /// reactor, and returns it along with the peer end. The stream waits for
    /// input with zero-byte recvs.
    fn registered(
        reactor: &Reactor,
    ) -> (
        ntex_io::Io,
        StreamCtl,
        StreamOps,
        WinSock::SOCKET,
        std::net::TcpStream,
    ) {
        registered_with(reactor, false, false)
    }

    /// Like `registered()`, but the stream waits for input with socket state
    /// notifications. Returns `None` if they are not available.
    fn registered_notify(
        reactor: &Reactor,
    ) -> Option<(
        ntex_io::Io,
        StreamCtl,
        StreamOps,
        WinSock::SOCKET,
        std::net::TcpStream,
    )> {
        let res = registered_with(reactor, true, false);
        if res
            .2
            .0
            .with(|st| st.streams[res.1.id].ops.read().is_notified())
        {
            Some(res)
        } else {
            eprintln!("socket state notifications are not available, skipped");
            cleanup(&res.2);
            None
        }
    }

    /// Like `registered()`, `prepared` registers the stream as prepared, its
    /// socket switched to non-blocking mode beforehand like an accepted one.
    fn registered_with(
        reactor: &Reactor,
        notify: bool,
        prepared: bool,
    ) -> (
        ntex_io::Io,
        StreamCtl,
        StreamOps,
        WinSock::SOCKET,
        std::net::TcpStream,
    ) {
        registered_cfg(reactor, notify, prepared, SharedCfg::default())
    }

    /// Like `registered_with()`, with the io configuration in `cfg`.
    fn registered_cfg(
        reactor: &Reactor,
        notify: bool,
        prepared: bool,
        cfg: SharedCfg,
    ) -> (
        ntex_io::Io,
        StreamCtl,
        StreamOps,
        WinSock::SOCKET,
        std::net::TcpStream,
    ) {
        let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
        let (peer, _) = lst.accept().unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let (io, ctl, ops, raw) = register_socket(reactor, notify, prepared, cfg, client.into());
        (io, ctl, ops, raw, peer)
    }

    /// Registers the connected `socket` with a private reactor.
    fn register_socket(
        reactor: &Reactor,
        notify: bool,
        prepared: bool,
        cfg: SharedCfg,
        socket: Socket,
    ) -> (ntex_io::Io, StreamCtl, StreamOps, WinSock::SOCKET) {
        if prepared {
            socket.set_nonblocking(true).unwrap();
        }

        let ops = StreamOps::get(reactor);
        let raw = socket.as_raw_socket() as WinSock::SOCKET;
        ops.0.api.attach(raw as _, true).unwrap();
        let ctl = Rc::new(Cell::new(None));
        let io = ntex_io::Io::new(
            TestStream {
                socket,
                ops: ops.clone(),
                ctl: ctl.clone(),
                notify,
                prepared,
            },
            cfg,
        );
        (io, ctl.take().unwrap(), ops, raw)
    }

    fn cleanup(ops: &StreamOps) {
        StreamOpsHandler {
            inner: ops.0.clone(),
        }
        .cleanup();
    }

    /// Asserts the socket is closed, and releases it if it is not.
    fn assert_closed(io: WinSock::SOCKET, peer: &mut std::net::TcpStream) {
        let open = is_ours(io, &peer.peer_addr().unwrap().into());
        if open {
            // SAFETY: the test owns `io`, and nothing else closes it.
            unsafe { WinSock::closesocket(io) };
        }
        assert!(!open, "cleanup leaked the socket");
        let mut buf = [0u8; 16];
        assert_eq!(std::io::Read::read(peer, &mut buf).unwrap(), 0);
    }

    /// Occupies the sole worker until the sender is used or dropped.
    fn block_worker() -> std::sync::mpsc::Sender<()> {
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        ntex_rt::spawn_blocking(move || {
            started_tx.send(()).unwrap();
            let _ = release_rx.recv();
        })
        .detach();
        started_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        release_tx
    }

    /// STATEMENT: A blocking close queued by a shutdown still runs after the shutdown future
    /// is dropped, and reactor cleanup leaves the socket to it.
    ///
    /// HOW:
    /// - Occupy the only blocking worker, mark the stream blocking, poll a shutdown once and
    ///   drop it.
    /// - Run cleanup; expect the socket still open.
    /// - Release the worker and wait for the pool; expect the socket closed and peer EOF.
    #[test]
    fn blocking_close_survives_cancelled_shutdown() {
        ntex_rt::System::build()
            .thread_pool_limit(1)
            .testing()
            .build(crate::DefaultRuntime)
            .block_on(async {
                let release = block_worker();
                let reactor = Reactor::new().unwrap();
                let (io, ctl, ops, raw, mut peer) = registered(&reactor);
                ops.0
                    .with(|st| st.streams[ctl.id].ops.read_mut().fake_blocking());

                {
                    let mut shutdown = pin!(ctl.shutdown(false));
                    std::future::poll_fn(|cx| {
                        assert!(shutdown.as_mut().poll(cx).is_pending());
                        std::task::Poll::Ready(())
                    })
                    .await;
                }

                // Cleanup must leave the socket to the queued close job.
                cleanup(&ops);
                assert!(is_ours(raw, &peer.peer_addr().unwrap().into()));
                release.send(()).unwrap();
                ntex_rt::spawn_blocking(|| ()).await.unwrap();
                assert_closed(raw, &mut peer);
                drop((ctl, io));
            });
    }

    /// STATEMENT: A blocking close queued before the runtime stops still runs after the
    /// runtime is gone.
    ///
    /// HOW:
    /// - Occupy the only blocking worker, shut down a blocking stream with a send in flight
    ///   and complete the aborted send, so the close is queued.
    /// - Run cleanup, drop the handles and stop the runtime; expect the socket still open.
    /// - Release the worker; expect the queue drained, the socket closed and peer EOF.
    #[test]
    fn blocking_close_survives_runtime_shutdown() {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let (release, raw, mut peer) = ntex_rt::System::build()
            .thread_pool_limit(1)
            .testing()
            .build(crate::DefaultRuntime)
            .block_on(async {
                let release = block_worker();
                let reactor = Reactor::new().unwrap();
                let (io, ctl, ops, raw, peer) = registered(&reactor);
                ops.0.with(|st| {
                    st.streams[ctl.id].ops.read_mut().fake_blocking();
                    st.streams[ctl.id].ops.write_mut().fake_pending();
                });

                {
                    let mut shutdown = pin!(ctl.shutdown(false));
                    std::future::poll_fn(|cx| {
                        assert!(shutdown.as_mut().poll(cx).is_pending());
                        std::task::Poll::Ready(())
                    })
                    .await;
                    complete_aborted_send(&ops, ctl.id);
                }

                cleanup(&ops);
                drop((ctl, io));
                // A fence behind the close lets us observe the drained queue
                // after runtime teardown has dropped its async result relay.
                ntex_rt::spawn_blocking(move || done_tx.send(()).unwrap()).detach();
                (release, raw, peer)
            });

        assert!(is_ours(raw, &peer.peer_addr().unwrap().into()));
        release.send(()).unwrap();
        done_rx
            .recv_timeout(std::time::Duration::from_secs(5))
            .unwrap();
        assert_closed(raw, &mut peer);
    }

    /// STATEMENT: A close in blocking mode closes a socket whose connection is gone, and
    /// reports no error when `shutdown` fails with `WSAENOTCONN`.
    ///
    /// HOW:
    /// - Close a bound, never connected socket in blocking mode and wait for the result.
    /// - Expect the socket closed and no error reported.
    #[ntex::test]
    async fn blocking_close_closes_unconnected_socket() {
        let sock = Socket::new(Domain::IPV4, Type::STREAM, Some(Protocol::TCP)).unwrap();
        sock.bind(
            &"127.0.0.1:0"
                .parse::<std::net::SocketAddr>()
                .unwrap()
                .into(),
        )
        .unwrap();
        let addr = sock.local_addr().unwrap();
        let raw = sock.into_raw_socket() as WinSock::SOCKET;

        let result = close_socket(raw, false, SocketState::default())
            .wait()
            .await;
        let open = is_ours(raw, &addr);
        if open {
            // SAFETY: the test owns `raw`, and nothing else closes it.
            unsafe { WinSock::closesocket(raw) };
        }
        assert!(!open, "blocking close leaked the socket");
        result.unwrap();
    }

    /// STATEMENT: A blocking close that is dropped without running, as the blocking pool
    /// drops queued jobs it cannot start a worker for, still closes its socket.
    ///
    /// HOW:
    /// - Close a connected socket in blocking mode; expect a blocking close.
    /// - Drop the close without running it.
    /// - Expect the socket closed and the peer to read EOF.
    #[test]
    fn dropped_blocking_close_closes_socket() {
        let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
        let (mut peer, _) = lst.accept().unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let raw = client.into_raw_socket() as WinSock::SOCKET;

        let close = close_socket(raw, false, SocketState::default());
        assert!(
            matches!(close, Close::Blocking(_)),
            "expected a blocking close"
        );
        drop(close);

        assert_closed(raw, &mut peer);
    }

    /// STATEMENT: Reactor cleanup closes a socket still open when the runtime stops, and
    /// handles dropped afterwards do not touch it again.
    ///
    /// HOW:
    /// - Register a stream; expect its peer address reported.
    /// - Run cleanup; expect the socket closed, peer EOF and no peer address.
    /// - Drop the handles and run cleanup again without a panic.
    #[ntex::test]
    async fn cleanup_closes_idle_socket() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);

        let addr = peer.local_addr().unwrap();
        assert_eq!(
            io.query::<ntex_io::types::PeerAddr>().get().unwrap().0,
            addr
        );

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        assert!(io.query::<ntex_io::types::PeerAddr>().get().is_none());

        drop(ctl);
        drop(io);
        cleanup(&ops);
    }

    /// STATEMENT: Reactor cleanup closes a socket with a recv in flight.
    ///
    /// HOW:
    /// - Start a read with no input; expect a recv pending.
    /// - Run cleanup; expect the socket closed and peer EOF.
    /// - Drop the handles without a panic.
    #[ntex::test]
    async fn cleanup_closes_socket_with_pending_recv() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        ctl.read();
        assert!(
            ops.0.with(|st| st.streams[ctl.id].ops.read().is_pending()),
            "recv completed without data"
        );

        cleanup(&ops);
        assert_closed(raw, &mut peer);

        drop(ctl);
        drop(io);
    }

    /// STATEMENT: Reactor cleanup releases the io state of a stream with an operation still
    /// in flight, only the operations stay allocated for the kernel.
    ///
    /// HOW:
    /// - Fake a recv in flight, then a send, so the kernel never completes them, and close a
    ///   stream with a recv whose completion is never dequeued.
    /// - Drop the handles; expect the item kept.
    /// - Run cleanup; expect the io state dropped, counted as a closed connection.
    #[ntex::test]
    async fn cleanup_releases_io_state_of_stuck_operations() {
        let reactor = Reactor::new().unwrap();
        for case in ["recv", "send", "closed"] {
            let (io, ctl, ops, _raw, _peer) = registered(&reactor);
            let id = ctl.id;
            match case {
                "recv" => ops
                    .0
                    .with(|st| st.streams[id].ops.read_mut().fake_pending()),
                "send" => ops.0.with(|st| {
                    st.streams[id].ops.write_mut().fake_pending_with(&[b"data"]);
                }),
                _ => {
                    ctl.read();
                    std::future::poll_fn(|cx| {
                        let mut fut = pin!(ctl.shutdown(false));
                        assert!(fut.as_mut().poll(cx).is_ready());
                        std::task::Poll::Ready(())
                    })
                    .await;
                    assert!(ops.0.with(|st| {
                        let item = &st.streams[id];
                        item.flags.contains(Flags::CLOSED) && item.ops.read().is_pending()
                    }));
                }
            }
            let metrics = io.get_ref().cfg().metrics();
            let closed = metrics.snapshot().closed.total;

            drop(ctl);
            drop(io);
            assert!(
                ops.0.with(|st| st.streams.contains(id)),
                "{case}: item freed with an operation in flight"
            );
            cleanup(&ops);
            assert_eq!(
                metrics.snapshot().closed.total,
                closed + 1,
                "{case}: io state leaked"
            );
        }
    }
    /// STATEMENT: On shutdown, `cancel()` cancels a pending recv, and its
    /// completion is dispatched without releasing the item, which
    /// `cleanup()` then frees with its socket closed.
    ///
    /// HOW:
    /// - Register a stream and start a recv that stays pending.
    /// - Call `cancel()`, and dispatch completions until `in_flight()` is 0.
    /// - Confirm the item is still registered with no recv pending, then run
    ///   `cleanup()` and confirm the socket is closed and the item removed.
    #[ntex::test]
    async fn cancel_drains_pending_recv() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        ctl.read();
        assert!(
            ops.0.with(|st| st.streams[ctl.id].ops.read().is_pending()),
            "recv completed without data"
        );

        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };
        handler.cancel();
        let deadline = Instant::now() + Duration::from_secs(5);
        while handler.in_flight() > 0 && Instant::now() < deadline {
            reactor.dispatch(10);
        }
        assert_eq!(handler.in_flight(), 0, "cancelled recv did not complete");
        assert!(
            ops.0.with(|st| !st.streams[ctl.id].ops.read().is_pending()),
            "item was released by the completion"
        );

        handler.cleanup();
        assert!(ops.0.with(|st| st.streams.is_empty()));
        assert_closed(raw, &mut peer);

        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A recv waiting for input on an idle connection holds no read buffer, the
    /// kernel only reports that input is available.
    ///
    /// HOW:
    /// - Allocate and free a read page to note its address.
    /// - Start a read with no input; expect a recv pending.
    /// - Allocate a page again; expect the same address, so the recv took no buffer.
    #[ntex::test]
    async fn idle_recv_holds_no_read_buffer() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let page = io.cfg().read_size_min();
        let buf = BytesMut::with_page_size(page);
        let ptr = buf.as_ptr();
        drop(buf);

        ctl.read();
        assert!(
            ops.0.with(|st| st.streams[ctl.id].ops.read().is_pending()),
            "recv completed without data"
        );
        let buf = BytesMut::with_page_size(page);
        assert_eq!(buf.as_ptr(), ptr, "idle recv took a read buffer");
        drop(buf);

        cleanup(&ops);
        assert_closed(raw, &mut peer);

        drop(ctl);
        drop(io);
    }

    /// STATEMENT: Available input is read in place, then a recv waits for more.
    ///
    /// HOW:
    /// - Send `hello` from the peer and start a read.
    /// - Expect a recv pending and `hello` in the read buffer.
    #[ntex::test]
    async fn available_input_is_read_in_place() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        std::io::Write::write_all(&mut peer, b"hello").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));

        ctl.read();
        assert!(
            ops.0.with(|st| st.streams[ctl.id].ops.read().is_pending()),
            "no recv waits for more input"
        );
        assert_eq!(
            io.with_read_dst(|buf| buf.split_to(buf.len())),
            b"hello".as_ref()
        );

        cleanup(&ops);
        assert_closed(raw, &mut peer);

        drop(ctl);
        drop(io);
    }

    /// Delivers an aborted completion for a recv marked by `fake_pending()`.
    fn complete_aborted_recv(ops: &StreamOps, id: usize) {
        let optr = ops
            .0
            .with(|st| st.streams[id].ops.read_overlapped().cast::<Overlapped>());
        complete_aborted(ops, ops::RD_OP, optr);
    }

    /// Delivers an aborted completion for a send marked by `fake_pending()`.
    fn complete_aborted_send(ops: &StreamOps, id: usize) {
        let optr = ops
            .0
            .with(|st| st.streams[id].ops.write_overlapped().cast::<Overlapped>());
        complete_aborted(ops, ops::WR_OP, optr);
    }

    fn complete_aborted(ops: &StreamOps, udata: u32, optr: *mut Overlapped) {
        let err = io::Error::from_raw_os_error(
            i32::try_from(windows_sys::Win32::Foundation::ERROR_OPERATION_ABORTED).unwrap(),
        );
        StreamOpsHandler {
            inner: ops.0.clone(),
        }
        .completed(udata, Err(err), optr);
    }

    /// STATEMENT: A shutdown with both a recv and a send in flight cancels only the send, and
    /// closes the socket once the send completes, leaving the recv to the close.
    ///
    /// HOW:
    /// - Fake a pending recv and send, and poll a shutdown once; expect the send cancelled
    ///   and no recv cancel recorded.
    /// - Complete the aborted send; expect no recv cancel recorded by its completion, its
    ///   pages dropped, the shutdown to finish with the recv still in flight, the socket
    ///   closed and peer EOF.
    /// - Drop the handles; expect the item kept until the aborted recv completes, then freed.
    #[ntex::test]
    async fn shutdown_cancels_pending_send_and_leaves_recv() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let id = ctl.id;
        ops.0.with(|st| {
            st.streams[id].ops.read_mut().fake_blocking();
            st.streams[id].ops.read_mut().fake_pending();
            st.streams[id].ops.write_mut().fake_pending_with(&[b"data"]);
        });

        close_calls::take();
        {
            let mut fut = pin!(ntex::time::timeout(
                ntex::time::Seconds(5),
                ctl.shutdown(false)
            ));
            std::future::poll_fn(|cx| {
                assert!(fut.as_mut().poll(cx).is_pending());
                std::task::Poll::Ready(())
            })
            .await;
            assert!(
                ops.0.with(|st| st.streams[id].ops.write().is_closing()),
                "send in flight not cancelled"
            );
            assert_eq!(close_calls::take().cancel, 0, "recv in flight cancelled");

            complete_aborted_send(&ops, id);
            assert_eq!(
                close_calls::take().cancel,
                0,
                "recv in flight cancelled by the send completion"
            );
            assert_eq!(
                ops.0.with(|st| st.streams[id].ops.write().unsent()),
                0,
                "cancelled send kept its pages"
            );
            fut.await
                .expect("close did not start after the send completion")
                .unwrap();
        }
        assert!(
            ops.0.with(|st| st.streams[id].ops.read().is_pending()),
            "close waited for the recv"
        );
        assert_closed(raw, &mut peer);

        drop(ctl);
        drop(io);
        assert!(
            ops.0.with(|st| st.streams.contains(id)),
            "item freed with a recv in flight"
        );
        complete_aborted_recv(&ops, id);
        assert!(
            !ops.0.with(|st| st.streams.contains(id)),
            "item not freed after the completion"
        );
    }

    /// STATEMENT: A shutdown left with a recv in flight closes the socket gracefully on its
    /// first poll, without cancelling the recv, which the close aborts; the item stays
    /// allocated until the aborted recv completes.
    ///
    /// HOW:
    /// - Start a read with no input; expect a recv pending.
    /// - Poll a shutdown once; expect it to finish successfully, with no recv cancel recorded
    ///   and the recv still pending.
    /// - Expect the socket closed and peer EOF, not a reset.
    /// - Drop the handles; expect the item kept.
    /// - Dequeue the recv completion the close posted and dispatch it; expect the item freed.
    #[ntex::test]
    async fn shutdown_leaves_pending_recv_to_close() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let id = ctl.id;
        ctl.read();
        assert!(
            ops.0.with(|st| st.streams[id].ops.read().is_pending()),
            "recv completed without data"
        );
        let optr = rd_optr(&ops, id);

        close_calls::take();
        std::future::poll_fn(|cx| {
            let mut fut = pin!(ctl.shutdown(false));
            assert!(matches!(
                fut.as_mut().poll(cx),
                std::task::Poll::Ready(Ok(()))
            ));
            std::task::Poll::Ready(())
        })
        .await;
        assert_eq!(close_calls::take().cancel, 0, "recv in flight cancelled");
        assert!(
            ops.0.with(|st| st.streams[id].ops.read().is_pending()),
            "recv completion dispatched before the close"
        );
        assert_closed(raw, &mut peer);

        drop(ctl);
        drop(io);
        assert!(
            ops.0.with(|st| st.streams.contains(id)),
            "item freed with a recv in flight"
        );
        assert_eq!(
            dequeue(&reactor, 5000),
            Some(optr),
            "close did not abort the recv"
        );
        complete_aborted(&ops, ops::RD_OP, optr);
        assert!(
            !ops.0.with(|st| st.streams.contains(id)),
            "item not freed after the completion"
        );
    }

    /// STATEMENT: A shutdown waiting for a cancelled send that never completes times out and
    /// resets the connection, and the item stays allocated until the send completes.
    ///
    /// HOW:
    /// - Fake a pending send and shut down; expect a `TimedOut` error within 5 s.
    /// - Expect the socket closed and a `ConnectionReset` read on the peer.
    /// - Drop the handles; expect the item kept until the aborted send completes, then freed.
    #[ntex::test]
    async fn shutdown_closes_socket_when_cancel_does_not_complete() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let id = ctl.id;
        ops.0
            .with(|st| st.streams[id].ops.write_mut().fake_pending());

        let err = ntex::time::timeout(ntex::time::Seconds(5), ctl.shutdown(false))
            .await
            .expect("close waited for the send past the shutdown timeout")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);

        let open = is_ours(raw, &peer.peer_addr().unwrap().into());
        if open {
            // SAFETY: the test owns `raw`, and nothing else closes it.
            unsafe { WinSock::closesocket(raw) };
        }
        assert!(!open, "socket not closed");
        let mut buf = [0u8; 16];
        let err = std::io::Read::read(&mut peer, &mut buf).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);

        drop(ctl);
        drop(io);
        assert!(
            ops.0.with(|st| st.streams.contains(id)),
            "item freed with a send in flight"
        );
        complete_aborted_send(&ops, id);
        assert!(
            !ops.0.with(|st| st.streams.contains(id)),
            "item not freed after the completion"
        );
    }

    /// STATEMENT: Handles dropped without a shutdown while a recv is in flight keep the item,
    /// and the recv completion frees it and closes the socket.
    ///
    /// HOW:
    /// - Fake a pending recv and drop the handles; expect the item kept.
    /// - Complete the aborted recv; expect the item freed and the socket closed.
    #[ntex::test]
    async fn drop_without_shutdown_waits_for_pending_recv() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, peer) = registered(&reactor);
        let id = ctl.id;
        ops.0
            .with(|st| st.streams[id].ops.read_mut().fake_pending());

        drop(ctl);
        drop(io);
        assert!(
            ops.0.with(|st| st.streams.contains(id)),
            "item freed with a recv in flight"
        );

        complete_aborted_recv(&ops, id);
        assert!(
            !ops.0.with(|st| st.streams.contains(id)),
            "item not freed after the completion"
        );
        let addr = peer.peer_addr().unwrap().into();
        assert!(!is_ours(raw, &addr), "socket not closed");
    }

    /// STATEMENT: A `PeerAddr` query made while the stream storage is in use,
    /// e.g. from a write filter, returns nothing instead of panicking.
    ///
    /// HOW:
    /// - Take the storage, as `StreamOpsInner::with` does, and query `PeerAddr`
    ///   through the io handle; confirm it returns `None`.
    /// - Put the storage back and confirm the query returns the peer address.
    #[ntex::test]
    async fn peer_addr_query_while_storage_in_use() {
        let reactor = Reactor::new().unwrap();
        let (io, _ctl, ops, _raw, peer) = registered(&reactor);

        let storage = ops.0.storage.take().unwrap();
        assert!(io.query::<ntex_io::types::PeerAddr>().get().is_none());
        ops.0.storage.set(Some(storage));

        assert_eq!(
            io.query::<ntex_io::types::PeerAddr>().get().map(|a| a.0),
            Some(peer.local_addr().unwrap())
        );
        cleanup(&ops);
    }

    /// STATEMENT: A handle dropped while the storage is in use, e.g. from within a completion,
    /// is released on the next reactor tick.
    ///
    /// HOW:
    /// - Take the storage, drop the primary handle and put the storage back; expect a
    ///   deferred release queued and the item not marked dropped.
    /// - Run a tick; expect the queue empty and the item marked dropped.
    /// - Drop the `Io`; expect the item freed and the socket closed.
    #[ntex::test]
    async fn drop_during_completion_is_deferred_to_tick() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, peer) = registered(&reactor);
        let id = ctl.id;

        let storage = ops.0.storage.take().unwrap();
        drop(ctl);
        ops.0.storage.set(Some(storage));
        assert!(!ops.0.delayed_feed.is_empty());
        assert!(
            !ops.0
                .with(|st| st.streams[id].flags.contains(Flags::DROPPED_PRI))
        );

        StreamOpsHandler {
            inner: ops.0.clone(),
        }
        .tick();
        assert!(ops.0.delayed_feed.is_empty());
        assert!(
            ops.0
                .with(|st| st.streams[id].flags.contains(Flags::DROPPED_PRI))
        );

        // the weak handle goes with the io, then the item is freed
        drop(io);
        assert!(!ops.0.with(|st| st.streams.contains(id)));
        let addr = peer.peer_addr().unwrap().into();
        assert!(!is_ours(raw, &addr), "socket not closed");
    }

    /// STATEMENT: A second shutdown finds the close done and succeeds, and no operation starts
    /// on a closed stream.
    ///
    /// HOW:
    /// - Shut down with nothing in flight; expect it to finish on the first poll.
    /// - Shut down again; expect success.
    /// - Request a read and a write; expect no recv pending, the socket closed and peer EOF.
    #[ntex::test]
    async fn repeated_shutdown_succeeds() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let id = ctl.id;

        // nothing is in flight, the socket is closed without suspending
        std::future::poll_fn(|cx| {
            let mut fut = pin!(ctl.shutdown(false));
            assert!(matches!(
                fut.as_mut().poll(cx),
                std::task::Poll::Ready(Ok(()))
            ));
            std::task::Poll::Ready(())
        })
        .await;
        ctl.shutdown(false).await.unwrap();

        ctl.read();
        ctl.write();
        assert!(!ops.0.with(|st| st.streams[id].ops.read().is_pending()));
        assert_closed(raw, &mut peer);

        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A send that fails right away reports the error and drops its pages.
    ///
    /// HOW:
    /// - Reset the connection from the peer, queue output and start a write.
    /// - Expect the flush to fail with `ConnectionReset`.
    /// - Expect no send pending and no unsent bytes.
    #[ntex::test]
    async fn send_to_reset_peer_reports_error() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, peer) = registered(&reactor);
        let addr = peer.peer_addr().unwrap().into();
        Socket::from(peer)
            .set_linger(Some(std::time::Duration::ZERO))
            .unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));

        io.encode(
            ntex::util::Bytes::from_static(b"data"),
            &ntex::codec::BytesCodec,
        )
        .unwrap();
        ctl.write();

        let err = ntex::time::timeout(ntex::time::Seconds(5), io.flush(true))
            .await
            .expect("send error not reported")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
        assert!(!ops.0.with(|st| st.streams[ctl.id].ops.write().is_pending()));
        assert_eq!(ops.0.with(|st| st.streams[ctl.id].ops.write().unsent()), 0);

        cleanup(&ops);
        assert!(!is_ours(raw, &addr));
        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A graceful close of a non-blocking stream drains the receive queue and shuts
    /// the connection down without switching the socket to non-blocking mode again.
    ///
    /// HOW:
    /// - Register a stream, which switches its socket to non-blocking mode.
    /// - Shut it down with nothing in flight; expect success.
    /// - Expect one drain and one shutdown recorded, and no mode switch.
    /// - Expect the socket closed and peer EOF.
    #[ntex::test]
    async fn graceful_close_keeps_socket_mode() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, _ops, raw, mut peer) = registered(&reactor);

        close_calls::take();
        ctl.shutdown(false).await.unwrap();
        assert_eq!(
            close_calls::take(),
            close_calls::Calls {
                set_nonblocking: 0,
                drain: 1,
                shutdown: 1,
                cancel: 0,
            }
        );
        assert_closed(raw, &mut peer);

        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A close after a read returned eof does not drain the receive queue, which
    /// is empty then, but still shuts the connection down.
    ///
    /// HOW:
    /// - Shut down the peer's write half and start a read; expect read EOF and no recv
    ///   pending.
    /// - Shut the stream down; expect success.
    /// - Expect a shutdown recorded and no drain.
    /// - Expect the socket closed and peer EOF.
    #[ntex::test]
    async fn close_after_eof_skips_drain() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        std::thread::sleep(Duration::from_millis(100));

        ctl.read();
        assert!(io.is_read_eof(), "eof not read");
        assert!(!ops.0.with(|st| st.streams[ctl.id].ops.read().is_pending()));

        close_calls::take();
        ctl.shutdown(false).await.unwrap();
        assert_eq!(
            close_calls::take(),
            close_calls::Calls {
                set_nonblocking: 0,
                drain: 0,
                shutdown: 1,
                cancel: 0,
            }
        );
        assert_closed(raw, &mut peer);

        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A prepared stream closed after a read returned eof is neither drained nor
    /// shut down, the close of its only handle sends the FIN.
    ///
    /// HOW:
    /// - Register a prepared stream, shut down the peer's write half and start a read; expect
    ///   read EOF and no recv pending.
    /// - Shut the stream down; expect success and no drain or shutdown recorded.
    /// - Expect the socket closed and peer EOF, not a reset.
    #[ntex::test]
    async fn prepared_close_after_eof_skips_shutdown() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered_with(&reactor, false, true);
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        std::thread::sleep(Duration::from_millis(100));

        ctl.read();
        assert!(io.is_read_eof(), "eof not read");
        assert!(!ops.0.with(|st| st.streams[ctl.id].ops.read().is_pending()));

        close_calls::take();
        ctl.shutdown(false).await.unwrap();
        assert_eq!(close_calls::take(), close_calls::Calls::default());
        assert_closed(raw, &mut peer);

        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A close after a read found the connection reset neither drains, nor shuts
    /// down, nor reports an error, the connection is gone already.
    ///
    /// HOW:
    /// - Reset the connection from the peer and start a read; expect `ConnectionReset`
    ///   reported and no recv pending.
    /// - Shut the stream down; expect success and no drain or shutdown recorded.
    /// - Expect the socket closed.
    #[ntex::test]
    async fn close_after_reset_skips_drain_and_shutdown() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, peer) = registered(&reactor);
        let addr = peer.peer_addr().unwrap().into();
        Socket::from(peer).set_linger(Some(Duration::ZERO)).unwrap();
        std::thread::sleep(Duration::from_millis(100));

        ctl.read();
        let err = ntex::time::timeout(ntex::time::Seconds(5), io.recv(&ntex::codec::BytesCodec))
            .await
            .expect("read error not reported")
            .unwrap_err();
        assert!(
            matches!(&err, Either::Right(e) if e.kind() == io::ErrorKind::ConnectionReset),
            "{err:?}"
        );
        assert!(!ops.0.with(|st| st.streams[ctl.id].ops.read().is_pending()));

        close_calls::take();
        ctl.shutdown(false).await.unwrap();
        assert_eq!(close_calls::take(), close_calls::Calls::default());
        assert!(!is_ours(raw, &addr), "socket not closed");

        drop(ctl);
        drop(io);
    }

    /// Dequeues a completion from the reactor's port, waiting up to `timeout`
    /// milliseconds. The kernel writes the result into the `OVERLAPPED` only
    /// once its completion is dequeued, so its status cannot be polled.
    fn dequeue(reactor: &Reactor, timeout: u32) -> Option<*mut Overlapped> {
        let mut entry = OVERLAPPED_ENTRY::default();
        let mut count = 0;
        // SAFETY: `entry` and `count` outlive the call, and the port handle is valid.
        let res = unsafe {
            GetQueuedCompletionStatusEx(
                reactor.as_raw_handle().cast(),
                &raw mut entry,
                1,
                &raw mut count,
                timeout,
                0,
            )
        };
        (res != 0 && count == 1).then_some(entry.lpOverlapped.cast())
    }

    fn rd_optr(ops: &StreamOps, id: usize) -> *mut Overlapped {
        ops.0
            .with(|st| st.streams[id].ops.read_overlapped().cast::<Overlapped>())
    }

    /// STATEMENT: A pause leaves the zero-byte recv in flight, since cancelling it would cost
    /// a syscall and a completion on every pause.
    ///
    /// HOW:
    /// - Start a read and pause; expect the recv still pending and no completion queued.
    /// - Resume; expect the recv still pending and no completion queued.
    #[ntex::test]
    async fn pause_keeps_recv_in_flight() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let id = ctl.id;
        ctl.read();
        assert!(ops.0.with(|st| st.streams[id].ops.read().is_pending()));

        ctl.pause();
        assert!(ops.0.with(|st| st.streams[id].ops.read().is_pending()));
        assert_eq!(dequeue(&reactor, 50), None, "pause cancelled recv");

        // resuming finds the recv still in flight and issues no other
        ctl.read();
        assert!(ops.0.with(|st| st.streams[id].ops.read().is_pending()));
        assert_eq!(dequeue(&reactor, 50), None, "resume completed recv");

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A recv that completes during a pause does not read, the input stays in the
    /// socket until reading resumes.
    ///
    /// HOW:
    /// - Start a read and pause, then send `hello` and deliver the recv completion.
    /// - Expect no recv re-armed and nothing read.
    /// - Resume; expect `hello` read and a recv pending for more input.
    #[ntex::test]
    async fn recv_completed_while_paused_reads_on_resume() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let id = ctl.id;
        ctl.read();
        ctl.pause();

        std::io::Write::write_all(&mut peer, b"hello").unwrap();
        let optr = rd_optr(&ops, id);
        assert_eq!(dequeue(&reactor, 5000), Some(optr), "recv not completed");
        StreamOpsHandler {
            inner: ops.0.clone(),
        }
        .completed(ops::RD_OP, Ok(0), optr);
        assert!(
            !ops.0.with(|st| st.streams[id].ops.read().is_pending()),
            "recv re-armed while paused"
        );
        assert!(io.with_read_dst(|buf| buf.is_empty()), "read while paused");

        ctl.read();
        assert_eq!(
            io.with_read_dst(|buf| buf.split_to(buf.len())),
            b"hello".as_ref()
        );
        assert!(
            ops.0.with(|st| st.streams[id].ops.read().is_pending()),
            "no recv waits for more input"
        );

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A cancelled recv of a stream that is not paused resumes reading, so input
    /// that arrived meanwhile is not left unread.
    ///
    /// HOW:
    /// - Fake a pending recv, send `hello` and complete the recv as aborted.
    /// - Expect `hello` read and a recv pending for more input.
    #[ntex::test]
    async fn cancelled_recv_resumes_reading() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let id = ctl.id;
        ops.0
            .with(|st| st.streams[id].ops.read_mut().fake_pending());
        std::io::Write::write_all(&mut peer, b"hello").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));

        complete_aborted_recv(&ops, id);
        assert_eq!(
            io.with_read_dst(|buf| buf.split_to(buf.len())),
            b"hello".as_ref()
        );
        assert!(
            ops.0.with(|st| st.streams[id].ops.read().is_pending()),
            "no recv waits for more input"
        );

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A socket left in blocking mode is only read once the kernel reported input,
    /// so a read never blocks the reactor.
    ///
    /// HOW:
    /// - Mark the stream blocking and set the socket blocking with a 2 s read timeout.
    /// - Start a read with no input; expect it to return within 1 s with a recv pending.
    /// - Send `hello` and complete the recv; expect `hello` read and a recv pending again.
    #[ntex::test]
    async fn blocking_socket_is_read_after_readiness() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let id = ctl.id;
        ops.0
            .with(|st| st.streams[id].ops.read_mut().fake_blocking());
        // SAFETY: the registered stream keeps the socket open
        unsafe {
            crate::helpers::with_sock_ref(raw as _, |s| {
                s.set_nonblocking(false).unwrap();
                // a recv issued without input fails after this instead of hanging
                s.set_read_timeout(Some(std::time::Duration::from_secs(2)))
                    .unwrap();
            });
        }

        let start = std::time::Instant::now();
        ctl.read();
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "read blocked without input"
        );
        assert!(
            ops.0.with(|st| st.streams[id].ops.read().is_pending()),
            "no recv waits for input"
        );

        // the recv reports the input, the kernel is done with the operation
        // once the input has arrived
        std::io::Write::write_all(&mut peer, b"hello").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        StreamOpsHandler {
            inner: ops.0.clone(),
        }
        .completed(
            ops::RD_OP,
            Ok(0),
            ops.0
                .with(|st| st.streams[id].ops.read_overlapped().cast::<Overlapped>()),
        );
        assert_eq!(
            io.with_read_dst(|buf| buf.split_to(buf.len())),
            b"hello".as_ref()
        );
        assert!(
            ops.0.with(|st| st.streams[id].ops.read().is_pending()),
            "no recv waits for more input"
        );

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// Dequeues the next socket state notification from the reactor's port,
    /// waiting up to `timeout` milliseconds, and delivers it like the reactor
    /// does. Returns `false` if none arrived.
    fn deliver_notification(reactor: &Reactor, ops: &StreamOps, timeout: u32) -> bool {
        let mut entry = OVERLAPPED_ENTRY::default();
        let mut count = 0;
        // SAFETY: `entry` and `count` outlive the call, and the port handle is valid.
        let res = unsafe {
            GetQueuedCompletionStatusEx(
                reactor.as_raw_handle().cast(),
                &raw mut entry,
                1,
                &raw mut count,
                timeout,
                0,
            )
        };
        if res == 0 || count != 1 {
            return false;
        }
        let (_, id) = super::super::reactor::decode_notify_key(entry.lpCompletionKey)
            .expect("not a socket state notification");
        StreamOpsHandler {
            inner: ops.0.clone(),
        }
        .notified(id, entry.dwNumberOfBytesTransferred);
        true
    }

    /// STATEMENT: A stream that uses socket notifications waits for input without a recv in
    /// flight, so it holds no read buffer and its close has nothing to cancel.
    ///
    /// HOW:
    /// - Skip when notifications are not supported.
    /// - Start a read; expect no recv pending and the noted page address still free.
    /// - Shut down; expect it to finish on the first poll, the socket closed and peer EOF.
    #[ntex::test]
    async fn notified_idle_stream_has_no_recv_in_flight() {
        let reactor = Reactor::new().unwrap();
        let Some((io, ctl, ops, raw, mut peer)) = registered_notify(&reactor) else {
            return;
        };
        let page = io.cfg().read_size_min();
        let buf = BytesMut::with_page_size(page);
        let ptr = buf.as_ptr();
        drop(buf);

        ctl.read();
        assert!(!ops.0.with(|st| st.streams[ctl.id].ops.read().is_pending()));
        let buf = BytesMut::with_page_size(page);
        assert_eq!(buf.as_ptr(), ptr, "idle stream took a read buffer");
        drop(buf);

        // nothing to cancel, the close does not suspend
        std::future::poll_fn(|cx| {
            let mut fut = pin!(ctl.shutdown(false));
            assert!(matches!(
                fut.as_mut().poll(cx),
                std::task::Poll::Ready(Ok(()))
            ));
            std::task::Poll::Ready(())
        })
        .await;
        assert_closed(raw, &mut peer);

        drop(ctl);
        drop(io);
    }

    /// STATEMENT: With socket notifications, available input is read in place, and later
    /// input is read once its notification is delivered, up to the peer's EOF.
    ///
    /// HOW:
    /// - Send `hello` and start a read; expect `hello` read.
    /// - Send `world` and deliver its notification; expect `world` read.
    /// - Send `bye`, shut the peer's write half and deliver; expect `bye` read and read EOF.
    #[ntex::test]
    async fn notification_reads_new_input() {
        let reactor = Reactor::new().unwrap();
        let Some((io, ctl, ops, raw, mut peer)) = registered_notify(&reactor) else {
            return;
        };
        std::io::Write::write_all(&mut peer, b"hello").unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));

        ctl.read();
        assert_eq!(
            io.with_read_dst(|buf| buf.split_to(buf.len())),
            b"hello".as_ref()
        );
        // the input present at registration may have raised a notification
        while deliver_notification(&reactor, &ops, 50) {}

        std::io::Write::write_all(&mut peer, b"world").unwrap();
        assert!(
            deliver_notification(&reactor, &ops, 5000),
            "no notification for new input"
        );
        assert_eq!(
            io.with_read_dst(|buf| buf.split_to(buf.len())),
            b"world".as_ref()
        );

        // input queued along with the peer's close is read up to the eof
        std::io::Write::write_all(&mut peer, b"bye").unwrap();
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        assert!(deliver_notification(&reactor, &ops, 5000));
        while deliver_notification(&reactor, &ops, 100) {}
        assert_eq!(
            io.with_read_dst(|buf| buf.split_to(buf.len())),
            b"bye".as_ref()
        );
        assert!(io.is_read_eof(), "eof queued with the input not read");

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A notification that arrives during a pause does not read, the input stays
    /// in the socket until reading resumes.
    ///
    /// HOW:
    /// - Start a read and pause, then send `hello` and deliver its notification.
    /// - Expect nothing read.
    /// - Resume; expect `hello` read.
    #[ntex::test]
    async fn notification_while_paused_reads_on_resume() {
        let reactor = Reactor::new().unwrap();
        let Some((io, ctl, ops, raw, mut peer)) = registered_notify(&reactor) else {
            return;
        };
        ctl.read();
        ctl.pause();

        std::io::Write::write_all(&mut peer, b"hello").unwrap();
        assert!(deliver_notification(&reactor, &ops, 5000));
        assert!(io.with_read_dst(|buf| buf.is_empty()), "read while paused");

        ctl.read();
        assert_eq!(
            io.with_read_dst(|buf| buf.split_to(buf.len())),
            b"hello".as_ref()
        );

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// STATEMENT: Once reading stops at the read backpressure, notifications read no more
    /// until the I/O layer resumes reading.
    ///
    /// HOW:
    /// - Send chunks and deliver their notifications until the read buffer reaches the limit.
    /// - Send 8 more chunks and deliver notifications; expect the buffer size unchanged.
    /// - Clear the buffer and resume; expect the queued input read.
    #[ntex::test]
    async fn notification_respects_read_backpressure() {
        let reactor = Reactor::new().unwrap();
        let Some((io, ctl, ops, raw, mut peer)) = registered_notify(&reactor) else {
            return;
        };
        let limit = io.cfg().read_backpressure();
        let chunk = [1u8; 1022];
        ctl.read();

        let mut size = 0;
        while size < limit {
            std::io::Write::write_all(&mut peer, &chunk).unwrap();
            assert!(deliver_notification(&reactor, &ops, 5000));
            size = io.with_read_dst(|buf| buf.len());
        }

        // the stream is at the back-pressure, further input stays unread. The
        // socket is not drained, so the writes raise one edge at most.
        for _ in 0..8 {
            std::io::Write::write_all(&mut peer, &chunk).unwrap();
            while deliver_notification(&reactor, &ops, 100) {}
        }
        assert_eq!(
            io.with_read_dst(|buf| buf.len()),
            size,
            "read past the back-pressure"
        );

        // resuming reads the queued input
        io.with_read_dst(ntex_bytes::BytesMut::clear);
        ctl.read();
        assert!(
            !io.with_read_dst(|buf| buf.is_empty()),
            "resume did not read"
        );

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A send that completes without writing anything fails the connection, since
    /// retrying it would spin.
    ///
    /// HOW:
    /// - Fake a pending send and complete it with 0 bytes.
    /// - Expect the flush to fail with `WriteZero`.
    #[ntex::test]
    async fn zero_byte_send_completion_is_write_zero() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let id = ctl.id;
        ops.0
            .with(|st| st.streams[id].ops.write_mut().fake_pending());

        StreamOpsHandler {
            inner: ops.0.clone(),
        }
        .completed(
            ops::WR_OP,
            Ok(0),
            ops.0
                .with(|st| st.streams[id].ops.write_overlapped().cast::<Overlapped>()),
        );
        let err = ntex::time::timeout(ntex::time::Seconds(5), io.flush(true))
            .await
            .expect("send error not reported")
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::WriteZero);

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// Handles completions until `done` returns `true` and no send is in
    /// flight.
    async fn drive_sends(reactor: &Reactor, ops: &StreamOps, id: usize, done: impl Fn() -> bool) {
        for _ in 0..500 {
            reactor.dispatch(0);
            if done() && !ops.0.with(|st| st.streams[id].ops.write().is_pending()) {
                return;
            }
            ntex::time::sleep(ntex::time::Millis(10)).await;
        }
        panic!("output not sent");
    }

    /// STATEMENT: The rest of a partly completed send goes out before newer output.
    ///
    /// HOW:
    /// - Fake a pending send of `hello world`, queue `!!` and complete the send with 3 bytes.
    /// - Expect the peer to read `lo world!!`.
    /// - Drive the sends; expect no unsent bytes.
    #[ntex::test]
    async fn partial_send_is_resent_before_newer_output() {
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let id = ctl.id;
        ops.0.with(|st| {
            st.streams[id]
                .ops
                .write_mut()
                .fake_pending_with(&[b"hello ", b"world"]);
        });
        io.encode_slice(b"!!").unwrap();

        StreamOpsHandler {
            inner: ops.0.clone(),
        }
        .completed(
            ops::WR_OP,
            Ok(3),
            ops.0
                .with(|st| st.streams[id].ops.write_overlapped().cast::<Overlapped>()),
        );
        let mut buf = [0u8; 10];
        std::io::Read::read_exact(&mut peer, &mut buf).unwrap();
        assert_eq!(&buf, b"lo world!!");
        drive_sends(&reactor, &ops, id, || true).await;
        assert_eq!(ops.0.with(|st| st.streams[id].ops.write().unsent()), 0);

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// STATEMENT: Output in more pages and bytes than one send takes is sent in order.
    ///
    /// HOW:
    /// - Queue 100 pages of 5000 patterned bytes and start a write.
    /// - Drive the sends while the peer reads all of them.
    /// - Expect the received bytes to match and no unsent bytes.
    #[ntex::test]
    async fn large_output_is_sent_in_order() {
        const PAGE: usize = 5000;
        const PAGES: usize = 100;

        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered(&reactor);
        let id = ctl.id;
        let data: Vec<u8> = (0..PAGE * PAGES)
            .map(|i| u8::try_from((i / PAGE + i % 251) % 256).unwrap())
            .collect();
        // output over 4 KiB is added as a separate page
        for chunk in data.chunks(PAGE) {
            io.encode_bytes(ntex::util::Bytes::copy_from_slice(chunk))
                .unwrap();
        }

        let reader = std::thread::spawn(move || {
            let mut buf = vec![0; PAGE * PAGES];
            std::io::Read::read_exact(&mut peer, &mut buf).unwrap();
            (peer, buf)
        });
        ctl.write();
        drive_sends(&reactor, &ops, id, || reader.is_finished()).await;
        let (mut peer, received) = reader.join().unwrap();
        assert!(received == data, "output reordered");
        assert_eq!(ops.0.with(|st| st.streams[id].ops.write().unsent()), 0);

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// Byte `pos` of the patterned input or output of a budget test.
    fn pattern_at(pos: usize) -> u8 {
        u8::try_from(pos % 251).unwrap()
    }

    /// The socket of a registered stream, left open when dropped.
    fn sock_ref(raw: WinSock::SOCKET) -> mem::ManuallyDrop<Socket> {
        use std::os::windows::io::FromRawSocket;
        // SAFETY: the stream owns `raw` and keeps it open while the test uses
        // it, and the socket is never dropped, so it is not closed here
        mem::ManuallyDrop::new(unsafe { Socket::from_raw_socket(raw as _) })
    }

    /// Fills the receive queue of the stream's socket with patterned input
    /// from `peer`, up to `max` bytes as far as the sockets take them.
    /// Returns the bytes sent.
    fn fill(raw: WinSock::SOCKET, peer: &mut std::net::TcpStream, max: usize) -> usize {
        sock_ref(raw).set_recv_buffer_size(max).unwrap();
        socket2::SockRef::from(&*peer)
            .set_send_buffer_size(max)
            .unwrap();
        peer.set_nonblocking(true).unwrap();
        let data: Vec<u8> = (0..max).map(pattern_at).collect();
        let mut sent = 0;
        while sent < max {
            let end = (sent + 64 * 1024).min(max);
            match std::io::Write::write(peer, &data[sent..end]) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e}"),
            }
        }
        peer.set_nonblocking(false).unwrap();
        // loopback input reaches the stream's socket shortly
        std::thread::sleep(Duration::from_millis(100));
        sent
    }

    /// Takes the packets queued in the port, without dispatching them.
    fn take_packets(reactor: &Reactor) -> Vec<OVERLAPPED_ENTRY> {
        let mut entries = [OVERLAPPED_ENTRY::default(); 64];
        let mut count = 0;
        // SAFETY: `entries` and `count` outlive the call, and the port handle is valid.
        let res = unsafe {
            GetQueuedCompletionStatusEx(
                reactor.as_raw_handle().cast(),
                entries.as_mut_ptr(),
                64,
                &raw mut count,
                0,
                0,
            )
        };
        if res == 0 {
            Vec::new()
        } else {
            entries[..count as usize].to_vec()
        }
    }

    /// Reads a stream whose socket holds more than twice `READ_BUDGET` of
    /// input, waiting for it with notifications if `notify`.
    fn read_stops_at_budget(notify: bool) {
        // A recv fills the spare capacity of the read buffer. It grows by up
        // to half a page, to a 256 KiB page at most, and then in 64 KiB steps.
        const MAX_RECV: usize = 128 * 1024;

        let page = ntex_bytes::BytePageSize::Size16;
        let cfg = SharedCfg::new("BUDGET")
            .add(
                ntex_io::IoConfig::new()
                    .set_read_size(page, page)
                    .set_read_backpressure(8 * ops::READ_BUDGET),
            )
            .build();
        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, mut peer) = registered_cfg(&reactor, notify, false, cfg);
        if notify && !ops.0.with(|st| st.streams[ctl.id].ops.read().is_notified()) {
            eprintln!("socket state notifications are not available, skipped");
            cleanup(&ops);
            return;
        }
        let sent = fill(raw, &mut peer, 4 * ops::READ_BUDGET);
        assert!(
            sent > 2 * (ops::READ_BUDGET + MAX_RECV),
            "socket too small: {sent}"
        );
        let received = || io.with_read_dst(|buf| buf.len());

        // a read stops at the budget, and does not wait for input with a recv
        ctl.read();
        let first = received();
        assert!(
            first >= ops::READ_BUDGET,
            "stopped before the budget: {first}"
        );
        // the last recv may start just below the budget
        assert!(
            first < ops::READ_BUDGET + MAX_RECV,
            "budget exceeded: {first}"
        );
        assert!(
            !ops.0.with(|st| st.streams[ctl.id].ops.read().is_pending()),
            "the read stopped at a recv, not at the budget"
        );

        // a read before the packet arrives stops at the budget as well, and
        // queues no other packet
        ctl.read();
        let second = received() - first;
        assert!(
            (ops::READ_BUDGET..ops::READ_BUDGET + MAX_RECV).contains(&second),
            "second read not at the budget: {second}"
        );
        let packets = take_packets(&reactor);
        let resumes = packets
            .iter()
            .filter(|entry| entry.dwNumberOfBytesTransferred & RESUME_READ != 0)
            .count();
        assert_eq!(resumes, 1, "packets: {}", packets.len());

        // the packet reads on in a later turn, until all input is read
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };
        for entry in packets {
            let (_, id) = super::super::reactor::decode_notify_key(entry.lpCompletionKey)
                .expect("not a stream packet");
            handler.notified(id, entry.dwNumberOfBytesTransferred);
        }
        for _ in 0..100 {
            if received() >= sent {
                break;
            }
            reactor.dispatch(100);
        }
        let input = io.with_read_dst(|buf| buf.split_to(buf.len()));
        assert_eq!(input.len(), sent, "input not read");
        assert!(
            input.iter().enumerate().all(|(i, b)| *b == pattern_at(i)),
            "input reordered"
        );

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// STATEMENT: A read stops once `READ_BUDGET` is read, and the packet it queues reads the
    /// rest of the input in a later turn.
    ///
    /// HOW:
    /// - Fill the socket of a stream that waits for input with zero-byte recvs, with more
    ///   than twice the budget of patterned input.
    /// - Read twice; expect the budget read each time, no recv in flight and one packet queued.
    /// - Deliver the packet and dispatch the reactor; expect all input read in order.
    #[ntex::test]
    async fn read_stops_at_budget_with_recv() {
        read_stops_at_budget(false);
    }

    /// STATEMENT: With socket notifications, a read also stops at `READ_BUDGET`, and the
    /// packet it queues reads the rest of the input in a later turn.
    ///
    /// HOW:
    /// - Skip when notifications are not supported.
    /// - Same steps as `read_stops_at_budget_with_recv`.
    #[ntex::test]
    async fn read_stops_at_budget_with_notifications() {
        read_stops_at_budget(true);
    }

    /// STATEMENT: A write stops once `WRITE_BUDGET` is sent, and the packet it queues sends
    /// the rest of the output in a later turn.
    ///
    /// HOW:
    /// - Queue 100 pages of 5000 patterned bytes, on a socket whose send buffer takes them
    ///   all, so every send completes at once.
    /// - Start a write; expect no send in flight, at least the budget sent, and less than
    ///   one more send.
    /// - Dispatch the reactor while the peer reads; expect all output in order.
    #[ntex::test]
    async fn write_stops_at_budget() {
        const PAGE: usize = 5000;
        const PAGES: usize = 100;
        // a send takes 32 pages at most
        const SEND: usize = 32 * PAGE;

        let reactor = Reactor::new().unwrap();
        let (io, ctl, ops, raw, peer) = registered(&reactor);
        let id = ctl.id;
        let total = PAGE * PAGES;
        sock_ref(raw).set_send_buffer_size(2 * total).unwrap();
        socket2::SockRef::from(&peer)
            .set_recv_buffer_size(2 * total)
            .unwrap();
        let data: Vec<u8> = (0..total).map(pattern_at).collect();
        // output over 4 KiB is added as a separate page
        for chunk in data.chunks(PAGE) {
            io.encode_bytes(ntex::util::Bytes::copy_from_slice(chunk))
                .unwrap();
        }

        ctl.write();
        assert!(
            !ops.0.with(|st| st.streams[id].ops.write().is_pending()),
            "a send waits for the kernel"
        );
        let unsent = ops.0.with(|st| st.streams[id].ops.write().unsent())
            + io.with_write_dst(|buf| buf.len());
        let sent = total - unsent;
        assert!(
            sent >= ops::WRITE_BUDGET,
            "stopped before the budget: {sent}"
        );
        assert!(sent < ops::WRITE_BUDGET + SEND, "budget exceeded: {sent}");

        let reader = std::thread::spawn(move || {
            let mut peer = peer;
            let mut buf = vec![0; PAGE * PAGES];
            std::io::Read::read_exact(&mut peer, &mut buf).unwrap();
            (peer, buf)
        });
        drive_sends(&reactor, &ops, id, || reader.is_finished()).await;
        let (mut peer, received) = reader.join().unwrap();
        assert!(received == data, "output reordered");
        assert_eq!(ops.0.with(|st| st.streams[id].ops.write().unsent()), 0);

        cleanup(&ops);
        assert_closed(raw, &mut peer);
        drop(ctl);
        drop(io);
    }

    /// The peer closes the connection while reads are paused.
    mod peer_close {
        use std::sync::{Arc, atomic::AtomicBool, atomic::AtomicUsize, atomic::Ordering};
        use std::task::{Context, Wake};
        use std::{io::Write, net::Shutdown};

        use ntex_bytes::BytePageSize;
        use ntex_io::{Io, IoConfig, IoStatusUpdate};
        use socket2::SockAddr;

        use super::*;

        const PAIRS: [fn() -> (Socket, Socket); 2] = [tcp_pair, unix_pair];

        #[derive(Default)]
        struct Woken(AtomicBool);

        impl Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        fn tcp_pair() -> (Socket, Socket) {
            let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let sock = std::net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
            (sock.into(), lst.accept().unwrap().0.into())
        }

        fn unix_pair() -> (Socket, Socket) {
            static ID: AtomicUsize = AtomicUsize::new(0);

            let path = std::env::temp_dir().join(format!(
                "ntex-iocp-peer-close-{}-{}.sock",
                std::process::id(),
                ID.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_file(&path);
            let addr = SockAddr::unix(&path).unwrap();
            let lst = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
            lst.bind(&addr).unwrap();
            lst.listen(1).unwrap();
            let sock = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
            sock.connect(&addr).unwrap();
            let peer = lst.accept().unwrap().0;
            let _ = std::fs::remove_file(&path);
            (sock, peer)
        }

        /// Registers a stream that waits for input with socket state notifications.
        /// Returns `None` if they are not available.
        fn register(
            reactor: &Reactor,
            sock: Socket,
            cfg: SharedCfg,
        ) -> Option<(Io, StreamCtl, StreamOps)> {
            let (io, ctl, ops, _) = register_socket(reactor, true, false, cfg, sock);
            if ops.0.with(|st| st.streams[ctl.id].ops.read().is_notified()) {
                Some((io, ctl, ops))
            } else {
                eprintln!("socket state notifications are not available, skipped");
                cleanup(&ops);
                None
            }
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

        fn dispatch_until(reactor: &Reactor, mut done: impl FnMut() -> bool) {
            for _ in 0..500 {
                if done() {
                    return;
                }
                reactor.dispatch(10);
            }
            panic!("condition not reached");
        }

        fn is_close_only(ops: &StreamOps, ctl: &StreamCtl) -> bool {
            ops.0
                .with(|st| st.streams[ctl.id].ops.read().is_close_only())
        }

        /// Runs what the reactor does before it waits, without handling packets.
        fn before_wait(ops: &StreamOps) {
            StreamOpsHandler {
                inner: ops.0.clone(),
            }
            .before_wait();
        }

        /// Pauses reads as a dispatcher and the io task do, returns the waker of the
        /// dispatcher.
        fn pause(io: &Io, ctl: &StreamCtl) -> Arc<Woken> {
            let woken = Arc::new(Woken::default());
            let waker = woken.clone().into();
            assert!(
                io.poll_read_pause(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            ctl.pause();
            assert!(!io.is_read_closed());
            woken
        }

        /// Resumes reads until eof, returns the number of bytes received.
        fn resume_until_eof(reactor: &Reactor, io: &Io, ctl: &StreamCtl) -> usize {
            let mut received = 0;
            dispatch_until(reactor, || {
                received += io.with_read_dst(|buf| buf.take().len());
                if !io.is_read_eof() {
                    ctl.read();
                }
                io.is_read_eof()
            });
            received + io.with_read_dst(|buf| buf.take().len())
        }

        /// Shuts the write half of the peer, or closes it.
        fn close(peer: Socket, half: bool) -> Option<Socket> {
            if half {
                peer.shutdown(Shutdown::Write).unwrap();
                Some(peer)
            } else {
                None
            }
        }

        /// STATEMENT: A peer that closes while reads are paused is reported once and wakes
        /// the dispatcher. The connection stays open, input that is still queued is not
        /// read until reads resume.
        ///
        /// HOW:
        /// - For a TCP and a Unix stream, with a half-close and a close: drain the socket
        ///   and pause, then close the peer, without input, right behind 5000 bytes, and
        ///   after the notification for 5000 bytes was delivered.
        /// - Dispatch until `is_read_closed()`. Expect a woken dispatcher and an active
        ///   `Io` without input or eof.
        /// - Pause again, run `before_wait()` and wait 20 ms, expect no further packet.
        /// - Resume reads and expect the input followed by eof.
        #[ntex::test]
        async fn close_while_paused_is_reported() {
            let reactor = Reactor::new().unwrap();

            for pair in PAIRS {
                for (size, delivered) in [(0, false), (5000, false), (5000, true)] {
                    for half in [true, false] {
                        let (sock, mut peer) = pair();
                        let Some((io, ctl, ops)) = register(&reactor, sock, SharedCfg::default())
                        else {
                            return;
                        };
                        ctl.read();
                        let woken = pause(&io, &ctl);

                        peer.write_all(&vec![b'x'; size]).unwrap();
                        if delivered {
                            dispatch_until(&reactor, || is_close_only(&ops, &ctl));
                        }
                        let peer = close(peer, half);
                        dispatch_until(&reactor, || io.is_read_closed());

                        assert!(woken.0.load(Ordering::Relaxed), "dispatcher was not woken");
                        assert!(io.is_active(), "close stopped the stream");
                        assert!(!io.is_read_eof(), "read during a pause");
                        assert_eq!(io.read_dst_size(), 0, "read during a pause");

                        ctl.pause();
                        before_wait(&ops);
                        std::thread::sleep(Duration::from_millis(20));
                        assert!(take_packets(&reactor).is_empty(), "reported again");

                        assert_eq!(resume_until_eof(&reactor, &io, &ctl), size);
                        drop(peer);
                    }
                }
            }
        }

        /// STATEMENT: A close is reported if it happened before the stream was registered
        /// and reads are paused before the first one.
        ///
        /// HOW:
        /// - For a TCP and a Unix socket, without input and with 5000 bytes: close the peer,
        ///   wait 20 ms, then register the socket and pause.
        /// - Dispatch until `is_read_closed()`, expect nothing read.
        /// - Resume reads and expect the input followed by eof.
        #[ntex::test]
        async fn close_before_registration_is_reported() {
            let reactor = Reactor::new().unwrap();

            for pair in PAIRS {
                for size in [0, 5000] {
                    let (sock, mut peer) = pair();
                    peer.write_all(&vec![b'x'; size]).unwrap();
                    drop(peer);
                    std::thread::sleep(Duration::from_millis(20));

                    let Some((io, ctl, _ops)) = register(&reactor, sock, SharedCfg::default())
                    else {
                        return;
                    };
                    pause(&io, &ctl);
                    dispatch_until(&reactor, || io.is_read_closed());
                    assert_eq!(io.read_dst_size(), 0, "read during a pause");
                    assert_eq!(resume_until_eof(&reactor, &io, &ctl), size);
                }
            }
        }

        /// STATEMENT: A half-close behind more input than read backpressure admits is
        /// reported once the reads stop.
        ///
        /// HOW:
        /// - For a TCP and a Unix stream with 1 KiB of read backpressure, send 32 KiB from
        ///   the peer, shut its write half and wait 20 ms.
        /// - Let a direct read find the input, and the notification of a stream that
        ///   drained its socket before.
        /// - Dispatch until `is_read_closed()`, expect only a part of the input and no eof.
        /// - Resume reads and expect all input followed by eof.
        #[ntex::test]
        async fn half_close_behind_backpressure_is_reported() {
            const SIZE: usize = 32 * 1024;

            let reactor = Reactor::new().unwrap();
            for pair in PAIRS {
                for direct in [true, false] {
                    let (sock, mut peer) = pair();
                    let Some((io, ctl, _ops)) = register(&reactor, sock, small_reads()) else {
                        return;
                    };
                    if !direct {
                        ctl.read();
                    }
                    peer.write_all(&vec![b'x'; SIZE]).unwrap();
                    peer.shutdown(Shutdown::Write).unwrap();
                    std::thread::sleep(Duration::from_millis(20));
                    if direct {
                        ctl.read();
                    }

                    dispatch_until(&reactor, || io.is_read_closed());
                    let received = io.with_read_dst(|buf| buf.take().len());
                    assert!(received > 0 && received < SIZE, "{received}");
                    assert!(!io.is_read_eof());
                    assert_eq!(received + resume_until_eof(&reactor, &io, &ctl), SIZE);
                }
            }
        }

        /// STATEMENT: A close is reported if reads are paused after one stopped at
        /// `READ_BUDGET`, and the packet that would continue it does not read.
        ///
        /// HOW:
        /// - Fill the socket with more than twice the budget and read, pause and read again,
        ///   expect input left in the socket.
        /// - Run `before_wait()`, expect the notifications unchanged, reads are not paused.
        /// - Pause, close the peer and dispatch until `is_read_closed()`, expect nothing
        ///   more read.
        /// - Resume reads and expect all input followed by eof.
        #[ntex::test]
        async fn close_behind_read_budget_is_reported() {
            let page = BytePageSize::Size16;
            let cfg = SharedCfg::new("BUDGET").add(
                IoConfig::default()
                    .set_read_size(page, page)
                    .set_read_backpressure(8 * ops::READ_BUDGET),
            );
            let reactor = Reactor::new().unwrap();
            let (sock, peer) = tcp_pair();
            let raw = sock.as_raw_socket() as WinSock::SOCKET;
            let Some((io, ctl, ops)) = register(&reactor, sock, cfg.into()) else {
                return;
            };
            let mut peer = peer.into();
            let sent = fill(raw, &mut peer, 4 * ops::READ_BUDGET);
            ctl.read();
            ctl.pause();
            ctl.read();
            let received = io.read_dst_size();
            assert!(received >= 2 * ops::READ_BUDGET && received < sent);
            before_wait(&ops);
            assert!(!is_close_only(&ops, &ctl), "changed while reads run");

            pause(&io, &ctl);
            drop(peer);
            dispatch_until(&reactor, || io.is_read_closed());
            assert_eq!(io.read_dst_size(), received, "read during a pause");
            assert_eq!(resume_until_eof(&reactor, &io, &ctl), sent);
        }

        /// STATEMENT: A reset while reads are paused, or stopped by read backpressure,
        /// stops the stream with the socket error and is not reported as a close of the
        /// sending side.
        ///
        /// HOW:
        /// - For a TCP and a Unix stream: drain the socket and pause, send 5000 bytes from
        ///   the peer and reset the connection, right away and after the notification for
        ///   the input was delivered.
        /// - Do the same for a stream with 1 KiB of read backpressure, after 32 KiB of
        ///   input stopped its reads.
        /// - Expect the peer-gone status with `WSAECONNRESET`, and `is_read_closed()`
        ///   unset.
        #[ntex::test]
        async fn reset_while_paused_stops() {
            let reactor = Reactor::new().unwrap();

            for pair in PAIRS {
                for (backpressure, delivered) in [(false, false), (false, true), (true, false)] {
                    let cfg = if backpressure {
                        small_reads()
                    } else {
                        SharedCfg::default()
                    };
                    let (sock, mut peer) = pair();
                    let Some((io, ctl, ops)) = register(&reactor, sock, cfg) else {
                        return;
                    };
                    if backpressure {
                        peer.write_all(&vec![b'x'; 32 * 1024]).unwrap();
                        ctl.read();
                        dispatch_until(&reactor, || is_close_only(&ops, &ctl));
                    } else {
                        ctl.read();
                        pause(&io, &ctl);
                        peer.write_all(&[b'x'; 5000]).unwrap();
                        if delivered {
                            dispatch_until(&reactor, || is_close_only(&ops, &ctl));
                        }
                    }
                    assert!(io.is_active());

                    peer.set_linger(Some(Duration::ZERO)).unwrap();
                    drop(peer);
                    dispatch_until(&reactor, || !io.is_active());
                    let st = std::future::poll_fn(|cx| io.poll_status_update(cx)).await;
                    let IoStatusUpdate::PeerGone(Some(err)) = st else {
                        panic!("unexpected status {st:?}");
                    };
                    assert_eq!(err.raw_os_error(), Some(WinSock::WSAECONNRESET));
                    assert!(!io.is_read_closed(), "reset was reported as a close");
                }
            }
        }

        /// STATEMENT: A notification left over from an earlier socket in the same slot does
        /// not report a close of a paused stream, nor hides the real one.
        ///
        /// HOW:
        /// - Drain and pause a stream, then deliver `HANGUP` and `ERR` events for it while
        ///   the peer is connected. Expect an active `Io` and no close.
        /// - Close the peer and dispatch until `is_read_closed()`.
        #[ntex::test]
        async fn stale_close_notification_is_ignored() {
            let reactor = Reactor::new().unwrap();

            for pair in PAIRS {
                let (sock, peer) = pair();
                let Some((io, ctl, ops)) = register(&reactor, sock, SharedCfg::default()) else {
                    return;
                };
                ctl.read();
                pause(&io, &ctl);

                let mut handler = StreamOpsHandler {
                    inner: ops.0.clone(),
                };
                for events in [
                    WinSock::SOCK_NOTIFY_EVENT_HANGUP,
                    WinSock::SOCK_NOTIFY_EVENT_ERR,
                ] {
                    handler.notified(ctl.id, events);
                    assert!(io.is_active());
                    assert!(!io.is_read_closed());
                }

                drop(peer);
                dispatch_until(&reactor, || io.is_read_closed());
            }
        }

        /// STATEMENT: Notifications are changed only for a pause that has unread input, and
        /// new input is reported again once reads resume.
        ///
        /// HOW:
        /// - Three times for a TCP and a Unix stream: drain the socket, pause and run
        ///   `before_wait()`, expect the notifications unchanged.
        /// - Send a byte and dispatch until they report only the close.
        /// - Resume, expect the byte read and the notifications changed back.
        /// - Send another byte, expect it read by dispatching alone.
        /// - Pause, close the `Io`, send a byte and dispatch it, expect no change.
        #[ntex::test]
        async fn notifications_change_only_with_unread_input() {
            let reactor = Reactor::new().unwrap();

            for pair in PAIRS {
                let (sock, mut peer) = pair();
                let Some((io, ctl, ops)) = register(&reactor, sock, SharedCfg::default()) else {
                    return;
                };
                for _ in 0..3 {
                    ctl.read();
                    ctl.pause();
                    before_wait(&ops);
                    assert!(!is_close_only(&ops, &ctl), "changed without unread input");

                    peer.write_all(b"x").unwrap();
                    dispatch_until(&reactor, || is_close_only(&ops, &ctl));
                    assert_eq!(io.read_dst_size(), 0, "read during a pause");

                    ctl.read();
                    assert!(!is_close_only(&ops, &ctl));
                    assert_eq!(io.with_read_dst(BytesMut::take), b"x".as_ref());

                    peer.write_all(b"y").unwrap();
                    dispatch_until(&reactor, || io.read_dst_size() != 0);
                    assert_eq!(io.with_read_dst(BytesMut::take), b"y".as_ref());
                }

                ctl.pause();
                io.close();
                peer.write_all(b"z").unwrap();
                std::thread::sleep(Duration::from_millis(20));
                reactor.dispatch(0);
                before_wait(&ops);
                assert!(!is_close_only(&ops, &ctl), "changed for a closing stream");
            }
        }

        /// STATEMENT: Reads that stop with unread input and resume before the reactor waits
        /// do not change the notifications, a stop that lasts until then does.
        ///
        /// HOW:
        /// - For a TCP and a Unix stream with 1 KiB of read backpressure, send 16 KiB. Take
        ///   the input and read again until the socket is drained. Expect at least three
        ///   stops with the notifications unchanged.
        /// - Pause and run `before_wait()`, expect no change for the drained socket.
        /// - Send 16 KiB and read until the first stop, expect a change by `before_wait()`
        ///   only.
        /// - Resume, stop again and free the stream, expect `before_wait()` to skip it.
        #[ntex::test]
        async fn notifications_change_only_before_wait() {
            const SIZE: usize = 16 * 1024;

            let reactor = Reactor::new().unwrap();
            for pair in PAIRS {
                let (sock, mut peer) = pair();
                let Some((io, ctl, ops)) = register(&reactor, sock, small_reads()) else {
                    return;
                };

                peer.write_all(&[b'x'; SIZE]).unwrap();
                std::thread::sleep(Duration::from_millis(20));
                let (mut received, mut stops) = (0, 0);
                loop {
                    ctl.read();
                    assert!(!is_close_only(&ops, &ctl), "changed before the wait");
                    let size = io.with_read_dst(|buf| buf.take().len());
                    if size == 0 {
                        break;
                    }
                    received += size;
                    stops += 1;
                }
                assert_eq!(received, SIZE);
                assert!(stops >= 3, "{stops}");
                ctl.pause();
                before_wait(&ops);
                assert!(!is_close_only(&ops, &ctl), "changed without unread input");

                peer.write_all(&[b'x'; SIZE]).unwrap();
                std::thread::sleep(Duration::from_millis(20));
                ctl.read();
                assert!(!is_close_only(&ops, &ctl), "changed before the wait");
                before_wait(&ops);
                assert!(is_close_only(&ops, &ctl));

                io.with_read_dst(BytesMut::take);
                ctl.read();
                assert!(!is_close_only(&ops, &ctl));
                assert!(!ops.0.paused.is_empty());
                let id = ctl.id;
                drop(ctl);
                drop(io);
                assert!(ops.0.with(|st| st.streams.get(id).is_none()));
                before_wait(&ops);
                assert!(ops.0.paused.is_empty());
            }
        }
    }
}
