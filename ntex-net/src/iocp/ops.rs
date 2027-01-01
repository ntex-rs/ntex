#![allow(clippy::cast_possible_wrap)]
use std::{cmp, io, mem, os::windows::io::RawSocket, ptr, rc::Rc, task::Poll};

use windows_sys::Win32::{
    Foundation::{ERROR_IO_PENDING, ERROR_NOT_FOUND, ERROR_OPERATION_ABORTED, GetLastError},
    Networking::WinSock::{
        MSG_PEEK, POLLERR, POLLHUP, SOCK_NOTIFY_EVENT_ERR, SOCK_NOTIFY_EVENT_HANGUP, SOCKET_ERROR,
        WSABUF, WSAECONNABORTED, WSAECONNRESET, WSAENETRESET, WSAETIMEDOUT, WSAEWOULDBLOCK,
        WSAPOLLFD, WSAPoll, WSARecv, WSASend,
    },
    System::IO::{CancelIoEx, OVERLAPPED},
};

#[cfg(test)]
use tests::recv;
#[cfg(not(test))]
use windows_sys::Win32::Networking::WinSock::recv;

use ntex_bytes::{BufMut, BytePages};
use ntex_io::{IoContext, IoTaskStatus};

use super::reactor::{NotifyOn, RESUME_READ, RESUME_WRITE, Resumer};
use super::{Op, Overlapped};
use crate::helpers::{Queue, syscall};

pub(crate) const RD_OP: u32 = 1;
pub(crate) const WR_OP: u32 = 2;
const MAX_WRITE_BUFS: usize = 32;
/// Bytes sent at once, the kernel locks the pages of a send in memory.
const MAX_WRITE_SIZE: usize = 256 * 1024;
/// Bytes read per reactor turn at most. Reading continues in a later turn, so
/// a peer that keeps the socket filled does not hold up the other streams,
/// tasks and timers, see [`Resumer`].
pub(crate) const READ_BUDGET: usize = 256 * 1024;
/// Bytes sent per reactor turn at most, see [`READ_BUDGET`].
pub(crate) const WRITE_BUDGET: usize = 256 * 1024;

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug)]
    struct Flags: u16 {
        const WAITING     = 0b0000_0001;
        const CLOSING     = 0b0000_0010;
        /// The socket could not be switched to non-blocking mode, so it is
        /// only read once the kernel reported it readable.
        const BLOCKING    = 0b0000_0100;
        /// Reading is paused, by the io layer or by the read status, a recv
        /// that completes or a notification that arrives meanwhile is not
        /// followed by a read.
        const PAUSED      = 0b0000_1000;
        /// Input is reported by socket state notifications instead of a
        /// zero-byte recv.
        const NOTIFY      = 0b0001_0000;
        /// A read returned eof, the receive queue is empty and stays empty.
        const EOF         = 0b0010_0000;
        /// The connection is gone, a read failed or the socket reported it
        /// during a pause, see `is_reset()`.
        const RESET       = 0b0100_0000;
        /// The operation stopped at its budget, and a packet that resumes it
        /// is queued, see `resume_later()`.
        const RESUMING    = 0b1000_0000;
        /// The last read found the socket empty and no notification arrived
        /// since, so the next change is reported, the peer's close included.
        const DRAINED     = 0b0001_0000_0000;
        /// Notifications report only the peer's close, see `watch_close()`.
        const CLOSE_ONLY  = 0b0010_0000_0000;
        /// The peer's close was reported during a pause.
        const PEER_CLOSED = 0b0100_0000_0000;
        /// The stream is queued for `before_wait()`, see `watch_close()`.
        const QUEUED      = 0b1000_0000_0000;
    }
}

/// Stops an operation at its budget: queues a packet with `events` that
/// resumes it in a later reactor turn, unless one is queued already.
///
/// Returns `false` if no packet could be queued, the operation then goes on.
fn resume_later(flags: &mut Flags, resumer: Option<&Resumer>, events: u32) -> bool {
    if flags.contains(Flags::RESUMING) {
        return true;
    }
    let queued = resumer.is_some_and(|r| r.post(events));
    if queued {
        flags.insert(Flags::RESUMING);
    }
    queued
}

/// Flags of a read that failed with `err`: `EOF | RESET` if the connection is
/// gone, reset by the peer or aborted locally after a timeout or a failed
/// keep-alive probe, otherwise none.
///
/// Such a socket has no input left to drain, and shutting it down would fail.
fn ended_by(err: &io::Error) -> Flags {
    match err.raw_os_error() {
        Some(WSAECONNRESET | WSAECONNABORTED | WSAENETRESET | WSAETIMEDOUT) => {
            Flags::EOF | Flags::RESET
        }
        _ => Flags::empty(),
    }
}

/// Waits for input with a zero-byte recv, so the kernel holds no buffer.
///
/// # Safety
///
/// `overlapped` must be the header of a live read op without a recv in flight.
unsafe fn wait_input(io: RawSocket, overlapped: *mut OVERLAPPED) -> Poll<io::Result<()>> {
    debug_assert!(!overlapped.is_null(), "recv without a read header");
    let lpbufs = [WSABUF {
        len: 0,
        buf: ptr::null_mut(),
    }];
    let mut size = 0;
    let mut flags = 0;
    // SAFETY: Winsock copies the zero-length descriptor; the driver retains the header
    // until completion, and the stack outputs are used only during this call.
    let result = unsafe {
        WSARecv(
            io as _,
            ptr::from_ref(&lpbufs[0]),
            1,
            &raw mut size,
            &raw mut flags,
            overlapped,
            None,
        )
    };
    winsock_result(result)
}

/// Returns the error of a failed connection, which `SO_ERROR` does not report.
fn socket_error(io: RawSocket) -> io::Error {
    let mut buf = 0u8;
    // SAFETY: the live non-blocking socket writes at most one byte into `buf`
    let res = unsafe { recv(io as _, &raw mut buf, 1, MSG_PEEK) };
    if res == SOCKET_ERROR {
        io::Error::last_os_error()
    } else {
        io::ErrorKind::ConnectionReset.into()
    }
}

#[derive(Debug)]
pub(crate) struct ReadOperation {
    id: usize, // idx for StreamItem
    io: RawSocket,
    ctx: IoContext,
    flags: Flags,
    /// Resumes reading after the budget, `None` reads without one
    resumer: Option<Resumer>,
    /// Streams to call `before_wait()` for, set for a notified stream
    paused: Option<Rc<Queue<usize>>>,
}

impl ReadOperation {
    /// Creates the read operation of a socket.
    ///
    /// `nonblocking` tells whether the socket is in non-blocking mode, which
    /// lets it be read without waiting for the kernel to report it readable.
    /// Without a `resumer`, a read goes on until the socket is drained.
    pub(crate) fn new(
        id: usize,
        io: RawSocket,
        ctx: IoContext,
        nonblocking: bool,
        resumer: Option<Resumer>,
    ) -> Self {
        Self {
            id,
            io,
            ctx,
            flags: if nonblocking {
                Flags::empty()
            } else {
                Flags::BLOCKING
            },
            resumer,
            paused: None,
        }
    }

    pub(crate) fn tag(&self) -> &'static str {
        self.ctx.tag()
    }

    /// The connection's shutdown timeout, it bounds the wait for cancelled
    /// operations too.
    pub(crate) fn shutdown_timeout(&self) -> ntex_util::time::Seconds {
        self.ctx.shutdown_timeout()
    }

    /// Marks a recv as in flight without issuing one, so that the kernel never
    /// completes it, as when a cancel does not take.
    #[cfg(test)]
    pub(crate) fn fake_pending(&mut self) {
        self.flags.insert(Flags::WAITING);
    }

    /// Reads as if the socket could not be switched to non-blocking mode.
    #[cfg(test)]
    pub(crate) fn fake_blocking(&mut self) {
        self.flags.insert(Flags::BLOCKING);
    }

    /// Whether a recv is in flight, so the kernel still owns this operation.
    pub(crate) fn is_pending(&self) -> bool {
        self.flags.contains(Flags::WAITING)
    }

    /// Drops the parts of a leaked operation that the kernel does not use.
    ///
    /// A recv in flight is zero-byte, the kernel only completes into the
    /// operation's header, see `OpPairBox::leak()`.
    ///
    /// # Safety
    ///
    /// `this` points to a live operation in a leaked allocation, which is not
    /// used afterwards.
    pub(crate) unsafe fn release_leaked(this: *mut Self) {
        // SAFETY: the caller gives up the operation, each field is read once
        // and the allocation is never dropped
        unsafe {
            drop(ptr::read(&raw const (*this).ctx));
            drop(ptr::read(&raw const (*this).resumer));
            drop(ptr::read(&raw const (*this).paused));
        }
    }

    /// Whether the socket could not be switched to non-blocking mode.
    pub(crate) fn is_blocking(&self) -> bool {
        self.flags.contains(Flags::BLOCKING)
    }

    /// Whether a read returned eof, or the connection was found gone, so the
    /// receive queue is empty.
    pub(crate) fn is_eof(&self) -> bool {
        self.flags.contains(Flags::EOF)
    }

    /// Whether the connection was found reset or aborted.
    pub(crate) fn is_reset(&self) -> bool {
        self.flags.contains(Flags::RESET)
    }

    /// Whether input is reported by socket state notifications.
    #[cfg(test)]
    pub(crate) fn is_notified(&self) -> bool {
        self.flags.contains(Flags::NOTIFY)
    }

    /// Waits for input with socket state notifications instead of a zero-byte
    /// recv, the socket is registered for them.
    ///
    /// [`before_wait()`](Self::before_wait) must be called for the streams in
    /// `paused` before the reactor waits for completions.
    pub(crate) fn use_notifications(&mut self, paused: Rc<Queue<usize>>) {
        self.flags.insert(Flags::NOTIFY);
        self.paused = Some(paused);
    }

    /// Whether notifications report only the peer's close.
    #[cfg(test)]
    pub(crate) fn is_close_only(&self) -> bool {
        self.flags.contains(Flags::CLOSE_ONLY)
    }

    /// Handles the socket state notification `events`.
    ///
    /// Reads the input, or the error, unless closing. While reading is paused
    /// the input stays in the socket, and only the peer's close is reported.
    ///
    /// # Safety
    ///
    /// Same as for [`read`](Self::read).
    pub(crate) unsafe fn notified(this: *mut Self, overlapped: *mut OVERLAPPED, events: u32) {
        // SAFETY: the caller guarantees `this` is live and not borrowed, the
        // borrow ends before the read and the `IoContext` calls
        let rd = unsafe { &mut *this };
        #[cfg(feature = "trace")]
        log::trace!(
            "{}: RcvNotify({}) {events:#x} {:?}",
            rd.ctx.tag(),
            rd.io,
            rd.flags
        );
        if rd.flags.contains(Flags::CLOSING) {
            return;
        }
        if !rd.flags.contains(Flags::PAUSED) {
            // SAFETY: guaranteed by the caller
            unsafe { Self::read(this, overlapped) };
            return;
        }

        rd.flags.remove(Flags::DRAINED);
        if let Some(res) = rd.peer_closed(events) {
            let ctx = rd.ctx.clone();
            match res {
                Ok(()) => ctx.read_closed(),
                Err(err) => ctx.stop(Some(err)),
            }
        } else {
            rd.watch_close();
        }
    }

    /// The packet queued when reading stopped at its budget arrived, reads on
    /// unless reading is paused or closing.
    ///
    /// # Safety
    ///
    /// Same as for [`read`](Self::read).
    pub(crate) unsafe fn resumed(this: *mut Self, overlapped: *mut OVERLAPPED) {
        // SAFETY: the caller guarantees `this` is live and not borrowed, the
        // borrow ends before the read
        let rd = unsafe { &mut *this };
        rd.flags.remove(Flags::RESUMING);
        if !rd.flags.intersects(Flags::PAUSED | Flags::CLOSING) {
            // SAFETY: guaranteed by the caller
            unsafe { Self::read(this, overlapped) };
        }
    }

    /// Makes sure that the peer's close is reported while reading is paused.
    ///
    /// A drained socket reports it already. With unread input the close may
    /// have been missed, see [`NotifyOn::Input`], so the notifications are
    /// changed until [`read`](Self::read) resumes.
    ///
    /// Each change is a syscall, and read backpressure mostly ends in the
    /// reactor turn it started in. So this only queues the stream, and
    /// [`before_wait()`](Self::before_wait) makes the change if it is still
    /// needed.
    fn watch_close(&mut self) {
        if self.may_miss_close()
            && !self.flags.contains(Flags::QUEUED)
            && let Some(paused) = &self.paused
        {
            paused.push(self.id);
            self.flags.insert(Flags::QUEUED);
        }
    }

    /// Whether the peer's close may not be reported while reading is paused.
    fn may_miss_close(&self) -> bool {
        self.flags.contains(Flags::NOTIFY)
            && !self.flags.intersects(
                Flags::DRAINED
                    | Flags::CLOSE_ONLY
                    | Flags::PEER_CLOSED
                    | Flags::EOF
                    | Flags::CLOSING,
            )
    }

    /// Changes the notifications of a stream queued by
    /// [`watch_close()`](Self::watch_close), unless reading resumed meanwhile.
    pub(crate) fn before_wait(&mut self) {
        self.flags.remove(Flags::QUEUED);
        if self.flags.contains(Flags::PAUSED)
            && self.may_miss_close()
            && self.ctx.is_active()
            && let Some(resumer) = &self.resumer
        {
            match resumer.notify_on(self.io as _, NotifyOn::Close) {
                Ok(()) => self.flags.insert(Flags::CLOSE_ONLY),
                Err(err) => log::error!(
                    "{}: Cannot wait for the peer's close({}): {err:?}",
                    self.ctx.tag(),
                    self.io
                ),
            }
        }
    }

    /// Reverts [`watch_close()`](Self::watch_close), before the read that
    /// drains the socket.
    fn watch_input(&mut self) -> io::Result<()> {
        if self.flags.contains(Flags::CLOSE_ONLY)
            && let Some(resumer) = &self.resumer
        {
            resumer.notify_on(self.io as _, NotifyOn::Input)?;
            self.flags.remove(Flags::CLOSE_ONLY);
        }
        Ok(())
    }

    /// Checks whether the peer closed its sending side, or the connection
    /// failed, after `events` reported so.
    ///
    /// The events are not enough, they may be those of an earlier socket in
    /// the same slot, see `StreamOpsHandler::notified()`.
    fn peer_closed(&mut self, events: u32) -> Option<io::Result<()>> {
        if events & (SOCK_NOTIFY_EVENT_HANGUP | SOCK_NOTIFY_EVENT_ERR) == 0
            || self.flags.contains(Flags::EOF)
        {
            return None;
        }
        let mut fd = WSAPOLLFD {
            fd: self.io as _,
            events: 0,
            revents: 0,
        };
        // SAFETY: `fd` is a single descriptor that outlives the call, which does not wait
        let res = unsafe { WSAPoll(&raw mut fd, 1, 0) };
        if res <= 0 {
            None
        } else if fd.revents & POLLERR != 0 {
            self.flags.insert(Flags::EOF | Flags::RESET);
            Some(Err(socket_error(self.io)))
        } else if fd.revents & POLLHUP != 0 {
            self.flags.insert(Flags::PEER_CLOSED);
            Some(Ok(()))
        } else {
            None
        }
    }

    /// Pauses reading until the next `read()`.
    ///
    /// A recv in flight is left running: it is zero-byte, so it holds no
    /// buffer, and cancelling it would cost a syscall and a completion on every
    /// pause. If it completes during the pause, the input stays in the socket
    /// until reading resumes.
    pub(crate) fn pause(&mut self) {
        #[cfg(feature = "trace")]
        log::trace!(
            "{}: RcvPause({}) flags:{:?}",
            self.ctx.tag(),
            self.io,
            self.flags
        );
        self.flags.insert(Flags::PAUSED);
        self.watch_close();
    }

    /// Cancels the recv in flight for a close, its completion starts the close.
    /// Returns `true` if none is in flight.
    pub(crate) fn cancel(&mut self, overlapped: *mut OVERLAPPED) -> bool {
        if self.flags.contains(Flags::WAITING) {
            // a null pointer would cancel every operation of the socket
            debug_assert!(!overlapped.is_null(), "recv without a read header");
            #[cfg(feature = "trace")]
            log::trace!(
                "{}: RcvCancel({}) flags:{:?}",
                self.ctx.tag(),
                self.io,
                self.flags
            );

            #[cfg(test)]
            crate::helpers::close_calls::record(|c| c.cancel += 1);
            if let Err(err) = syscall!(
                BOOL,
                // SAFETY: The socket is not closed yet, and the header of a recv in flight is
                // alive. `CancelIoEx` only uses its address to find the recv.
                unsafe { CancelIoEx(self.io as _, overlapped) }
            ) {
                let e = err.raw_os_error();
                if e != Some(ERROR_NOT_FOUND as _) && e != Some(ERROR_OPERATION_ABORTED as _) {
                    // The recv is still live and the kernel still owns the
                    // operation, so fall through and wait for the completion
                    // rather than reporting the op as finished.
                    log::error!(
                        "{}: failed to cancel recv({}): {err:?}",
                        self.ctx.tag(),
                        self.io
                    );
                }
            }
            self.flags.insert(Flags::CLOSING);
            false
        } else {
            true
        }
    }

    /// Leaves the recv in flight, if any, to the close of the socket instead of
    /// cancelling it: `closesocket` aborts it, and its completion then only
    /// frees the item. Saves a `CancelIoEx`, and the close does not wait for the
    /// completion.
    ///
    /// The recv is zero-byte, so it takes no input from the drain of a graceful
    /// close.
    pub(crate) fn leave_to_close(&mut self) {
        if self.flags.contains(Flags::WAITING) {
            #[cfg(feature = "trace")]
            log::trace!(
                "{}: RcvLeftToClose({}) flags:{:?}",
                self.ctx.tag(),
                self.io,
                self.flags
            );
            self.flags.insert(Flags::CLOSING);
        }
    }

    /// Reads available input into the read buffer of the connection.
    ///
    /// Input is read in place with a non-blocking `recv`. Once the socket has
    /// no more input, a zero-byte overlapped recv is posted to wait for more,
    /// so no buffer is handed to the kernel while the connection is idle, and
    /// input that arrives while earlier input is still unconsumed is appended
    /// to it instead of going into a buffer of its own.
    ///
    /// Once `READ_BUDGET` is read, reading stops and continues in a later
    /// reactor turn, see [`Resumer`].
    ///
    /// `overlapped` is the read op's kernel header, null for a socket read
    /// through notifications, which never waits with a recv.
    ///
    /// `IoContext` calls run filters and wake tasks, and can terminate the
    /// connection, which drops its handle. These can access the op, so it is
    /// never borrowed across them, as for [`WriteOperation::write_with`].
    ///
    /// # Safety
    ///
    /// `this` must point to a live read op that is not borrowed for the
    /// duration of the call, and `overlapped` must be its kernel header, or
    /// null if it has none.
    pub(crate) unsafe fn read(this: *mut Self, overlapped: *mut OVERLAPPED) {
        let (io, ctx, blocking, notify, res) = {
            // SAFETY: the caller guarantees `this` is live and not borrowed,
            // the borrow ends before anything else runs
            let rd = unsafe { &mut *this };
            rd.flags.remove(Flags::PAUSED | Flags::DRAINED);
            if rd.flags.contains(Flags::WAITING) {
                return;
            }

            #[cfg(feature = "trace")]
            log::trace!("{}: Rcv({})", rd.ctx.tag(), rd.io);

            // both are fixed once the stream is registered
            let blocking = rd.flags.contains(Flags::BLOCKING);
            let notify = rd.flags.contains(Flags::NOTIFY);
            let res = rd.watch_input();
            (rd.io, rd.ctx.clone(), blocking, notify, res)
        };
        if let Err(err) = res {
            // new input would not be reported
            ctx.stop(Some(err));
            return;
        }

        // A blocking socket is only read once it has been reported readable
        let mut readable = !blocking;
        // bytes read by this call, see `READ_BUDGET`
        let mut total = 0;
        loop {
            if readable {
                if total >= READ_BUDGET {
                    // SAFETY: the op is live, and no other borrow of it is held
                    let rd = unsafe { &mut *this };
                    if resume_later(&mut rd.flags, rd.resumer.as_ref(), RESUME_READ) {
                        #[cfg(feature = "trace")]
                        log::trace!("{}: RcvBudget({})", rd.ctx.tag(), rd.io);
                        break;
                    }
                    total = 0;
                }
                // a read that fills the buffer is likely to leave more input
                // behind, a shorter one most likely drained the socket
                let mut drained = false;
                let mut found = Flags::empty();
                let st = ctx.with_read_buf(|buf| {
                    let chunk = buf.chunk_mut();
                    let len = i32::try_from(chunk.len()).unwrap_or(i32::MAX);
                    // SAFETY: The live socket writes at most `len` bytes into this borrowed spare chunk.
                    let res = unsafe { recv(io as _, chunk.as_mut_ptr(), len, 0) };
                    if res == SOCKET_ERROR {
                        let err = io::Error::last_os_error();
                        if err.raw_os_error() == Some(WSAEWOULDBLOCK) {
                            drained = true;
                            found = Flags::DRAINED;
                            Poll::Pending
                        } else {
                            found = ended_by(&err);
                            Poll::Ready(Err(err))
                        }
                    } else {
                        if res == 0 {
                            found = Flags::EOF;
                        }
                        let size = usize::try_from(res).unwrap_or_default();
                        // a queued FIN raises no edge after a short read, so a
                        // notified socket is read until it would block
                        drained = res < len && !notify;
                        total += size;
                        // SAFETY: winsock tells us how many bytes it read
                        unsafe { buf.advance_mut(size) };
                        Poll::Ready(Ok(size))
                    }
                });
                // SAFETY: the op is live, and no other borrow of it is held
                let rd = unsafe { &mut *this };
                rd.flags.insert(found);
                if st != IoTaskStatus::Io {
                    // Reading resumes only through `read()`, once the io
                    // layer reports read readiness again. A notification
                    // meanwhile must not read past the back-pressure.
                    rd.flags.insert(Flags::PAUSED);
                    rd.watch_close();
                    break;
                }
                if !drained && !blocking {
                    continue;
                }
            }

            // a notification reports more input, the socket is drained
            if notify {
                break;
            }

            // SAFETY: the caller guarantees the header belongs to this op,
            // which has no recv in flight
            match unsafe { wait_input(io, overlapped) } {
                // input is available already, completions are skipped on success
                Poll::Ready(Ok(())) => readable = true,
                Poll::Ready(Err(err)) => {
                    // SAFETY: the op is live, the borrow ends before the
                    // `IoContext` call
                    unsafe { (*this).flags.insert(ended_by(&err)) };
                    ctx.with_read_buf(|_| Poll::Ready(Err(err)));
                    break;
                }
                Poll::Pending => {
                    // SAFETY: the op is live, and no other borrow of it is held
                    unsafe { (*this).flags.insert(Flags::WAITING) };
                    break;
                }
            }
        }
    }

    pub(crate) fn completed(res: io::Result<usize>, optr: *mut Overlapped) -> Option<usize> {
        // SAFETY: RD_OP identifies a live read op
        let this = unsafe { Op::<Self>::data_from_overlapped(optr) };

        let failed = {
            // SAFETY: only the payload is borrowed, and the borrow ends before
            // the `IoContext` calls below, which can access the op
            let rd = unsafe { &mut *this };

            #[cfg(feature = "trace")]
            log::trace!(
                "{}: RcvDone({}) {res:?} {:?}",
                rd.ctx.tag(),
                rd.io,
                rd.flags
            );

            rd.flags.remove(Flags::WAITING);

            // The recv is zero-byte, it only reports that input is available.
            // The input stays in the socket, and a close discards it.
            if rd.flags.contains(Flags::CLOSING) {
                return Some(rd.id);
            }
            match res {
                Err(err) if err.raw_os_error() != Some(ERROR_OPERATION_ABORTED as _) => {
                    rd.flags.insert(ended_by(&err));
                    Some((rd.ctx.clone(), err))
                }
                // input is available, or the recv was cancelled. A paused read
                // resumes through `read()`, which then finds no recv in flight.
                _ if rd.flags.contains(Flags::PAUSED) => return None,
                _ => None,
            }
        };

        if let Some((ctx, err)) = failed {
            ctx.with_read_buf(|_| Poll::Ready(Err(err)));
        } else {
            // `read()` does not take the completion as readiness, a blocking
            // socket is re-checked with another zero-byte recv first. This
            // costs one call per input on the blocking fallback only, and a
            // recv cancelled from outside reports no input, so reading after
            // it would block the reactor.
            //
            // SAFETY: `optr` is the op's kernel header, and no borrow of the
            // op is held. The op stays live even if the read drops the
            // stream's `Handle`: the item is freed only once `StreamCtl` is
            // dropped too, which does not happen while a stream that is not
            // closing is dispatched, see `StreamOpsStorage::drop_stream()`.
            unsafe { Self::read(this, optr.cast()) };
        }
        None
    }
}

#[derive(Debug)]
pub(crate) struct WriteOperation {
    id: usize, // idx for StreamItem
    io: RawSocket,
    ctx: IoContext,
    flags: Flags,
    /// Output taken from the write buffer and not sent yet. The kernel reads
    /// from these pages while a send is in flight, so they are not modified
    /// until it completes.
    pages: BytePages,
    /// Resumes sending after the budget, `None` sends without one
    resumer: Option<Resumer>,
}

impl WriteOperation {
    /// Creates the write operation of a socket. Without a `resumer`, a write
    /// goes on until the output is sent or a send waits for the kernel.
    pub(crate) fn new(id: usize, io: RawSocket, ctx: IoContext, resumer: Option<Resumer>) -> Self {
        Self {
            id,
            io,
            ctx,
            flags: Flags::empty(),
            pages: BytePages::default(),
            resumer,
        }
    }

    #[cfg(test)]
    pub(crate) fn fake_pending(&mut self) {
        self.flags.insert(Flags::WAITING);
    }

    /// Marks a send of `pages` as in flight, without sending it.
    #[cfg(test)]
    pub(crate) fn fake_pending_with(&mut self, pages: &[&'static [u8]]) {
        for page in pages.iter().rev() {
            self.pages.prepend(ntex_bytes::Bytes::from_static(page));
        }
        self.flags.insert(Flags::WAITING);
    }

    /// Number of bytes taken from the write buffer and not sent yet.
    #[cfg(test)]
    pub(crate) fn unsent(&self) -> usize {
        self.pages.len()
    }

    /// Whether the send was cancelled for a close.
    #[cfg(test)]
    pub(crate) fn is_closing(&self) -> bool {
        self.flags.contains(Flags::CLOSING)
    }

    /// Whether a send is in flight, so the kernel still owns this operation.
    pub(crate) fn is_pending(&self) -> bool {
        self.flags.contains(Flags::WAITING)
    }

    /// Drops the parts of a leaked operation that the kernel does not use.
    ///
    /// The kernel completes into the operation's header, and reads the pages
    /// of a send in flight, see `OpPairBox::leak()`.
    ///
    /// # Safety
    ///
    /// `this` points to a live operation in a leaked allocation, which is not
    /// used afterwards.
    pub(crate) unsafe fn release_leaked(this: *mut Self) {
        // SAFETY: the caller gives up the operation, each field is read once
        // and the allocation is never dropped
        unsafe {
            if !(*this).is_pending() {
                drop(ptr::read(&raw const (*this).pages));
            }
            drop(ptr::read(&raw const (*this).ctx));
            drop(ptr::read(&raw const (*this).resumer));
        }
    }

    pub(crate) fn pause(&mut self, overlapped: *mut OVERLAPPED) -> bool {
        if self.flags.contains(Flags::WAITING) {
            if let Err(err) = syscall!(
                BOOL,
                // SAFETY: The socket is not closed yet, and the header of a send in flight is
                // alive. `CancelIoEx` only uses its address to find the send.
                unsafe { CancelIoEx(self.io as _, overlapped) }
            ) {
                let e = err.raw_os_error();
                if e != Some(ERROR_NOT_FOUND as _) && e != Some(ERROR_OPERATION_ABORTED as _) {
                    // The send is still live and the kernel still owns the queued
                    // pages, so fall through and wait for the completion rather
                    // than reporting the op as finished and closing under it.
                    log::error!(
                        "{}: failed to cancel send({}): {err:?}",
                        self.ctx.tag(),
                        self.io
                    );
                }
            }
            self.flags.insert(Flags::CLOSING);
            false
        } else {
            true
        }
    }

    /// Sends the unsent pages and the output in the write buffer.
    ///
    /// # Safety
    ///
    /// `this` must point to a live write op that is not borrowed for the
    /// duration of the call, and `overlapped` must be its kernel header.
    pub(crate) unsafe fn write(this: *mut Self, overlapped: *mut OVERLAPPED) {
        // SAFETY: the caller guarantees `this` is live and not borrowed, the
        // shared borrow ends before anything else runs
        let ctx = unsafe { (*this).ctx.clone() };
        // SAFETY: guaranteed by the caller
        unsafe { Self::write_with(this, &ctx, overlapped) };
    }

    /// The packet queued when sending stopped at its budget arrived, sends
    /// the rest unless the send was cancelled for a close.
    ///
    /// # Safety
    ///
    /// Same as for [`write`](Self::write).
    pub(crate) unsafe fn resumed(this: *mut Self, overlapped: *mut OVERLAPPED) {
        let closing = {
            // SAFETY: the caller guarantees `this` is live and not borrowed,
            // the borrow ends before the write
            let wr = unsafe { &mut *this };
            wr.flags.remove(Flags::RESUMING);
            wr.flags.contains(Flags::CLOSING)
        };
        if !closing {
            // SAFETY: guaranteed by the caller
            unsafe { Self::write(this, overlapped) };
        }
    }

    /// Sends output until a send waits for the kernel, nothing is left, or
    /// `WRITE_BUDGET` is spent.
    ///
    /// `IoContext` calls run filters, io callbacks and wakers, and these can
    /// write to the same stream through its `Handle`. So the op is never
    /// borrowed across them, only inside the write buffer closure, which
    /// runs after the pending output was processed.
    ///
    /// # Safety
    ///
    /// Same as for [`write`](Self::write).
    unsafe fn write_with(this: *mut Self, ctx: &IoContext, overlapped: *mut OVERLAPPED) {
        // bytes sent by this call, see `WRITE_BUDGET`
        let mut total = 0;
        loop {
            // SAFETY: `this` is live, nothing else borrows it while the
            // temporary shared borrow exists
            if unsafe { (*this).is_pending() } {
                return;
            }
            if total >= WRITE_BUDGET {
                // SAFETY: `this` is live, and no other borrow of it is held
                let wr = unsafe { &mut *this };
                if resume_later(&mut wr.flags, wr.resumer.as_ref(), RESUME_WRITE) {
                    #[cfg(feature = "trace")]
                    log::trace!("{}: WrtBudget({})", ctx.tag(), wr.io);
                    return;
                }
                total = 0;
            }
            let st = ctx.with_write_dst(|wrt| {
                // SAFETY: `this` is live, and the closure calls no code that
                // could write to the stream, so the borrow is exclusive
                let wr = unsafe { &mut *this };

                // A nested write, from a filter or callback that processed
                // pending output, may have started a send already. The op's
                // overlapped header must not be submitted twice.
                if wr.flags.contains(Flags::WAITING) {
                    return None;
                }

                #[cfg(feature = "trace")]
                log::trace!(
                    "{}: Wrt({}) size:{:?} unsent:{:?}",
                    ctx.tag(),
                    wr.io,
                    wrt.len(),
                    wr.pages.len()
                );

                // newer output is sent after the unsent pages
                wrt.move_to(&mut wr.pages);
                Some(send(wr.io, overlapped, &mut wr.flags, &mut wr.pages))
            });
            let Some(st) = st else {
                return;
            };
            if let Ok(size) = &st {
                total += size;
            }

            let status = ctx.update_write_status(st);
            // SAFETY: see the check at the top of the loop
            if !unsafe { (*this).resume(status) } {
                break;
            }
        }
    }

    /// Whether to send again. Unsent pages are sent even if the write buffer
    /// is empty, since they were already taken from it.
    fn resume(&self, status: IoTaskStatus) -> bool {
        match status {
            IoTaskStatus::Io => true,
            IoTaskStatus::Pause => !self.pages.is_empty(),
            IoTaskStatus::Stop => false,
        }
    }

    pub(crate) fn completed(res: io::Result<usize>, optr: *mut Overlapped) -> Option<usize> {
        // SAFETY: WR_OP identifies a live write op
        let this = unsafe { Op::<Self>::data_from_overlapped(optr) };

        let (ctx, st) = {
            // SAFETY: only the payload is borrowed, and the borrow ends before
            // the `IoContext` calls below, which can write to the stream
            let wr = unsafe { &mut *this };

            #[cfg(feature = "trace")]
            log::trace!("{}: WrtDone({}) {res:?}", wr.ctx.tag(), wr.io);

            wr.flags.remove(Flags::WAITING);
            if wr.flags.contains(Flags::CLOSING) {
                wr.pages.clear();
                return Some(wr.id);
            }
            (wr.ctx.clone(), sent(&mut wr.pages, res))
        };

        let status = ctx.update_write_status(st);
        // SAFETY: the op stays live even if the write drops the stream's
        // `Handle`, as for a read completion, see `ReadOperation::completed()`.
        // No borrow of the op is held.
        if unsafe { (*this).resume(status) } {
            // SAFETY: as above, `optr` is the op's kernel header
            unsafe { Self::write_with(this, &ctx, optr.cast()) };
        }
        None
    }
}

/// Sends up to `MAX_WRITE_BUFS` pages and `MAX_WRITE_SIZE` bytes.
fn send(
    io: RawSocket,
    overlapped: *mut OVERLAPPED,
    flags: &mut Flags,
    pages: &mut BytePages,
) -> io::Result<usize> {
    let mut bufs = [mem::MaybeUninit::<WSABUF>::uninit(); MAX_WRITE_BUFS];
    let mut num = 0;
    let mut size = 0;
    for chunk in pages.iter() {
        let len = cmp::min(chunk.len(), MAX_WRITE_SIZE - size);
        bufs[num].write(WSABUF {
            len: len as u32,
            buf: chunk.as_ptr().cast_mut(),
        });
        num += 1;
        size += len;
        if num == MAX_WRITE_BUFS || size == MAX_WRITE_SIZE {
            break;
        }
    }
    if num == 0 {
        return Ok(0);
    }

    let mut written = 0;
    // SAFETY: page data is stored on the heap, and the pages are not
    // modified until the send completes. WSASend copies the descriptors.
    let result = unsafe {
        WSASend(
            io as _,
            bufs.as_ptr().cast(),
            num as u32,
            &raw mut written,
            0,
            overlapped,
            None,
        )
    };

    match winsock_result(result) {
        Poll::Ready(Ok(())) => sent(pages, Ok(written as usize)),
        Poll::Ready(Err(err)) => sent(pages, Err(err)),
        Poll::Pending => {
            flags.insert(Flags::WAITING);
            Ok(0)
        }
    }
}

/// Removes sent bytes from the unsent pages. After an error nothing is
/// sent anymore, so the pages are dropped.
fn sent(pages: &mut BytePages, res: io::Result<usize>) -> io::Result<usize> {
    match res {
        Ok(0) => {
            pages.clear();
            Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write frame to transport",
            ))
        }
        Ok(written) => {
            pages.advance_to(cmp::min(written, pages.len()));
            Ok(written)
        }
        Err(err) => {
            pages.clear();
            Err(err)
        }
    }
}

/// Result of a failed socket call: pending if the operation was queued,
/// otherwise its error. A pipe or end-of-file error of a socket is an error,
/// not a zero-byte transfer.
pub(crate) fn winapi_result() -> Poll<io::Result<()>> {
    // SAFETY: `GetLastError` reads only the calling thread's error state.
    let error = unsafe { GetLastError() };
    if error == ERROR_IO_PENDING {
        Poll::Pending
    } else {
        Poll::Ready(Err(io::Error::from_raw_os_error(error.cast_signed())))
    }
}

pub(crate) fn win32_result(res: i32) -> Poll<io::Result<()>> {
    if res == 0 {
        winapi_result()
    } else {
        Poll::Ready(Ok(()))
    }
}

fn winsock_result(res: i32) -> Poll<io::Result<()>> {
    if res != 0 {
        winapi_result()
    } else {
        Poll::Ready(Ok(()))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::AtomicPtr, atomic::Ordering};
    use std::task::{Context, Wake, Waker};
    use std::{cell::Cell, cell::RefCell, rc::Rc};

    use ntex_io::{Handle, Io, IoCallbacks, IoContext, IoRef, IoStream};
    use ntex_service::cfg::SharedCfg;
    use windows_sys::Win32::{Foundation::SetLastError, Networking::WinSock};

    use super::*;
    use crate::iocp::OpBox;

    thread_local! {
        static RECV_ERROR: Cell<Option<i32>> = const { Cell::new(None) };
    }

    /// Fails the next `recv` of this thread with `code`. The failure is
    /// simulated, Miri cannot call Winsock.
    fn fail_next_recv(code: i32) {
        RECV_ERROR.set(Some(code));
    }

    /// `recv`, unless a test set its failure with `fail_next_recv()`.
    pub(super) unsafe fn recv(
        s: WinSock::SOCKET,
        buf: *mut u8,
        len: i32,
        flags: WinSock::SEND_RECV_FLAGS,
    ) -> i32 {
        if let Some(code) = RECV_ERROR.take() {
            // SAFETY: sets only the calling thread's error state
            unsafe { SetLastError(code.cast_unsigned()) };
            return SOCKET_ERROR;
        }
        // SAFETY: the caller upholds the contract of `recv`
        unsafe { WinSock::recv(s, buf, len, flags) }
    }

    struct TestStream<H>(Rc<RefCell<Option<IoContext>>>, H);

    struct TestHandle;

    impl Handle for TestHandle {}

    impl<H: Handle + 'static> IoStream for TestStream<H> {
        fn start(self, ctx: IoContext) -> Box<dyn Handle> {
            *self.0.borrow_mut() = Some(ctx);
            Box::new(self.1)
        }
    }

    /// Returns a connection with `handle` as its transport handle, and its
    /// transport context.
    fn connect(handle: impl Handle + 'static) -> (Io, IoContext) {
        let slot = Rc::new(RefCell::new(None));
        let io = Io::new(TestStream(Rc::clone(&slot), handle), SharedCfg::default());
        let ctx = slot.borrow_mut().take().unwrap();
        (io, ctx)
    }

    /// Returns a connection, its transport context, and a write op for it.
    fn write_op() -> (Io, IoContext, OpBox<WriteOperation>) {
        let (io, ctx) = connect(TestHandle);
        let op = OpBox::new(
            Overlapped::new(0, WR_OP),
            WriteOperation::new(0, 0, ctx.clone(), None),
        );
        (io, ctx, op)
    }

    /// Writes to the op once, as a nested write that submitted a send does:
    /// it takes pages and waits for the kernel.
    struct NestedSend(AtomicPtr<WriteOperation>);

    impl NestedSend {
        fn new(op: &OpBox<WriteOperation>) -> Self {
            Self(AtomicPtr::new(op.as_ptr()))
        }

        fn send(&self) {
            let this = self.0.swap(ptr::null_mut(), Ordering::Relaxed);
            if !this.is_null() {
                // SAFETY: the test keeps the op alive, and the code under test
                // holds no borrow of it while it calls into the io layer
                let wr = unsafe { &mut *this };
                wr.pages.extend_from_slice(b"nested");
                wr.flags.insert(Flags::WAITING);
            }
        }
    }

    impl IoCallbacks for NestedSend {
        fn before_processing(&self, _: &IoRef) {
            self.send();
        }

        fn after_processing(&self, _: &IoRef) {}
    }

    impl Wake for NestedSend {
        fn wake(self: Arc<Self>) {
            self.send();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.send();
        }
    }

    /// STATEMENT: A send that a nested write starts while pending output is
    /// processed is not followed by a second send with the same op.
    ///
    /// HOW:
    /// - Queue output, and register io callbacks that simulate a nested write
    ///   submitting a send once the output is processed.
    /// - Call `WriteOperation::write` and check that the op still waits with
    ///   only the nested send's pages, and the output stays in the buffer.
    /// - Under Miri this also checks that the nested write does not alias a
    ///   borrow of the op.
    #[test]
    fn miri_nested_send_during_processing_is_not_resubmitted() {
        let (io, ctx, op) = write_op();
        ctx.with_write_dst(|buf| buf.extend_from_slice(b"first"));
        io.register_filter_callbacks(NestedSend::new(&op));

        // SAFETY: the op is live and not borrowed
        unsafe { WriteOperation::write(op.as_ptr(), op.as_overlapped()) };

        assert!(op.is_pending());
        assert_eq!(op.unsent(), b"nested".len());
        assert_eq!(ctx.with_write_dst(|buf| buf.len()), b"first".len());
    }

    /// STATEMENT: A failed socket call reports its error, also a pipe, end-of-file or
    /// more-data error, and only `ERROR_IO_PENDING` means the operation was queued.
    ///
    /// HOW:
    /// - Set each error as the thread's last error before a failed `win32_result` and
    ///   `winsock_result` call.
    /// - Expect the call to report that error, and to be pending for `ERROR_IO_PENDING`.
    #[test]
    fn failed_socket_call_reports_error() {
        use windows_sys::Win32::Foundation::{
            ERROR_BROKEN_PIPE, ERROR_HANDLE_EOF, ERROR_MORE_DATA, SetLastError,
        };

        let failed: [fn() -> Poll<io::Result<()>>; 2] =
            [|| win32_result(0), || winsock_result(SOCKET_ERROR)];
        for call in failed {
            for code in [ERROR_BROKEN_PIPE, ERROR_HANDLE_EOF, ERROR_MORE_DATA] {
                // SAFETY: sets only the calling thread's error state
                unsafe { SetLastError(code) };
                let res = call();
                assert!(
                    matches!(&res, Poll::Ready(Err(e)) if e.raw_os_error() == Some(code.cast_signed())),
                    "{code}: {res:?}"
                );
            }
            // SAFETY: sets only the calling thread's error state
            unsafe { SetLastError(ERROR_IO_PENDING) };
            assert!(call().is_pending());
        }
    }

    /// STATEMENT: A send completion holds no borrow of the op while waking
    /// tasks, which may write to the stream, and the op does not resubmit
    /// over the send such a write started.
    ///
    /// HOW:
    /// - Mark a send of the queued output in flight, and wait for a full
    ///   flush with a waker that simulates a nested write submitting a send.
    /// - Complete the first send, which drains the output and wakes the
    ///   flush waiter.
    /// - Check that the op waits with the nested send's pages. Under Miri
    ///   this checks that the nested write does not alias a borrow of the op.
    #[test]
    fn miri_nested_send_on_completion_does_not_alias() {
        let (io, ctx, mut op) = write_op();
        ctx.with_write_dst(|buf| buf.extend_from_slice(b"first"));
        ctx.with_write_dst(|buf| buf.move_to(&mut op.pages));
        op.fake_pending();

        let waker = Waker::from(Arc::new(NestedSend::new(&op)));
        let mut cx = Context::from_waker(&waker);
        assert!(io.poll_flush(&mut cx, true).is_pending());

        let optr = op.as_overlapped().cast();
        assert_eq!(WriteOperation::completed(Ok(b"first".len()), optr), None);

        assert!(op.is_pending());
        assert_eq!(op.unsent(), b"nested".len());
    }

    /// A connection handle that reads the state of a read op once dropped, as
    /// the stream's handle does when a read terminates the connection.
    struct InspectOnDrop(Rc<Cell<*const ReadOperation>>);

    impl Handle for InspectOnDrop {}

    impl Drop for InspectOnDrop {
        fn drop(&mut self) {
            let op = self.0.replace(ptr::null());
            if !op.is_null() {
                // SAFETY: the test keeps the op alive, and the code under test
                // holds no borrow of it while it calls into the io layer
                let rd = unsafe { &*op };
                assert!(!rd.is_pending(), "{}: recv in flight", rd.tag());
            }
        }
    }

    /// STATEMENT: A read that finds the connection reset holds no borrow of
    /// the op while the io layer terminates the connection, which drops its
    /// handle, and the handle may read the op.
    ///
    /// HOW:
    /// - Register a handle that reads the op once dropped, and fail the next
    ///   recv with `WSAECONNRESET`.
    /// - Call `ReadOperation::read`, and check that the handle was dropped
    ///   and the op recorded the reset with no recv in flight.
    /// - Under Miri this checks that the handle does not alias a borrow of
    ///   the op.
    #[test]
    fn miri_read_reset_handle_drop_does_not_alias() {
        let seen = Rc::new(Cell::new(ptr::null()));
        let (_io, ctx) = connect(InspectOnDrop(Rc::clone(&seen)));
        let op = OpBox::new(
            Overlapped::new(0, RD_OP),
            ReadOperation::new(0, 0, ctx, true, None),
        );
        seen.set(op.as_ptr().cast_const());
        fail_next_recv(WSAECONNRESET);

        // SAFETY: the op is live and not borrowed
        unsafe { ReadOperation::read(op.as_ptr(), op.as_overlapped()) };

        assert!(seen.get().is_null(), "handle not dropped");
        assert!(op.is_reset() && op.is_eof() && !op.is_pending());
    }
}
