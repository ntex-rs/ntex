#![allow(clippy::cast_possible_wrap)]
use std::{cell::Cell, cmp, io, mem, os, os::fd::AsRawFd, rc::Rc, task::Poll};

use ntex_bytes::{BufMut, BytePages};
use ntex_io::{IoContext, IoTaskStatus};
use ntex_rt::Arbiter;
use slab::Slab;
use socket2::Socket;

use super::{Event, Handler, Key, PollMode, Reactor, ReactorApi};
use crate::helpers::{MSG_NOSIGNAL, Queue, syscall};

const MAX_WRITE_SIZE: usize = 256 * 1024;
const MAX_WRITE_ITEMS: usize = 32;
/// Output written per write attempt at most, see `StreamItem::write()`.
const WRITE_BUDGET: usize = 256 * 1024;
const READ_BUDGET: usize = 256 * 1024;

pub(super) struct StreamCtl {
    id: u32,
    inner: Rc<StreamOpsInner>,
}

pub(super) struct WeakStreamCtl {
    id: u32,
    inner: Rc<StreamOpsInner>,
}

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, PartialEq, Eq)]
    struct Flags: u16 {
        const RD          = 0b0000_0001;
        const WR          = 0b0000_0010;
        const DETACHED    = 0b0000_0100;
        /// Reads are paused while read interest stays armed, it is disarmed
        /// by the next readable event. A resume before new data arrives then
        /// needs neither an interest update nor a speculative read.
        const RD_PAUSED   = 0b0000_1000;
        const DROPPED_PRI = 0b0001_0000;
        const DROPPED_SEC = 0b0010_0000;
        /// Closing the socket cannot wait for a linger timeout: it was aborted
        /// with a zero timeout, or it reached the reactor without one.
        const NO_LINGER   = 0b0100_0000;
        /// A read returned eof or an error, the receive queue is empty for good
        const RD_EOF      = 0b1000_0000;
        /// The connection was reset or timed out, the socket is closed
        const RD_RESET    = 0b1_0000_0000;
        /// Deleted from the poller after its input ended or the peer hung up,
        /// while no interest was armed. The next interest adds it again,
        /// unlike `DETACHED`.
        const UNREGISTERED = 0b10_0000_0000;
        /// The poller reported `HUP` without an error: the peer is gone, but
        /// input it sent may still be queued. Reads return that input and then
        /// eof without blocking, writes fail at once.
        const HUP          = 0b100_0000_0000;
        /// The peer closed its sending side and the stream reported it. Input
        /// may still be queued.
        const RDHUP        = 0b1000_0000_0000;
        /// Input filled the receive buffer of a kqueue stream while its read
        /// interest was disarmed. A close stays unnoticed until a read makes
        /// room, see `StreamOpsInner::modify`. In practice that concerns Unix
        /// sockets, their buffer holds only 8 KiB on macOS.
        const RD_FULL      = 0b1_0000_0000_0000;
    }
}

/// Whether read interest ends with the read that returns eof, and a stream
/// whose input ended is deleted from the poller once no interest is left,
/// instead of having its interest disarmed.
///
/// Ended input stays readable, so the poller usually reports it again before
/// the teardown, and that report costs a disarm. On epoll the delete replaces
/// both, together with the delete before close, which saves a syscall per
/// connection closed by its peer. kqueue disarms with a change submitted by
/// the next wait, and closing the descriptor removes its filters, so a delete
/// would only add a syscall there.
const DELETE_ON_EOF: bool = cfg!(any(target_os = "linux", target_os = "android"));

/// Whether the poller is kqueue.
///
/// It differs from epoll in how it reports a closed peer:
///
/// - The event is readable and writable whatever the interest, as `HUP` is on
///   epoll.
/// - A reset looks like a close, only the socket knows the error.
/// - Without read interest a close is watched by a read filter that waits for
///   more input than the receive buffer holds. A full buffer reports it anyway.
const KQUEUE: bool = cfg!(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
));

/// Whether interest includes `RDHUP`, which reports a peer that closed its
/// sending side while read interest is disarmed.
const SUBSCRIBE_RDHUP: bool = KQUEUE || cfg!(any(target_os = "linux", target_os = "android"));

/// Whether `err` reports a connection that the kernel already closed.
fn is_reset(err: &io::Error) -> bool {
    matches!(err.raw_os_error(), Some(libc::ECONNRESET | libc::ETIMEDOUT))
}

/// How a stream reached the reactor.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) enum Origin {
    /// Converted from a stream of the application, which may have set a
    /// linger timeout.
    Converted,
    /// Opened by the reactor, or converted from a prepared stream, without a
    /// linger timeout.
    Prepared,
    /// Opened by a connect that keeps it attached to the reactor, without a
    /// linger timeout.
    Attached,
}

#[cfg(test)]
thread_local! {
    /// Socket options queried by stream teardown on this thread.
    static OPTION_QUERIES: Cell<usize> = const { Cell::new(0) };
}

/// Counts a socket option query of stream teardown, for tests.
fn count_option_query() {
    #[cfg(test)]
    OPTION_QUERIES.with(|queries| queries.set(queries.get() + 1));
}

enum IdType {
    Stream(u32),
    Weak(u32),
    Write(u32),
}

#[derive(Debug)]
pub(super) struct StreamItem {
    io: Socket,
    flags: Flags,
    ctx: IoContext,
    generation: u16,
}

/// The slab of all streams, `None` while it is in use or after cleanup.
type Streams = Option<Box<Slab<StreamItem>>>;

pub(crate) struct StreamOps(Rc<StreamOpsInner>);

struct StreamOpsHandler {
    inner: Rc<StreamOpsInner>,
}

struct StreamOpsInner {
    api: ReactorApi,
    mode: PollMode,
    /// `DELETE_ON_EOF`, tests enable it on every poller
    delete_on_eof: Cell<bool>,
    delayed_feed: Queue<IdType>,
    streams: Cell<Streams>,
    /// Generation of the next registered stream
    generation: Cell<u16>,
}

impl StreamOps {
    /// Get `StreamOps` instance from the current runtime, or create new one
    pub(crate) fn get(driver: &Reactor) -> Self {
        Arbiter::get_value(|| {
            let mut inner = None;
            driver.register(|api| {
                // Level-triggered interest stays armed after an event, so it
                // only has to be modified when it changes.
                let mode = if api.supports_level() {
                    PollMode::Level
                } else {
                    PollMode::Oneshot
                };
                let ops = Rc::new(StreamOpsInner {
                    api,
                    mode,
                    delete_on_eof: Cell::new(DELETE_ON_EOF),
                    delayed_feed: Queue::new(),
                    streams: Cell::new(Some(Box::new(Slab::new()))),
                    generation: Cell::new(0),
                });
                inner = Some(ops.clone());
                Box::new(StreamOpsHandler { inner: ops })
            });

            StreamOps(inner.unwrap())
        })
    }

    /// Registers a stream, `origin` tells how `io` reached the reactor.
    pub(crate) fn register(
        &self,
        io: Socket,
        origin: Origin,
        ctx: IoContext,
    ) -> (StreamCtl, WeakStreamCtl) {
        let fd = io.as_raw_fd();
        let generation = self.0.generation.get();
        self.0.generation.set(generation.wrapping_add(1));
        // Only an application stream can come with a linger timeout, the
        // close of other streams does not query it.
        let flags = if origin == Origin::Converted {
            Flags::RD
        } else {
            Flags::RD | Flags::NO_LINGER
        };
        let stream = self.0.with(move |streams| {
            let item = StreamItem {
                io,
                flags,
                ctx,
                generation,
            };
            StreamCtl {
                id: u32::try_from(streams.insert(item)).expect("Too many streams"),
                inner: self.0.clone(),
            }
        });
        let key = Key::new(stream.id, generation).id();

        // Read interest is armed from the start, a new connection almost
        // always reads first. The io task then finds `Flags::RD` set and needs
        // neither a speculative read nor an interest update.
        //
        // `HUP` and `ERR` are not subscribed, epoll reports them whatever the
        // interest. `RDHUP` has to be, see `StreamOpsInner::modify`.
        let mut event = Event::new(0, true, false);
        event.set_rd_interrupt(SUBSCRIBE_RDHUP);
        if origin == Origin::Attached {
            // The connect registration is taken over under the key of the
            // stream, which saves a delete and an add.
            // SAFETY: The stream owns the socket in `streams` and detaches it
            // before closing it, see `drop_stream`.
            unsafe {
                self.0
                    .api
                    .modify_with_mode_deferred(fd, key, event, self.0.mode);
            }
        } else {
            // SAFETY: The stream owns the socket in `streams` and detaches it
            // before closing it, see `drop_stream`.
            unsafe { self.0.api.attach_with_mode(fd, key, event, self.0.mode) };
        }

        let weak = WeakStreamCtl {
            id: stream.id,
            inner: self.0.clone(),
        };

        (stream, weak)
    }
}

impl Clone for StreamOps {
    fn clone(&self) -> Self {
        Self(self.0.clone())
    }
}

impl Handler for StreamOpsHandler {
    /// Apply a notification to a stream.
    ///
    /// A peer half-close is reported as readable, and the read that follows
    /// returns eof once buffered input is drained. A peer that closed its socket
    /// may be reported as `HUP` by epoll, its input is read the same way.
    ///
    /// No read follows while reads are paused, so eof could stay unnoticed for
    /// as long as the pause lasts. `RDHUP` announces it ahead of the input that
    /// is still queued, and is passed on with `IoContext::read_closed()`.
    fn event(&mut self, id: usize, ev: Event) {
        let key = Key::from_id(id);
        let id = key.idx;
        self.inner.with(|streams| {
            let Some(io) = streams
                .get_mut(id as usize)
                .filter(|io| io.generation == key.generation)
            else {
                return;
            };
            // kqueue reports read and write separately, an earlier event of
            // the same poll may have detached the stream.
            if io.flags.contains(Flags::DETACHED) {
                return;
            }
            let prev = io.flags & (Flags::RD | Flags::WR);
            let mut renew_rd = false;
            let mut renew_wr = false;
            #[cfg(feature = "trace")]
            log::trace!("{}: {:?}-Evt {ev:?} {:?}", io.tag(), io.fd(), io.flags);

            let hup = ev.is_interrupt() && !io.flags.contains(Flags::HUP);
            if hup {
                io.flags.insert(Flags::HUP);
            }
            // epoll reports `HUP` and `ERR` whatever the interest, as readable
            // and writable, and kqueue a closed peer. Only armed interest reads
            // or writes then, a read pause would be bypassed otherwise.
            let readable = ev.readable && prev.contains(Flags::RD);
            let writable = ev.writable && prev.contains(Flags::WR);
            // Level mode would report a full receive buffer on every wait
            let full = KQUEUE && ev.readable && !ev.is_rd_interrupt() && !prev.contains(Flags::RD);
            if full {
                io.flags.insert(Flags::RD_FULL);
            }

            if readable {
                if io.flags.contains(Flags::RD_PAUSED) {
                    // Data arrived while reads are paused
                    io.flags.remove(Flags::RD | Flags::RD_PAUSED);
                } else {
                    match io.read() {
                        (IoTaskStatus::Io, _) => {
                            renew_rd = true;
                            io.flags.insert(Flags::RD);
                        }
                        // The socket is drained, no readable event is expected
                        // before the reads resume. Leftover data would report
                        // one right away, so interest is disarmed eagerly then.
                        // Ended input never resumes but stays readable, so its
                        // interest ends here when that deletes the stream. A
                        // hung-up socket stays readable too, and is deleted.
                        (IoTaskStatus::Pause, true)
                            if !(io.flags.contains(Flags::HUP)
                                || (io.flags.contains(Flags::RD_EOF)
                                    && self.inner.delete_on_eof.get())) =>
                        {
                            renew_rd = true;
                            io.flags.insert(Flags::RD | Flags::RD_PAUSED);
                        }
                        _ => io.flags.remove(Flags::RD),
                    }
                }
            } else if io.flags.contains(Flags::RD) {
                renew_rd = true;
            }

            if writable {
                if io.write() == IoTaskStatus::Io {
                    renew_wr = true;
                    io.flags.insert(Flags::WR);
                } else {
                    io.flags.remove(Flags::WR);
                }
            } else if io.flags.contains(Flags::WR) {
                renew_wr = true;
            }

            // Armed reads go on until they find eof or the error. The close is
            // only reported if none follow, because reads are paused or stopped
            // by backpressure. `HUP` needs no check, a hung-up socket reports
            // `RDHUP` as well.
            let reading = io.flags.contains(Flags::RD) && !io.flags.contains(Flags::RD_PAUSED);
            let closed = ev.is_rd_interrupt()
                && !reading
                && !io.flags.intersects(Flags::RDHUP | Flags::RD_EOF);

            // `EPOLLERR` is terminal. Re-arming on it makes no progress, and
            // level-triggered interest would keep reporting it, so the stream
            // is detached. `EPOLLHUP` without an error is not, input may still
            // be queued: reads go on while they are armed, and the stream is
            // deleted from the poller once no interest is left, see `modify`.
            if let Some(err) = io.failure(&ev, closed) {
                if is_reset(&err) {
                    io.flags.insert(Flags::RD_EOF | Flags::RD_RESET);
                }
                io.ctx.stop(Some(err));
                self.inner.detach(id, io);
                return;
            }

            if closed {
                io.flags.insert(Flags::RDHUP);
                io.ctx.read_closed();
            }
            if self.inner.mode != PollMode::Level
                || prev != io.flags & (Flags::RD | Flags::WR)
                || (hup && !(renew_rd || renew_wr))
                || closed
                || full
            {
                #[cfg(feature = "trace")]
                log::trace!(
                    "{}: {:?}-Renew rd({renew_rd:?}) wr({renew_wr:?})",
                    io.tag(),
                    io.fd()
                );
                self.inner.modify(id, io, renew_rd, renew_wr);
            }
        });
    }

    fn error(&mut self, id: usize, err: io::Error) {
        let key = Key::from_id(id);
        self.inner.with(|streams| {
            if let Some(io) = streams
                .get_mut(key.idx as usize)
                .filter(|io| io.generation == key.generation)
            {
                log::trace!("{}: {:?}-Failed err({err:?})", io.tag(), io.fd());
                io.ctx.stop(Some(err));
            }
        });
    }

    fn tick(&mut self) {
        self.inner.check_delayed_feed();
    }

    fn cleanup(&mut self) {
        if let Some(v) = self.inner.streams.take() {
            for (_, val) in v.into_iter() {
                if !val.flags.contains(Flags::DROPPED_PRI) {
                    log::trace!(
                        "{}: Unclosed sockets {:?}",
                        val.ctx.tag(),
                        val.io.peer_addr()
                    );
                }
                // A close job removes its entry; sockets still in the slab are ours.
                drop(val);
            }
        }
        self.inner.delayed_feed.clear();
    }
}

/// Puts the slab back when dropped, unwinding included. A filter that panics
/// would otherwise close all streams.
struct PutBack<'a>(&'a Cell<Streams>, Streams);

impl Drop for PutBack<'_> {
    fn drop(&mut self) {
        self.0.set(self.1.take());
    }
}

impl StreamOpsInner {
    fn with<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Slab<StreamItem>) -> R,
    {
        self.try_with(f)
            .expect("polling stream slab is in use, re-entrant call or after cleanup")
    }

    /// Runs `f` with the slab, returns `None` if it is in use or the reactor
    /// cleaned it up.
    fn try_with<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(&mut Slab<StreamItem>) -> R,
    {
        let mut taken = PutBack(&self.streams, self.streams.take());
        taken.1.as_deref_mut().map(f)
    }

    /// Initiate write operation for the stream
    fn write_stream(&self, id: u32) {
        let written = self.try_with(|streams| {
            if let Some(item) = streams.get_mut(id as usize) {
                self.write_item(id, item);
            }
        });
        if written.is_none() {
            // Write is initiated while `StreamOps` is handling an event
            // (e.g. a filter generated data during read processing).
            // Delay the write until the streams slab is released,
            // dropping it would stall the connection.
            self.delayed_feed.push(IdType::Write(id));
        }
    }

    /// Writes buffered output and arms write interest if any is left.
    ///
    /// This runs outside the write task, on the stack of whoever filled the
    /// write buffer. Arming here rather than leaving it to the write task
    /// saves a write syscall: `interest()` finds `Flags::WR` already set and
    /// returns without retrying the write.
    ///
    /// Interest is only ever added. Output that drained completely leaves the
    /// arming in place and costs at most one spurious writable event, which
    /// `event` clears; disarming here would cost a syscall on the
    /// common path instead.
    fn write_item(&self, id: u32, item: &mut StreamItem) {
        if item.write() == IoTaskStatus::Io && !item.flags.contains(Flags::WR) {
            item.flags.insert(Flags::WR);
            let rd = item.flags.contains(Flags::RD);
            self.modify(id, item, rd, true);
        }
    }

    /// Sets poll interest, `Flags::RD` and `Flags::WR` must match it.
    ///
    /// With `delete_on_eof`, a stream whose input ended is deleted from the
    /// poller instead of having all interest disarmed, and added again by the
    /// next interest. The input cannot resume, so interest usually ends there.
    ///
    /// A hung-up stream is deleted the same way on every poller, as epoll
    /// keeps reporting its `HUP` without interest, in level mode on every
    /// wait.
    ///
    /// `RDHUP` is part of every interest, also of an empty one, until the close
    /// of the peer is known. Level mode would report it on every wait after that.
    /// The same goes for a full receive buffer on kqueue, which drops `RDHUP` until
    /// a read makes room.
    fn modify(&self, id: u32, item: &mut StreamItem, rd: bool, wr: bool) {
        if item.flags.contains(Flags::DETACHED) {
            return;
        }
        let key = Key::new(id, item.generation).id();
        let mut event = Event::new(0, rd, wr);
        let known = Flags::RDHUP | Flags::RD_EOF | Flags::RD_FULL;
        event.set_rd_interrupt(SUBSCRIBE_RDHUP && !item.flags.intersects(known));
        if item.flags.contains(Flags::UNREGISTERED) {
            if rd || wr {
                item.flags.remove(Flags::UNREGISTERED);
                // SAFETY: `item` owns the socket and detaches it before closing
                // it, see `drop_stream`.
                unsafe {
                    self.api.attach_with_mode(item.fd(), key, event, self.mode);
                }
            }
        } else if !(rd || wr)
            && (item.flags.contains(Flags::HUP)
                || (item.flags.contains(Flags::RD_EOF) && self.delete_on_eof.get()))
        {
            item.flags.insert(Flags::UNREGISTERED);
            // SAFETY: `item` owns the socket, it is still open.
            unsafe { self.api.detach(item.fd(), key) };
        } else {
            // SAFETY: `item` owns the socket and detaches it before closing it,
            // which drops a deferred change.
            unsafe {
                self.api
                    .modify_with_mode_deferred(item.fd(), key, event, self.mode);
            }
        }
    }

    fn detach(&self, id: u32, item: &mut StreamItem) {
        if !item.flags.contains(Flags::DETACHED) {
            item.flags.insert(Flags::DETACHED);
            if !item.flags.contains(Flags::UNREGISTERED) {
                // SAFETY: `item` owns the socket, it is still open.
                unsafe {
                    self.api
                        .detach(item.fd(), Key::new(id, item.generation).id());
                }
            }
        }
    }

    fn drop_stream(&self, id: u32, streams: &mut Slab<StreamItem>) {
        // Dropping while `StreamOps` handling event
        let idx = id as usize;
        let item = &mut streams[idx];
        let fd = item.fd();
        log::trace!("{}: {fd:?}-Close flags: {:?}", item.tag(), item.flags);

        item.ctx.stop(None);

        if item.flags.contains(Flags::DROPPED_SEC) {
            let item = streams.remove(idx);
            if !item.flags.intersects(Flags::DETACHED | Flags::UNREGISTERED) {
                // `close_fd` closes the descriptor inline where kqueue is used,
                // the close removes its filters.
                // SAFETY: `item` owns the socket, `close_fd` closes it afterwards.
                unsafe {
                    self.api
                        .detach_closing(fd, Key::new(id, item.generation).id());
                }
            }
            close_fd(item.io, item.flags);
        } else {
            self.detach(id, item);
            item.flags.insert(Flags::DROPPED_PRI);
        }
    }

    fn drop_weak_stream(id: u32, streams: &mut Slab<StreamItem>) {
        // Dropping while `StreamOps` handling event
        let idx = id as usize;
        let item = &mut streams[idx];

        if item.flags.contains(Flags::DROPPED_PRI) {
            let item = streams.remove(idx);
            close_fd(item.io, item.flags);
        } else {
            item.flags.insert(Flags::DROPPED_SEC);
        }
    }

    fn check_delayed_feed(&self) {
        if !self.delayed_feed.is_empty() {
            self.try_with(|streams| {
                while let Some(id) = self.delayed_feed.pop() {
                    match id {
                        IdType::Stream(id) => self.drop_stream(id, streams),
                        IdType::Weak(id) => StreamOpsInner::drop_weak_stream(id, streams),
                        IdType::Write(id) => {
                            if let Some(item) = streams.get_mut(id as usize) {
                                self.write_item(id, item);
                            }
                        }
                    }
                }
            });
        }
    }

    /// Modify poll interest for the stream
    fn interest(&self, id: u32, rd: bool, wr: bool) {
        self.with(|streams| {
            let io = &mut streams[id as usize];
            let mut event_rd = false;
            let mut event_wr = false;
            #[cfg(feature = "trace")]
            log::trace!(
                "{}: {:?}-Mod rd({rd:?}) wr({wr:?}) {:?}",
                io.tag(),
                io.fd(),
                io.flags
            );

            let mut want_update_read = false;
            if rd {
                if io.flags.contains(Flags::RD) {
                    event_rd = true;
                    io.flags.remove(Flags::RD_PAUSED);
                } else {
                    // The read makes room, `RDHUP` is subscribed again even if
                    // backpressure stops the reads right away
                    want_update_read = io.flags.contains(Flags::RD_FULL);
                    io.flags.remove(Flags::RD_FULL);
                    if io.read().0 == IoTaskStatus::Io {
                        event_rd = true;
                        want_update_read = true;
                        io.flags.insert(Flags::RD);
                    }
                }
            } else if io.flags.contains(Flags::RD) {
                // Interest stays armed, the next readable event disarms it
                event_rd = true;
                io.flags.insert(Flags::RD_PAUSED);
            }

            let mut want_update_write = true;
            if wr {
                if io.flags.contains(Flags::WR) {
                    event_wr = true;
                    want_update_write = false;
                } else if io.write() == IoTaskStatus::Io {
                    event_wr = true;
                    io.flags.insert(Flags::WR);
                } else {
                    want_update_write = false;
                }
            } else if io.flags.contains(Flags::WR) {
                io.flags.remove(Flags::WR);
            } else {
                want_update_write = false;
            }

            if want_update_read || want_update_write {
                #[cfg(feature = "trace")]
                log::trace!(
                    "{}: {:?}-Upd rd({event_rd:?}) wr({event_wr:?})",
                    io.tag(),
                    io.fd()
                );
                self.modify(id, io, event_rd, event_wr);
            }
        });
    }
}

impl StreamCtl {
    /// Drains the socket and shuts it down.
    ///
    /// Both steps run inline: they do not block, and the descriptor is only
    /// valid while this handle is alive. A job deferred to the blocking pool
    /// could outlive the handle, if the runtime stops first, and then act on
    /// an unrelated socket that reused the descriptor.
    ///
    /// After a read returned eof or an error, the receive queue is empty and
    /// the peer cannot send more, so nothing is left to drain. After a reset
    /// the socket is closed and both steps are skipped.
    pub(crate) fn shutdown(self) -> io::Result<()> {
        self.inner.with(|streams| {
            let item = &streams[self.id as usize];
            if item.flags.contains(Flags::RD_RESET) {
                // `shutdown(2)` would only return `ENOTCONN`
                return Ok(());
            }
            let fd = item.fd();
            if !item.flags.contains(Flags::RD_EOF) {
                // SAFETY: the stream entry owns the fd until this handle is dropped
                unsafe { crate::helpers::with_sock_ref(fd, crate::helpers::drain_socket) };
            }
            let res = syscall!(
                // SAFETY: the stream entry owns the fd until this handle is dropped
                unsafe { libc::shutdown(fd, libc::SHUT_RDWR) }
            );
            crate::helpers::shutdown_result(res.map(|_| ()))
        })
    }

    /// Arranges for the socket to be aborted instead of closed gracefully.
    ///
    /// The descriptor itself is released when this handle is dropped.
    pub(crate) fn abort(&self) {
        self.inner.with(|streams| {
            let item = &mut streams[self.id as usize];
            // SAFETY: the stream entry owns the fd until this handle is dropped
            if unsafe { crate::helpers::with_sock_ref(item.fd(), crate::helpers::abort_socket) } {
                item.flags.insert(Flags::NO_LINGER);
            }
        });
    }

    /// Modify poll interest for the stream
    pub(crate) fn interest(&self, rd: bool, wr: bool) {
        self.inner.interest(self.id, rd, wr);
    }
}

impl Drop for StreamCtl {
    fn drop(&mut self) {
        let dropped = self
            .inner
            .try_with(|streams| self.inner.drop_stream(self.id, streams));
        if dropped.is_none() {
            self.inner.delayed_feed.push(IdType::Stream(self.id));
        }
    }
}

impl WeakStreamCtl {
    /// Runs `f` with the socket, returns `None` if the slab is in use, by a
    /// filter in the read path for example, or the reactor cleaned it up.
    pub(super) fn with_socket<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(&Socket) -> R,
    {
        self.inner
            .try_with(|streams| streams.get(self.id as usize).map(|item| f(&item.io)))
            .flatten()
    }

    /// Initiate write operation for the stream
    pub(super) fn write(&self) {
        self.inner.write_stream(self.id);
    }
}

impl Drop for WeakStreamCtl {
    fn drop(&mut self) {
        let dropped = self
            .inner
            .try_with(|streams| StreamOpsInner::drop_weak_stream(self.id, streams));
        if dropped.is_none() {
            self.inner.delayed_feed.push(IdType::Weak(self.id));
        }
    }
}

impl StreamItem {
    fn fd(&self) -> os::fd::RawFd {
        self.io.as_raw_fd()
    }

    fn tag(&self) -> &'static str {
        self.ctx.tag()
    }

    /// Returns the error of a connection that failed.
    ///
    /// kqueue does not report failures. They surface through reads and writes, or are
    /// taken from the socket if `closed` is set and no read follows.
    fn failure(&self, ev: &Event, closed: bool) -> Option<io::Error> {
        let failed = ev.is_err() == Some(true);
        // The error is not surfaced by a read or write when their interest is not
        // armed, so it is taken from the socket. It may already have been consumed by
        // an earlier operation, a read that failed with a reset always consumed it.
        let err = if (failed && !self.flags.contains(Flags::RD_RESET)) || (KQUEUE && closed) {
            count_option_query();
            self.io.take_error().ok().flatten()
        } else {
            None
        };
        if failed && err.is_none() {
            return Some(io::Error::new(
                io::ErrorKind::ConnectionReset,
                "transport error",
            ));
        }
        err
    }

    /// Writes buffered output until the socket is full or the write budget is
    /// spent.
    ///
    /// A single `writev` is limited to `MAX_WRITE_SIZE`, so writes continue
    /// while the socket accepts everything, a large buffer does not wait for
    /// a poll cycle per chunk. A short write means the socket is full and the
    /// next one would only return `EAGAIN`. `WRITE_BUDGET` keeps one
    /// connection from delaying the others.
    fn write(&mut self) -> IoTaskStatus {
        let fd = self.fd();
        let tag = self.ctx.tag();
        let res = self.ctx.with_write_dst(|wrt| {
            let mut total = 0;
            loop {
                let (written, size) = write_pages(fd, tag, wrt)?;
                total += written;
                if written == 0 || written < size || total >= WRITE_BUDGET {
                    return Ok(total);
                }
            }
        });
        self.ctx.update_write_status(res)
    }

    /// A read that fills the buffer chunk likely left more input in the
    /// socket, so reads continue until a short read or `READ_BUDGET` instead
    /// of waiting for the next poll cycle.
    /// Reads until the socket would block or the budget is used up.
    ///
    /// Also reports whether the last read drained the socket.
    fn read(&mut self) -> (IoTaskStatus, bool) {
        let fd = self.fd();
        #[cfg(feature = "trace")]
        let tag = self.tag();

        let mut total = 0;
        loop {
            let mut full = false;
            let mut ended = Flags::empty();
            let status = self.ctx.with_read_buf(|buf| {
                let chunk = buf.chunk_mut();
                let chunk_len = chunk.len();
                let chunk_ptr = chunk.as_mut_ptr();

                // `recv` instead of `read`, it skips the generic file layer and is
                // cheaper on macOS
                let result = syscall!(
                    // SAFETY: The stream owns the open socket. `chunk` is exclusively borrowed
                    // spare capacity, writable for `chunk_len` bytes.
                    break unsafe { libc::recv(fd, chunk_ptr.cast(), chunk_len, 0) }
                );
                #[cfg(feature = "trace")]
                log::trace!("{tag}: {fd:?}-Rdt sz() = {result:?}");

                match result {
                    Poll::Ready(Ok(0)) => ended = Flags::RD_EOF,
                    Poll::Ready(Ok(n)) => {
                        full = n == chunk_len;
                        total += n;
                        // SAFETY: `read` initialized exactly `n` bytes within the spare chunk.
                        unsafe { buf.advance_mut(n) };
                    }
                    Poll::Ready(Err(ref e)) if is_reset(e) => {
                        ended = Flags::RD_EOF | Flags::RD_RESET;
                    }
                    Poll::Ready(Err(_)) => ended = Flags::RD_EOF,
                    Poll::Pending => (),
                }
                result
            });
            self.flags.insert(ended);
            if status != IoTaskStatus::Io || !full || total >= READ_BUDGET {
                return (status, !full);
            }
        }
    }
}

/// Closes the socket of a dropped stream.
///
/// Closing a non-blocking socket does not wait, except on platforms where a
/// non-zero `SO_LINGER` timeout makes `close()` wait for unsent output even
/// then. Only the application can set it, before handing the stream over, and
/// such a close runs in the blocking pool. A stream that the reactor opened or
/// got prepared has no timeout, an aborted stream has a zero timeout, and a
/// reset connection is already closed, so these are closed inline without
/// querying it.
fn close_fd(io: Socket, flags: Flags) {
    if !flags.intersects(Flags::NO_LINGER | Flags::RD_RESET) && lingers(io.as_raw_fd()) {
        crate::helpers::close_in_pool(io.into());
    } else {
        crate::helpers::close_now(io.into());
    }
}

/// Whether closing the socket waits for a linger timeout.
///
/// The BSDs and macOS do not wait on a non-blocking socket.
#[cfg(not(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
)))]
fn lingers(fd: os::fd::RawFd) -> bool {
    count_option_query();
    // SAFETY: the fd is owned by the dropped stream and is not closed yet
    unsafe {
        crate::helpers::with_sock_ref(
            fd,
            |sock| matches!(sock.linger(), Ok(Some(t)) if !t.is_zero()),
        )
    }
}

#[cfg(any(
    target_vendor = "apple",
    target_os = "freebsd",
    target_os = "netbsd",
    target_os = "openbsd",
    target_os = "dragonfly",
))]
fn lingers(_: os::fd::RawFd) -> bool {
    false
}

/// Writes up to `MAX_WRITE_ITEMS` pages or `MAX_WRITE_SIZE` bytes of `wrt` to
/// the open socket `fd`.
///
/// Returns the written bytes and the size of the attempted write, both are
/// zero if `wrt` is empty. A write that would block writes zero bytes. A write
/// to a closed connection does not raise `SIGPIPE`, see
/// [`MSG_NOSIGNAL`](crate::helpers::MSG_NOSIGNAL).
#[allow(clippy::used_underscore_binding)]
fn write_pages(fd: os::fd::RawFd, _tag: &str, wrt: &mut BytePages) -> io::Result<(usize, usize)> {
    let pages = wrt.num_pages();
    let (res, size) = if pages <= 1 {
        // a single page is written without building the slice array
        let Some(chunk) = wrt.iter().next() else {
            return Ok((0, 0));
        };
        let size = chunk.len();
        let res = if let Some(flags) = MSG_NOSIGNAL {
            syscall!(
                // SAFETY: The caller keeps `fd` open, `chunk` is a slice of `size` bytes.
                break unsafe { libc::send(fd, chunk.as_ptr().cast(), size, flags) }
            )
        } else {
            syscall!(
                // SAFETY: The caller keeps `fd` open, `chunk` is a slice of `size` bytes.
                break unsafe { libc::write(fd, chunk.as_ptr().cast(), size) }
            )
        };
        (res, size)
    } else {
        let mut bufs = [io::IoSlice::new(&[]); MAX_WRITE_ITEMS];
        let mut num = 0;
        let mut size = 0;
        for chunk in wrt.iter() {
            bufs[num] = io::IoSlice::new(chunk);
            num += 1;
            size += chunk.len();
            if num == MAX_WRITE_ITEMS || size >= MAX_WRITE_SIZE {
                break;
            }
        }
        let res = if let Some(flags) = MSG_NOSIGNAL {
            // SAFETY: an all-zero `msghdr` is valid, without an address or control data
            let mut msg: libc::msghdr = unsafe { mem::zeroed() };
            msg.msg_iov = bufs.as_mut_ptr().cast();
            msg.msg_iovlen = num as _;
            syscall!(
                // SAFETY: The caller keeps `fd` open. `msg` refers to the first `num` slices of
                // `bufs`, which borrow pages of `wrt`; `IoSlice` is ABI compatible with `iovec`.
                break unsafe { libc::sendmsg(fd, &raw const msg, flags) }
            )
        } else {
            syscall!(
                // SAFETY: The caller keeps `fd` open. The first `num` slices of `bufs` borrow pages
                // of `wrt`; `IoSlice` is ABI compatible with `iovec`.
                break unsafe { libc::writev(fd, bufs.as_ptr().cast(), num as i32) }
            )
        };
        (res, size)
    };
    #[cfg(feature = "trace")]
    log::trace!("{_tag}: {fd:?}-Wrt buf({pages}:{size}) ({res:?})");

    // remove written bytes
    if let Poll::Ready(Ok(written)) = res {
        wrt.advance_to(cmp::min(written, size));
    }

    match res? {
        Poll::Ready(0) => Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "failed to write frame to transport",
        )),
        Poll::Ready(n) => Ok((n, size)),
        Poll::Pending => Ok((0, size)),
    }
}

#[cfg(test)]
mod tests {
    use std::os::{fd::FromRawFd, unix::net::UnixStream};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::{io::Read, mem, time::Duration};

    use ntex_io::{FilterBuf, FilterLayer, Handle, Io, IoStream};
    use ntex_service::cfg::SharedCfg;

    use super::*;

    struct TestStream {
        socket: Socket,
        ops: StreamOps,
        origin: Origin,
        ctl: Rc<Cell<Option<StreamCtl>>>,
    }

    struct TestHandle {
        _ctl: WeakStreamCtl,
    }

    impl Handle for TestHandle {}

    impl IoStream for TestStream {
        fn start(self, ctx: IoContext) -> Box<dyn Handle> {
            let (ctl, weak) = self.ops.register(self.socket, self.origin, ctx);
            self.ctl.set(Some(ctl));
            Box::new(TestHandle { _ctl: weak })
        }
    }

    /// STATEMENT: A `PeerAddr` query made while the stream slab is unavailable, from a
    /// filter in the read path or after the reactor cleaned up, returns nothing
    /// instead of panicking.
    ///
    /// HOW:
    /// - Register a loopback TCP stream through the reactor's `IoStream`.
    /// - Take the slab, as `StreamOpsInner::with` and the cleanup do, and query
    ///   `PeerAddr` through the io handle; expect `None`.
    /// - Put the slab back; expect the address of the peer.
    #[ntex::test]
    async fn peer_addr_query_while_slab_unavailable() {
        let reactor = Reactor::new().unwrap();
        let ops = StreamOps::get(&reactor);
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (socket, _) = listener.accept().unwrap();
        socket.set_nonblocking(true).unwrap();
        let io = Io::new(
            super::super::TcpStream(Socket::from(socket), ops.clone(), Origin::Converted),
            SharedCfg::default(),
        );

        let streams = ops.0.streams.take();
        assert!(io.query::<ntex_io::types::PeerAddr>().get().is_none());
        ops.0.streams.set(streams);
        assert_eq!(
            io.query::<ntex_io::types::PeerAddr>().get().map(|a| a.0),
            Some(peer.local_addr().unwrap())
        );
    }

    /// Panics on output.
    #[derive(Debug)]
    struct PanicOnWrite;

    impl FilterLayer for PanicOnWrite {
        fn process_read_buf(&self, _: &FilterBuf<'_>) -> io::Result<()> {
            Ok(())
        }

        fn process_write_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
            buf.with_write_buffers(|src, _| assert!(src.is_empty(), "filter failed"));
            Ok(())
        }
    }

    /// STATEMENT: A filter that panics during a write closes its own connection only, the
    /// other streams of the reactor stay usable.
    ///
    /// HOW:
    /// - Open two connections, the first one with a filter that panics on output, and wait
    ///   until their write tasks are paused.
    /// - Write as much as the write buffer threshold to the first one, so its filter runs
    ///   while the reactor holds the stream slab, and catch the panic.
    /// - Expect the peer of the second one to read a write made afterwards.
    /// - Expect the peer of the first one to read EOF, and its writes to fail.
    #[ntex::test]
    async fn filter_panic_keeps_other_streams() {
        let reactor = Reactor::new().unwrap();
        let ops = StreamOps::get(&reactor);
        let connection = || {
            let (socket, peer) = UnixStream::pair().unwrap();
            socket.set_nonblocking(true).unwrap();
            peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            let stream =
                super::super::UnixStream(Socket::from(socket), ops.clone(), Origin::Prepared);
            (Io::new(stream, SharedCfg::default()), peer)
        };
        let (failed, mut failed_peer) = connection();
        let failed = failed.add_filter(PanicOnWrite);
        let (io, mut peer) = connection();
        ntex_util::time::sleep(ntex_util::time::Millis(25)).await;

        let data = vec![1; failed.cfg().write_buf_threshold()];
        let write = AssertUnwindSafe(|| failed.encode_slice(&data));
        assert!(catch_unwind(write).is_err());

        io.encode_slice(&data).unwrap();
        let mut buf = vec![0; data.len()];
        peer.read_exact(&mut buf).expect("output not delivered");
        assert_eq!(buf, data);

        ntex_util::time::sleep(ntex_util::time::Millis(25)).await;
        let eof = failed_peer.read(&mut [0; 1]);
        assert_eq!(eof.expect("connection is not closed"), 0);
        let err = failed.encode_slice(b"more").unwrap_err();
        assert_eq!(err.to_string(), "write panicked");
    }

    /// STATEMENT: Reactor cleanup closes a socket whose primary handle was dropped while the
    /// release of the secondary handle is still deferred.
    ///
    /// HOW:
    /// - Drop the primary handle of a registered stream; expect it marked dropped, a deferred
    ///   release queued, and the peer still open.
    /// - Run the handler cleanup; expect EOF on the peer and no deferred releases.
    /// - Run cleanup again and drop the `Io` without a panic.
    #[ntex::test]
    async fn cleanup_closes_socket_with_deferred_secondary_drop() {
        let reactor = Reactor::new().unwrap();
        let ops = StreamOps::get(&reactor);
        // The close is observed through the peer, the descriptor number can
        // be reused by tests running in parallel.
        let (socket, mut peer) = UnixStream::pair().unwrap();
        peer.set_nonblocking(true).unwrap();
        let peer_closed = |peer: &mut UnixStream| match io::Read::read(peer, &mut [0u8; 1]) {
            Ok(0) => true,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
            res => panic!("unexpected: {res:?}"),
        };
        let ctl = Rc::new(Cell::new(None));
        let io = Io::new(
            TestStream {
                socket: Socket::from(socket),
                ops: ops.clone(),
                origin: Origin::Converted,
                ctl: ctl.clone(),
            },
            SharedCfg::default(),
        );
        let primary = ctl.take().unwrap();
        let id = primary.id as usize;
        drop(primary);
        assert!(
            ops.0
                .with(|streams| streams[id].flags.contains(Flags::DROPPED_PRI))
        );
        assert!(!ops.0.delayed_feed.is_empty());
        assert!(!peer_closed(&mut peer));

        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };
        handler.cleanup();

        assert!(peer_closed(&mut peer), "cleanup leaked the socket");
        assert!(ops.0.delayed_feed.is_empty());
        handler.cleanup();
        drop(io);
    }

    /// STATEMENT: A dropped stream reports no more events, in either drop order of its
    /// handles; a stream whose `Io` is still open is deleted from the poller, and a closed
    /// stream's descriptor number can be registered again.
    ///
    /// HOW:
    /// - Register a stream (read interest armed), write from the peer, and drop its primary
    ///   handle while the `Io` keeps the socket open.
    /// - Expect no poller event and the peer still open.
    /// - Register a second stream, write from its peer, drop its `Io` first, then the primary
    ///   handle.
    /// - Expect the peer to see the close (EOF, or a reset on Linux, where closing a Unix
    ///   socket with unread input resets its peer) and no poller event.
    /// - Register a third stream on the closed descriptor number (an end of a fresh pair
    ///   that got it, or a duplicate at the lowest free number at or above it) and write from
    ///   its peer; when the number is reused (another test thread may hold it), expect one
    ///   readable event.
    #[ntex::test]
    async fn dropped_stream_reports_no_events() {
        let reactor = Reactor::new().unwrap();
        let ops = StreamOps::get(&reactor);
        let register = |reuse: Option<os::fd::RawFd>| {
            let (mut socket, mut peer) = UnixStream::pair().unwrap();
            if let Some(reuse) = reuse {
                // The pair may hold the number already, otherwise the socket moves to the
                // lowest free number at or above it.
                if peer.as_raw_fd() == reuse {
                    mem::swap(&mut socket, &mut peer);
                } else if socket.as_raw_fd() != reuse {
                    // SAFETY: `socket` is open; the duplicate is owned by the new stream.
                    socket = unsafe {
                        let fd = libc::fcntl(socket.as_raw_fd(), libc::F_DUPFD_CLOEXEC, reuse);
                        assert!(fd >= 0, "{}", io::Error::last_os_error());
                        UnixStream::from_raw_fd(fd)
                    };
                }
            }
            peer.set_nonblocking(true).unwrap();
            let fd = socket.as_raw_fd();
            let ctl = Rc::new(Cell::new(None));
            let io = Io::new(
                TestStream {
                    socket: Socket::from(socket),
                    ops: ops.clone(),
                    origin: Origin::Converted,
                    ctl: ctl.clone(),
                },
                SharedCfg::default(),
            );
            let _ = io::Write::write(&mut peer, b"x");
            (fd, io, ctl.take().unwrap(), peer)
        };
        let events = || {
            let mut events = ntex_polling::Events::new();
            reactor
                .poller()
                .wait(&mut events, Some(std::time::Duration::ZERO))
                .unwrap();
            events.iter().collect::<Vec<_>>()
        };

        let (_, io, primary, mut peer) = register(None);
        drop(primary);
        assert_eq!(events(), []);
        assert!(matches!(
            io::Read::read(&mut peer, &mut [0u8; 1]),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock
        ));
        drop(io);

        let (closed, io, primary, mut peer) = register(None);
        drop(io);
        drop(primary);
        match io::Read::read(&mut peer, &mut [0u8; 1]) {
            Ok(0) => (),
            Err(e)
                if e.kind() == io::ErrorKind::ConnectionReset
                    && cfg!(any(target_os = "linux", target_os = "android")) => {}
            res => panic!("peer did not see the close: {res:?}"),
        }
        assert_eq!(events(), []);

        let (fd, _io, _primary, _peer) = register(Some(closed));
        if fd == closed {
            let events = events();
            assert_eq!(events.len(), 1);
            assert!(events[0].readable);
        }
    }

    /// Registers `socket` and drops both stream handles.
    fn drop_registered(socket: Socket) {
        let reactor = Reactor::new().unwrap();
        let ops = StreamOps::get(&reactor);
        let ctl = Rc::new(Cell::new(None));
        let io = Io::new(
            TestStream {
                socket,
                ops: ops.clone(),
                origin: Origin::Converted,
                ctl: ctl.clone(),
            },
            SharedCfg::default(),
        );
        drop(ctl.take().unwrap());
        drop(io);
        StreamOpsHandler {
            inner: ops.0.clone(),
        }
        .tick();
        assert!(ops.0.with(|streams| streams.is_empty()));
    }

    /// STATEMENT: A dropped stream without a linger timeout is closed inline, not in the
    /// blocking pool.
    ///
    /// HOW:
    /// - Register a socket, drop it and run one handler tick.
    /// - Expect a non-blocking read on the peer to return EOF at once.
    #[ntex::test]
    async fn dropped_stream_closes_inline() {
        let (socket, mut peer) = UnixStream::pair().unwrap();
        socket.set_nonblocking(true).unwrap();
        peer.set_nonblocking(true).unwrap();
        drop_registered(Socket::from(socket));
        assert_eq!(io::Read::read(&mut peer, &mut [0u8; 1]).unwrap(), 0);
    }

    /// STATEMENT: Neither a default socket nor an aborted socket with a zero linger timeout
    /// waits on close.
    ///
    /// HOW:
    /// - Expect a new TCP socket not to linger.
    /// - Abort the socket; expect it still not to linger.
    #[test]
    fn zero_linger_does_not_wait() {
        let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let sock = std::net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
        assert!(!lingers(sock.as_raw_fd()));
        crate::helpers::abort_socket(&socket2::SockRef::from(&sock));
        assert!(!lingers(sock.as_raw_fd()));
    }

    /// STATEMENT: The close of a socket with an application-set linger timeout runs in the
    /// blocking pool, and still delivers the unsent output.
    ///
    /// HOW:
    /// - Set a 5 s linger timeout and fill the socket's send buffer.
    /// - Drop the registered socket; expect it to return within 1 s.
    /// - Expect the peer to read every byte that was sent.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[allow(clippy::large_stack_arrays)]
    #[ntex::test]
    async fn lingering_close_runs_in_blocking_pool() {
        use std::time::{Duration, Instant};

        let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let sock = std::net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
        let (mut peer, _) = lst.accept().unwrap();
        let sock = Socket::from(sock);
        sock.set_nonblocking(true).unwrap();
        sock.set_linger(Some(Duration::from_secs(5))).unwrap();
        assert!(lingers(sock.as_raw_fd()));

        let mut sent = 0;
        loop {
            match sock.send(&[0u8; 65536]) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e:?}"),
            }
        }

        let start = Instant::now();
        drop_registered(sock);
        assert!(start.elapsed() < Duration::from_secs(1), "close waited");

        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .unwrap();
        let mut received = Vec::new();
        io::Read::read_to_end(&mut peer, &mut received).unwrap();
        assert_eq!(received.len(), sent);
    }

    /// STATEMENT: A runtime tick closes a dropped socket even when the reactor gets no new
    /// events.
    ///
    /// HOW:
    /// - Drop the primary handle inside the runtime after the first notification; expect a
    ///   deferred release queued.
    /// - Wait for a blocking peer read; expect EOF without any shutdown.
    /// - Expect no deferred releases or streams left.
    #[test]
    fn runtime_tick_closes_socket_without_new_events() {
        let reactor = Reactor::new().unwrap();
        let rt = ntex_rt::Runtime::builder()
            .event_interval(1)
            .build(ntex_rt::Driver::handle(&reactor));
        let ops = StreamOps::get(&reactor);
        let (socket, mut peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(std::time::Duration::from_secs(3)))
            .unwrap();
        let ctl = Rc::new(Cell::new(None));
        let io = Io::new(
            TestStream {
                socket: Socket::from(socket),
                ops: ops.clone(),
                origin: Origin::Converted,
                ctl: ctl.clone(),
            },
            SharedCfg::default(),
        );
        let primary = ctl.take().unwrap();
        let (tx, rx) = oneshot::async_channel();
        let reader = std::thread::spawn(move || {
            let result = io::Read::read(&mut peer, &mut [0u8; 1]);
            tx.send(result).unwrap();
        });

        let (result, pending) = rt.block_on(
            async {
                // Consume the initial runtime notification before queuing the
                // drop, so an after-wait tick cannot mask the missing pre-wait tick.
                let mut yielded = false;
                std::future::poll_fn(|cx| {
                    if yielded {
                        Poll::Ready(())
                    } else {
                        yielded = true;
                        cx.waker().wake_by_ref();
                        Poll::Pending
                    }
                })
                .await;
                drop(primary);
                assert!(!ops.0.delayed_feed.is_empty());

                let result = rx.await.unwrap();
                let pending =
                    !ops.0.delayed_feed.is_empty() || ops.0.with(|streams| !streams.is_empty());
                drop(io);
                (result, pending)
            },
            &reactor,
        );
        reader.join().unwrap();

        // No shutdown() was issued: EOF proves close() ran before reactor cleanup.
        assert_eq!(result.unwrap(), 0);
        assert!(!pending, "deferred socket cleanup was not drained");
    }

    /// Bytes waiting in the receive queue of `fd`.
    fn queued(fd: os::fd::RawFd) -> libc::c_int {
        let mut queued: libc::c_int = 0;
        // SAFETY: `FIONREAD` stores a `c_int` through the pointer.
        let res = unsafe { libc::ioctl(fd, libc::FIONREAD, &raw mut queued) };
        assert_eq!(res, 0, "FIONREAD failed: {}", io::Error::last_os_error());
        queued
    }

    struct Fixture<P = UnixStream> {
        io: Io,
        ops: StreamOps,
        handler: StreamOpsHandler,
        id: usize,
        /// Handler id of the stream
        key: usize,
        peer: P,
        ctl: Option<StreamCtl>,
        reactor: Reactor,
    }

    impl Fixture {
        fn new() -> Self {
            Self::with_cfg(SharedCfg::default())
        }

        fn with_cfg(cfg: impl Into<SharedCfg>) -> Self {
            let (socket, peer) = UnixStream::pair().unwrap();
            Fixture::with_socket(Socket::from(socket), peer, cfg)
        }
    }

    impl Fixture<()> {
        /// A loopback TCP connection, the stream is the accepted side. Returns its peer.
        fn tcp() -> (Self, std::net::TcpStream) {
            Self::tcp_with_cfg(SharedCfg::default())
        }

        fn tcp_with_cfg(cfg: impl Into<SharedCfg>) -> (Self, std::net::TcpStream) {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (socket, _) = listener.accept().unwrap();
            let fixture = Fixture::with_socket(Socket::from(socket), (), cfg);
            (fixture, peer)
        }
    }

    impl<P> Fixture<P> {
        fn with_socket(socket: Socket, peer: P, cfg: impl Into<SharedCfg>) -> Self {
            Fixture::with_origin(socket, peer, cfg, Origin::Converted)
        }

        fn with_origin(socket: Socket, peer: P, cfg: impl Into<SharedCfg>, origin: Origin) -> Self {
            let reactor = Reactor::new().unwrap();
            let ops = StreamOps::get(&reactor);
            socket.set_nonblocking(true).unwrap();
            let ctl = Rc::new(Cell::new(None));
            let io = Io::new(
                TestStream {
                    socket,
                    ops: ops.clone(),
                    origin,
                    ctl: ctl.clone(),
                },
                cfg.into(),
            );
            let ctl = ctl.take().unwrap();
            let generation = ops.0.with(|streams| streams[ctl.id as usize].generation);
            Fixture {
                id: ctl.id as usize,
                key: Key::new(ctl.id, generation).id() as usize,
                handler: StreamOpsHandler {
                    inner: ops.0.clone(),
                },
                io,
                ops,
                peer,
                ctl: Some(ctl),
                reactor,
            }
        }

        fn fire(&mut self, ev: Event) {
            let key = self.key;
            self.handler.event(key, ev);
        }

        fn flags(&self) -> Flags {
            self.ops.0.with(|streams| streams[self.id].flags)
        }

        fn mark(&self, flags: Flags) {
            self.ops
                .0
                .with(|streams| streams[self.id].flags.insert(flags));
        }

        fn fd(&self) -> os::fd::RawFd {
            self.ops.0.with(|streams| streams[self.id].fd())
        }

        /// Shuts the stream down the way the I/O task does at the end of a connection.
        fn shutdown(&mut self) -> io::Result<()> {
            self.ctl
                .take()
                .expect("stream is already shut down")
                .shutdown()
        }

        fn teardown(mut self) {
            self.handler.cleanup();
        }

        /// Drops both stream handles and runs one handler tick, which closes the socket.
        /// Returns the socket options queried meanwhile.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        fn close(self) -> usize {
            let Fixture {
                io,
                ops,
                mut handler,
                ctl,
                ..
            } = self;
            let before = OPTION_QUERIES.get();
            drop(ctl);
            drop(io);
            handler.tick();
            assert!(ops.0.with(|streams| streams.is_empty()));
            OPTION_QUERIES.get() - before
        }
    }

    /// Half-close and terminal-condition handling.
    ///
    /// Only epoll reports `HUP` and `ERR`, so those tests run on Linux. epoll and kqueue
    /// report a close while reads are paused.
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        target_os = "freebsd",
        target_os = "netbsd",
        target_os = "openbsd",
        target_os = "dragonfly",
    ))]
    mod hup {
        use std::net::Shutdown;
        use std::{
            io::Write,
            sync::{Arc, atomic::AtomicBool, atomic::Ordering},
            task::{Context, Wake},
            time::{Duration, Instant},
        };

        use ntex_bytes::BytePageSize;

        use super::*;

        /// STATEMENT: A peer half-close is reported as read EOF, not as a stop, so buffered
        /// output can still drain.
        ///
        /// HOW:
        /// - Shut the peer's write half and fire a readable event.
        /// - Expect read EOF and the `Io` still active.
        #[ntex::test]
        async fn half_close_with_read_armed_delivers_eof() {
            let mut fixture = Fixture::new();
            fixture.peer.shutdown(Shutdown::Write).unwrap();

            fixture.fire(Event::readable(0));

            let eof = fixture.io.is_read_eof();
            let closed = !fixture.io.is_active();
            fixture.teardown();

            assert!(eof, "half-close did not reach the io layer");
            assert!(!closed, "half-close terminated the connection");
        }

        /// Replaces the peer with an unconnected socket, which closes it.
        fn close_peer(fixture: &mut Fixture) {
            drop(mem::replace(
                &mut fixture.peer,
                UnixStream::pair().unwrap().0,
            ));
        }

        fn poll_events<P>(fixture: &Fixture<P>, timeout: Duration) -> Vec<Event> {
            let mut events = ntex_polling::Events::new();
            fixture
                .reactor
                .poller()
                .wait(&mut events, Some(timeout))
                .unwrap();
            events.iter().collect()
        }

        /// Handles the poller's events until `done` holds or five seconds passed.
        fn handle_events<P>(fixture: &mut Fixture<P>, done: impl Fn(&Fixture<P>) -> bool) {
            let deadline = Instant::now() + Duration::from_secs(5);
            while !done(fixture) && Instant::now() < deadline {
                for ev in poll_events(fixture, Duration::from_millis(10)) {
                    fixture.fire(ev);
                }
            }
        }

        /// Handles the events of a single wait.
        fn handle_batch<P>(fixture: &mut Fixture<P>) {
            for ev in poll_events(fixture, Duration::from_millis(50)) {
                fixture.fire(ev);
            }
        }

        /// 4 KiB read pages with 1 KiB of read backpressure, a single read stops the reads.
        fn small_reads() -> SharedCfg {
            SharedCfg::new("RDHUP")
                .add(
                    ntex_io::IoConfig::default()
                        .set_read_size(BytePageSize::Size4, BytePageSize::Size4)
                        .set_read_backpressure(1024),
                )
                .into()
        }

        /// Writes from the peer until the socket is full, returns the number of bytes.
        fn fill_from_peer(fixture: &mut Fixture) -> usize {
            fixture.peer.set_nonblocking(true).unwrap();
            let mut sent = 0;
            loop {
                match fixture.peer.write(&[b'x'; 1024]) {
                    Ok(n) => sent += n,
                    Err(err) => {
                        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
                        return sent;
                    }
                }
            }
        }

        /// Waits until the reset of the peer arrived, the socket has no peer after that.
        fn wait_reset<P>(fixture: &Fixture<P>) {
            let deadline = Instant::now() + Duration::from_secs(5);
            let connected = || {
                fixture
                    .ops
                    .0
                    .with(|streams| streams[fixture.id].io.peer_addr().is_ok())
            };
            while connected() {
                assert!(Instant::now() < deadline, "connection is still open");
                std::thread::sleep(Duration::from_millis(1));
            }
        }

        /// Takes the read buffer and returns its length.
        fn take_input<P>(fixture: &Fixture<P>) -> usize {
            fixture.io.with_read_dst(|b| b.take().len())
        }

        #[derive(Default)]
        struct Woken(AtomicBool);

        impl Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        /// Pauses reads as a dispatcher and the io task do, returns the waker of the
        /// dispatcher.
        fn pause<P>(fixture: &Fixture<P>) -> Arc<Woken> {
            let woken = Arc::new(Woken::default());
            let waker = woken.clone().into();
            let paused = fixture.io.poll_read_pause(&mut Context::from_waker(&waker));
            assert!(paused.is_pending());
            fixture.ops.0.interest(fixture.id as u32, false, false);
            woken
        }

        /// Pauses reads, then sends `size` bytes from the peer, which disarms
        /// read interest.
        fn pause_and_disarm<P>(
            fixture: &mut Fixture<P>,
            size: usize,
            send: impl FnOnce(&mut Fixture<P>, &[u8]),
        ) -> Arc<Woken> {
            let woken = pause(fixture);
            send(fixture, &vec![b'x'; size]);
            handle_events(fixture, |f| !f.flags().contains(Flags::RD));
            assert!(!fixture.flags().contains(Flags::RD), "still armed");
            assert!(!fixture.io.is_read_closed(), "closed before the peer");
            woken
        }

        /// Resumes reads and handles the poller's events until read eof, returns
        /// the number of bytes received.
        fn resume_until_eof<P>(fixture: &mut Fixture<P>) -> usize {
            let mut received = 0;
            let deadline = Instant::now() + Duration::from_secs(5);
            while !fixture.flags().contains(Flags::RD_EOF) && Instant::now() < deadline {
                received += take_input(fixture);
                fixture.ops.0.interest(fixture.id as u32, true, false);
                for ev in poll_events(fixture, Duration::from_millis(1)) {
                    fixture.fire(ev);
                }
            }
            received + take_input(fixture)
        }

        /// STATEMENT: A peer that closes while reads are paused is reported by the first
        /// poller event, which wakes the dispatcher and leaves the stream open.
        ///
        /// HOW:
        /// - Pause reads of a TCP stream, close the peer and handle one batch of poller events.
        /// - Expect `is_read_closed()` and a woken dispatcher, no read eof, and the `Io` still
        ///   active.
        /// - Expect no further poller event.
        #[ntex::test]
        async fn close_while_paused_is_reported() {
            let (mut fixture, peer) = Fixture::tcp();
            let woken = pause(&fixture);
            drop(peer);

            for ev in poll_events(&fixture, Duration::from_secs(5)) {
                fixture.fire(ev);
            }
            let closed = fixture.io.is_read_closed();
            let eof = fixture.io.is_read_eof();
            let active = fixture.io.is_active();
            let later = poll_events(&fixture, Duration::from_millis(50)).len();
            fixture.teardown();

            assert!(closed, "close was not reported");
            assert!(woken.0.load(Ordering::Relaxed), "dispatcher was not woken");
            assert!(!eof, "read during a pause");
            assert!(active, "close stopped the stream");
            assert_eq!(later, 0, "poller kept reporting the stream");
        }

        /// STATEMENT: A half-close behind input that arrived during a read pause is reported
        /// without reading that input, and resumed reads deliver it through eof.
        ///
        /// HOW:
        /// - Pause reads of a TCP stream and send 5000 bytes, which disarms read interest.
        /// - Shut the peer's write half and handle the poller's events until the close is
        ///   reported; expect a woken dispatcher.
        /// - Expect all 5000 bytes still queued in the socket and no further poller event.
        /// - Resume reads; expect 5000 bytes and then eof.
        #[ntex::test]
        async fn half_close_behind_paused_input_is_reported() {
            let (mut fixture, mut peer) = Fixture::tcp();
            let woken = pause_and_disarm(&mut fixture, 5000, |_, data| {
                peer.write_all(data).unwrap();
            });
            peer.shutdown(Shutdown::Write).unwrap();

            handle_events(&mut fixture, |f| f.io.is_read_closed());
            let closed = fixture.io.is_read_closed();
            let kept = queued(fixture.fd());
            let later = poll_events(&fixture, Duration::from_millis(50)).len();
            let received = resume_until_eof(&mut fixture);
            let eof = fixture.io.is_read_eof();
            fixture.teardown();

            assert!(closed, "half-close was not reported");
            assert!(woken.0.load(Ordering::Relaxed), "dispatcher was not woken");
            assert_eq!(kept, 5000, "read during a pause");
            assert_eq!(later, 0, "poller kept reporting the stream");
            assert_eq!(received, 5000, "queued input was lost");
            assert!(eof, "eof did not reach the io layer");
        }

        /// STATEMENT: A Unix peer that closes behind input that arrived during a read pause,
        /// which epoll also reports as `HUP`, is reported like a TCP peer.
        ///
        /// HOW:
        /// - Pause reads of a Unix stream and send 5000 bytes, which disarms read interest.
        /// - Close the peer and handle the poller's events until the close is reported.
        /// - Expect a woken dispatcher, the `HUP` flag on epoll, the `Io` still active, and no
        ///   further poller event.
        /// - Resume reads; expect 5000 bytes.
        #[ntex::test]
        async fn unix_close_behind_paused_input_is_reported() {
            let mut fixture = Fixture::new();
            let woken = pause_and_disarm(&mut fixture, 5000, |f, data| {
                f.peer.write_all(data).unwrap();
            });
            close_peer(&mut fixture);

            handle_events(&mut fixture, |f| f.io.is_read_closed());
            let closed = fixture.io.is_read_closed();
            let flags = fixture.flags();
            let active = fixture.io.is_active();
            let later = poll_events(&fixture, Duration::from_millis(50)).len();
            let received = resume_until_eof(&mut fixture);
            fixture.teardown();

            assert!(closed, "close was not reported");
            assert!(woken.0.load(Ordering::Relaxed), "dispatcher was not woken");
            assert!(
                KQUEUE || flags.contains(Flags::HUP),
                "not a hang-up: {flags:?}"
            );
            assert!(active, "close stopped the stream");
            assert_eq!(later, 0, "poller kept reporting the stream");
            assert_eq!(received, 5000, "queued input was lost");
        }

        /// STATEMENT: A half-close that arrives together with more input than read
        /// backpressure admits is reported before that input is read.
        ///
        /// HOW:
        /// - With 1 KiB of read backpressure and 4 KiB pages, send 6 KiB from the peer and
        ///   shut its write half.
        /// - Handle the poller's events until read interest ends; expect the close reported,
        ///   input still queued in the socket, and no further poller event.
        /// - Resume reads; expect all 6 KiB and then eof.
        #[ntex::test]
        async fn half_close_behind_backpressure_is_reported() {
            // Fits the 8 KiB buffer of a Unix socket on macOS
            const SIZE: usize = 6 * 1024;

            let mut fixture = Fixture::with_cfg(small_reads());
            fixture.peer.write_all(&[b'x'; SIZE]).unwrap();
            fixture.peer.shutdown(Shutdown::Write).unwrap();

            handle_events(&mut fixture, |f| !f.flags().contains(Flags::RD));
            let closed = fixture.io.is_read_closed();
            let kept = queued(fixture.fd());
            let later = poll_events(&fixture, Duration::from_millis(50)).len();
            let received = resume_until_eof(&mut fixture);
            let eof = fixture.io.is_read_eof();
            fixture.teardown();

            assert!(closed, "half-close was not reported");
            assert!(kept > 0, "input was not held back");
            assert_eq!(later, 0, "poller kept reporting the stream");
            assert_eq!(received, SIZE, "queued input was lost");
            assert!(eof, "eof did not reach the io layer");
        }

        /// STATEMENT: Reporting a half-close during a read pause keeps write interest, so
        /// pending output still reaches the peer.
        ///
        /// HOW:
        /// - Pause reads and send 1 KiB from the peer, which disarms read interest.
        /// - Queue 1 MiB of output and write the stream directly, which arms write interest.
        /// - Shut the peer's write half and handle the poller's events until the close is
        ///   reported; expect `WR` still set and no further poller event.
        /// - Drain the peer while handling the poller's events; expect all output.
        #[ntex::test]
        async fn close_report_keeps_write_interest() {
            const SIZE: usize = 1024 * 1024;

            let mut fixture = Fixture::new();
            pause_and_disarm(&mut fixture, 1024, |f, data| {
                f.peer.write_all(data).unwrap();
            });
            fixture.io.encode_slice(&vec![b'x'; SIZE]).unwrap();
            fixture.ops.0.write_stream(fixture.id as u32);
            fixture.peer.shutdown(Shutdown::Write).unwrap();

            handle_events(&mut fixture, |f| f.io.is_read_closed());
            let closed = fixture.io.is_read_closed();
            let flags = fixture.flags();
            let later = poll_events(&fixture, Duration::from_millis(50)).len();

            fixture.peer.set_nonblocking(true).unwrap();
            let mut received = 0;
            let mut buf = vec![0u8; 64 * 1024];
            let deadline = Instant::now() + Duration::from_secs(5);
            while received < SIZE && Instant::now() < deadline {
                while let Ok(n) = fixture.peer.read(&mut buf) {
                    assert_ne!(n, 0, "stream closed");
                    received += n;
                }
                for ev in poll_events(&fixture, Duration::from_millis(1)) {
                    fixture.fire(ev);
                }
            }
            fixture.teardown();

            assert!(closed, "half-close was not reported");
            assert!(
                flags.contains(Flags::WR) && !flags.contains(Flags::RD),
                "unexpected interest: {flags:?}"
            );
            assert_eq!(later, 0, "poller kept reporting the stream");
            assert_eq!(received, SIZE, "output was not sent completely");
        }

        /// STATEMENT: A reset behind input that arrived during a read pause stops the stream
        /// with the socket error, and is not reported as a close of the sending side.
        ///
        /// HOW:
        /// - Pause reads of a TCP stream and send 5000 bytes, which disarms read interest.
        /// - Reset the connection from the peer and handle the poller's events until the
        ///   stream is detached.
        /// - Expect peer-gone status with `ECONNRESET`, and `is_read_closed()` unset.
        #[ntex::test]
        async fn reset_behind_paused_input_stops() {
            let (mut fixture, mut peer) = Fixture::tcp();
            pause_and_disarm(&mut fixture, 5000, |_, data| peer.write_all(data).unwrap());
            // abortive close sends a reset
            let peer = Socket::from(peer);
            peer.set_linger(Some(Duration::ZERO)).unwrap();
            drop(peer);

            handle_events(&mut fixture, |f| f.flags().contains(Flags::DETACHED));
            let closed = fixture.io.is_read_closed();
            let detached = fixture.flags().contains(Flags::DETACHED);
            assert!(detached, "reset did not stop the stream");
            let err = peer_gone_error(&fixture.io).await;
            fixture.teardown();

            assert_eq!(err.and_then(|e| e.raw_os_error()), Some(libc::ECONNRESET));
            assert!(!closed, "reset was reported as a close");
        }

        /// STATEMENT: A reset behind more input than read backpressure admits stops the
        /// stream with the socket error, although no read gets far enough to find it.
        ///
        /// HOW:
        /// - With 1 KiB of read backpressure and 4 KiB pages, send 16 KiB over TCP, reset the
        ///   connection from the peer and wait until the socket knows about it.
        /// - Handle the poller's events until the stream is detached.
        /// - Expect peer-gone status with `ECONNRESET`, and `is_read_closed()` unset.
        #[ntex::test]
        async fn reset_behind_backpressure_stops() {
            let (mut fixture, mut peer) = Fixture::tcp_with_cfg(small_reads());
            peer.write_all(&[b'x'; 16 * 1024]).unwrap();
            // abortive close sends a reset
            let peer = Socket::from(peer);
            peer.set_linger(Some(Duration::ZERO)).unwrap();
            drop(peer);
            wait_reset(&fixture);

            handle_events(&mut fixture, |f| f.flags().contains(Flags::DETACHED));
            let detached = fixture.flags().contains(Flags::DETACHED);
            let closed = fixture.io.is_read_closed();
            assert!(detached, "reset did not stop the stream");
            let err = peer_gone_error(&fixture.io).await;
            fixture.teardown();

            assert_eq!(err.and_then(|e| e.raw_os_error()), Some(libc::ECONNRESET));
            assert!(!closed, "reset was reported as a close");
        }

        /// STATEMENT: Input that fills the receive buffer during a read pause is neither
        /// read nor reported on every wait, and arrives completely once reads resume.
        ///
        /// HOW:
        /// - Pause reads and write from the peer until its writes would block.
        /// - Handle the events of one wait; expect no further poller event and all input
        ///   still queued in the socket.
        /// - Arm and disarm write interest as a flush does; expect no event for the input.
        /// - Close the peer and resume reads; expect everything it sent and then eof.
        #[ntex::test]
        async fn full_buffer_behind_pause_is_reported_once() {
            let mut fixture = Fixture::new();
            pause_and_disarm(&mut fixture, 1024, |f, data| {
                f.peer.write_all(data).unwrap();
            });
            let sent = 1024 + fill_from_peer(&mut fixture);

            handle_batch(&mut fixture);
            let later = poll_events(&fixture, Duration::from_millis(50)).len();
            let kept = queued(fixture.fd());

            let id = fixture.id as u32;
            fixture.ops.0.with(|streams| {
                let item = &mut streams[id as usize];
                fixture.ops.0.modify(id, item, false, true);
                fixture.ops.0.modify(id, item, false, false);
            });
            let after_write = poll_events(&fixture, Duration::from_millis(50)).len();

            close_peer(&mut fixture);
            let received = resume_until_eof(&mut fixture);
            let eof = fixture.io.is_read_eof();
            fixture.teardown();

            assert_eq!(later, 0, "poller kept reporting the full buffer");
            assert_eq!(
                usize::try_from(kept),
                Ok(sent),
                "input was read during the pause"
            );
            assert_eq!(after_write, 0, "write interest armed the reports again");
            assert_eq!(received, sent, "input was lost");
            assert!(eof, "eof did not reach the io layer");
        }

        /// STATEMENT: After a full receive buffer, a close is reported again once a resume
        /// read some of the input, even if backpressure stops the reads right away.
        ///
        /// HOW:
        /// - With 1 KiB of read backpressure and 4 KiB pages, pause reads and write from the
        ///   peer until its writes would block. Handle the events of one wait.
        /// - Resume reads once; expect read interest still disarmed.
        /// - Close the peer and handle the poller's events until the close is reported.
        /// - Resume reads; expect everything the peer sent and then eof.
        #[ntex::test]
        async fn close_is_reported_after_full_buffer_made_room() {
            let mut fixture = Fixture::with_cfg(small_reads());
            pause_and_disarm(&mut fixture, 1024, |f, data| {
                f.peer.write_all(data).unwrap();
            });
            let sent = 1024 + fill_from_peer(&mut fixture);
            handle_batch(&mut fixture);

            fixture.ops.0.interest(fixture.id as u32, true, false);
            let flags = fixture.flags();
            close_peer(&mut fixture);
            handle_events(&mut fixture, |f| f.io.is_read_closed());
            let closed = fixture.io.is_read_closed();
            let later = poll_events(&fixture, Duration::from_millis(50)).len();
            let received = resume_until_eof(&mut fixture);
            let eof = fixture.io.is_read_eof();
            fixture.teardown();

            assert!(
                !flags.contains(Flags::RD),
                "reads were not stopped: {flags:?}"
            );
            assert!(closed, "close was not reported");
            assert_eq!(later, 0, "poller kept reporting the stream");
            assert_eq!(received, sent, "input was lost");
            assert!(eof, "eof did not reach the io layer");
        }

        /// STATEMENT: A peer that closes with input still queued is reported by epoll as
        /// `HUP`, and the stream reads that input and then eof instead of stopping.
        ///
        /// HOW:
        /// - Write 8 KiB from the peer and close it.
        /// - Handle the poller's events until read eof.
        /// - Expect all 8 KiB read, read eof with the `Io` still active, `HUP` and
        ///   `UNREGISTERED` without `RD` or `DETACHED`, and no further poller event.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        #[ntex::test]
        async fn hup_reads_queued_input() {
            let mut fixture = Fixture::new();
            fixture.peer.write_all(&[b'x'; 8192]).unwrap();
            close_peer(&mut fixture);

            handle_events(&mut fixture, |f| f.flags().contains(Flags::RD_EOF));
            let flags = fixture.flags();
            let read = take_input(&fixture);
            let eof = fixture.io.is_read_eof();
            let active = fixture.io.is_active();
            let later = poll_events(&fixture, Duration::from_millis(50)).len();
            fixture.teardown();

            assert_eq!(read, 8192, "queued input was lost");
            assert!(eof, "eof did not reach the io layer");
            assert!(active, "hang-up stopped the stream");
            assert!(
                flags.contains(Flags::HUP | Flags::RD_EOF | Flags::UNREGISTERED)
                    && !flags.intersects(Flags::RD | Flags::DETACHED),
                "hung-up stream was not deleted after eof: {flags:?}"
            );
            assert_eq!(later, 0, "poller kept reporting the stream");
        }

        /// STATEMENT: A hang-up while read backpressure holds input back deletes the stream
        /// from the poller, and resumed reads deliver the input it kept through eof.
        ///
        /// HOW:
        /// - With 1 KiB of read backpressure and 4 KiB pages, write 16 KiB from the peer and
        ///   close it.
        /// - Handle the poller's events until the stream is deleted.
        /// - Expect `HUP` without `RD`, `RD_EOF` or `DETACHED`, input queued in the socket,
        ///   and no further poller event.
        /// - Take the read buffer and resume read interest, handling the poller's events,
        ///   until read eof; expect all 16 KiB received.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        #[ntex::test]
        async fn hup_while_paused_deletes_and_resumes() {
            use ntex_bytes::BytePageSize;
            use ntex_io::IoConfig;

            const SIZE: usize = 16 * 1024;

            let mut fixture = Fixture::with_cfg(
                SharedCfg::new("HUP").add(
                    IoConfig::default()
                        .set_read_size(BytePageSize::Size4, BytePageSize::Size4)
                        .set_read_backpressure(1024),
                ),
            );
            fixture.peer.write_all(&[b'x'; SIZE]).unwrap();
            close_peer(&mut fixture);

            handle_events(&mut fixture, |f| f.flags().contains(Flags::UNREGISTERED));
            let paused = fixture.flags();
            let kept = queued(fixture.fd());
            let later = poll_events(&fixture, Duration::from_millis(50)).len();

            let received = resume_until_eof(&mut fixture);
            let eof = fixture.io.is_read_eof();
            fixture.teardown();

            assert!(
                paused.contains(Flags::HUP | Flags::UNREGISTERED)
                    && !paused.intersects(Flags::RD | Flags::RD_EOF | Flags::DETACHED),
                "paused stream was not deleted: {paused:?}"
            );
            assert!(kept > 0, "input was not held back");
            assert_eq!(later, 0, "poller kept reporting the paused stream");
            assert_eq!(received, SIZE, "queued input was lost");
            assert!(eof, "eof did not reach the io layer");
        }

        /// STATEMENT: A hang-up reported while no interest is armed neither reads nor stops
        /// the stream, and deletes it from the poller.
        ///
        /// HOW:
        /// - Write 1 KiB from the peer and disarm read interest.
        /// - Fire a readable and writable hang-up event, as epoll reports one.
        /// - Expect nothing read, the `Io` still active, and `HUP` and `UNREGISTERED`
        ///   without `RD`, `RD_EOF` or `DETACHED`.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        #[ntex::test]
        async fn hup_without_interest_does_not_read() {
            let mut fixture = Fixture::new();
            fixture.peer.write_all(&[b'x'; 1024]).unwrap();
            // read interest is armed at registration
            fixture
                .ops
                .0
                .with(|streams| streams[fixture.id].flags.remove(Flags::RD));

            fixture.fire(Event::all(0).with_interrupt());
            let flags = fixture.flags();
            let read = take_input(&fixture);
            let active = fixture.io.is_active();
            fixture.teardown();

            assert_eq!(read, 0, "read while not armed");
            assert!(active, "hang-up stopped the stream");
            assert!(
                flags.contains(Flags::HUP | Flags::UNREGISTERED)
                    && !flags.intersects(Flags::RD | Flags::RD_EOF | Flags::DETACHED),
                "hung-up stream was not deleted: {flags:?}"
            );
        }

        /// STATEMENT: An `EPOLLERR` reset stops the stream with the socket error, even while
        /// read interest is not armed.
        ///
        /// HOW:
        /// - Clear read interest and reset the connection from the peer.
        /// - Expect a separate poller to report an error event for the socket.
        /// - Deliver that event; expect peer-gone status with `ECONNRESET`.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        #[ntex::test]
        async fn err_without_read_armed_reports_socket_error() {
            use ::ntex_polling::{Events, PollMode, Poller};

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (socket, _) = listener.accept().unwrap();
            socket.set_nonblocking(true).unwrap();

            // a separate poller observes the kernel event for the socket
            let poller = Poller::new().unwrap();
            // SAFETY: The poller is dropped before `socket` is closed.
            unsafe {
                poller
                    .add_with_mode(&socket, Event::none(0), PollMode::Oneshot)
                    .unwrap();
            }

            let reactor = Reactor::new().unwrap();
            let ops = StreamOps::get(&reactor);
            let ctl = Rc::new(Cell::new(None));
            let io = Io::new(
                TestStream {
                    socket: Socket::from(socket),
                    ops: ops.clone(),
                    origin: Origin::Converted,
                    ctl: ctl.clone(),
                },
                SharedCfg::default(),
            );
            let ctl = ctl.take().unwrap();
            // read interest is armed at registration
            ops.0
                .with(|streams| streams[ctl.id as usize].flags.remove(Flags::RD));
            let mut handler = StreamOpsHandler {
                inner: ops.0.clone(),
            };

            // abortive close sends a reset
            let peer = Socket::from(peer);
            peer.set_linger(Some(std::time::Duration::ZERO)).unwrap();
            drop(peer);

            let mut events = Events::new();
            poller
                .wait(&mut events, Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let ev = events.iter().next().expect("no event for the reset");
            assert_eq!(ev.is_err(), Some(true));
            drop(poller);

            handler.event(ctl.id as usize, ev);

            let err = peer_gone_error(&io).await;
            let flags = ops.0.with(|streams| streams[ctl.id as usize].flags);
            handler.cleanup();
            drop(ctl);

            assert_eq!(err.and_then(|e| e.raw_os_error()), Some(libc::ECONNRESET));
            assert!(
                flags.contains(Flags::RD_EOF | Flags::RD_RESET),
                "reset did not mark the stream: {flags:?}"
            );
        }

        async fn peer_gone_error(io: &Io) -> Option<io::Error> {
            match std::future::poll_fn(|cx| io.poll_status_update(cx)).await {
                ntex_io::IoStatusUpdate::PeerGone(err) => err,
                st => panic!("unexpected status {st:?}"),
            }
        }
    }

    /// Socket options queried by stream teardown.
    ///
    /// Only epoll reports `ERR` and the linger query is a stub on Apple and BSD platforms,
    /// so these tests run on Linux.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    mod option_queries {
        use super::*;

        /// STATEMENT: Only a stream converted from an application stream queries its linger
        /// timeout on close; a prepared stream is closed without a socket option query.
        ///
        /// HOW:
        /// - Register the accepted side of a loopback TCP connection as converted, then as
        ///   prepared.
        /// - Close each stream; expect one socket option query for the converted stream and
        ///   none for the prepared one.
        #[ntex::test]
        async fn only_converted_stream_queries_linger() {
            let queries = |origin| {
                let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let _peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
                let (socket, _) = listener.accept().unwrap();
                Fixture::with_origin(Socket::from(socket), (), SharedCfg::default(), origin).close()
            };

            assert_eq!(queries(Origin::Converted), 1);
            assert_eq!(queries(Origin::Prepared), 0);
        }

        /// STATEMENT: The teardown of a reset connection queries no socket option: the
        /// failed read already took the socket error, and a reset socket never lingers.
        ///
        /// HOW:
        /// - Reset a converted TCP stream from the peer and take the readable error event
        ///   for it from a separate poller.
        /// - Deliver the event; expect peer-gone status with the `ECONNRESET` of the read.
        /// - Close the stream; expect no socket option query from the event or the close.
        #[ntex::test]
        async fn reset_teardown_queries_no_socket_option() {
            use ::ntex_polling::{Events, PollMode, Poller};

            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let peer = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
            let (socket, _) = listener.accept().unwrap();

            // a separate poller observes the kernel event for the socket
            let poller = Poller::new().unwrap();
            // SAFETY: The poller is dropped before `socket` is closed.
            unsafe {
                poller
                    .add_with_mode(&socket, Event::readable(0), PollMode::Oneshot)
                    .unwrap();
            }
            let mut fixture = Fixture::with_socket(Socket::from(socket), (), SharedCfg::default());

            // abortive close sends a reset
            let peer = Socket::from(peer);
            peer.set_linger(Some(std::time::Duration::ZERO)).unwrap();
            drop(peer);

            let mut events = Events::new();
            poller
                .wait(&mut events, Some(std::time::Duration::from_secs(5)))
                .unwrap();
            let ev = events.iter().next().expect("no event for the reset");
            assert!(ev.readable);
            assert_eq!(ev.is_err(), Some(true));
            drop(poller);

            let before = OPTION_QUERIES.get();
            fixture.fire(ev);
            let queried = OPTION_QUERIES.get() - before;
            let flags = fixture.flags();
            let err = match std::future::poll_fn(|cx| fixture.io.poll_status_update(cx)).await {
                ntex_io::IoStatusUpdate::PeerGone(err) => err,
                st => panic!("unexpected status {st:?}"),
            };

            assert!(
                flags.contains(Flags::RD_RESET),
                "reset was not read: {flags:?}"
            );
            assert_eq!(err.and_then(|e| e.raw_os_error()), Some(libc::ECONNRESET));
            assert_eq!(queried + fixture.close(), 0);
        }
    }

    /// Teardown of streams whose input ended.
    mod input_end {
        use std::{io::Write, net::Shutdown, time::Duration};

        use super::*;

        fn wait_readable(fd: os::fd::RawFd) {
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `pfd` is valid for the duration of the call.
            let res = unsafe { libc::poll(&raw mut pfd, 1, 5000) };
            assert_eq!(res, 1, "socket did not become readable");
        }

        /// STATEMENT: A read that ends the input marks the stream: eof as ended, a reset as
        /// ended and closed. A read that returns data leaves it unmarked.
        ///
        /// HOW:
        /// - Write from the peer and fire a readable event; expect neither `RD_EOF` nor
        ///   `RD_RESET`.
        /// - Shut the peer's write half and fire a readable event; expect `RD_EOF` only.
        /// - Close a TCP peer with a zero linger timeout, which sends a reset, wait until the
        ///   socket is readable and fire a readable event; expect `RD_EOF` and `RD_RESET`.
        #[ntex::test]
        async fn read_end_marks_the_stream() {
            // streams of one thread share the slab, `teardown` of the last cleans up all
            let mut unix = Fixture::new();
            let (mut tcp, peer) = Fixture::tcp();

            unix.peer.write_all(b"data").unwrap();
            unix.fire(Event::readable(0));
            let data = unix.flags();
            unix.peer.shutdown(Shutdown::Write).unwrap();
            unix.fire(Event::readable(0));
            let eof = unix.flags();

            socket2::SockRef::from(&peer)
                .set_linger(Some(Duration::ZERO))
                .unwrap();
            drop(peer);
            wait_readable(tcp.fd());
            tcp.fire(Event::readable(0));
            let reset = tcp.flags();
            drop(unix);
            tcp.teardown();

            assert!(
                !data.intersects(Flags::RD_EOF | Flags::RD_RESET),
                "data marked the stream: {data:?}"
            );
            assert!(eof.contains(Flags::RD_EOF), "eof did not mark the stream");
            assert!(
                !eof.contains(Flags::RD_RESET),
                "eof marked the stream as reset"
            );
            assert!(
                reset.contains(Flags::RD_EOF | Flags::RD_RESET),
                "reset did not mark the stream: {reset:?}"
            );
        }

        /// STATEMENT: Shutting down a stream whose input ended leaves its receive queue alone,
        /// a stream without a recorded end drains it.
        ///
        /// HOW:
        /// - The peer writes 4 bytes and shuts its write half, so the queue keeps the bytes
        ///   through `shutdown(2)` on every platform (macOS flushes it unless the input
        ///   already ended).
        /// - Shut down an unmarked stream; expect an empty receive queue.
        /// - Shut down a stream marked `RD_EOF`; expect the 4 bytes still queued.
        #[ntex::test]
        async fn shutdown_after_eof_skips_drain() {
            let mut unmarked = Fixture::new();
            let mut ended = Fixture::new();
            for fixture in [&mut unmarked, &mut ended] {
                fixture.peer.write_all(b"data").unwrap();
                fixture.peer.shutdown(Shutdown::Write).unwrap();
            }
            ended.mark(Flags::RD_EOF);

            unmarked.shutdown().unwrap();
            ended.shutdown().unwrap();
            let drained = queued(unmarked.fd());
            let kept = queued(ended.fd());
            drop(unmarked);
            ended.teardown();

            assert_eq!(drained, 0, "unmarked stream was not drained");
            assert_eq!(kept, 4, "stream was drained after eof");
        }

        /// STATEMENT: Shutting down a reset stream skips `shutdown(2)`, a stream that only
        /// read eof is still shut down.
        ///
        /// HOW:
        /// - Mark one stream `RD_EOF` and another `RD_EOF | RD_RESET`, their peers stay open.
        /// - Shut both down; expect the first peer to read eof and the read of the second peer
        ///   to would-block.
        #[ntex::test]
        async fn shutdown_after_reset_skips_shutdown() {
            let mut ended = Fixture::new();
            let mut reset = Fixture::new();
            ended.mark(Flags::RD_EOF);
            reset.mark(Flags::RD_EOF | Flags::RD_RESET);

            ended.shutdown().unwrap();
            reset.shutdown().unwrap();
            let mut buf = [0u8; 1];
            ended.peer.set_nonblocking(true).unwrap();
            reset.peer.set_nonblocking(true).unwrap();
            let ended_read = io::Read::read(&mut ended.peer, &mut buf);
            let reset_read = io::Read::read(&mut reset.peer, &mut buf);
            drop(ended);
            reset.teardown();

            assert_eq!(ended_read.unwrap(), 0, "eof stream was not shut down");
            assert_eq!(
                reset_read.map_err(|e| e.kind()),
                Err(io::ErrorKind::WouldBlock),
                "reset stream was shut down"
            );
        }
    }

    /// Deleting streams from the poller once their input ended.
    mod delete_at_eof {
        use std::{
            io::Read,
            net::Shutdown,
            os::fd::BorrowedFd,
            time::{Duration, Instant},
        };

        use super::*;

        /// A stream that is deleted at eof whatever the poller, so kqueue runs the shared
        /// logic too.
        fn deleting() -> Fixture {
            let fixture = Fixture::new();
            fixture.ops.0.delete_on_eof.set(true);
            fixture
        }

        /// Shuts the peer's write half and handles the readable event that reports it.
        fn end_input(fixture: &mut Fixture) {
            fixture.peer.shutdown(Shutdown::Write).unwrap();
            fixture.fire(Event::readable(0));
            assert!(fixture.flags().contains(Flags::RD_EOF));
        }

        /// Whether the poller rejects a change of the stream as not registered.
        fn unknown_to_poller(fixture: &Fixture) -> bool {
            // SAFETY: the stream entry keeps the fd open for the duration of the call.
            let fd = unsafe { BorrowedFd::borrow_raw(fixture.fd()) };
            match fixture.reactor.poller().modify(fd, Event::none(0)) {
                Err(e) => e.kind() == io::ErrorKind::NotFound,
                Ok(()) => false,
            }
        }

        fn failed_changes(fixture: &Fixture) -> bool {
            fixture.ops.0.api.has_changes()
        }

        /// STATEMENT: A stream whose input ended while no write interest was armed is deleted
        /// from the poller by the read that returned eof, and stays usable.
        ///
        /// HOW:
        /// - Shut the peer's write half and fire one readable event, which reads eof.
        /// - Expect `UNREGISTERED` without `RD` or `DETACHED`, the poller to reject a change
        ///   of the stream as unknown, and no failed poller operation.
        #[ntex::test]
        async fn eof_without_write_interest_deletes() {
            let mut fixture = deleting();
            end_input(&mut fixture);

            let flags = fixture.flags();
            let unknown = unknown_to_poller(&fixture);
            let failed = failed_changes(&fixture);
            fixture.teardown();

            assert!(
                flags.contains(Flags::UNREGISTERED)
                    && !flags.intersects(Flags::RD | Flags::DETACHED),
                "eof did not delete the stream: {flags:?}"
            );
            assert!(unknown, "stream is still registered");
            assert!(!failed, "a poller operation failed");
        }

        /// STATEMENT: Output written after the stream was deleted at eof adds it to the poller
        /// again, is sent completely, and the stream is deleted again once it drained.
        ///
        /// HOW:
        /// - End the input, then queue 1 MiB of output and write the stream directly.
        /// - Expect `WR` without `UNREGISTERED`.
        /// - Drain the peer and handle the poller's events until write interest ends.
        /// - Expect the peer to receive all output, `UNREGISTERED` again, the poller to reject
        ///   a change of the stream as unknown, and no failed poller operation.
        #[ntex::test]
        async fn write_after_eof_adds_again() {
            const SIZE: usize = 1024 * 1024;

            let mut fixture = deleting();
            end_input(&mut fixture);
            fixture.io.encode_slice(&vec![b'x'; SIZE]).unwrap();
            fixture.ops.0.write_stream(fixture.id as u32);
            let armed = fixture.flags();

            fixture.peer.set_nonblocking(true).unwrap();
            let mut received = 0;
            let mut buf = vec![0u8; 64 * 1024];
            let mut events = ntex_polling::Events::new();
            let deadline = Instant::now() + Duration::from_secs(5);
            loop {
                loop {
                    match fixture.peer.read(&mut buf) {
                        Ok(n) => {
                            assert_ne!(n, 0, "stream closed");
                            received += n;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => panic!("peer read failed: {e}"),
                    }
                }
                if !fixture.flags().contains(Flags::WR) || Instant::now() > deadline {
                    break;
                }
                events.clear();
                fixture
                    .reactor
                    .poller()
                    .wait(&mut events, Some(Duration::from_millis(10)))
                    .unwrap();
                for ev in events.iter() {
                    fixture.fire(ev);
                }
            }
            let flags = fixture.flags();
            let unknown = unknown_to_poller(&fixture);
            let failed = failed_changes(&fixture);
            fixture.teardown();

            assert!(
                armed.contains(Flags::WR) && !armed.contains(Flags::UNREGISTERED),
                "write did not add the stream again: {armed:?}"
            );
            assert_eq!(received, SIZE, "output was not sent completely");
            assert!(
                flags.contains(Flags::UNREGISTERED) && !flags.contains(Flags::WR),
                "drained stream was not deleted again: {flags:?}"
            );
            assert!(unknown, "stream is still registered");
            assert!(!failed, "a poller operation failed");
        }

        /// STATEMENT: A stream whose input ended while write interest is armed stays
        /// registered for output only.
        ///
        /// HOW:
        /// - Queue 1 MiB of output and write the stream directly, which arms write interest.
        /// - End the input.
        /// - Expect `RD_EOF` and `WR` without `RD` or `UNREGISTERED`.
        #[ntex::test]
        async fn eof_with_write_interest_stays_registered() {
            let mut fixture = deleting();
            fixture.io.encode_slice(&vec![b'x'; 1024 * 1024]).unwrap();
            fixture.ops.0.write_stream(fixture.id as u32);
            end_input(&mut fixture);

            let flags = fixture.flags();
            fixture.teardown();

            assert!(
                flags.contains(Flags::RD_EOF | Flags::WR)
                    && !flags.intersects(Flags::RD | Flags::UNREGISTERED),
                "stream with pending output was deleted or kept reading: {flags:?}"
            );
        }

        /// STATEMENT: Closing a stream that was deleted at eof deletes nothing more from the
        /// poller, in either drop order of its handles.
        ///
        /// HOW:
        /// - End the input of two streams.
        /// - Drop the primary handle of the first before its `Io`, and the `Io` of the second
        ///   before its primary handle.
        /// - Expect no failed poller operation (deleting an unknown descriptor fails), no
        ///   streams left, and both peers reading eof.
        #[ntex::test]
        async fn closing_deleted_stream_deletes_nothing() {
            let mut primary_first = deleting();
            let mut io_first = deleting();
            for fixture in [&mut primary_first, &mut io_first] {
                end_input(fixture);
                fixture.peer.set_nonblocking(true).unwrap();
            }
            let ops = primary_first.ops.clone();

            let Fixture {
                io,
                ctl,
                mut peer,
                mut handler,
                reactor,
                ..
            } = primary_first;
            drop(ctl);
            drop(io);
            handler.tick();
            let primary_first_read = peer.read(&mut [0u8; 1]).map_err(|e| e.kind());

            let Fixture {
                io, ctl, mut peer, ..
            } = io_first;
            drop(io);
            drop(ctl);
            handler.tick();
            let io_first_read = peer.read(&mut [0u8; 1]).map_err(|e| e.kind());

            let failed = ops.0.api.has_changes();
            let empty = ops.0.with(|streams| streams.is_empty());
            handler.cleanup();
            drop(reactor);

            assert!(!failed, "a poller operation failed");
            assert!(empty, "streams were left");
            assert_eq!(primary_first_read, Ok(0), "primary-first stream not closed");
            assert_eq!(io_first_read, Ok(0), "io-first stream not closed");
        }

        /// STATEMENT: Only epoll deletes a stream at eof, where it saves a syscall; kqueue
        /// keeps read interest armed as after any drained read, and the stream registered.
        ///
        /// HOW:
        /// - End the input of a stream with the default setting.
        /// - Expect `UNREGISTERED` on Linux and Android, and `RD | RD_PAUSED` elsewhere.
        #[ntex::test]
        async fn eof_deletes_only_on_epoll() {
            let mut fixture = Fixture::new();
            end_input(&mut fixture);

            let flags = fixture.flags();
            fixture.teardown();

            if cfg!(any(target_os = "linux", target_os = "android")) {
                assert!(flags.contains(Flags::UNREGISTERED), "{flags:?}");
            } else {
                assert!(
                    flags.contains(Flags::RD | Flags::RD_PAUSED)
                        && !flags.contains(Flags::UNREGISTERED),
                    "{flags:?}"
                );
            }
        }
    }

    /// STATEMENT: Pollers that support it use level-triggered interest, so unchanged interest
    /// needs no re-arm after every event.
    ///
    /// HOW:
    /// - Create a stream fixture.
    /// - On Linux and Android, expect `PollMode::Level`.
    #[ntex::test]
    async fn level_mode_where_supported() {
        let fixture = Fixture::new();
        let mode = fixture.ops.0.mode;
        fixture.teardown();

        #[cfg(any(target_os = "linux", target_os = "android"))]
        assert_eq!(mode, PollMode::Level);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let _ = mode;
    }

    /// STATEMENT: A failed reactor operation stops its stream, and errors for unknown streams
    /// are ignored.
    ///
    /// HOW:
    /// - Report an error for the stream and for an unknown key.
    /// - Expect the `Io` stopped.
    #[ntex::test]
    async fn reactor_error_stops_the_stream() {
        let mut fixture = Fixture::new();
        let key = fixture.key;
        fixture
            .handler
            .error(key, io::Error::other("reactor error"));
        // an unknown stream is ignored
        fixture
            .handler
            .error(key + 100, io::Error::other("unknown"));

        let closed = !fixture.io.is_active();
        fixture.teardown();
        assert!(closed, "reactor error did not stop the stream");
    }

    /// STATEMENT: Events queued for a released stream do not reach a new
    /// stream that reuses its slot.
    ///
    /// HOW:
    /// - Register a stream, drop it and run a tick so its slot is released.
    /// - Register a second stream and confirm it reuses the slot with another
    ///   generation.
    /// - Deliver a reactor error, and on epoll a `HUP` event, with the old id
    ///   and confirm the new stream stays active, attached and not hung up.
    /// - Deliver a reactor error with the new id and confirm it stops the
    ///   stream, so the old id was ignored only because of its generation.
    #[ntex::test]
    async fn stale_event_skips_reused_slot() {
        let first = Fixture::new();
        let (id, key) = (first.id, first.key);
        let Fixture { io, ops, ctl, .. } = first;
        drop(ctl);
        drop(io);
        StreamOpsHandler {
            inner: ops.0.clone(),
        }
        .tick();
        assert!(ops.0.with(|streams| !streams.contains(id)));

        let mut fixture = Fixture::new();
        assert_eq!(fixture.id, id, "slot was not reused");
        assert_ne!(fixture.key, key, "generation was not changed");

        fixture.handler.error(key, io::Error::other("stale"));
        #[cfg(any(target_os = "linux", target_os = "android"))]
        fixture.handler.event(key, Event::none(0).with_interrupt());
        let active = fixture.io.is_active();
        let flags = fixture.flags();

        let new_key = fixture.key;
        fixture.handler.error(new_key, io::Error::other("current"));
        let stopped = !fixture.io.is_active();
        fixture.teardown();

        assert!(active, "stale event stopped the new stream");
        assert!(
            !flags.intersects(Flags::DETACHED | Flags::HUP | Flags::UNREGISTERED),
            "stale event reached the new stream: {flags:?}"
        );
        assert!(stopped, "event for the new stream was ignored");
    }

    /// STATEMENT: A new stream is registered with read interest armed, so the first read of
    /// the I/O task needs no interest update.
    ///
    /// HOW:
    /// - Create a stream fixture.
    /// - Expect read interest armed and write interest not armed.
    #[ntex::test]
    async fn registration_arms_read_interest() {
        let fixture = Fixture::new();
        let flags = fixture.flags();
        fixture.teardown();
        assert!(flags.contains(Flags::RD), "read interest was not armed");
        assert!(!flags.contains(Flags::WR), "write interest was armed");
    }

    /// STATEMENT: A read that would block keeps read interest armed.
    ///
    /// HOW:
    /// - Fire a readable event with no data on the socket.
    /// - Expect read interest still armed.
    #[ntex::test]
    async fn readable_without_data_renews_read_interest() {
        let mut fixture = Fixture::new();
        fixture.fire(Event::readable(0));

        let flags = fixture.flags();
        fixture.teardown();
        assert!(flags.contains(Flags::RD), "read interest was not armed");
    }

    /// STATEMENT: A readable event keeps armed write interest.
    ///
    /// HOW:
    /// - Arm write interest and fire a readable event.
    /// - Expect write interest still armed.
    #[ntex::test]
    async fn readable_event_keeps_write_interest() {
        let mut fixture = Fixture::new();
        fixture
            .ops
            .0
            .with(|streams| streams[fixture.id].flags.insert(Flags::WR));
        fixture.fire(Event::readable(0));

        let flags = fixture.flags();
        fixture.teardown();
        assert!(flags.contains(Flags::WR), "write interest was lost");
    }

    /// STATEMENT: Asking for write interest with output left over arms it, and dropping the
    /// request disarms it.
    ///
    /// HOW:
    /// - Queue twice `WRITE_BUDGET` of output and ask for write interest twice; expect it
    ///   armed both times.
    /// - Ask for no write interest; expect it disarmed.
    #[ntex::test]
    async fn write_interest_with_pending_output() {
        let fixture = Fixture::new();
        // a write stops at the budget, so output is left over whatever the
        // socket accepts
        fixture
            .io
            .encode_slice(&vec![b'x'; WRITE_BUDGET * 2])
            .unwrap();

        fixture.ops.0.interest(fixture.id as u32, false, true);
        let armed = fixture.flags().contains(Flags::WR);
        // interest is already armed
        fixture.ops.0.interest(fixture.id as u32, false, true);
        let armed2 = fixture.flags().contains(Flags::WR);
        // write interest is dropped
        fixture.ops.0.interest(fixture.id as u32, false, false);
        let dropped = !fixture.flags().contains(Flags::WR);
        fixture.teardown();

        assert!(armed && armed2, "write interest was not armed");
        assert!(dropped, "write interest was not dropped");
    }

    /// STATEMENT: Pausing reads leaves read interest armed, and resuming before a readable
    /// event needs neither an interest update nor a speculative read.
    ///
    /// HOW:
    /// - Pause reads; expect read interest armed and marked paused.
    /// - Send data from the peer and resume reads; expect interest armed, not paused.
    /// - Expect nothing read on resume.
    #[ntex::test]
    async fn read_pause_keeps_interest_armed() {
        use std::io::Write;

        let mut fixture = Fixture::new();
        let id = fixture.id as u32;
        fixture.ops.0.interest(id, false, false);
        let paused = fixture.flags();
        fixture.peer.write_all(b"data").unwrap();
        fixture.ops.0.interest(id, true, false);
        let resumed = fixture.flags();
        let read = fixture.io.with_read_dst(|b| b.len());
        fixture.teardown();

        assert!(paused.contains(Flags::RD | Flags::RD_PAUSED), "{paused:?}");
        assert!(resumed.contains(Flags::RD), "{resumed:?}");
        assert!(!resumed.contains(Flags::RD_PAUSED), "{resumed:?}");
        assert_eq!(read, 0, "speculative read on resume");
    }

    /// Reads performed for a single readable event.
    mod read {
        use std::io::Write;

        use ntex_bytes::BytePageSize;
        use ntex_io::IoConfig;

        use super::*;

        /// Fills the stream's receive queue as far as the socket allows.
        fn fill(fixture: &mut Fixture) -> usize {
            let size = 2 * READ_BUDGET;
            fixture.ops.0.with(|streams| {
                streams[fixture.id].io.set_recv_buffer_size(size).unwrap();
            });
            let peer = socket2::SockRef::from(&fixture.peer);
            peer.set_send_buffer_size(size).unwrap();
            fixture.peer.set_nonblocking(true).unwrap();

            // Large writes: each one costs kernel overhead against the send
            // buffer, which Linux caps at `wmem_max`, 208 KB by default
            let chunk = vec![b'x'; 64 * 1024];
            let mut sent = 0;
            while sent < 4 * READ_BUDGET {
                match fixture.peer.write(&chunk) {
                    Ok(n) => sent += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("{e}"),
                }
            }
            sent
        }

        fn received(fixture: &Fixture) -> usize {
            fixture.io.with_read_dst(|b| b.len())
        }

        /// STATEMENT: Reads continue past one filled chunk, but stop at `READ_BUDGET`.
        ///
        /// HOW:
        /// - Fill the socket with more than `READ_BUDGET` plus one chunk and fire a readable
        ///   event.
        /// - Expect more than one chunk read, and less than `READ_BUDGET` plus two chunks.
        #[ntex::test]
        async fn read_continues_until_budget() {
            let max = BytePageSize::Size64;
            let mut fixture = Fixture::with_cfg(
                SharedCfg::new("READ").add(
                    IoConfig::default()
                        .set_read_size(BytePageSize::Size4, max)
                        .set_read_backpressure(8 * READ_BUDGET),
                ),
            );
            let sent = fill(&mut fixture);
            fixture.fire(Event::readable(0));

            let read = received(&fixture);
            fixture.teardown();

            assert!(
                sent > READ_BUDGET + max.capacity(),
                "socket too small: {sent}"
            );
            assert!(read > max.capacity(), "stopped after one chunk: {read}");
            // The last read may start just below the budget
            assert!(
                read < READ_BUDGET + 2 * max.capacity(),
                "budget exceeded: {read}"
            );
        }

        /// STATEMENT: Read backpressure ends the reads of an event and disarms read interest.
        ///
        /// HOW:
        /// - Fill the socket and fire a readable event with 16 KiB of read backpressure.
        /// - Expect at least the backpressure size read, and less than one more page.
        /// - Expect read interest disarmed.
        #[ntex::test]
        async fn read_stops_on_backpressure() {
            let backpressure = BytePageSize::Size16.capacity();
            let mut fixture = Fixture::with_cfg(
                SharedCfg::new("READ").add(
                    IoConfig::default()
                        .set_read_size(BytePageSize::Size4, BytePageSize::Size4)
                        .set_read_backpressure(backpressure),
                ),
            );
            fill(&mut fixture);
            fixture.fire(Event::readable(0));

            let read = received(&fixture);
            let armed = fixture.flags().contains(Flags::RD);
            fixture.teardown();

            assert!(read >= backpressure, "stopped before backpressure: {read}");
            assert!(
                read < backpressure + BytePageSize::Size4.capacity(),
                "read past backpressure: {read}"
            );
            assert!(!armed, "read interest kept under backpressure");
        }

        /// STATEMENT: Backpressure reached by a read that drains the socket keeps read interest
        /// armed, and the next readable event disarms it without reading.
        ///
        /// HOW:
        /// - Send 2 KiB with 1 KiB of backpressure and fire a readable event; expect all
        ///   of it read and read interest armed and paused.
        /// - Send 2 KiB more and fire again; expect interest disarmed and nothing more read.
        #[ntex::test]
        async fn drained_backpressure_keeps_interest_armed() {
            let mut fixture = Fixture::with_cfg(
                SharedCfg::new("READ").add(
                    IoConfig::default()
                        .set_read_size(BytePageSize::Size4, BytePageSize::Size4)
                        .set_read_backpressure(1024),
                ),
            );
            fixture.peer.write_all(&[b'x'; 2048]).unwrap();
            fixture.fire(Event::readable(0));
            let paused = fixture.flags();
            let read = received(&fixture);

            fixture.peer.write_all(&[b'x'; 2048]).unwrap();
            fixture.fire(Event::readable(0));
            let disarmed = fixture.flags();
            let read2 = received(&fixture);
            fixture.teardown();

            assert_eq!(read, 2048);
            assert!(paused.contains(Flags::RD | Flags::RD_PAUSED), "{paused:?}");
            assert!(
                !disarmed.intersects(Flags::RD | Flags::RD_PAUSED),
                "{disarmed:?}"
            );
            assert_eq!(read2, read, "read while paused");
        }
    }

    /// Out-of-band writes, performed on the stack of whoever filled the write
    /// buffer rather than by the write task.
    mod write {
        use super::*;

        /// More than any socket buffer holds, so output is guaranteed to be
        /// left over whatever the socket accepts.
        const LARGE: usize = 8 * 1024 * 1024;

        /// STATEMENT: Output left over after a direct write arms write interest at once, in the
        /// reactor as well as in the stream flags.
        ///
        /// HOW:
        /// - Queue more output than the socket accepts; expect no write interest.
        /// - Write the stream directly.
        /// - Expect write interest armed.
        #[ntex::test]
        async fn direct_write_arms_write_interest() {
            let fixture = Fixture::new();
            fixture.io.encode_slice(&vec![b'x'; LARGE]).unwrap();
            assert!(!fixture.flags().contains(Flags::WR));

            fixture.ops.0.write_stream(fixture.id as u32);

            let armed = fixture.flags().contains(Flags::WR);
            fixture.teardown();

            assert!(armed, "leftover output did not arm write interest");
        }

        /// STATEMENT: A direct write that drains all output does not arm write interest.
        ///
        /// HOW:
        /// - Queue a small output and write the stream directly.
        /// - Expect no write interest.
        #[ntex::test]
        async fn drained_write_does_not_arm_write_interest() {
            let fixture = Fixture::new();
            fixture.io.encode_slice(b"small").unwrap();

            fixture.ops.0.write_stream(fixture.id as u32);

            let armed = fixture.flags().contains(Flags::WR);
            fixture.teardown();

            assert!(!armed, "drained output armed write interest");
        }

        /// STATEMENT: A second direct write keeps write interest armed by the first.
        ///
        /// HOW:
        /// - Queue more output than the socket accepts and write the stream directly twice.
        /// - Expect write interest armed.
        #[ntex::test]
        async fn repeated_direct_writes_keep_interest_armed() {
            let fixture = Fixture::new();
            fixture.io.encode_slice(&vec![b'x'; LARGE]).unwrap();
            fixture.ops.0.write_stream(fixture.id as u32);
            fixture.ops.0.write_stream(fixture.id as u32);

            let armed = fixture.flags().contains(Flags::WR);
            fixture.teardown();

            assert!(armed, "write interest was lost on a repeat write");
        }

        /// STATEMENT: A write continues past one `writev` while the socket accepts the data,
        /// and stops at `WRITE_BUDGET`.
        ///
        /// HOW:
        /// - Queue `LARGE` output in 4 KiB pages on a socket with buffers of twice the budget.
        /// - Write the stream directly.
        /// - Expect more than one `writev` of pages written, and less than `WRITE_BUDGET`
        ///   plus one `writev`.
        #[ntex::test]
        async fn write_continues_until_budget() {
            use ntex_bytes::BytePageSize;
            use ntex_io::IoConfig;

            let page = BytePageSize::Size4;
            let fixture = Fixture::with_cfg(
                SharedCfg::new("WRITE").add(IoConfig::default().set_write_size(page)),
            );
            let size = 2 * WRITE_BUDGET;
            fixture.ops.0.with(|streams| {
                streams[fixture.id].io.set_send_buffer_size(size).unwrap();
            });
            socket2::SockRef::from(&fixture.peer)
                .set_recv_buffer_size(size)
                .unwrap();
            // Small pages cap a single `writev` at `MAX_WRITE_ITEMS` pages
            let chunk = [b'x'; 1024];
            for _ in 0..LARGE / chunk.len() {
                fixture.io.encode_slice(&chunk).unwrap();
            }

            fixture.ops.0.write_stream(fixture.id as u32);

            let written = LARGE - fixture.io.with_write_dst(|b| b.len());
            fixture.teardown();

            assert!(
                written > MAX_WRITE_ITEMS * page.capacity(),
                "stopped after one writev: {written}"
            );
            // The last `writev` may start just below the budget
            assert!(
                written < WRITE_BUDGET + MAX_WRITE_SIZE,
                "budget exceeded: {written}"
            );
        }

        /// STATEMENT: A failed write stops the stream and returns the pages it took to the
        /// write buffer.
        ///
        /// HOW:
        /// - Queue 5 bytes and close the peer, so the next write fails.
        /// - Write the stream directly.
        /// - Expect the `Io` stopped and the 5 bytes still in the write buffer.
        #[ntex::test]
        async fn failed_write_returns_pages_to_the_buffer() {
            let mut fixture = Fixture::new();
            fixture.io.encode_slice(b"hello").unwrap();
            // Closing the peer makes the next write fail with `EPIPE`.
            drop(mem::replace(
                &mut fixture.peer,
                UnixStream::pair().unwrap().0,
            ));

            fixture.ops.0.write_stream(fixture.id as u32);

            let buffered = fixture.io.with_write_dst(|b| b.len());
            let closed = !fixture.io.is_active();
            fixture.teardown();

            assert!(closed, "write error did not stop the stream");
            assert_eq!(buffered, 5, "failed write dropped its pages");
        }
    }
}
