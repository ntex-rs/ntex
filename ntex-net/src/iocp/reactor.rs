use std::ops::{Deref, DerefMut};
use std::os::windows::io::{
    AsRawHandle, AsRawSocket, FromRawHandle, OwnedHandle, OwnedSocket, RawHandle,
};
use std::panic::{self, AssertUnwindSafe};
use std::sync::{Arc, OnceLock, atomic::AtomicU8, atomic::Ordering};
use std::time::{Duration, Instant};
use std::{cell::Cell, cell::OnceCell, fmt, io, mem, net, ptr};

use windows_sys::Win32::{
    Foundation::{
        ERROR_CONNECTION_ABORTED, ERROR_CONNECTION_REFUSED, ERROR_HOST_UNREACHABLE,
        ERROR_MORE_DATA, ERROR_NETNAME_DELETED, ERROR_NETWORK_UNREACHABLE,
        ERROR_PIPE_NOT_CONNECTED, ERROR_PORT_UNREACHABLE, ERROR_SEM_TIMEOUT, HANDLE,
        INVALID_HANDLE_VALUE, NTSTATUS, RtlNtStatusToDosError, WAIT_TIMEOUT,
    },
    Networking::WinSock,
    Storage::FileSystem::SetFileCompletionNotificationModes,
    System::{
        IO::{
            CreateIoCompletionPort, GetQueuedCompletionStatusEx, OVERLAPPED_ENTRY,
            PostQueuedCompletionStatus,
        },
        LibraryLoader::{GetModuleHandleA, GetProcAddress},
        Threading::INFINITE,
        WindowsProgramming::{FILE_SKIP_COMPLETION_PORT_ON_SUCCESS, FILE_SKIP_SET_EVENT_ON_HANDLE},
    },
};

use ntex_io::Io;
use ntex_rt::{DriverType, Notify, PollResult, Runtime};
use ntex_service::cfg::SharedCfg;
use socket2::{Domain, Protocol, SockAddr, Socket, Type};

use super::{Overlapped, TcpStream, UnixStream, connect, stream::StreamOps};
use crate::channel::Receiver;
use crate::helpers::syscall;

pub(crate) trait Handler {
    /// Operation is completed.
    fn completed(&mut self, udata: u32, result: io::Result<usize>, optr: *mut Overlapped);

    /// Socket state notification for the stream `id`, see
    /// [`ReactorApi::register_notify()`], or a packet posted by its
    /// [`Resumer`], which reports [`RESUME_READ`] or [`RESUME_WRITE`].
    fn notified(&mut self, _id: usize, _events: u32) {}

    /// Reactor turn is completed
    fn tick(&mut self) {}

    /// The tasks of this turn have run, the reactor waits for completions next
    fn before_wait(&mut self) {}

    /// The runtime has stopped: cancels the operations in flight, so that
    /// their completions are dispatched before `cleanup()`.
    ///
    /// Completions, notifications and ticks dispatched afterwards must not
    /// start new operations.
    fn cancel(&mut self) {}

    /// Number of operations the kernel still owns.
    fn in_flight(&self) -> usize {
        0
    }

    /// Clean up the handle before dropping the driver.
    ///
    /// Operations still in flight never complete, the memory the kernel
    /// writes their completion into must be leaked.
    fn cleanup(&mut self) {}
}

#[allow(clippy::box_collection)]
type Handlers = Box<Vec<Box<dyn Handler>>>;

/// Handlers taken out of the reactor, put back when dropped.
///
/// Handlers own the memory of their in-flight operations. Put back while
/// unwinding, they are released by the reactor shutdown once the kernel is
/// done with it, instead of being dropped with the panic.
struct TakenHandlers<'a> {
    slot: &'a Cell<Option<Handlers>>,
    handlers: Option<Handlers>,
}

impl<'a> TakenHandlers<'a> {
    /// Returns `None` if the handlers are taken already, by a registration
    /// or a dispatch that is in progress.
    fn new(slot: &'a Cell<Option<Handlers>>) -> Option<Self> {
        let handlers = Some(slot.take()?);
        Some(Self { slot, handlers })
    }
}

impl Deref for TakenHandlers<'_> {
    type Target = Vec<Box<dyn Handler>>;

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

/// IOCP reactor api.
pub(crate) struct ReactorApi {
    hnd: u32,
    reactor: Arc<ReactorInner>,
}

impl ReactorApi {
    /// Attach handle
    #[cfg(test)]
    pub(crate) fn attach(&self, hnd: RawHandle, skip_iocp_on_success: bool) -> io::Result<()> {
        self.reactor.attach(hnd, skip_iocp_on_success)
    }

    /// Attach stream socket of the `domain` with `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS`
    pub(crate) fn attach_stream(&self, hnd: RawHandle, domain: Domain) -> io::Result<()> {
        self.reactor.attach_stream(hnd, domain)
    }

    /// Registers a stream socket for persistent edge-triggered read
    /// notifications, delivered to `Handler::notified()` with `id`.
    ///
    /// Returns `false` if socket state notifications are not available, or
    /// `id` does not fit into a completion key. The stream then waits for
    /// input with a zero-byte recv.
    pub(crate) fn register_notify(&self, sock: WinSock::SOCKET, id: usize) -> bool {
        self.resumer(id)
            .is_some_and(|r| r.notify_on(sock, NotifyOn::Input).is_ok())
    }

    /// Returns the [`Resumer`] of the stream `id`, `None` if `id` does not
    /// fit into a completion key.
    pub(crate) fn resumer(&self, id: usize) -> Option<Resumer> {
        notify_key(self.hnd as usize, id).map(|key| Resumer {
            reactor: self.reactor.clone(),
            key,
        })
    }

    /// Get overlapped.
    pub(crate) fn overlapped(&self, id: u32) -> Overlapped {
        Overlapped::new(self.hnd, id)
    }

    pub(crate) fn notify(&self) -> io::Result<()> {
        self.reactor.notify()
    }
}

/// Events of a packet that resumes reading, see [`Resumer`]. Socket state
/// notifications report `SOCK_NOTIFY_EVENT_*` bits, all in the low byte.
pub(crate) const RESUME_READ: u32 = 1 << 30;
/// Events of a packet that resumes writing, see [`Resumer`].
pub(crate) const RESUME_WRITE: u32 = 1 << 31;

/// What the socket state notifications of a stream report. Errors are always
/// reported.
#[derive(Copy, Clone, Debug)]
pub(crate) enum NotifyOn {
    /// New input and the peer's close, as they happen.
    ///
    /// Nothing is reported for a change that happens before the registration,
    /// or while the packet of an earlier change is still queued.
    Input,
    /// The peer's close, once, even if it happened before the registration or
    /// waits behind unread input.
    Close,
}

/// Resumes the reads or writes of a stream in a later reactor turn, and
/// selects what its socket state notifications report.
///
/// The packet is queued behind the completions in the port already, so the
/// other streams, tasks and timers run before it is delivered to
/// [`Handler::notified()`] with the stream's id.
#[derive(Clone)]
pub(crate) struct Resumer {
    reactor: Arc<ReactorInner>,
    /// The stream's notification key, see `notify_key()`
    key: usize,
}

impl Resumer {
    /// Posts a packet with `events`, returns `false` if it could not be posted.
    pub(crate) fn post(&self, events: u32) -> bool {
        syscall!(
            BOOL,
            // SAFETY: `self.reactor` keeps the port open, the other values are only passed through.
            // A notification key marks the packet, it has no `OVERLAPPED`.
            unsafe {
                PostQueuedCompletionStatus(
                    self.reactor.port.as_raw_handle().cast(),
                    events,
                    self.key,
                    ptr::null_mut(),
                )
            }
        )
        .is_ok()
    }

    /// Registers the stream's socket for notifications, or changes what they
    /// report.
    pub(crate) fn notify_on(&self, sock: WinSock::SOCKET, on: NotifyOn) -> io::Result<()> {
        self.reactor.notify_on(sock, self.key, on)
    }
}

impl fmt::Debug for Resumer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Resumer").field("key", &self.key).finish()
    }
}

/// IOCP reactor.
pub struct Reactor {
    hid: Cell<u32>,
    #[allow(clippy::struct_field_names)]
    reactor: Arc<ReactorInner>,
    handlers: Cell<Option<Handlers>>,
    /// The reactor has shut down, see [`Reactor::check_running()`]
    stopped: Cell<bool>,
    /// Registered on first use, see [`StreamOps::get()`]. The ops belong to
    /// the reactor, not the thread: a socket attached to this port must
    /// complete with this reactor's handler IDs.
    pub(super) stream_ops: OnceCell<StreamOps>,
    /// Registered on first use, see [`connect::ConnectOps::get()`]
    pub(super) connect_ops: OnceCell<connect::ConnectOps>,
}

impl Reactor {
    /// Create iocp driver
    pub fn new() -> io::Result<Self> {
        Ok(Self {
            hid: Cell::new(0),
            reactor: Arc::new(ReactorInner::new()?),
            handlers: Cell::new(Some(Box::new(vec![Box::new(Dummy)]))),
            stopped: Cell::new(false),
            stream_ops: OnceCell::new(),
            connect_ops: OnceCell::new(),
        })
    }

    /// Driver type
    pub const fn tp(&self) -> DriverType {
        DriverType::Iocp
    }

    /// Registers a reactor handler.
    ///
    /// # Panics
    ///
    /// Panics if called during handler construction or completion dispatch,
    /// including notification and tick callbacks.
    pub(crate) fn register<F>(&self, f: F)
    where
        F: FnOnce(ReactorApi) -> Box<dyn Handler>,
    {
        let mut handlers = TakenHandlers::new(&self.handlers)
            .expect("Cannot register an IOCP handler during registration or dispatch");
        let hnd = self.hid.get() + 1;
        handlers.push(f(ReactorApi {
            hnd,
            reactor: self.reactor.clone(),
        }));
        drop(handlers);
        self.hid.set(hnd);
    }
}

impl AsRawHandle for Reactor {
    fn as_raw_handle(&self) -> RawHandle {
        self.reactor.port.as_raw_handle()
    }
}

impl crate::Reactor for Reactor {
    fn tcp_connect(&self, addr: net::SocketAddr, cfg: SharedCfg) -> Receiver<Io> {
        let addr = SockAddr::from(addr);
        let result = self
            .check_running()
            .and_then(|()| Socket::new(addr.domain(), Type::STREAM, Some(Protocol::TCP)))
            .and_then(crate::helpers::prep_tcp_socket)
            .map(move |sock| (addr, sock));

        match result {
            Err(err) => Receiver::new(Err(err)),
            Ok((addr, sock)) => connect::ConnectOps::get(self).connect(sock, addr, cfg),
        }
    }

    fn unix_connect(&self, addr: std::path::PathBuf, cfg: SharedCfg) -> Receiver<Io> {
        let result = self
            .check_running()
            .and_then(|()| SockAddr::unix(addr))
            .and_then(|addr| {
                Socket::new(addr.domain(), Type::STREAM, None).map(move |sock| (addr, sock))
            });

        match result {
            Err(err) => Receiver::new(Err(err)),
            Ok((addr, sock)) => connect::ConnectOps::get(self).connect(sock, addr, cfg),
        }
    }

    fn from_tcp_stream(&self, stream: net::TcpStream, cfg: SharedCfg) -> io::Result<Io> {
        let addr = stream.peer_addr()?;
        self.attach_tcp_stream(stream, addr, false, cfg)
    }

    fn from_prepared_tcp_stream(
        &self,
        stream: net::TcpStream,
        addr: Option<net::SocketAddr>,
        cfg: SharedCfg,
    ) -> io::Result<Io> {
        let addr = match addr {
            Some(addr) => addr,
            None => stream.peer_addr()?,
        };
        self.attach_tcp_stream(stream, addr, true, cfg)
    }

    fn from_unix_socket(&self, sock: OwnedSocket, cfg: SharedCfg) -> io::Result<Io> {
        self.check_running()?;
        self.reactor
            .attach_stream(sock.as_raw_socket() as _, Domain::UNIX)?;

        Ok(Io::new(
            UnixStream(Socket::from(sock), StreamOps::get(self)),
            cfg,
        ))
    }

    fn is_unix_socket_supported(&self) -> bool {
        true
    }
}

impl Reactor {
    /// Fails once the reactor has shut down.
    ///
    /// Nothing dispatches completions anymore, so an operation started then
    /// could never release its memory, and the handlers that would own it
    /// have been cleaned up.
    fn check_running(&self) -> io::Result<()> {
        if self.stopped.get() {
            Err(io::Error::other("reactor is stopped"))
        } else {
            Ok(())
        }
    }

    fn attach_tcp_stream(
        &self,
        stream: net::TcpStream,
        addr: net::SocketAddr,
        prepared: bool,
        cfg: SharedCfg,
    ) -> io::Result<Io> {
        self.check_running()?;
        let domain = if addr.is_ipv4() { Domain::IPV4 } else { Domain::IPV6 };
        self.reactor
            .attach_stream(stream.as_raw_socket() as _, domain)?;

        Ok(Io::new(
            TcpStream(
                Socket::from(stream),
                Some(addr),
                prepared,
                StreamOps::get(self),
            ),
            cfg,
        ))
    }
}

impl ntex_rt::Driver for Reactor {
    /// Poll the driver and handle completed operations.
    fn run(&self, rt: &Runtime) -> io::Result<()> {
        let mut events = [OVERLAPPED_ENTRY::default(); 512];
        let mut recv_count = 0;
        // the reactor sends scheduled writes after running tasks
        let writes = ntex_io::DriverWrites::enable();

        // A panic of a task or a handler must not skip the shutdown, which
        // releases handlers only after the kernel is done with their memory.
        let result = panic::catch_unwind(AssertUnwindSafe(|| {
            loop {
                let timeout = match crate::helpers::poll(rt, &writes) {
                    PollResult::Pending(Some(timeout)) => wait_ms(timeout),
                    PollResult::Pending(None) => INFINITE,
                    PollResult::PollAgain => 0,
                    PollResult::Ready => break Ok(()),
                };
                self.before_wait();

                let result = syscall!(
                    BOOL,
                    // SAFETY: The reactor owns the open port. `events` has room for 512 entries,
                    // and `recv_count` is writable.
                    unsafe {
                        GetQueuedCompletionStatusEx(
                            self.reactor.port.as_raw_handle().cast(),
                            events.as_mut_ptr().cast(),
                            512,
                            &raw mut recv_count,
                            timeout,
                            0,
                        )
                    }
                );
                // tasks woken until the runtime is polled do not need to notify
                rt.awake();

                if let Err(err) = result {
                    if err.raw_os_error() != Some(WAIT_TIMEOUT.cast_signed()) {
                        break Err(err);
                    }
                } else {
                    self.poll_completions(&events[..recv_count as usize]);
                    // Run the woken tasks and send their writes in this turn,
                    // the poll that ends the turn has to run the runtime
                    // again for writes scheduled in it.
                    rt.run_ready();
                    writes.flush();
                }
            }
        }));

        // unwinding out of the shutdown would drop handlers with operations in flight
        let guard = ntex_rt::AbortOnUnwind("IOCP reactor shutdown panicked");
        self.shutdown(Self::SHUTDOWN_TIMEOUT);
        guard.disarm();
        result.unwrap_or_else(|payload| panic::resume_unwind(payload))
    }

    /// Get notification handle
    fn handle(&self) -> Box<dyn Notify> {
        Box::new(ReactorHandle {
            inner: self.reactor.clone(),
        })
    }
}

/// Converts a timeout to the milliseconds `GetQueuedCompletionStatusEx` waits.
///
/// Rounds up, a shorter wait would return before the timeout, and stays below
/// `INFINITE`, which would wait without a timeout.
fn wait_ms(timeout: Duration) -> u32 {
    let ms = timeout.as_nanos().div_ceil(1_000_000);
    u32::try_from(ms).unwrap_or(INFINITE - 1).min(INFINITE - 1)
}

/// Maps a Win32 error of a socket completion to its `WinSock` error.
///
/// `RtlNtStatusToDosError` maps socket NTSTATUS codes to Win32 network errors,
/// such as `ERROR_CONNECTION_REFUSED`, which `io::Error::kind()` does not
/// classify. `WSAGetOverlappedResult` reports `WinSock` errors instead.
fn wsa_error(error: u32) -> i32 {
    match error {
        ERROR_CONNECTION_REFUSED => WinSock::WSAECONNREFUSED,
        ERROR_NETNAME_DELETED | ERROR_PORT_UNREACHABLE => WinSock::WSAECONNRESET,
        ERROR_CONNECTION_ABORTED => WinSock::WSAECONNABORTED,
        ERROR_NETWORK_UNREACHABLE => WinSock::WSAENETUNREACH,
        ERROR_HOST_UNREACHABLE => WinSock::WSAEHOSTUNREACH,
        ERROR_SEM_TIMEOUT => WinSock::WSAETIMEDOUT,
        // `STATUS_PIPE_DISCONNECTED`, the status of a shut down socket
        ERROR_PIPE_NOT_CONNECTED => WinSock::WSAESHUTDOWN,
        _ => error.cast_signed(),
    }
}

/// Maps a Win32 network error of a socket completion to its `WinSock` error,
/// so that `io::Error::kind()` classifies it.
#[cfg_attr(not(feature = "compio"), allow(dead_code))]
pub(crate) fn map_socket_error(err: io::Error) -> io::Error {
    match err.raw_os_error() {
        Some(code) => {
            let mapped = wsa_error(code.cast_unsigned());
            if mapped == code {
                err
            } else {
                io::Error::from_raw_os_error(mapped)
            }
        }
        None => err,
    }
}

impl Reactor {
    /// How long a stopped runtime waits for its cancelled operations.
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(1);

    /// Cancels the operations in flight and dispatches their completions for
    /// up to `timeout`, then cleans up the handlers.
    ///
    /// The kernel writes the completion of an operation into its `OVERLAPPED`
    /// and buffers even after its socket is closed, so `cleanup()` has to
    /// leak the memory of the operations still in flight.
    ///
    /// New streams and connects fail from here on. Destructors of the tasks
    /// that the runtime drops afterwards still run with this reactor current.
    fn shutdown(&self, timeout: Duration) {
        self.stopped.set(true);
        for h in self.taken().iter_mut() {
            h.cancel();
        }

        let deadline = Instant::now() + timeout;
        let mut events = [OVERLAPPED_ENTRY::default(); 64];
        loop {
            let in_flight = self.in_flight();
            if in_flight == 0 {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                log::warn!(
                    "{in_flight} operation(s) did not complete on shutdown, their memory is leaked"
                );
                break;
            }
            let wait = wait_ms(left);
            let mut count = 0;
            let result = syscall!(
                BOOL,
                // SAFETY: The reactor owns the open port. `events` has room for 64 entries, and
                // `count` is writable.
                unsafe {
                    GetQueuedCompletionStatusEx(
                        self.reactor.port.as_raw_handle().cast(),
                        events.as_mut_ptr().cast(),
                        64,
                        &raw mut count,
                        wait,
                        0,
                    )
                }
            );
            match result {
                Ok(_) => self.poll_completions(&events[..count as usize]),
                Err(err) if err.raw_os_error() == Some(WAIT_TIMEOUT.cast_signed()) => (),
                Err(err) => {
                    log::error!(
                        "Cannot wait for {in_flight} cancelled operation(s), their memory is leaked: {err:?}"
                    );
                    break;
                }
            }
        }

        for mut h in self.handlers.take().unwrap().into_iter() {
            h.cleanup();
        }
    }

    fn in_flight(&self) -> usize {
        self.taken().iter().map(|h| h.in_flight()).sum()
    }

    /// Takes the handlers for a dispatch.
    ///
    /// # Panics
    ///
    /// Panics if called from a handler factory or a dispatch.
    fn taken(&self) -> TakenHandlers<'_> {
        TakenHandlers::new(&self.handlers).expect("IOCP handlers are in use, re-entrant dispatch")
    }

    fn before_wait(&self) {
        for hnd in self.taken().iter_mut() {
            hnd.before_wait();
        }
    }

    /// Handle ring completions, forward changes to specific handler
    fn poll_completions(&self, events: &[OVERLAPPED_ENTRY]) {
        let mut handlers = self.taken();
        for entry in events {
            // socket state notification or a packet posted by a `Resumer`,
            // `lpOverlapped` is not a pointer
            if let Some((hnd, id)) = decode_notify_key(entry.lpCompletionKey) {
                if let Some(h) = handlers.get_mut(hnd) {
                    h.notified(id, entry.dwNumberOfBytesTransferred);
                }
                continue;
            }
            let overlapped_ptr: *mut Overlapped = entry.lpOverlapped.cast();
            // The port handle is public, so other code may post a packet
            // without an `OVERLAPPED`, e.g. to wake the thread.
            if overlapped_ptr.is_null() {
                continue;
            }
            // Copy completion data without borrowing the header: the handler
            // may resubmit the same op and let the kernel write it again.
            // SAFETY: Non-null, non-notification packets reference a retained operation or the live notify header.
            let hnd = unsafe { (*overlapped_ptr).hnd };
            if hnd == 0 {
                continue;
            }

            #[allow(clippy::cast_possible_wrap)]
            // SAFETY: Completion has returned the retained header to the driver before dispatch.
            let (udata, status, size) = unsafe {
                (
                    (*overlapped_ptr).udata,
                    (*overlapped_ptr).base.Internal as NTSTATUS,
                    (*overlapped_ptr).base.InternalHigh,
                )
            };
            let result = if status >= 0 {
                Ok(size)
            } else {
                // SAFETY: Status translation accepts any `NTSTATUS` and accesses no caller memory.
                let error = unsafe { RtlNtStatusToDosError(status) };
                match error {
                    // Partial transfer: data was delivered and more remains, so
                    // reporting 0 here would be read as a clean eof / write-zero.
                    ERROR_MORE_DATA => Ok(size),
                    _ => Err(io::Error::from_raw_os_error(wsa_error(error))),
                }
            };
            if let Some(h) = handlers.get_mut(hnd as usize) {
                h.completed(udata, result, overlapped_ptr);
            }
        }
        for hnd in handlers.iter_mut() {
            hnd.tick();
        }
    }
}

#[cfg(test)]
impl Reactor {
    /// Handles the queued completions, waiting up to `timeout` milliseconds.
    pub(crate) fn dispatch(&self, timeout: u32) {
        self.before_wait();
        let mut events = [OVERLAPPED_ENTRY::default(); 64];
        let mut count = 0;
        let result = syscall!(
            BOOL,
            // SAFETY: The reactor owns the open port. `events` has room for 64 entries, and `count`
            // is writable.
            unsafe {
                GetQueuedCompletionStatusEx(
                    self.reactor.port.as_raw_handle().cast(),
                    events.as_mut_ptr().cast(),
                    64,
                    &raw mut count,
                    timeout,
                    0,
                )
            }
        );
        if result.is_ok() {
            self.poll_completions(&events[..count as usize]);
        }
    }
}

#[derive(Debug)]
struct ReactorInner {
    port: OwnedHandle,
    overlapped: Overlapped,
    /// Domains whose stream sockets passed the IFS check
    ifs: AtomicU8,
}

impl ReactorInner {
    fn new() -> io::Result<Self> {
        // SAFETY: The sentinel requests a new port; a non-null result is owned and wrapped once.
        let port = unsafe {
            let port = CreateIoCompletionPort(INVALID_HANDLE_VALUE, ptr::null_mut(), 0, 1);
            if port.is_null() {
                return Err(io::Error::last_os_error());
            }
            OwnedHandle::from_raw_handle(port)
        };
        log::trace!("New iocp reactor: {port:?}");

        Ok(ReactorInner {
            port,
            overlapped: Overlapped::new(0, 0),
            ifs: AtomicU8::new(0),
        })
    }

    fn notify(&self) -> io::Result<()> {
        syscall!(
            BOOL,
            // SAFETY: `self` owns the open port. The kernel does not access the `OVERLAPPED` of a
            // posted packet. It lives as long as the port, and the completion only reads its
            // handler index.
            unsafe {
                PostQueuedCompletionStatus(
                    self.port.as_raw_handle().cast(),
                    0,
                    0,
                    (&raw const self.overlapped.base).cast_mut().cast(),
                )
            }
        )?;
        Ok(())
    }

    #[cfg(test)]
    fn attach(&self, h: RawHandle, skip_iocp_on_success: bool) -> io::Result<()> {
        if skip_iocp_on_success {
            check_ifs_socket(h)?;
        }
        self.register(h, skip_iocp_on_success)
    }

    /// Attaches a stream socket, the IFS check runs once per domain.
    ///
    /// The provider of a socket is selected by its domain, type and protocol
    /// from the Winsock catalog, which does not change in practice while
    /// the process runs.
    fn attach_stream(&self, h: RawHandle, domain: Domain) -> io::Result<()> {
        let flag = ifs_flag(domain);
        if flag == 0 || self.ifs.load(Ordering::Relaxed) & flag == 0 {
            check_ifs_socket(h)?;
            self.ifs.fetch_or(flag, Ordering::Relaxed);
        }
        self.register(h, true)
    }

    fn notify_on(&self, sock: WinSock::SOCKET, key: usize, on: NotifyOn) -> io::Result<()> {
        let Some(psn) = process_socket_notifications() else {
            return Err(io::ErrorKind::Unsupported.into());
        };
        let (events, trigger) = match on {
            NotifyOn::Input => (
                WinSock::SOCK_NOTIFY_REGISTER_EVENT_IN | WinSock::SOCK_NOTIFY_REGISTER_EVENT_HANGUP,
                WinSock::SOCK_NOTIFY_TRIGGER_PERSISTENT | WinSock::SOCK_NOTIFY_TRIGGER_EDGE,
            ),
            NotifyOn::Close => (
                WinSock::SOCK_NOTIFY_REGISTER_EVENT_HANGUP,
                WinSock::SOCK_NOTIFY_TRIGGER_ONESHOT | WinSock::SOCK_NOTIFY_TRIGGER_LEVEL,
            ),
        };
        let mut reg = WinSock::SOCK_NOTIFY_REGISTRATION {
            socket: sock,
            completionKey: key as _,
            eventFilter: events as u16,
            operation: WinSock::SOCK_NOTIFY_OP_ENABLE as u8,
            triggerFlags: trigger as u8,
            registrationResult: 0,
        };
        // SAFETY: The port and socket are live; `reg` is writable and no completion output is requested.
        let res = unsafe {
            psn(
                self.port.as_raw_handle(),
                1,
                &raw mut reg,
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
            )
        };
        match if res == 0 { reg.registrationResult } else { res } {
            0 => Ok(()),
            err => Err(io::Error::from_raw_os_error(err.cast_signed())),
        }
    }

    fn register(&self, h: RawHandle, skip_iocp_on_success: bool) -> io::Result<()> {
        syscall!(
            BOOL,
            // SAFETY: The caller keeps `h` open and `self` the port, no memory is passed.
            unsafe { CreateIoCompletionPort(h, self.port.as_raw_handle(), 0, 0) as isize }
        )?;
        if skip_iocp_on_success {
            syscall!(
                BOOL,
                // SAFETY: The caller keeps `h` open, the modes are passed by value.
                unsafe {
                    SetFileCompletionNotificationModes(
                        h,
                        (FILE_SKIP_COMPLETION_PORT_ON_SUCCESS | FILE_SKIP_SET_EVENT_ON_HANDLE) as _,
                    )
                }
            )?;
        }
        Ok(())
    }
}

/// Completion keys of socket state notifications have the top bit set, all
/// other packets use key 0. Below it are the handler index, then the stream
/// id in the low `NOTIFY_ID_BITS` bits: 15 and 48 bits on 64-bit targets,
/// 7 and 24 bits on 32-bit ones.
const NOTIFY_KEY: usize = 1 << (usize::BITS - 1);
const NOTIFY_ID_BITS: u32 = usize::BITS * 3 / 4;
const NOTIFY_ID_MASK: usize = (1 << NOTIFY_ID_BITS) - 1;
const NOTIFY_HND_LIMIT: usize = NOTIFY_KEY >> NOTIFY_ID_BITS;

fn notify_key(hnd: usize, id: usize) -> Option<usize> {
    (hnd < NOTIFY_HND_LIMIT && id <= NOTIFY_ID_MASK)
        .then_some(NOTIFY_KEY | hnd << NOTIFY_ID_BITS | id)
}

/// Returns the handler index and stream id of a notification packet's key.
pub(crate) fn decode_notify_key(key: usize) -> Option<(usize, usize)> {
    (key & NOTIFY_KEY != 0).then_some(((key & !NOTIFY_KEY) >> NOTIFY_ID_BITS, key & NOTIFY_ID_MASK))
}

type ProcessSocketNotificationsFn = unsafe extern "system" fn(
    HANDLE,
    u32,
    *mut WinSock::SOCK_NOTIFY_REGISTRATION,
    u32,
    u32,
    *mut OVERLAPPED_ENTRY,
    *mut u32,
) -> u32;

/// `ProcessSocketNotifications`, available since Windows build 20348 (Windows
/// Server 2022, Windows 11). It is looked up at runtime, a static import would
/// fail to load on older builds, which wait for input with zero-byte recvs.
fn process_socket_notifications() -> Option<ProcessSocketNotificationsFn> {
    static PSN: OnceLock<Option<ProcessSocketNotificationsFn>> = OnceLock::new();
    *PSN.get_or_init(|| {
        // SAFETY: Both names are NUL-terminated; loaded Winsock exports the named function
        // with this system ABI and remains loaded while the cached pointer is used.
        unsafe {
            let module = GetModuleHandleA(c"ws2_32.dll".as_ptr().cast());
            if module.is_null() {
                return None;
            }
            GetProcAddress(module, c"ProcessSocketNotifications".as_ptr().cast()).map(|f| {
                mem::transmute::<unsafe extern "system" fn() -> isize, ProcessSocketNotificationsFn>(f)
            })
        }
    })
}

fn ifs_flag(domain: Domain) -> u8 {
    if domain == Domain::IPV4 {
        1
    } else if domain == Domain::IPV6 {
        2
    } else if domain == Domain::UNIX {
        4
    } else {
        0
    }
}

/// Fails for sockets whose provider does not return IFS handles.
///
/// A non-IFS layered service provider (LSP) can post a completion packet for
/// an operation that completed synchronously, even with
/// `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS` set. The reactor already handles
/// such operations inline, so the extra packet would complete the slot a
/// second time, possibly after it was reused by another operation.
fn check_ifs_socket(h: RawHandle) -> io::Result<()> {
    // SAFETY: All fields are integers or integer arrays, for which zero is valid.
    let mut info: WinSock::WSAPROTOCOL_INFOW = unsafe { mem::zeroed() };
    let mut len = i32::try_from(mem::size_of_val(&info)).unwrap();
    syscall!(
        SOCKET,
        // SAFETY: The caller keeps `h` open. `info` and `len` are writable locals, `len` is the
        // size of `info`.
        unsafe {
            WinSock::getsockopt(
                h as _,
                WinSock::SOL_SOCKET,
                WinSock::SO_PROTOCOL_INFOW,
                (&raw mut info).cast(),
                &raw mut len,
            )
        }
    )?;
    if info.dwServiceFlags1 & WinSock::XP1_IFS_HANDLES == 0 {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "Socket provider does not support IFS handles, non-IFS LSPs are not supported",
        ))
    } else {
        Ok(())
    }
}

#[derive(Clone, Debug)]
/// A notify handle to the driver.
pub(crate) struct ReactorHandle {
    inner: Arc<ReactorInner>,
}

// SAFETY: The port is thread-safe, the notify header is immutable, and the cache is atomic.
unsafe impl Send for ReactorInner {}
// SAFETY: Concurrent notifications only read the header; the kernel never writes posted headers.
unsafe impl Sync for ReactorInner {}

impl Notify for ReactorHandle {
    /// Notify the driver.
    fn notify(&self) -> io::Result<()> {
        self.inner.notify()
    }
}

impl fmt::Debug for Reactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Reactor")
            .field("hid", &self.hid)
            .field("reactor", &self.reactor)
            .field("stopped", &self.stopped)
            .finish()
    }
}

impl fmt::Debug for ReactorApi {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ReactorApi")
            .field("hnd", &self.hnd)
            .finish()
    }
}

struct Dummy;

impl Handler for Dummy {
    fn completed(&mut self, _: u32, _: io::Result<usize>, _: *mut Overlapped) {}

    fn cleanup(&mut self) {}
}

#[cfg(test)]
mod tests {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::rc::{Rc, Weak};

    use super::*;

    /// STATEMENT: The IOCP reactor sends the writes that tasks schedule, without a write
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

    fn assert_registration_rejected(reactor: &Reactor) {
        let called = Cell::new(false);
        let id = reactor.hid.get();
        let result = catch_unwind(AssertUnwindSafe(|| {
            reactor.register(|_| {
                called.set(true);
                Box::new(Dummy)
            });
        }));
        assert!(result.is_err(), "reentrant registration was accepted");
        assert!(!called.get(), "reentrant handler factory was called");
        assert_eq!(reactor.hid.get(), id, "rejection changed the handler ID");
    }

    /// STATEMENT: The IOCP reactor rejects a registration from inside a handler factory, and
    /// accepts the next one.
    ///
    /// HOW:
    /// - Register from inside a factory; expect a panic, no factory call and the same next id.
    /// - Register another handler; expect id 2 and both handlers stored.
    #[test]
    fn register_rejects_nested_factory() {
        let reactor = Reactor::new().unwrap();
        reactor.register(|api| {
            assert_eq!(api.hnd, 1);
            assert_registration_rejected(&reactor);
            Box::new(Dummy)
        });
        reactor.register(|api| {
            assert_eq!(api.hnd, 2);
            Box::new(Dummy)
        });
        let handlers = reactor.handlers.take().unwrap();
        assert_eq!(handlers.len(), 3);
        reactor.handlers.set(Some(handlers));
    }

    /// STATEMENT: The IOCP reactor rejects registrations from completion, notification and
    /// tick callbacks, and keeps dispatching afterwards.
    ///
    /// HOW:
    /// - Deliver a completion and a notification to a handler that registers in each callback;
    ///   expect three rejections.
    /// - Register a handler with id 2 and deliver a completion; expect it delivered with one
    ///   tick.
    #[test]
    fn register_rejects_dispatch_callbacks() {
        struct Reentrant {
            reactor: Weak<Reactor>,
            calls: Rc<Cell<usize>>,
        }

        impl Reentrant {
            fn reject(&self) {
                assert_registration_rejected(&self.reactor.upgrade().unwrap());
                self.calls.set(self.calls.get() + 1);
            }
        }

        impl Handler for Reentrant {
            fn completed(&mut self, _: u32, _: io::Result<usize>, _: *mut Overlapped) {
                self.reject();
            }

            fn notified(&mut self, _: usize, _: u32) {
                self.reject();
            }

            fn tick(&mut self) {
                self.reject();
            }
        }

        let reactor = Rc::new(Reactor::new().unwrap());
        let calls = Rc::new(Cell::new(0));
        reactor.register(|_| {
            Box::new(Reentrant {
                reactor: Rc::downgrade(&reactor),
                calls: calls.clone(),
            })
        });
        let mut ov = Overlapped::new(1, 0);
        reactor.poll_completions(&[
            OVERLAPPED_ENTRY {
                lpOverlapped: &raw mut ov.base,
                ..OVERLAPPED_ENTRY::default()
            },
            OVERLAPPED_ENTRY {
                lpCompletionKey: notify_key(1, 0).unwrap(),
                ..OVERLAPPED_ENTRY::default()
            },
        ]);
        assert_eq!(calls.get(), 3);

        let done = Completions::default();
        let ticks = Rc::new(Cell::new(0));
        reactor.register(|api| {
            assert_eq!(api.hnd, 2);
            Box::new(Recorder(done.clone(), ticks.clone()))
        });
        let mut ov = Overlapped::new(2, 7);
        ov.base.InternalHigh = 11;
        reactor.poll_completions(&[OVERLAPPED_ENTRY {
            lpOverlapped: &raw mut ov.base,
            ..OVERLAPPED_ENTRY::default()
        }]);
        assert_eq!(*done.borrow(), [(7, Ok(11))]);
        assert_eq!(ticks.get(), 1);
    }

    /// STATEMENT: Socket completion errors have the same kind as synchronous socket errors.
    ///
    /// HOW:
    /// - Convert each socket `NTSTATUS` to a Win32 error.
    /// - Expect the `io::ErrorKind` from its WSA error and from `map_socket_error` to match.
    #[test]
    fn socket_completion_error_kind() {
        use windows_sys::Win32::Foundation as f;
        for (status, kind) in [
            (
                f::STATUS_CONNECTION_REFUSED,
                io::ErrorKind::ConnectionRefused,
            ),
            (f::STATUS_CONNECTION_RESET, io::ErrorKind::ConnectionReset),
            (f::STATUS_REMOTE_DISCONNECT, io::ErrorKind::ConnectionReset),
            (
                f::STATUS_CONNECTION_ABORTED,
                io::ErrorKind::ConnectionAborted,
            ),
            (
                f::STATUS_NETWORK_UNREACHABLE,
                io::ErrorKind::NetworkUnreachable,
            ),
            (f::STATUS_HOST_UNREACHABLE, io::ErrorKind::HostUnreachable),
            (f::STATUS_IO_TIMEOUT, io::ErrorKind::TimedOut),
            (f::STATUS_PIPE_DISCONNECTED, io::ErrorKind::BrokenPipe),
        ] {
            // SAFETY: `RtlNtStatusToDosError` takes an integer and has no other preconditions.
            let error = unsafe { RtlNtStatusToDosError(status) };
            let err = io::Error::from_raw_os_error(wsa_error(error));
            assert_eq!(err.kind(), kind, "{status:#x}: {err:?}");

            let err = map_socket_error(io::Error::from_raw_os_error(error.cast_signed()));
            assert_eq!(err.kind(), kind, "{status:#x}: {err:?}");
        }
    }

    type Completions = std::rc::Rc<std::cell::RefCell<Vec<(u32, Result<usize, io::ErrorKind>)>>>;

    struct Recorder(Completions, std::rc::Rc<Cell<usize>>);

    impl Handler for Recorder {
        fn completed(&mut self, udata: u32, result: io::Result<usize>, _: *mut Overlapped) {
            self.0
                .borrow_mut()
                .push((udata, result.map_err(|e| e.kind())));
        }

        fn tick(&mut self) {
            self.1.set(self.1.get() + 1);
        }
    }

    /// STATEMENT: Completion statuses become operation results, and notification packets are
    /// skipped.
    ///
    /// HOW:
    /// - Deliver completions for success, pipe end, end of file, partial transfer, refused and
    ///   cancelled statuses, plus a notification packet.
    /// - Expect pipe end and end of file to report errors instead of 0 bytes, a partial transfer
    ///   its count, and errors for refused and cancelled.
    /// - Expect no result for the notification packet and one tick for the batch.
    #[test]
    fn poll_completions_translates_status() {
        use windows_sys::Win32::Foundation as f;

        let reactor = Reactor::new().unwrap();
        let done = Completions::default();
        let ticks = std::rc::Rc::new(Cell::new(0));
        reactor.register(|_| Box::new(Recorder(done.clone(), ticks.clone())));

        let mut ops: Vec<Box<Overlapped>> = [
            (f::STATUS_SUCCESS, 7),
            (f::STATUS_PIPE_BROKEN, 7),
            (f::STATUS_END_OF_FILE, 7),
            (f::STATUS_BUFFER_OVERFLOW, 5),
            (f::STATUS_CONNECTION_REFUSED, 0),
            (f::STATUS_CANCELLED, 0),
        ]
        .into_iter()
        .enumerate()
        .map(|(i, (status, len))| {
            let mut ov = Box::new(Overlapped::new(1, u32::try_from(i).unwrap()));
            ov.base.Internal = status.cast_unsigned() as usize;
            ov.base.InternalHigh = len;
            ov
        })
        .collect();
        // a notification packet, it has no handler
        ops.push(Box::new(Overlapped::new(0, 99)));

        let events: Vec<_> = ops
            .iter_mut()
            .map(|ov| OVERLAPPED_ENTRY {
                lpOverlapped: (&raw mut ov.base),
                ..OVERLAPPED_ENTRY::default()
            })
            .collect();
        reactor.poll_completions(&events);

        assert_eq!(
            *done.borrow(),
            [
                (0, Ok(7)),
                (1, Err(io::ErrorKind::BrokenPipe)),
                (
                    2,
                    Err(io::Error::from_raw_os_error(f::ERROR_HANDLE_EOF.cast_signed()).kind())
                ),
                (3, Ok(5)),
                (4, Err(io::ErrorKind::ConnectionRefused)),
                (
                    5,
                    Err(
                        io::Error::from_raw_os_error(f::ERROR_OPERATION_ABORTED.cast_signed())
                            .kind()
                    )
                ),
            ]
        );
        // one tick per batch of completions
        assert_eq!(ticks.get(), 1);
    }

    /// STATEMENT: Sockets of the base Winsock providers pass the IFS check and can be attached
    /// with `FILE_SKIP_COMPLETION_PORT_ON_SUCCESS`.
    ///
    /// HOW:
    /// - Create IPv4 stream and datagram sockets.
    /// - Expect each to pass the IFS check and be attached.
    #[test]
    fn attach_accepts_ifs_socket() {
        let reactor = ReactorInner::new().unwrap();
        for ty in [Type::STREAM, Type::DGRAM] {
            let sock = Socket::new(Domain::IPV4, ty, None).unwrap();
            check_ifs_socket(sock.as_raw_socket() as _).unwrap();
            reactor.attach(sock.as_raw_socket() as _, true).unwrap();
        }
    }

    /// STATEMENT: The IFS check of stream sockets is cached per domain, and failed checks are
    /// not cached.
    ///
    /// HOW:
    /// - Attach a file handle as an IPv4 stream; expect an error and nothing cached.
    /// - Attach two IPv4 and two IPv6 stream sockets; expect both domains cached.
    #[test]
    fn attach_stream_caches_ifs_check() {
        let reactor = ReactorInner::new().unwrap();
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        assert!(
            reactor
                .attach_stream(file.as_raw_handle(), Domain::IPV4)
                .is_err()
        );
        assert_eq!(reactor.ifs.load(Ordering::Relaxed), 0);

        for domain in [Domain::IPV4, Domain::IPV6] {
            for _ in 0..2 {
                let sock = Socket::new(domain, Type::STREAM, None).unwrap();
                reactor
                    .attach_stream(sock.as_raw_socket() as _, domain)
                    .unwrap();
            }
        }
        assert_eq!(reactor.ifs.load(Ordering::Relaxed), 3);
    }

    /// STATEMENT: Reactor `Debug` output shows handler ids and the notify header, but not the
    /// raw `OVERLAPPED` contents.
    ///
    /// HOW:
    /// - Expect the reactor output to show its handler id and the notify header.
    /// - Expect a registered `ReactorApi` to show its id.
    /// - Expect an `Overlapped` to show `hnd` and `udata`, with `base` as `OVERLAPPED`.
    #[test]
    fn debug_output() {
        let reactor = Reactor::new().unwrap();
        let hid = reactor.hid.get();
        let s = format!("{reactor:?}");
        assert!(s.starts_with("Reactor {"), "{s}");
        assert!(s.contains(&format!("hid: Cell {{ value: {hid} }}")), "{s}");
        assert!(
            s.contains(r#"overlapped: Overlapped { base: "OVERLAPPED", hnd: 0, udata: 0 }"#),
            "{s}"
        );

        reactor.register(|api| {
            assert_eq!(
                format!("{api:?}"),
                format!("ReactorApi {{ hnd: {} }}", hid + 1)
            );
            Box::new(Dummy)
        });
        assert_eq!(
            format!("{:?}", Overlapped::new(3, 7)),
            r#"Overlapped { base: "OVERLAPPED", hnd: 3, udata: 7 }"#
        );
    }

    /// STATEMENT: `from_tcp_stream` leaves `TCP_NODELAY` as the caller set it.
    ///
    /// HOW:
    /// - Accept a stream, which starts with `TCP_NODELAY` disabled.
    /// - Convert it with `from_tcp_stream` and check the option is still
    ///   disabled on the socket.
    #[ntex::test]
    async fn from_tcp_stream_keeps_nodelay() {
        let reactor = Reactor::new().unwrap();
        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _client = net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream, _) = listener.accept().unwrap();
        assert!(!stream.nodelay().unwrap());

        let raw = stream.as_raw_socket();
        let io = crate::Reactor::from_tcp_stream(&reactor, stream, SharedCfg::default()).unwrap();
        // SAFETY: `io` keeps the socket open
        assert!(!unsafe { crate::helpers::with_sock_ref(raw, |s| s.tcp_nodelay()) }.unwrap());
        drop(io);
    }

    /// STATEMENT: `from_prepared_tcp_stream` reports the accept address as the peer address,
    /// and asks the socket for it only when no address is given.
    ///
    /// HOW:
    /// - Accept two streams and switch them to non-blocking mode, as the accept loop does.
    /// - Convert the first with an address that is not the real peer; expect that address
    ///   reported as `PeerAddr`.
    /// - Convert the second without an address; expect the real peer address reported.
    #[ntex::test]
    async fn prepared_stream_reports_given_peer_address() {
        let reactor = Reactor::new().unwrap();
        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let _client1 = net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _client2 = net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (stream1, _) = listener.accept().unwrap();
        let (stream2, real) = listener.accept().unwrap();
        stream1.set_nonblocking(true).unwrap();
        stream2.set_nonblocking(true).unwrap();

        let given: net::SocketAddr = "192.0.2.1:4321".parse().unwrap();
        let io1 = crate::Reactor::from_prepared_tcp_stream(
            &reactor,
            stream1,
            Some(given),
            SharedCfg::default(),
        )
        .unwrap();
        assert_eq!(
            io1.query::<ntex_io::types::PeerAddr>().get().unwrap().0,
            given
        );

        let io2 =
            crate::Reactor::from_prepared_tcp_stream(&reactor, stream2, None, SharedCfg::default())
                .unwrap();
        assert_eq!(
            io2.query::<ntex_io::types::PeerAddr>().get().unwrap().0,
            real
        );
        drop(io1);
        drop(io2);
    }

    /// STATEMENT: Once the reactor has shut down, new streams and connects fail
    /// instead of starting operations whose completions are never dispatched.
    ///
    /// HOW:
    /// - Create the stream and connect handlers, then shut the reactor down.
    /// - Convert an accepted stream with `from_tcp_stream` and
    ///   `from_prepared_tcp_stream`, and an accepted Unix socket with
    ///   `from_unix_socket`; expect all three to fail.
    /// - Connect over TCP to a live listener and over a Unix socket; expect
    ///   both to resolve to the error right away, and the listener to see no
    ///   connection.
    #[ntex::test]
    async fn shutdown_rejects_new_streams_and_connects() {
        use ntex::time::{Millis, timeout};

        let reactor = Reactor::new().unwrap();
        connect::ConnectOps::get(&reactor);
        reactor.shutdown(Duration::ZERO);

        let listener = net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let _client1 = net::TcpStream::connect(addr).unwrap();
        let _client2 = net::TcpStream::connect(addr).unwrap();
        let (stream1, _) = listener.accept().unwrap();
        let (stream2, _) = listener.accept().unwrap();
        stream2.set_nonblocking(true).unwrap();

        let err = crate::Reactor::from_tcp_stream(&reactor, stream1, SharedCfg::default())
            .expect_err("stream was registered after shutdown");
        assert_eq!(err.to_string(), "reactor is stopped");
        let err =
            crate::Reactor::from_prepared_tcp_stream(&reactor, stream2, None, SharedCfg::default())
                .expect_err("prepared stream was registered after shutdown");
        assert_eq!(err.to_string(), "reactor is stopped");

        let uds_path = std::env::temp_dir().join(format!(
            "ntex-iocp-stopped-reactor-{}.sock",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&uds_path);
        let uds_addr = SockAddr::unix(&uds_path).unwrap();
        let uds_listener = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        uds_listener.bind(&uds_addr).unwrap();
        uds_listener.listen(1).unwrap();
        let uds_client = Socket::new(Domain::UNIX, Type::STREAM, None).unwrap();
        uds_client.connect(&uds_addr).unwrap();
        let (uds_stream, _) = uds_listener.accept().unwrap();
        let _ = std::fs::remove_file(&uds_path);
        let err =
            crate::Reactor::from_unix_socket(&reactor, uds_stream.into(), SharedCfg::default())
                .expect_err("unix socket was registered after shutdown");
        assert_eq!(err.to_string(), "reactor is stopped");

        let err = timeout(
            Millis(1_000),
            crate::Reactor::tcp_connect(&reactor, addr, SharedCfg::default()),
        )
        .await
        .expect("tcp connect did not resolve")
        .expect_err("tcp connect succeeded after shutdown");
        assert_eq!(err.to_string(), "reactor is stopped");
        listener.set_nonblocking(true).unwrap();
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock,
            "tcp connect reached the listener"
        );

        let path = std::env::temp_dir().join("ntex-iocp-stopped-reactor.sock");
        let err = timeout(
            Millis(1_000),
            crate::Reactor::unix_connect(&reactor, path, SharedCfg::default()),
        )
        .await
        .expect("unix connect did not resolve")
        .expect_err("unix connect succeeded after shutdown");
        assert_eq!(err.to_string(), "reactor is stopped");
    }

    /// STATEMENT: The IFS check rejects handles that are not sockets.
    ///
    /// HOW:
    /// - Open the test executable as a file.
    /// - Expect the IFS check to fail for its handle.
    #[test]
    fn check_ifs_rejects_non_socket() {
        let file = std::fs::File::open(std::env::current_exe().unwrap()).unwrap();
        assert!(check_ifs_socket(file.as_raw_handle()).is_err());
    }

    type Events = Rc<std::cell::RefCell<Vec<&'static str>>>;

    /// An operation that is in flight until its completion is dispatched.
    /// `cancel()` posts that completion, unless the operation is stuck.
    struct Cancellable {
        api: ReactorApi,
        ov: Box<Overlapped>,
        pending: bool,
        stuck: bool,
        events: Events,
    }

    impl Cancellable {
        fn register(reactor: &Reactor, stuck: bool, events: &Events) {
            reactor.register(|api| {
                let ov = Box::new(api.overlapped(0));
                Box::new(Cancellable {
                    api,
                    ov,
                    pending: true,
                    stuck,
                    events: events.clone(),
                })
            });
        }
    }

    impl Handler for Cancellable {
        fn completed(&mut self, _: u32, _: io::Result<usize>, optr: *mut Overlapped) {
            assert_eq!(optr, &raw mut *self.ov);
            self.pending = false;
            self.events.borrow_mut().push("completed");
        }

        fn cancel(&mut self) {
            self.events.borrow_mut().push("cancel");
            if !self.stuck {
                syscall!(
                    BOOL,
                    // SAFETY: The port is open. The kernel does not access the `OVERLAPPED` of a
                    // posted packet, which outlives the dispatch of the packet.
                    unsafe {
                        PostQueuedCompletionStatus(
                            self.api.reactor.port.as_raw_handle().cast(),
                            0,
                            0,
                            (&raw mut self.ov.base).cast(),
                        )
                    }
                )
                .unwrap();
            }
        }

        fn in_flight(&self) -> usize {
            usize::from(self.pending)
        }

        fn cleanup(&mut self) {
            self.events
                .borrow_mut()
                .push(if self.pending { "cleanup-pending" } else { "cleanup" });
        }
    }

    /// STATEMENT: On shutdown, the completions of cancelled operations are
    /// dispatched before `cleanup()`, so their memory can be freed.
    ///
    /// HOW:
    /// - Register a handler whose `cancel()` posts the completion of its
    ///   in-flight operation.
    /// - Run `shutdown()` with a long timeout, and confirm the handler saw
    ///   `cancel`, `completed`, then `cleanup` with nothing in flight, well
    ///   before the timeout.
    #[test]
    fn shutdown_dispatches_cancelled_completions() {
        let reactor = Reactor::new().unwrap();
        let events = Events::default();
        Cancellable::register(&reactor, false, &events);

        let start = Instant::now();
        reactor.shutdown(Duration::from_secs(10));
        assert!(start.elapsed() < Duration::from_secs(5));
        assert_eq!(*events.borrow(), ["cancel", "completed", "cleanup"]);
    }

    /// STATEMENT: The IOCP reactor ignores packets that other code posts to its port without
    /// an `OVERLAPPED` or for a handler it does not have, and keeps dispatching.
    ///
    /// HOW:
    /// - Post a packet without an `OVERLAPPED`, and one whose header names an unknown
    ///   handler; dispatch and expect no crash or panic.
    /// - Register a handler whose `cancel()` posts its completion and shut down; expect
    ///   the completion delivered before the cleanup.
    #[test]
    fn foreign_completion_packets_are_ignored() {
        let reactor = Reactor::new().unwrap();
        let mut foreign = Box::new(Overlapped::new(7, 0));
        for ov in [ptr::null_mut(), &raw mut foreign.base] {
            syscall!(
                BOOL,
                // SAFETY: The port is open. The kernel does not access the `OVERLAPPED` of a posted
                // packet, which is null or outlives the dispatch of the packet.
                unsafe { PostQueuedCompletionStatus(reactor.as_raw_handle().cast(), 0, 0, ov) }
            )
            .unwrap();
        }
        reactor.dispatch(0);

        let events = Events::default();
        Cancellable::register(&reactor, false, &events);
        reactor.shutdown(Duration::from_secs(5));
        assert_eq!(*events.borrow(), ["cancel", "completed", "cleanup"]);
    }

    /// STATEMENT: On shutdown, an operation that never completes delays the
    /// cleanup only up to the timeout, and does not hold up the completions
    /// of other handlers.
    ///
    /// HOW:
    /// - Register a stuck handler that never posts its completion, and one
    ///   that does.
    /// - Run `shutdown()` with a 100 ms timeout, and confirm it waited for
    ///   the timeout, the second handler's completion was dispatched, and
    ///   both handlers were cleaned up, the stuck one with its op in flight.
    #[test]
    fn shutdown_gives_up_on_stuck_operations() {
        let reactor = Reactor::new().unwrap();
        let stuck = Events::default();
        let events = Events::default();
        Cancellable::register(&reactor, true, &stuck);
        Cancellable::register(&reactor, false, &events);

        let start = Instant::now();
        reactor.shutdown(Duration::from_millis(100));
        assert!(start.elapsed() >= Duration::from_millis(100));
        assert_eq!(*stuck.borrow(), ["cancel", "cleanup-pending"]);
        assert_eq!(*events.borrow(), ["cancel", "completed", "cleanup"]);
    }

    /// STATEMENT: Reactor waits round up to whole milliseconds and never reach
    /// `INFINITE`, which would wait without a timeout.
    ///
    /// HOW:
    /// - Convert zero, 1 ns, 1 ms and 1 ms + 1 ns; expect 0, 1, 1 and 2.
    /// - Convert `INFINITE - 1` ms, `INFINITE` ms and the longest `Duration`;
    ///   expect `INFINITE - 1` for all three.
    #[test]
    fn wait_ms_rounds_up_below_infinite() {
        assert_eq!(wait_ms(Duration::ZERO), 0);
        assert_eq!(wait_ms(Duration::from_nanos(1)), 1);
        assert_eq!(wait_ms(Duration::from_millis(1)), 1);
        assert_eq!(wait_ms(Duration::from_nanos(1_000_001)), 2);
        let ms = |n: u32| Duration::from_millis(u64::from(n));
        assert_eq!(wait_ms(ms(INFINITE - 1)), INFINITE - 1);
        assert_eq!(wait_ms(ms(INFINITE)), INFINITE - 1);
        assert_eq!(wait_ms(Duration::MAX), INFINITE - 1);
    }

    struct PanicOnCompletion;

    impl Handler for PanicOnCompletion {
        fn completed(&mut self, _: u32, _: io::Result<usize>, _: *mut Overlapped) {
            panic!("handler panicked");
        }
    }

    /// Runs `fut` on the reactor, expects a panic and returns its message.
    fn run_until_panic<F: Future<Output = ()>>(reactor: &Reactor, fut: F) -> &'static str {
        use ntex_rt::Driver;

        let rt = Runtime::new(reactor.handle());
        let payload = catch_unwind(AssertUnwindSafe(|| rt.block_on(fut, reactor))).unwrap_err();
        *payload.downcast::<&'static str>().unwrap()
    }

    /// STATEMENT: A panic of a task does not skip the reactor shutdown, the
    /// cancelled operations complete before their handlers are cleaned up.
    ///
    /// HOW:
    /// - Register a handler whose `cancel()` posts the completion of its
    ///   in-flight operation.
    /// - Run a future that panics; expect its panic to reach the caller of
    ///   `block_on`, and the handler to see `cancel`, `completed`, then
    ///   `cleanup`.
    #[test]
    fn task_panic_runs_shutdown() {
        let reactor = Reactor::new().unwrap();
        let events = Events::default();
        Cancellable::register(&reactor, false, &events);

        let msg = run_until_panic(&reactor, async { panic!("task panicked") });
        assert_eq!(msg, "task panicked");
        assert_eq!(*events.borrow(), ["cancel", "completed", "cleanup"]);
    }

    /// STATEMENT: A panic of a completion handler does not drop the handlers
    /// or skip the reactor shutdown.
    ///
    /// HOW:
    /// - Register a handler whose `cancel()` posts the completion of its
    ///   in-flight operation, and one whose `completed()` panics.
    /// - Post a completion for the panicking handler and run a future that
    ///   never completes; expect the handler's panic to reach the caller of
    ///   `block_on`, and the first handler to see `cancel`, `completed`, then
    ///   `cleanup`.
    #[test]
    fn handler_panic_runs_shutdown() {
        let reactor = Reactor::new().unwrap();
        let events = Events::default();
        Cancellable::register(&reactor, false, &events);
        reactor.register(|api| {
            assert_eq!(api.hnd, 2);
            Box::new(PanicOnCompletion)
        });

        let mut ov = Box::new(Overlapped::new(2, 0));
        syscall!(
            BOOL,
            // SAFETY: The port is open. The kernel does not access the `OVERLAPPED` of a posted
            // packet, which outlives the dispatch of the packet.
            unsafe {
                PostQueuedCompletionStatus(
                    reactor.as_raw_handle().cast(),
                    0,
                    0,
                    (&raw mut ov.base).cast(),
                )
            }
        )
        .unwrap();

        let msg = run_until_panic(&reactor, std::future::pending());
        assert_eq!(msg, "handler panicked");
        assert_eq!(*events.borrow(), ["cancel", "completed", "cleanup"]);
    }

    /// STATEMENT: A panic of a handler factory leaves the reactor's handlers
    /// in place, and the next registration succeeds.
    ///
    /// HOW:
    /// - Register a handler, then one whose factory panics, and catch the
    ///   panic.
    /// - Register another handler; expect id 2 and the first two handlers
    ///   stored.
    #[test]
    fn register_survives_factory_panic() {
        let reactor = Reactor::new().unwrap();
        reactor.register(|_| Box::new(Dummy));
        let result = catch_unwind(AssertUnwindSafe(|| {
            reactor.register(|_| panic!("factory panicked"));
        }));
        assert!(result.is_err());

        reactor.register(|api| {
            assert_eq!(api.hnd, 2);
            Box::new(Dummy)
        });
        let handlers = reactor.handlers.take().unwrap();
        assert_eq!(handlers.len(), 3);
        reactor.handlers.set(Some(handlers));
    }
}
