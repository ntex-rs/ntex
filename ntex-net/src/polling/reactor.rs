use std::os::fd::{AsRawFd, BorrowedFd, RawFd};
use std::{cell::Cell, cell::UnsafeCell, fmt, io, net, rc::Rc};
use std::{collections::VecDeque, num::NonZeroUsize, time::Instant};
use std::{ops::Deref, ops::DerefMut, panic, panic::AssertUnwindSafe};

#[cfg(unix)]
use std::os::unix::net::UnixStream as OsUnixStream;

use ::ntex_polling::{Event, Events, Notifier, PollMode, Poller};
use ntex_io::Io;
use ntex_rt::{DriverType, Notify, PollResult, Runtime};
use ntex_service::cfg::SharedCfg;
use socket2::{Protocol, SockAddr, Socket, Type};

use super::{TcpStream, UnixStream, stream::Origin, stream::StreamOps};
use crate::channel::Receiver;

pub trait Handler {
    /// Submitted interest, `id` is the one passed to [`ReactorApi`].
    ///
    /// Tasks run between chunks of events of one poll, so `id` may belong to
    /// a registration released by a task after the poll.
    fn event(&mut self, id: usize, event: Event);

    /// Operation submission has failed, `id` is the one passed to [`ReactorApi`].
    fn error(&mut self, id: usize, err: io::Error);

    /// Process deferred work after events and before the driver waits.
    ///
    /// Called even when no events were received.
    fn tick(&mut self);

    /// Cleanup before drop
    fn cleanup(&mut self);
}

type HandlerItem = Box<dyn Handler>;

/// Handlers taken out of the reactor, put back when dropped.
///
/// Put back while unwinding, they are cleaned up when the reactor stops,
/// instead of being dropped with the panic.
#[allow(clippy::box_collection)]
struct TakenHandlers<'a> {
    slot: &'a Cell<Option<Box<Vec<HandlerItem>>>>,
    handlers: Option<Box<Vec<HandlerItem>>>,
}

impl<'a> TakenHandlers<'a> {
    /// Returns `None` if the handlers are taken already, by a registration or
    /// event handling in progress, or by the cleanup.
    #[allow(clippy::box_collection)]
    fn new(slot: &'a Cell<Option<Box<Vec<HandlerItem>>>>) -> Option<Self> {
        let handlers = Some(slot.take()?);
        Some(Self { slot, handlers })
    }
}

impl Deref for TakenHandlers<'_> {
    type Target = Vec<HandlerItem>;

    fn deref(&self) -> &Self::Target {
        self.handlers.as_ref().unwrap()
    }
}

impl DerefMut for TakenHandlers<'_> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        self.handlers.as_mut().unwrap()
    }
}

impl Drop for TakenHandlers<'_> {
    fn drop(&mut self) {
        self.slot.set(self.handlers.take());
    }
}

enum Change {
    Error {
        batch: usize,
        user_data: u64,
        error: io::Error,
    },
}

#[derive(Debug)]
/// Polling reactor api.
///
/// Ids identify registrations to the handler, only their low 48 bits are
/// available.
pub struct ReactorApi {
    id: usize,
    batch: u64,
    poll: Rc<Poller>,
    changes: Rc<UnsafeCell<VecDeque<Change>>>,
}

impl ReactorApi {
    /// Attach an fd to the driver.
    ///
    /// `fd` must be attached to the driver before using register/unregister
    /// methods.
    ///
    /// # Safety
    ///
    /// `fd` must be an open file descriptor owned by the caller. It must stay
    /// open until it is detached with [`detach`](Self::detach) or
    /// [`detach_closing`](Self::detach_closing).
    pub unsafe fn attach(&self, fd: RawFd, id: u64, event: Event) {
        // SAFETY: The caller upholds the contract of `attach`.
        unsafe { self.attach_with_mode(fd, id, event, PollMode::Oneshot) };
    }

    /// Attach an fd to the driver with specific mode.
    ///
    /// `fd` must be attached to the driver before using register/unregister
    /// methods.
    ///
    /// # Safety
    ///
    /// See [`attach`](Self::attach).
    pub unsafe fn attach_with_mode(&self, fd: RawFd, id: u64, event: Event, mode: PollMode) {
        // SAFETY: The caller upholds the contract of `attach`.
        let result = unsafe { self.try_attach_with_mode(fd, id, event, mode) };
        self.check(id, result);
    }

    /// Attach an fd to the driver, returning a failure instead of reporting
    /// it to the handler.
    ///
    /// A failed fd is not attached.
    ///
    /// # Safety
    ///
    /// See [`attach`](Self::attach).
    pub(crate) unsafe fn try_attach(&self, fd: RawFd, id: u64, event: Event) -> io::Result<()> {
        // SAFETY: The caller upholds the contract of `attach`.
        unsafe { self.try_attach_with_mode(fd, id, event, PollMode::Oneshot) }
    }

    /// # Safety
    ///
    /// See [`attach`](Self::attach).
    unsafe fn try_attach_with_mode(
        &self,
        fd: RawFd,
        id: u64,
        mut event: Event,
        mode: PollMode,
    ) -> io::Result<()> {
        event.key = self.key(id);
        // SAFETY: The caller keeps `fd` open and detaches it before closing it.
        unsafe { self.poll.add_with_mode(fd, event, mode) }
    }

    /// Detach an fd from the driver.
    ///
    /// # Safety
    ///
    /// `fd` must be an open file descriptor owned by the caller.
    pub unsafe fn detach(&self, fd: RawFd, id: u64) {
        // SAFETY: The caller keeps `fd` open during the call.
        if let Err(err) = self.poll.delete(unsafe { BorrowedFd::borrow_raw(fd) }) {
            self.change(Change::Error {
                batch: self.id,
                user_data: id,
                error: err,
            });
        }
    }

    /// Detach an fd that is closed before the next poll.
    ///
    /// Closing the fd removes its kqueue filters, so kqueue only forgets it,
    /// without a system call. Other pollers delete it as `detach` does.
    ///
    /// # Safety
    ///
    /// `fd` must be an open file descriptor owned by the caller.
    pub unsafe fn detach_closing(&self, fd: RawFd, id: u64) {
        // SAFETY: The caller keeps `fd` open during the call.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        if let Err(err) = self.poll.delete_before_close(fd) {
            self.change(Change::Error {
                batch: self.id,
                user_data: id,
                error: err,
            });
        }
    }

    /// Register interest for specified file descriptor.
    ///
    /// # Safety
    ///
    /// `fd` must be an open file descriptor owned by the caller.
    pub unsafe fn modify(&self, fd: RawFd, id: u64, event: Event) {
        // SAFETY: The caller upholds the contract of `modify`.
        unsafe { self.modify_with_mode(fd, id, event, PollMode::Oneshot) };
    }

    /// Register interest for specified file descriptor.
    ///
    /// # Safety
    ///
    /// `fd` must be an open file descriptor owned by the caller.
    pub unsafe fn modify_with_mode(&self, fd: RawFd, id: u64, mut event: Event, mode: PollMode) {
        event.key = self.key(id);

        let result = self
            .poll
            // SAFETY: The caller keeps `fd` open during the call.
            .modify_with_mode(unsafe { BorrowedFd::borrow_raw(fd) }, event, mode);
        self.check(id, result);
    }

    /// Register interest for specified file descriptor, the change may be
    /// deferred to the next poll.
    ///
    /// On kqueue the change is submitted together with the next wait, saving
    /// a syscall. A failure of a deferred change is reported as a readable
    /// and writable event.
    ///
    /// # Safety
    ///
    /// `fd` must be an open file descriptor owned by the caller. It must stay
    /// open until the next poll, which applies the change on kqueue, or until
    /// it is detached.
    pub unsafe fn modify_with_mode_deferred(
        &self,
        fd: RawFd,
        id: u64,
        mut event: Event,
        mode: PollMode,
    ) {
        event.key = self.key(id);

        let result = self
            .poll
            // SAFETY: The caller keeps `fd` open until the change is applied or
            // the fd is detached.
            .modify_with_mode_deferred(unsafe { BorrowedFd::borrow_raw(fd) }, event, mode);
        self.check(id, result);
    }

    /// Whether the poller supports level-triggered events.
    pub fn supports_level(&self) -> bool {
        self.poll.supports_level()
    }

    fn check(&self, id: u64, result: io::Result<()>) {
        if let Err(err) = result {
            self.change(Change::Error {
                batch: self.id,
                user_data: id,
                error: err,
            });
        }
    }

    /// Event key of `id`, ids are limited to 48 bits.
    fn key(&self, id: u64) -> usize {
        debug_assert_eq!(id & !Reactor::DATA_MASK, 0, "id {id:#x} exceeds 48 bits");
        (id | self.batch) as usize
    }

    fn change(&self, ev: Change) {
        // SAFETY: This thread-local queue is borrowed only for this non-reentrant push.
        unsafe { (*self.changes.get()).push_back(ev) };
    }

    /// Whether a failed poller operation is queued.
    #[cfg(test)]
    pub(super) fn has_changes(&self) -> bool {
        // SAFETY: Thread-local queue, no push or pop overlaps this read.
        unsafe { !(*self.changes.get()).is_empty() }
    }
}

/// Polling reactor.
///
/// Uses `epoll` or `kqueue`, depending on the platform.
pub struct Reactor {
    poll: Rc<Poller>,
    capacity: usize,
    changes: Rc<UnsafeCell<VecDeque<Change>>>,
    hid: Cell<u64>,
    #[allow(clippy::box_collection)]
    handlers: Cell<Option<Box<Vec<HandlerItem>>>>,
    /// The reactor has stopped, see [`Reactor::check_running()`]
    stopped: Cell<bool>,
}

impl Reactor {
    const BATCH: u64 = 48;
    const BATCH_MASK: u64 = 0xFFFF_0000_0000_0000;
    const DATA_MASK: u64 = 0x0000_FFFF_FFFF_FFFF;

    /// Events read per poll.
    const EVENTS_CAPACITY: u32 = 512;

    /// Events handled between task runs.
    ///
    /// Small chunks let a connection write its response while its socket
    /// state is still in cache. A chunk must stay below the runtime's event
    /// interval (61 tasks by default): `run_ready` runs at most that many
    /// tasks, so larger chunks leave read connections waiting in the run
    /// queue, at thousands of busy connections nearly all of them. In HTTP/1
    /// benchmarks handling 2048 events at once ran ~20% slower, 8 events
    /// ~3% slower than 32 or 48.
    const EVENTS_PER_CHUNK: usize = 48;

    pub fn new() -> io::Result<Self> {
        Reactor::with_capacity(Self::EVENTS_CAPACITY)
    }

    /// The poller, for tests that check registrations.
    #[cfg(test)]
    pub(super) fn poller(&self) -> &Poller {
        &self.poll
    }

    pub fn with_capacity(io_queue_capacity: u32) -> io::Result<Self> {
        log::trace!("New poll driver");

        Ok(Self {
            hid: Cell::new(0),
            poll: Rc::new(Poller::new()?),
            capacity: io_queue_capacity as usize,
            changes: Rc::new(UnsafeCell::new(VecDeque::with_capacity(32))),
            handlers: Cell::new(Some(Box::new(Vec::default()))),
            stopped: Cell::new(false),
        })
    }

    /// Reactor type
    pub const fn tp(&self) -> DriverType {
        DriverType::Poll
    }

    /// Register updates handler
    ///
    /// # Panics
    ///
    /// Panics if called from a handler callback while the reactor handles
    /// events, from `f`, or after the reactor has stopped.
    pub fn register<F>(&self, f: F)
    where
        F: FnOnce(ReactorApi) -> Box<dyn Handler>,
    {
        let id = self.hid.get();
        let Some(mut handlers) = TakenHandlers::new(&self.handlers) else {
            assert!(
                !self.stopped.get(),
                "Cannot register a polling handler after the reactor stopped"
            );
            panic!("Cannot register handler during event handling");
        };

        let api = ReactorApi {
            id: id as usize,
            batch: id << Self::BATCH,
            poll: self.poll.clone(),
            changes: self.changes.clone(),
        };
        handlers.push(f(api));
        self.hid.set(id + 1);
    }

    /// Fails once the reactor has stopped.
    ///
    /// Its handlers have been cleaned up, nothing would handle the events of a
    /// new stream, connect or listener.
    fn check_running(&self) -> io::Result<()> {
        if self.stopped.get() {
            Err(io::Error::other("reactor is stopped"))
        } else {
            Ok(())
        }
    }

    /// Takes the handlers for event handling.
    fn taken(&self) -> TakenHandlers<'_> {
        TakenHandlers::new(&self.handlers)
            .expect("Polling handlers are taken, by a re-entrant run or the cleanup")
    }

    fn apply_changes(&self, handlers: &mut [HandlerItem]) {
        // SAFETY: Queue access is thread-local and the borrow ends before handler callbacks.
        while let Some(op) = unsafe { (*self.changes.get()).pop_front() } {
            match op {
                Change::Error {
                    batch,
                    user_data,
                    error,
                } => handlers[batch].error(user_data as usize, error),
            }
        }
    }

    fn tick(&self, handlers: &mut [HandlerItem]) {
        loop {
            self.apply_changes(handlers);
            for h in handlers.iter_mut() {
                h.tick();
            }
            // Ticks can fail poller operations, and handling those errors can
            // enqueue more deferred work. Finish both before waiting.
            // SAFETY: No queue mutation or handler callback overlaps this thread-local read.
            if unsafe { (*self.changes.get()).is_empty() } {
                break;
            }
        }
    }
}

impl AsRawFd for Reactor {
    fn as_raw_fd(&self) -> RawFd {
        self.poll.as_raw_fd()
    }
}

impl fmt::Debug for Reactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reactor")
            .field("poll", &self.poll)
            .field("capacity", &self.capacity)
            .field("hid", &self.hid)
            .field("stopped", &self.stopped)
            .finish()
    }
}

impl crate::Reactor for Reactor {
    fn tcp_connect(&self, addr: net::SocketAddr, cfg: SharedCfg) -> Receiver<Io> {
        let addr = SockAddr::from(addr);
        let result = self
            .check_running()
            .and_then(|()| Socket::new(addr.domain(), Type::STREAM, Some(Protocol::TCP)))
            .and_then(crate::helpers::prep_tcp_socket)
            .and_then(crate::helpers::prep_socket)
            .map(move |sock| (addr, sock));

        match result {
            Err(err) => Receiver::new(Err(err)),
            Ok((addr, sock)) => {
                super::connect::ConnectOps::get(self).connect(sock, &addr, cfg, false)
            }
        }
    }

    fn unix_connect(&self, addr: std::path::PathBuf, cfg: SharedCfg) -> Receiver<Io> {
        let result = self
            .check_running()
            .and_then(|()| SockAddr::unix(addr))
            .and_then(|addr| {
                Socket::new(addr.domain(), Type::STREAM, None)
                    .and_then(crate::helpers::prep_socket)
                    .map(move |sock| (addr, sock))
            });

        match result {
            Err(err) => Receiver::new(Err(err)),
            Ok((addr, sock)) => {
                super::connect::ConnectOps::get(self).connect(sock, &addr, cfg, true)
            }
        }
    }

    fn from_tcp_stream(&self, stream: net::TcpStream, cfg: SharedCfg) -> io::Result<Io> {
        self.check_running()?;
        let sock = crate::helpers::prep_socket(Socket::from(stream))?;
        Ok(Io::new(
            TcpStream(sock, StreamOps::get(self), Origin::Converted),
            cfg,
        ))
    }

    #[cfg(unix)]
    fn from_unix_stream(&self, stream: OsUnixStream, cfg: SharedCfg) -> io::Result<Io> {
        self.check_running()?;
        let sock = crate::helpers::prep_socket(Socket::from(stream))?;
        Ok(Io::new(
            UnixStream(sock, StreamOps::get(self), Origin::Converted),
            cfg,
        ))
    }

    fn from_prepared_tcp_stream(
        &self,
        stream: net::TcpStream,
        _: Option<net::SocketAddr>,
        cfg: SharedCfg,
    ) -> io::Result<Io> {
        self.check_running()?;
        Ok(Io::new(
            TcpStream(Socket::from(stream), StreamOps::get(self), Origin::Prepared),
            cfg,
        ))
    }

    #[cfg(unix)]
    fn from_prepared_unix_stream(&self, stream: OsUnixStream, cfg: SharedCfg) -> io::Result<Io> {
        self.check_running()?;
        Ok(Io::new(
            UnixStream(Socket::from(stream), StreamOps::get(self), Origin::Prepared),
            cfg,
        ))
    }

    fn tcp_listener(&self, sock: net::TcpListener) -> io::Result<crate::Listener> {
        self.check_running()?;
        Ok(super::accept::AcceptOps::get(self).listener(sock))
    }

    fn is_tcp_listener_supported(&self) -> bool {
        true
    }
}

impl ntex_rt::Driver for Reactor {
    /// Poll the driver and handle completed entries.
    fn run(&self, rt: &Runtime) -> io::Result<()> {
        let mut events = if self.capacity == 0 {
            Events::new()
        } else {
            Events::with_capacity(NonZeroUsize::new(self.capacity).unwrap())
        };

        // the reactor sends scheduled writes after running tasks
        let writes = ntex_io::DriverWrites::enable();

        // A panic of a task or a handler must not skip the cleanup of the
        // handlers, as it releases their sockets and pending operations.
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            loop {
                let deadline = match crate::helpers::poll(rt, &writes) {
                    // Waits for the same runtime timer use the same deadline, so
                    // the poller does not re-arm its timer.
                    PollResult::Pending(timeout) => timeout.map(|timeout| {
                        rt.next_deadline()
                            .unwrap_or_else(|| Instant::now() + timeout)
                    }),
                    PollResult::PollAgain => Some(Instant::now()),
                    PollResult::Ready => break Ok(()),
                };
                // Runtime tasks can queue cleanup without receiving a stream event.
                self.tick(&mut self.taken());

                events.clear();
                let waited = match deadline {
                    Some(deadline) => self.poll.wait_deadline(&mut events, deadline),
                    None => self.poll.wait(&mut events, None),
                };
                if let Err(e) = waited {
                    // handlers are cleaned up after the loop
                    break Err(e);
                }
                // tasks woken until the runtime is polled do not need to notify
                rt.awake();

                let mut handlers = self.taken();
                for (idx, event) in events.iter().enumerate() {
                    if idx != 0 && idx % Self::EVENTS_PER_CHUNK == 0 {
                        // Run the tasks woken by the previous chunk within the
                        // same runtime turn. Handlers are released, so tasks
                        // can register new ones. A task can also release a
                        // registration with events still queued, handlers check
                        // the generation in their ids.
                        self.tick(&mut handlers);
                        drop(handlers);
                        rt.run_ready();
                        writes.flush();
                        handlers = self.taken();
                    }
                    let key = event.key as u64;
                    let batch = ((key & Self::BATCH_MASK) >> Self::BATCH) as usize;
                    handlers[batch].event((key & Self::DATA_MASK) as usize, event);
                }
                self.tick(&mut handlers);
                drop(handlers);
                // Run the woken tasks and send their writes in this turn, the
                // poll that ends the turn has to run the runtime again for
                // writes scheduled in it. Their poller changes are applied
                // before the wait.
                rt.run_ready();
                writes.flush();
            }
        }));

        self.stopped.set(true);
        if let Some(handlers) = self.handlers.take() {
            for mut h in handlers.into_iter() {
                h.cleanup();
            }
        }
        result.unwrap_or_else(|payload| panic::resume_unwind(payload))
    }

    /// Get notification handle
    fn handle(&self) -> Box<dyn Notify> {
        Box::new(NotifyHandle::new(self.poll.notifier()))
    }

    /// Clear handlers
    fn clear(&self) {}
}

#[derive(Clone, Debug)]
/// A notify handle to the inner driver.
pub(crate) struct NotifyHandle {
    notifier: Notifier,
}

impl NotifyHandle {
    fn new(notifier: Notifier) -> Self {
        Self { notifier }
    }
}

impl Notify for NotifyHandle {
    /// Notify the driver
    fn notify(&self) -> io::Result<()> {
        self.notifier.notify()
    }
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;

    use super::*;

    /// STATEMENT: The polling reactor sends the writes that tasks schedule, without a write
    /// task, and enables driver writes only while it runs.
    ///
    /// HOW:
    /// - Run `check_driver_writes`: writes from the first poll of the runtime, from a
    ///   task woken by input and from a task woken by a send reach the peer, and the
    ///   flushes complete in under a second.
    /// - It also checks driver writes are enabled only inside the runtime.
    #[test]
    #[cfg(not(any(feature = "tokio", feature = "compio")))]
    fn reactor_sends_scheduled_writes() {
        let reactor = Reactor::new().unwrap();
        crate::helpers::check_driver_writes(&reactor);
    }

    struct Recorder(Rc<RefCell<Vec<(usize, io::ErrorKind)>>>);

    impl Handler for Recorder {
        fn event(&mut self, _: usize, _: Event) {}

        fn error(&mut self, id: usize, err: io::Error) {
            self.0.borrow_mut().push((id, err.kind()));
        }

        fn tick(&mut self) {}

        fn cleanup(&mut self) {}
    }

    /// STATEMENT: The polling reactor reports its driver type, a valid descriptor and its
    /// capacity in debug output.
    ///
    /// HOW:
    /// - Create a reactor with capacity 0.
    /// - Expect `DriverType::Poll`, a non-negative fd, and `Reactor` and `capacity` in
    ///   `Debug`.
    #[test]
    fn reactor_info() {
        let reactor = Reactor::with_capacity(0).unwrap();
        assert_eq!(reactor.tp(), DriverType::Poll);
        assert!(reactor.as_raw_fd() >= 0);
        let s = format!("{reactor:?}");
        assert!(s.contains("Reactor") && s.contains("capacity"), "{s}");
    }

    /// STATEMENT: A failed poller wait ends the driver with the error and still cleans up and
    /// drops the registered handlers.
    ///
    /// HOW:
    /// - Register a handler that records `cleanup` and holds an `Rc`.
    /// - Replace the poller descriptor with `/dev/null`, so the wait fails.
    /// - Run the driver; expect an error, `cleanup` called and the handler's `Rc` released.
    #[test]
    fn failed_wait_cleans_up_handlers() {
        struct Cleanup(Rc<Cell<bool>>);

        impl Handler for Cleanup {
            fn event(&mut self, _: usize, _: Event) {}
            fn error(&mut self, _: usize, _: io::Error) {}
            fn tick(&mut self) {}
            fn cleanup(&mut self) {
                self.0.set(true);
            }
        }

        let reactor = Reactor::new().unwrap();
        let cleaned = Rc::new(Cell::new(false));
        reactor.register(|_| Box::new(Cleanup(cleaned.clone())));

        let null = std::fs::File::open("/dev/null").unwrap();
        // SAFETY: Both descriptors are open, the poller keeps owning its descriptor number.
        assert!(unsafe { libc::dup2(null.as_raw_fd(), reactor.as_raw_fd()) } >= 0);

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        let err = ntex_rt::Driver::run(&reactor, &rt).unwrap_err();
        assert_ne!(err.kind(), io::ErrorKind::Interrupted);
        assert!(cleaned.get());
        assert_eq!(Rc::strong_count(&cleaned), 1);
    }

    #[derive(Copy, Clone, PartialEq, Eq)]
    enum PanicIn {
        Never,
        Tick,
        Event,
    }

    /// Records its cleanup, and panics in the callback set by `panic_in`.
    struct Tracked {
        cleaned: Rc<Cell<bool>>,
        panic_in: PanicIn,
    }

    impl Handler for Tracked {
        fn event(&mut self, _: usize, _: Event) {
            assert!(self.panic_in != PanicIn::Event, "handler panicked");
        }
        fn error(&mut self, _: usize, _: io::Error) {}
        fn tick(&mut self) {
            assert!(self.panic_in != PanicIn::Tick, "handler panicked");
        }
        fn cleanup(&mut self) {
            self.cleaned.set(true);
        }
    }

    /// Registers a [`Tracked`] handler, `attach` runs with its api.
    fn track(
        reactor: &Reactor,
        panic_in: PanicIn,
        attach: impl FnOnce(&ReactorApi),
    ) -> Rc<Cell<bool>> {
        let cleaned = Rc::new(Cell::new(false));
        reactor.register(|api| {
            attach(&api);
            Box::new(Tracked {
                cleaned: cleaned.clone(),
                panic_in,
            })
        });
        cleaned
    }

    /// Whether the handler was cleaned up and dropped.
    fn released(cleaned: &Rc<Cell<bool>>) -> bool {
        cleaned.get() && Rc::strong_count(cleaned) == 1
    }

    /// Runs `fut` on the reactor, expects a panic and returns its message.
    fn run_until_panic(reactor: &Reactor, fut: impl Future<Output = ()>) -> &'static str {
        let rt = Runtime::new(ntex_rt::Driver::handle(reactor));
        let payload =
            panic::catch_unwind(AssertUnwindSafe(|| rt.block_on(fut, reactor))).unwrap_err();
        *payload.downcast::<&'static str>().unwrap()
    }

    /// STATEMENT: A panic of a task does not skip the cleanup of the handlers.
    ///
    /// HOW:
    /// - Register a handler that records its cleanup.
    /// - Run a future that panics; expect its panic to reach the caller of
    ///   `block_on`, and the handler to be cleaned up and dropped.
    #[test]
    fn task_panic_runs_cleanup() {
        let reactor = Reactor::new().unwrap();
        let cleaned = track(&reactor, PanicIn::Never, |_| {});

        let msg = run_until_panic(&reactor, async { panic!("task panicked") });
        assert_eq!(msg, "task panicked");
        assert!(released(&cleaned));
    }

    /// STATEMENT: A panic of a handler, while the reactor holds the handlers to
    /// tick them or to deliver events, keeps them in the reactor, so all of them
    /// are cleaned up.
    ///
    /// HOW:
    /// - Register a handler that records its cleanup, and one that panics in
    ///   `tick`, or in `event` for a readable socket attached with its api.
    /// - Run a future that never completes; expect the handler's panic to reach
    ///   the caller of `block_on`, and both handlers to be cleaned up and
    ///   dropped.
    #[test]
    fn handler_panic_runs_cleanup() {
        for panic_in in [PanicIn::Tick, PanicIn::Event] {
            let reactor = Reactor::new().unwrap();
            let (sock, mut peer) = OsUnixStream::pair().unwrap();
            io::Write::write_all(&mut peer, b"x").unwrap();
            let other = track(&reactor, PanicIn::Never, |_| {});
            let panicking = track(&reactor, panic_in, |api| {
                // SAFETY: The socket stays open until the reactor is dropped.
                unsafe { api.attach(sock.as_raw_fd(), 0, Event::readable(0)) };
            });

            let msg = run_until_panic(&reactor, std::future::pending());
            assert_eq!(msg, "handler panicked");
            assert!(released(&other));
            assert!(released(&panicking));
            drop(reactor);
        }
    }

    /// STATEMENT: A panic of a handler factory leaves the reactor's handlers in
    /// place, and the next registration succeeds.
    ///
    /// HOW:
    /// - Register a handler, then one whose factory panics, and catch the panic.
    /// - Register another handler and run a future that completes; expect both
    ///   handlers to be cleaned up and dropped.
    #[test]
    fn register_survives_factory_panic() {
        let reactor = Reactor::new().unwrap();
        let first = track(&reactor, PanicIn::Never, |_| {});
        let payload = panic::catch_unwind(AssertUnwindSafe(|| {
            reactor.register(|_| panic!("factory panicked"));
        }))
        .unwrap_err();
        assert_eq!(
            *payload.downcast::<&'static str>().unwrap(),
            "factory panicked"
        );
        let second = track(&reactor, PanicIn::Never, |_| {});

        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        rt.block_on(async {}, &reactor);
        assert!(released(&first));
        assert!(released(&second));
    }

    /// STATEMENT: Once the reactor has stopped, new streams, connects and listeners
    /// fail instead of panicking or never completing, and a handler registration
    /// panics with a message for a stopped reactor.
    ///
    /// HOW:
    /// - Create the stream, connect and accept handlers, then run the reactor
    ///   until a future completes, which stops it.
    /// - Convert TCP and Unix streams with `from_*` and `from_prepared_*`, and a TCP
    ///   listener with `tcp_listener`; expect each to fail with "reactor is stopped".
    /// - Connect over TCP to a live listener and over a Unix socket; expect both
    ///   receivers to be ready with the error, and the listener to see no connection.
    /// - Register a handler and expect the panic for a stopped reactor.
    #[test]
    fn stopped_reactor_rejects_new_streams_and_connects() {
        let assert_stopped = |err: Option<io::Error>| {
            let err = err.expect("succeeded after the reactor stopped");
            assert_eq!(err.to_string(), "reactor is stopped");
        };
        let assert_connect_stopped = |rx: Receiver<Io>| {
            let mut rx = std::pin::pin!(rx);
            let mut cx = std::task::Context::from_waker(std::task::Waker::noop());
            match Future::poll(rx.as_mut(), &mut cx) {
                std::task::Poll::Ready(res) => assert_stopped(res.err()),
                std::task::Poll::Pending => panic!("connect did not fail at once"),
            }
        };

        let reactor = Reactor::new().unwrap();
        StreamOps::get(&reactor);
        super::super::connect::ConnectOps::get(&reactor);
        super::super::accept::AcceptOps::get(&reactor);
        let rt = Runtime::new(ntex_rt::Driver::handle(&reactor));
        rt.block_on(async {}, &reactor);

        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _client1 = net::TcpStream::connect(addr).unwrap();
        let _client2 = net::TcpStream::connect(addr).unwrap();
        let (stream1, _) = listener.accept().unwrap();
        let (stream2, _) = listener.accept().unwrap();
        let cfg = SharedCfg::default;
        assert_stopped(crate::Reactor::from_tcp_stream(&reactor, stream1, cfg()).err());
        assert_stopped(
            crate::Reactor::from_prepared_tcp_stream(&reactor, stream2, None, cfg()).err(),
        );
        let (uds1, _peer1) = OsUnixStream::pair().unwrap();
        let (uds2, _peer2) = OsUnixStream::pair().unwrap();
        assert_stopped(crate::Reactor::from_unix_stream(&reactor, uds1, cfg()).err());
        assert_stopped(crate::Reactor::from_prepared_unix_stream(&reactor, uds2, cfg()).err());
        let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
        assert_stopped(crate::Reactor::tcp_listener(&reactor, lst).err());

        assert_connect_stopped(crate::Reactor::tcp_connect(&reactor, addr, cfg()));
        let path = std::env::temp_dir().join("ntex-polling-stopped-reactor.sock");
        assert_connect_stopped(crate::Reactor::unix_connect(&reactor, path, cfg()));
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        let payload = panic::catch_unwind(AssertUnwindSafe(|| {
            reactor.register(|_| Box::new(Recorder(Rc::default())));
        }))
        .unwrap_err();
        assert_eq!(
            *payload.downcast::<&'static str>().unwrap(),
            "Cannot register a polling handler after the reactor stopped"
        );
    }

    /// STATEMENT: Failed poller operations are reported to the handler that submitted them,
    /// once the changes are applied.
    ///
    /// HOW:
    /// - Modify and detach a socket that is not attached, with ids 1 and 2.
    /// - Expect no errors before the changes are applied.
    /// - Apply the changes; expect errors for ids 1 and 2.
    #[test]
    fn api_errors_are_reported() {
        let reactor = Reactor::new().unwrap();
        let errors = Rc::new(RefCell::new(Vec::new()));
        let mut api = None;
        reactor.register(|a| {
            api = Some(a);
            Box::new(Recorder(errors.clone()))
        });
        let api = api.unwrap();

        // the socket is not attached
        let (sock, _peer) = OsUnixStream::pair().unwrap();
        // SAFETY: The test owns the socket, it is still open.
        unsafe {
            api.modify(sock.as_raw_fd(), 1, Event::readable(0));
            api.detach(sock.as_raw_fd(), 2);
        }
        assert!(errors.borrow().is_empty());

        let mut handlers = reactor.handlers.take().unwrap();
        reactor.apply_changes(&mut handlers);
        reactor.handlers.set(Some(handlers));

        let ids: Vec<_> = errors.borrow().iter().map(|(id, _)| *id).collect();
        assert_eq!(ids, vec![1, 2]);
    }

    /// STATEMENT: A reactor tick reports errors from changes queued by handler ticks, including
    /// changes queued while handling those errors.
    ///
    /// HOW:
    /// - Register a handler whose tick modifies an unattached socket with id 1, and that
    ///   queues id 2 when it gets the error for id 1.
    /// - Run one reactor tick.
    /// - Expect errors for ids 1 and 2, and no queued changes left.
    #[test]
    fn tick_drains_errors_and_their_deferred_work() {
        struct TickErrors {
            api: ReactorApi,
            socket: OsUnixStream,
            next: Option<u64>,
            errors: Rc<RefCell<Vec<usize>>>,
        }

        impl Handler for TickErrors {
            fn event(&mut self, _: usize, _: Event) {
                panic!("unexpected socket event");
            }

            fn error(&mut self, id: usize, _: io::Error) {
                self.errors.borrow_mut().push(id);
                if id == 1 {
                    self.next = Some(2);
                }
            }

            fn tick(&mut self) {
                if let Some(id) = self.next.take() {
                    // The socket is not attached, so the operation fails.
                    // SAFETY: The handler owns the socket, it is still open.
                    unsafe {
                        self.api
                            .modify(self.socket.as_raw_fd(), id, Event::readable(0));
                    }
                }
            }

            fn cleanup(&mut self) {}
        }

        let reactor = Reactor::new().unwrap();
        let (socket, _peer) = OsUnixStream::pair().unwrap();
        let errors = Rc::new(RefCell::new(Vec::new()));
        reactor.register(|api| {
            Box::new(TickErrors {
                api,
                socket,
                next: Some(1),
                errors: errors.clone(),
            })
        });

        let mut handlers = reactor.handlers.take().unwrap();
        reactor.tick(&mut handlers);
        reactor.handlers.set(Some(handlers));

        assert_eq!(*errors.borrow(), vec![1, 2]);
        // SAFETY: Dispatch has finished and no callback can mutate the thread-local queue.
        assert!(unsafe { (*reactor.changes.get()).is_empty() });
    }

    /// STATEMENT: Prepared streams are registered without socket setup, other streams are
    /// switched to non-blocking mode first.
    ///
    /// HOW:
    /// - Convert blocking TCP and Unix streams with `from_prepared_tcp_stream` and
    ///   `from_prepared_unix_stream`, and two more with `from_tcp_stream` and
    ///   `from_unix_stream`.
    /// - Read `O_NONBLOCK` through duplicated descriptors, which share the file status flags.
    /// - Expect only the streams converted with setup to be non-blocking.
    #[ntex::test]
    async fn prepared_streams_skip_socket_setup() {
        use crate::Reactor as _;

        let reactor = Reactor::new().unwrap();
        let lst = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = lst.local_addr().unwrap();
        let nonblocking = |probe: &Socket| probe.nonblocking().unwrap();

        let convert = |prepared: bool| {
            let cfg = SharedCfg::default();
            let tcp = net::TcpStream::connect(addr).unwrap();
            let (uds, peer) = OsUnixStream::pair().unwrap();
            let probes = [
                Socket::from(tcp.try_clone().unwrap()),
                Socket::from(uds.try_clone().unwrap()),
            ];
            let ios = if prepared {
                [
                    reactor
                        .from_prepared_tcp_stream(tcp, None, cfg.clone())
                        .unwrap(),
                    reactor.from_prepared_unix_stream(uds, cfg).unwrap(),
                ]
            } else {
                [
                    reactor.from_tcp_stream(tcp, cfg.clone()).unwrap(),
                    reactor.from_unix_stream(uds, cfg).unwrap(),
                ]
            };
            (ios, probes, peer)
        };

        let (_ios, probes, _peer) = convert(true);
        assert!(
            !probes.iter().any(nonblocking),
            "prepared stream was set up"
        );
        let (_ios, probes, _peer) = convert(false);
        assert!(probes.iter().all(nonblocking), "stream was not set up");
    }
}
