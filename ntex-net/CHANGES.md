# Changes

## [4.16.0] - 2026-12-31

* polling, io-uring, iocp, tokio: Detect that the peer closed the connection while
  reads are paused, see `IoRef::is_read_closed()`. iocp needs Windows 11 or
  Server 2022, tokio supports it on Linux and Android only

* io-uring, compio: Keep unread input when the connection closes. Input left in
  the read buffer, such as a partial frame, was lost if a read was pending

## [4.15.3] - 2026-12-25

* io-uring: Wait for completions with `IORING_ENTER_NO_IOWAIT` where the
  kernel supports it (Linux 6.15+), so an idle reactor is not accounted as
  iowait and IO pressure; older kernels wait as before

* polling: Fail a Unix socket connect on Linux when the backlog of the listener
  is full. It returned an unconnected stream, whose first read or write failed

* io-uring: Limit the completions handled per runtime turn. Under constant load
  a turn could last as long as the load, timers did not fire and the worker did
  not stop

* io-uring: Count zero-copy output as written once the socket accepts it, not
  once the peer acknowledges it. Such output was limited to one write buffer
  per round trip, a full flush waited for the peer, and closing the connection
  could reset it before a slow peer received everything

* io-uring: Report the cause when a worker ends because the kernel dropped
  completions. The panic said only "Invalid request descriptor"

* io-uring: Reuse the buffers that describe sends of several pages instead of
  allocating one for each send

* polling: A filter that panics during a write closes only its own connection
  if the application catches the panic. Previously all connections of the
  worker were closed and the worker stopped

## [4.15.2] - 2026-12-17

* io-uring: Batch provided buffer ring tail updates once per reactor tick
  instead of publishing after each receive completion

* io-uring: Enable `IORING_SETUP_SUBMIT_ALL` so an entry that fails during
  submission does not stop the kernel from submitting the rest of the batch

* io-uring: Size the provided buffer ring adaptively between 64 and 1024
  buffers (256 KiB to 4 MiB), doubling on sustained `ENOBUFS` pressure and
  shrinking back down after sustained low utilization while retiring replaced
  rings cleanly once in-flight receives drain

* io-uring: Enable `IORING_SETUP_TASKRUN_FLAG` and adaptive user-space
  busy-spinning (up to 30 µs, bounded by active work credit and hit rate with
  exponential backoff) before blocking on `io_uring_enter`

## [4.15.1] - 2026-12-15

* polling: Read input still queued when epoll reports a peer hang-up
  (`EPOLLHUP`), also while reads are paused, instead of stopping the
  connection. The input was lost on Linux, for example from a Unix domain
  socket whose peer wrote and closed

* io-uring: Do not register the socket of a closed stream in the file table
  when a receive completes after the close. A socket with a linger timeout was
  not closed until the runtime stopped, and a socket whose descriptor was
  closed already disabled the file table for every stream of the reactor

* io-uring: Do not issue another receive when a receive ends without input
  (`ENOBUFS`, `EINVAL` or `EAGAIN`) after reading was paused. It read one more
  buffer past the read backpressure, and an idle paused connection held a
  read buffer

* polling: Register a listener with the poller again when its registration
  fails, instead of failing every later accept. A connect whose socket fails
  to register fails at once, without a spurious error log

* **Breaking:** polling: `ReactorApi::attach()`, `attach_with_mode()`,
  `detach()`, `detach_closing()`, `modify()`, `modify_with_mode()` and
  `modify_with_mode_deferred()` are `unsafe`. They take a raw file descriptor,
  which must be open and owned by the caller, and an attached one must stay
  open until it is detached

* polling: `from_unix_stream()` and `from_tcp_stream()` accept a socket whose
  peer already closed or reset it on Apple platforms. Setting `SO_NOSIGPIPE`
  failed with `EINVAL`, and the input still queued in the socket was lost

* polling, tokio: Writes use `MSG_NOSIGNAL` on Linux and the BSDs, so a write
  to a closed connection fails with `EPIPE` without raising `SIGPIPE`. The
  signal killed a process that does not ignore it; Rust programs ignore it by
  default. The tokio reactor raised it only for writes of several buffers

* io-uring: `Reactor::register()` panics when called from a handler callback
  during dispatch or from another registration, as the polling and IOCP
  reactors do. The handler was lost, and its completions panicked the reactor
  or went to another handler. After the reactor stopped, new streams, connects
  and listeners fail with "reactor is stopped" instead of never completing

* polling: A panic of a task or a handler no longer skips the cleanup of the
  reactor's handlers, which releases pending connects and listeners. A panic
  of a handler, or of a handler factory in `Reactor::register()`, dropped all
  handlers and left the reactor without them

* polling: A `PeerAddr` query no longer panics while the reactor's streams are
  in use or after it cleaned them up, it returns nothing, as with the IOCP
  reactor. A query from a `Drop` while a panic unwound the runtime aborted the
  process. After the reactor stopped, new streams, connects and listeners fail
  with "reactor is stopped" instead of panicking or never completing

* io-uring: A write buffer page of 2 GiB or more, for example a `Vec` passed
  to `encode_bytes()`, is sent in parts instead of failing the connection.
  Linux 6.10 and later reject a send of 2 GiB or more with `EINVAL`, and the
  length of the send wrapped around at 4 GiB, so the send failed with
  `WriteZero` once the rest of the page was a multiple of 4 GiB

## [4.15.0] - 2026-12-15

* Add `from_unix_socket()` and `is_unix_socket_supported()` on Windows. They
  convert a connected Unix domain stream socket, for example one accepted from
  a listener, into an `Io`. The `Reactor` trait has matching methods whose
  defaults report no support; only the IOCP reactor (neon) implements them

## [4.14.2] - 2026-12-12

* iocp: Report socket operations that fail with a pipe or end-of-file status
  as errors instead of zero-byte transfers or successful connects, and a send
  to a shut down socket as `BrokenPipe`

* iocp: Fix undefined behavior when a read terminates the connection, for
  example after a peer reset: the read held a mutable borrow of its operation
  while the stream's handle, dropped by the termination, read it

* iocp: Look up `ConnectEx` on the socket being connected, once per address
  family, and fail that connect if the lookup fails. It was looked up on an
  IPv4 socket for all families, and a failed lookup panicked and left the
  reactor unusable

* iocp: Fail new connects and `from_tcp_stream` conversions once the reactor
  has shut down, for example from destructors of the tasks the runtime drops
  then. A connect never completed, and a stream could start a send that the
  kernel still owned when its memory was freed

* iocp: Run the reactor shutdown when a task or a completion handler panics.
  The runtime catches the panic, and the reactor was dropped with operations
  in flight, so the kernel could complete them into freed memory. A panicking
  handler factory also left the reactor without handlers

* iocp: Keep the stream and connect handlers per reactor instead of per
  thread. With several IOCP reactors on one thread, for example outside a
  `System`, a reactor used the handlers of another: its connects never
  completed, and its stream completions reached a handler of the wrong type.
  Ignore packets that other code posts to the reactor's port without an
  `OVERLAPPED` instead of crashing

* iocp: Fix a process abort when a filter writes to another connection of the
  same worker while it processes output. That write panicked, it is now left
  to the write task of the other connection

* iocp: Read and write at most 256 KiB per connection in one reactor turn, and
  go on in a later turn. A peer that sent faster than a filter dropped its
  input, so that the read buffer never filled up, held up the timers and the
  other connections of the worker

* iocp: Release the io state of connections whose operations are still in
  flight at the end of the reactor shutdown. Only the memory the kernel can
  still complete into stays allocated; the buffers and filters of such
  connections, and the reactor's completion port, were kept for the life of
  the process

## [4.14.1] - 2026-12-04

* The io-uring, polling and IOCP reactors send the writes that connections
  schedule after they run tasks, instead of waking a write task. The write is
  submitted in the turn that scheduled it, without a task wake and run per turn

## [4.14.0] - 2026-12-03

* Add `Listener::pause()` and `Listener::resume()`; a paused listener leaves
  new connections in the kernel listen backlog, the io-uring reactor cancels
  its multishot accept and does not arm a new one until the listener is
  resumed

* io-uring: Close connections a multishot accept delivers while the reactor
  shuts down; their completions were only counted and the descriptors leaked.
  New `Handler::discarded` method receives such completions

* io-uring: Close listeners, their queued connections and connecting sockets
  when operations are still in flight at the end of the reactor shutdown; the
  abandoned accept and connect handlers kept them open for the life of the
  process

* io-uring: Keep waiting for in-flight operations on shutdown when the kernel
  reports dropped completions (`EBADR`); the shutdown stopped waiting and
  abandoned every handler with operations in flight, leaking their memory

* polling, io-uring, iocp: Close a dropped connection's socket that has a
  linger timeout on the dropping thread if the blocking thread pool drops the
  close without running it, which happens when the pool cannot start a worker
  thread; the descriptor leaked

* polling: Clean up the reactor's handlers, and close the connections they
  hold, when waiting for events fails; the driver returned the error without
  releasing them

* tokio, compio: Cancel a connect whose result is no longer awaited; the
  connect kept running and its socket stayed open until it finished

* tokio, compio: Close a socket with a linger timeout set by the application
  in the blocking thread pool; the close blocked the runtime thread, and on
  Windows tokio failed to close the non-blocking socket, which leaked

## [4.13.3] - 2026-11-30

* polling: Run woken tasks every 48 events instead of 8; ~3% more HTTP/1
  requests per second with 512 to 4096 connections per worker

* polling: Do not drain a connection that read eof or was reset before
  closing it, and do not shut down a reset one; saves 1-2 syscalls per closed
  connection

* polling: Accept connections non-blocking and close-on-exec with `accept4` on
  Linux and Android, and add hidden `from_prepared_tcp_stream` and
  `from_prepared_unix_stream` that register such streams without socket
  setup; saves 2 syscalls per accepted connection on Linux, 3 on macOS

* polling: Do not delete kqueue filters of a connection that is closed right
  away, the close removes them; saves 1 syscall per closed connection on macOS
  and BSD. Requires ntex-polling 4.4.0

* polling: Do not query the socket error or the linger timeout of a reset
  connection, and do not query the linger timeout of connections opened by
  the reactor or registered with `from_prepared_*`, which now require no
  linger timeout; saves 1-2 syscalls per closed connection on Linux

* polling: Delete a connection from epoll when the read that returns eof
  leaves it without interest, instead of disarming it once epoll reports the
  ended input again; saves 1 syscall per connection closed by its peer on
  Linux

* polling: Wait until the deadline of the next runtime timer instead of for a
  timeout, so epoll keeps its timer armed while the deadline does not change;
  saves `timerfd_settime` calls. Requires ntex-rt 4.10.3 and ntex-polling 4.4.0

* io-uring: Post no completion for a successful cancel request; saves a
  completion per canceled receive or send, for example at close

* io-uring: Keep one multishot poll armed for the runtime's wakeup notifier
  instead of a read per wakeup; saves a submission per wakeup from another
  thread

* io-uring: Close the descriptor of a dropped connection without a fixed file
  slot with a detached request, the connection is released right away; saves
  a completion per closed connection

* io-uring: Do not shut down connections registered with `from_prepared_*`
  after the peer ended its output, the close sends the FIN; saves a syscall
  per connection closed by its peer

* io-uring: Close the descriptor of a dropped connection whose socket has a
  linger timeout in the blocking thread pool, once no operation and no fixed
  file slot refers to it; the close waited for unsent output on the runtime
  thread. The linger timeout is not queried for connections registered with
  `from_prepared_*`, aborted or reset

* iocp: Do not drain a connection whose read returned eof before closing it,
  and neither drain nor shut down a reset or aborted one; saves 2 socket calls
  per connection closed by its peer and 3 per reset connection

* iocp: Do not switch a connection's socket to non-blocking mode again to
  drain it at close

* iocp: `from_prepared_tcp_stream` registers accepted streams without
  switching them to non-blocking mode or querying the peer address, which the
  hidden method now takes from the caller, and does not shut them down after
  the peer ended its output, the close sends the FIN; saves 2 socket calls per
  accepted connection

* iocp: A graceful close of a connection that is not connected, for example
  one reset by its peer, reports success instead of a `NotConnected` error

* iocp: Close a connection that waits for input with a zero-byte receive, on
  Windows builds without socket state notifications, without cancelling the
  receive first, `closesocket` aborts it; saves a `CancelIoEx` per connection
  closed by the server, and the close no longer waits for the receive to
  complete

## [4.13.2] - 2026-11-30

* io-uring: Handle completions of sends posted during their submission in the
  same turn when the turn handled few events, saves a runtime turn per request
  at low load

* io-uring: Keep one multishot ring receive armed per connection while its
  input is consumed, limited to the input the connection can buffer before
  read backpressure; saves a receive submission per input. Kernels before
  Linux 6.17 cannot limit it and keep one receive per input

## [4.13.1] - 2026-11-25

* io-uring: Skip the `shutdown(2)` call when closing a connection that the
  peer reset or that timed out, the socket is closed already

* io-uring: Close the descriptor of a stream registered in the fixed file
  table without a completion; saves a completion per connection

* io-uring: Register a stream socket in the fixed file table on its 16th
  receive instead of at start, short connections skip the `io_uring_register`
  call and the extra `Close` of the slot

* io-uring: Require Linux 6.1+, detected by the ring setup flags, features and
  opcodes; without `neon-uring`, older kernels use the polling driver. Remove
  the fallbacks for older kernels, listeners always use a multishot accept.
  Deprecate `ReactorApi::is_new()`, it is always `true`

* Add `Listener::poll_accept_stream()`, which returns an accepted connection
  without its peer address; the io-uring listener calls `getpeername` only
  when the address is requested

## [4.13.0] - 2026-11-24

* io-uring: Register stream sockets in the ring's fixed file table, so reads
  and writes skip the per-operation descriptor lookup. The default table size
  is 16384, capped by the open file limit; set `NTEX_URING_FIXED_FILES` to
  change it, or to `0` to disable it

## [4.12.5] - 2026-11-23

* io-uring: `Handle::write` submits the send directly, instead of waking the
  connection io task to submit it

## [4.12.4] - 2026-11-22

* io-uring: Post deferred completions when the submission queue is flushed
  during a busy turn, instead of collecting them until the loop waits for events

## [4.12.3] - 2026-11-17

* io-uring: Fix use-after-free when a task or an io handler panics, the reactor
  now cancels in-flight operations before releasing their buffers

* iocp: Fix aliasing of the write operation and a duplicate send when a write is
  requested while the previous send completes

## [4.12.2] - 2026-11-16

* io-uring: Shut down sockets with `shutdown(2)` instead of the io-uring
  `Shutdown` op, which always runs on an io-wq thread

* io-uring: Leave sockets in their existing blocking mode, saving the `fcntl`
  calls per connection

* io-uring: Skip draining the receive queue on shutdown once a receive returned
  eof or an error

* `from_tcp_stream()` no longer enables `TCP_NODELAY`; callers set socket
  options before converting the stream

* io-uring: Reduce the ring size from 2048 submission and 4096 completion
  entries to 256 and 512

* io-uring: Accept connections with a multishot accept on Linux 6.0+, a
  listener queues up to 32 accepted connections

* io-uring: Set up the ring without `IORING_SETUP_TASKRUN_FLAG`, deferred
  completions are processed when the loop waits for events or tasks remain
  ready

## [4.12.1] - 2026-11-15

* polling: Read sockets with `recv` instead of `read`

## [4.12.0] - 2026-11-13

* Native reactors wait for the next runtime timer batch instead of a timer
  driver task

* io-uring: Require Linux 5.11+ (`IORING_FEAT_EXT_ARG`)

## [4.11.0] - 2026-11-12

* Add `tcp_listener()` and `Listener` for accepting TCP connections on the native polling and io-uring reactors

* Add `is_tcp_listener_supported()` and `Listener::poll_accept()`

## [4.10.3] - 2026-11-12

* polling: Rearm a pending connect with a modify instead of re-adding its
  registered socket, which failed the connect on epoll

## [4.10.2] - 2026-11-12

* polling: Read up to 512 events per poll and run ready tasks after every 8
  dispatched events

* polling: Ignore events queued for a released stream or connect when its slot
  is reused, `ReactorApi` ids are `u64` with the low 48 bits available

## [4.10.1] - 2026-11-12

* io-uring: Remove unused `ReactorApi::cancel_all_sync()`

* polling: Close an aborted stream without querying `SO_LINGER`

* polling: Hand a finished connect's registration over to the stream with one
  interest update instead of a delete and an add

* Read the shutdown drain with `MSG_DONTWAIT` on Unix instead of switching the
  socket to non-blocking mode

## [4.10.0] - 2026-11-11

* tokio: Read through tokio's `try_read_buf` instead of exposing the read
  buffer's uninitialized spare capacity as `&mut [u8]`

* polling: Handle up to 16 events per poll instead of 2048, so tasks write
  while socket state is still cached (~20% faster HTTP/1 under many connections)

* io-uring: Run tasks after every 16 completions instead of after the whole
  completion queue, submissions still share one `io_uring_enter` (~15% faster
  HTTP/1 under many connections)

* io-uring: Flush a full submission queue without ending the runtime turn, and do
  not block when completions arrived during the turn on kernels without deferred
  task running

## [4.9.0] - 2026-11-09

* compio: The read task no longer submits a read while reads are paused, for
  example after eof. Such a read held buffered input, so a stream truncated
  mid-frame was reported as a clean `PeerGone(None)` instead of `UnexpectedEof`

* connect: `Connect` owns a single pre-resolved address list, seeded from
  `Address::addr()` by `Connect::new()`. `set_addr`/`set_addrs` overrides now
  take precedence in `addrs()`/`take_addrs()` as they already did when
  connecting, and `take_addrs()` empties the list for `SocketAddr` requests too

* connect: Add `Connect::clear_addrs()`, `set_addr(None)` keeps the current addresses

* connect: `Connect::new(SocketAddr)` reports the address port from `port()`

## [4.8.1] - 2026-11-07

* io-uring: take send buffer and connect address pointers after the operation is stored,
  so moving it no longer invalidates pointers passed to the kernel

* io-uring: `ReactorApi::submit` is `unsafe`, entries refer to memory the kernel uses
  until the request completes

* io-uring: `submit` callbacks must not submit or cancel requests, debug builds panic
  if they do

* io-uring: completions that arrive after a stream is closed no longer reach a new
  stream that reuses its slot

* io-uring: on shutdown, wait up to 1s for canceled operations to complete before
  releasing their buffers and sockets, leak them if they do not complete. Handlers
  are released when the driver fails too

* io-uring: a `PeerAddr` query from a filter that processes received data returns `None`
  instead of panicking, and a panic while the stream storage is in use aborts the process
  instead of releasing buffers of in-flight operations

* iocp: a `PeerAddr` query from a filter that processes output returns `None` instead of
  panicking, and a panic while the stream storage is in use aborts the process instead of
  releasing `OVERLAPPED`s and buffers of in-flight operations

* iocp: on runtime shutdown, wait up to 1s for cancelled operations to complete and free
  their memory, only operations that do not complete in time are leaked

## [4.8.0] - 2026-11-06

* `tokio` feature enables `ntex-io/tokio`, the tokio `AsyncRead` and `AsyncWrite` implementations
  of `Io` and `IoBoxed`

* Deprecate `TokioIoBoxed` in favor of the `ntex-io` implementations, it delegates to them.
  Writes now wait while write backpressure is active, and `poll_flush` waits for a full flush

## [4.7.0] - 2026-10-17

* compio: abort the process if dropping the runtime panics after the event loop panicked

## [4.6.0] - 2026-10-21

* Add `tracker` feature, enables `ntex-io/tracker`. io-uring charges a received ring page to
  the connection's read buffer tracker

* iocp: co-allocate each stream's read and write operations, removing one heap
  allocation per connection while preserving their completion lifetimes

* iocp: allocate the operations of a stream read through socket state
  notifications without the unused read `OVERLAPPED`, 40 bytes less per
  connection

* iocp: reject handler registration during construction or dispatch with an
  explicit panic instead of losing registrations

* iocp: cancel abandoned connection attempts promptly while retaining operation
  memory until Windows delivers the completion

* **Breaking:** make IOCP `Handler`, `ReactorApi`, `Overlapped` and
  `Reactor::register()` crate-private; `Reactor` remains public

* iocp: queued blocking closes continue when shutdown is cancelled or the
  runtime stops, without losing their sockets

* iocp: keep operation-state borrows disjoint from kernel-owned `OVERLAPPED`
  memory during submission, cancellation and completion

* iocp: wait for input with socket state notifications (`ProcessSocketNotifications`)
  instead of a zero-byte `WSARecv` per read, saves a recv post and its completion per
  read. Windows builds before 20348 (Windows 10, Server 2019), blocking sockets and
  sockets that fail to register keep using zero-byte recvs

* io-uring: protect the notifier read buffer during errors and unwinding;
  retain only the counter allocation if cancellation cannot establish its safety

* compio: drive the runtime loop from ntex to track runtime busy time

* polling, tokio: write a single page without building the `writev` slice array

* polling, io-uring: dropping a pending connect future cancels the connect and closes
  its socket, instead of keeping it until the connect completes

* polling: keep read interest armed while reads are paused, it is disarmed by the next
  readable event. A resume before new data needs neither an interest update nor a
  speculative read

## [4.5.0] - 2026-10-12

* polling, tokio: keep writing within one write cycle until the socket stops
  accepting data or 256 KB is written, instead of a single 64 KB `writev`

* polling: keep reading while reads fill the read buffer, up to 256 KB or
  read backpressure, instead of waiting for the next poll cycle

* polling: connection teardown does not reset poll interest before detaching the socket,
  saves an `epoll_ctl` per connection

* polling: new connections are registered with read interest armed, saves an `epoll_ctl`
  and a speculative read per connection

* polling, tokio: write directly from the write buffer pages instead of
  taking them out and returning the unwritten ones

* polling, tokio: raise `writev` limits to 32 buffers and 256 KB

* io-uring: register the ring fd to skip the fd lookup on every `io_uring_enter`

* io-uring: rings are created with `IORING_SETUP_NO_SQARRAY` on Linux 6.6+

* io-uring: the remote notifier is a re-armed eventfd read instead of a multishot poll,
  a notification does not need a `read()` syscall

* io-uring: receives that wait for input select 4 KB read pages from a per-reactor provided
  buffer ring, idle connections do not hold read buffers. Received pages are passed to the
  connection without a copy

* io-uring: `ReactorApi::submit()` takes a closure that initializes the submission entry
  in place, `submit_inline()` is removed. Requires ntex-io-uring 1.0

* iocp: pausing reads leaves the zero-byte recv in flight instead of cancelling it, saves a
  `CancelIoEx` and a completion per pause

* iocp: keep unsent output in a `BytePages` instead of a fixed array of 32
  pages, send up to 256 KB at once, and send the rest of a partial send
  before newer output

* iocp: store stream items inline in the slab and keep the peer address as
  a `SocketAddr`, saving an allocation and ~100 bytes per connection

* iocp: close sockets on the reactor thread instead of the blocking pool,
  only a close that waits for an application-set linger timeout is moved
  there

* iocp: check that the socket provider returns IFS handles once per address
  family instead of for every accepted or connected stream

* polling: close sockets on the reactor thread instead of the blocking pool,
  only a close that waits for an application-set linger timeout is moved
  there

## [4.4.0] - 2026-10-08

* polling: drain deferred socket cleanup before waiting, even when no new
  stream events arrive

* Disable Nagle (`TCP_NODELAY`) on connected tcp streams for the polling, io-uring,
  iocp and compio backends, as on accepted streams

## [4.3.0] - 2026-10-07

* Update to ntex-io 4.3 config api, iocp read buffers use the adaptive read page size

## [4.2.1] - 2026-10-05

* `Address::port()` for `urly::Url` uses the urly default ports, `ftp` gets port 21

## [4.2.0] - 2026-10-04

* Implement `Address` for `urly::Url`, remove `Address` impl for `http::Uri` and
  `ntex-http` dependency

* iocp: send up to 32 buffers per `WSASend`, was 16

## [4.1.0] - 2026-10-01

* polling: use level-triggered interest where supported and change it only
  when it differs, instead of re-arming oneshot interest after every event

* polling: queue interest changes and apply them with the next wait, avoids a
  syscall per change on kqueue

* polling: detach the stream on `EPOLLHUP`/`EPOLLERR`

* polling: use the `ntex-polling` fork of `polling`

* polling: wake the reactor with a `Notifier`, the poller is no longer shared
  between threads

* io-uring: publish consumed completions before waiting, the kernel counted
  them as pending and the wait returned immediately, doubling loop iterations

* Do not notify the driver for tasks woken while handling driver events,
  avoids a wakeup syscall and an extra loop iteration per woken task

* io-uring: push operations without synchronizing the submission queue for
  every operation

* io-uring: fix stalled I/O while tasks keep the runtime busy, deferred
  completions were not posted until the runtime became idle; skip the submit
  syscall when there is nothing to submit

* io-uring: fix stalled I/O while tasks keep the runtime busy, deferred
  completions were not posted until the runtime became idle; skip the submit
  syscall when there is nothing to submit

* io-uring: fix lost submissions when queued operations wrap around the end of
  the pending queue storage, the wrapped part was dropped without being
  submitted

* Remove the `neon-iocp` feature, it had no effect, Windows always uses IOCP

* IOCP: support unix domain socket connect, `ConnectEx` requires a bound socket
  and only IP sockets were bound, so `unix_connect` failed with
  "Unsupported address domain"

* compio: map Win32 network errors of connect, read and write on Windows to
  `WinSock` errors, a refused connect reported `ErrorKind::Uncategorized`

* IOCP: failed socket completions report `WinSock` errors, a refused `ConnectEx`
  returned `ERROR_CONNECTION_REFUSED` with `ErrorKind::Uncategorized` instead of
  `ConnectionRefused`, resets, aborts and unreachable errors were also uncategorized

* polling: shut the socket down inline instead of on the blocking pool; a
  deferred shutdown could run after the runtime stopped and the descriptor was
  closed and reused, shutting down an unrelated socket

* IOCP: querying `PeerAddr` after the runtime stopped returns `None` instead of
  panicking

* IOCP: derive the `OVERLAPPED` pointer handed to the kernel from the pointer
  owning the op, instead of a shared borrow of its first field

* IOCP: refuse sockets from non-IFS layered service providers (LSPs), which can
  post completions for synchronously completed operations and corrupt reused
  operation slots

* IOCP: close the sockets of connects still pending when the runtime stops, and
  keep their `OVERLAPPED` allocated since the kernel still completes into it

* The compio runtime start log reports the actual driver, it always reported `Poll`

* Fix stalled I/O in the compio backend when the `block_on` future woke another task
  whenever it was polled, e.g. while reading an h2 response body

* Fix panic on compio runtime shutdown when a dropped task spawned a new task
  from its destructor, e.g. an h2 stream sending RST_STREAM

* IOCP reads wait for input with a zero-byte recv and then read it in place,
  idle connections no longer hold a read buffer and input arriving while
  earlier input is unconsumed is appended without a second buffer

* Fix lost input in the compio backend, a read shorter than the unconsumed
  input already in the read buffer was dropped

* Do not report `NotConnected` from a graceful shutdown as a transport error, macOS
  fails `shutdown()` with `ENOTCONN` once the peer has closed the connection

* Fix aliasing violation in the IOCP backend when a write was issued while a
  recv completed immediately, the operations are now boxed separately

* Fix IOCP shutdown not cancelling an in-flight send while a recv was also
  pending, the send could start another one after the close had begun

* Fix compio graceful shutdown hanging past the shutdown timeout when the peer
  stops reading. The write task waited on the in-flight write and never polled
  the shutdown deadline; the write is now cancelled once the connection is
  terminated

* Fix IPv6 host handling in `Connect`: parse the port of `[v6]:port`, and
  resolve `[v6]`, `[v6]:port` and bare `v6` hosts (including `Uri` hosts)
  without DNS lookup

* Fix `Connect` display repeating the port of `host:port` hosts, IPv6 hosts are
  displayed in brackets

* Resolve IPv6 hosts with a numeric zone id (`fe80::1%3`) without DNS lookup

* Fix corrupted output in the polling backend when a write includes inline
  pages. The write vector pointed into each page before it was moved into
  place, so for a page stored inline it pointed at a reused local, and the
  last such page was sent in place of the others

* Fix corrupted output in the tokio backend when the write buffer holds
  inline pages. The write slice was taken before the page was moved into
  the pages array, so it pointed at the data's old location

* Resend with a plain send when an io-uring zero-copy send fails with
  `ENOMEM` or `ENOBUFS` and disable zero-copy for the connection. Pinned
  pages are charged against `RLIMIT_MEMLOCK`, shared by all connections,
  and exhausting it terminated the connection

* Disable io-uring zero-copy sends for a connection once the kernel reports
  that it copied the data anyway (loopback, veth, NICs without scatter-gather),
  using `IORING_SEND_ZC_REPORT_USAGE`; kernels without it fall back to plain
  zero-copy. Zero-copy is used only for sends of 16KiB or more

* Send a single heap backed page with an io-uring `SendOne` operation that
  stores the page itself, without allocating a boxed send buffer

* Gather up to 16 write pages into one io-uring send with `SendMsg` /
  `SendMsgZc`, up to 256KiB, or 128KiB for zero-copy. A send op per page
  took a ring round-trip for every page and limited write throughput.
  Send buffers are boxed, so the kernel no longer references pages stored
  in the operations slab, which moves its entries when it grows

* Fix reordered output after a partial io-uring zero-copy send. The next
  chunk was sent right away while the unsent remainder was only returned to
  the write buffer once the notification arrived, so it reached the peer
  after later data. The remainder is now returned before the next send; it
  shares the page's data, only `Vec` backed pages are copied, and the page
  itself stays with the kernel until the notification

* Fix a panic in the IOCP backend when a filter writes while processing
  input, as a TLS server answering a ClientHello does. A recv that completed
  immediately ran the read filters while the stream storage was taken, so a
  direct write of their output, once it reached the write buffer threshold,
  panicked and left the storage taken, breaking every stream on that thread

* Bound io-uring reads chained on `IORING_CQE_F_SOCK_NONEMPTY` by the read
  buffer's capacity. The chain grew the buffer while the peer kept sending
  and ignored read backpressure; it now stops once the buffer is full and
  releases it, so the high watermark applies

* Keep io-uring zero-copy sends alive until their notification arrives. A
  send that completed after its stream was closed, or was canceled, was
  released before the notification, which then panicked with `invalid key`
  and freed a buffer the kernel still referenced

* Bound the IOCP socket close by the connection's shutdown timeout. The
  close waits for cancelled operations to complete before closing the
  socket, and a cancellation that never completed left the socket open and
  `Io::shutdown()` pending forever. Once the timeout expires the socket is
  now closed with a reset and the close fails with `TimedOut`; the stream
  is released when the operations complete. No read or write is started
  once the close has begun

* Update the connect context of client sockets in the IOCP backend. Sockets
  connected with `ConnectEx` stayed partially connected, so `shutdown` failed
  with `WSAENOTCONN`: a graceful close skipped `closesocket`, leaking the
  socket and never sending a `FIN`, and a force close ended with a `FIN`
  instead of a reset

* Always close the socket in the IOCP backend, even if the graceful
  `shutdown` fails. The socket was released without `closesocket` on a
  failed `shutdown`, leaking it. The close that follows pending operations
  also reports its outcome only once the socket is closed, and with the
  error, instead of reporting success before closing it

* Close sockets that are still open when the runtime stops in the IOCP
  backend. They were never closed. A socket with an operation still in
  flight is closed, but its state is kept allocated, since the kernel
  completes the cancelled operation into it after the reactor has stopped

* Report the socket error on `EPOLLERR` in the polling backend. When no read or
  write surfaced it, a reset was reported as a clean close

* Treat peer half-close as read eof in the io-uring backend, as the polling
  backend does. `POLLRDHUP` terminated the connection, so a response to a
  peer that half-closed after its request was dropped and the peer saw a
  clean close. The disconnect poll is removed, disconnects are detected by
  reads and writes

* Reset read cancel state when a canceled `Recv` completes normally in the
  io-uring backend, the stale state disabled later read pauses

* Cancel in-flight operations of a stream before closing it in the io-uring
  backend. `Close` only removes the descriptor from the file table, pending
  operations kept the socket open, so a
  force-closed or dropped connection was neither reset nor closed until the
  peer went away

* Fix socket leak on runtime shutdown in the io-uring backend. Operations
  queued during the last turn are submitted and all in-flight operations are
  canceled before cleanup, then every socket still owned by the backend is
  closed, which also breaks the `IoContext` reference cycle

* Return the pages a failed write took to the write buffer in the polling and
  tokio backends, they were dropped and stayed counted as in-flight output

* Arm write interest from the out-of-band write path in the polling backend
  instead of leaving it to the write task, which retried the write only to
  have it block again

* Treat `EPOLLERR` as terminal in the polling backend, it is reported whether
  or not it was requested and re-arming on it makes no progress

* Fix polling reactor cleanup leaking sockets whose primary handle was dropped
  but whose secondary drop had not yet been processed

* Reset the connection on a force close instead of closing it gracefully, the
  receive queue drain and SHUT_RDWR turned a truncated response into a clean
  FIN that a peer could not tell apart from a complete one

* Drop poll interest before tearing a connection down in the polling backend,
  and drain its receive queue on the reactor thread instead of the blocking
  pool, the socket is still registered so the drain raced the reactor

* Read into the io context buffer in place in the tokio and polling backends,
  they read synchronously so they no longer need a detached buffer

* Discard the socket receive queue before closing a connection, closing a
  socket with unread input aborts it with an RST and loses the output that the
  graceful shutdown just drained. The io-uring backend leaves this to a recv
  that is already in flight rather than racing it

* Report the number of bytes written to the peer from every backend, so that
  output a completion based backend still owns is accounted for as outstanding

* Return output that did not reach the peer back to the write buffer in the
  io-uring backend, a partial send silently dropped the rest of the page

* Close both directions of the connection at the end of a graceful shutdown in
  the tokio and compio backends, previously they only shut down the write
  direction

* Fix compio backend hang, the io task could stop without reporting completion
  to the io context if the write buffer was empty

* Drop unreachable IoContext::shutdown() step from io task shutdown

* Support eager writes with the IOCP backend

* Update IoContext::take_read_buf()/release_read_buf() api usage

* Update IoContext::update_write_status() api usage

* Produce io::ErrorKind::WriteZero for backend impl

* Update compio to 0.19

## [4.0.1] - 2026-09-18

* Api docs improvements

## [4.0.0] - 2026-09-14

* Migrate to ntex-service 5

## [3.15.0] - 2026-08-09

* Do not unwind reactor panics, forward handling to arbiter

## [3.14.1] - 2026-08-06

* IOCP driver cleanups

## [3.14.0] - 2026-08-03

* Add windows IOCP driver (neon-iocp)

## [3.13.1] - 2026-07-17

* io-ring driver could use invalid BytePage pointer #932

## [3.13.0] - 2026-06-21

* Cleanup io-uring requests before drop

* polling (neon) driver: do not panic with "called `Option::unwrap()` on a `None`
  value" when a filter emits a large (>= write_buf_threshold) write burst during
  read processing; the reentrant write is now deferred until the streams slab is
  released instead of re-taking it

## [3.12.0] - 2026-05-15

* Update ntex-io

* Fix readiness checks in tokio support

## [3.11.0] - 2026-05-08

* Simplify tokio integration impl

* Optimize neon(polling) impl

## [3.10.0] - 2026-05-03

* Enable vectored writes for tokio,compio,neon runtime

## [3.9.1] - 2026-04-07

* Update tokio compat impl

## [3.9.0] - 2026-04-02

* Update to ntex-error 2.0

## [3.8.0] - 2026-03-08

* Use ntex_error::Error for connect service

## [3.7.0] - 2026-02-16

* SharedCfg is not Copy

## [3.6.3] - 2026-02-12

* Fix compio io shutdown

## [3.6.2] - 2026-02-09

* Fix windows compilation

## [3.6.0] - 2026-02-01

* Update compio to 0.18

## [3.5.2] - 2026-01-29

* Fix socket close process for polling driver

## [3.5.1] - 2026-01-08

* Remove changes queue checks for io-uring driver

## [3.5.0] - 2026-01-03

* Refactor io driver

* Move tokio impl from ntex-tokio

* Move compio impl from ntex-compio

## [3.4.1] - 2025-12-18

* Cleanup and improvements for polling driver

## [3.4.0] - 2025-12-17

* Upgrade to ntex-service v4

## [3.3.1] - 2025-12-16

* Refactor neon and neon-uring drivers

## [3.3.0] - 2025-12-15

* Drop all sockets on driver drop for neon driver

## [3.2.0] - 2025-12-08

* Enable unix_connect for compio on windows

## [3.1.0] - 2025-12-05

* Remove useless service Resolver

## [3.0.0-pre.3] - 2025-12-01

* Export missing types

## [3.0.0-pre.2] - 2025-11-30

* Do not swallow error from rt-polling/rt-uring drivers

## [3.0.0-pre.0] - 2025-11-27

* New io configuration subsystem

## [2.9.0] - 2025-11-12

* Update to compio 0.16

## [2.8.1] - 2025-09-24

* Omitimize neon polling driver

## [2.8.0] - 2025-08-15

* Fix io disconnect handling for io-uring driver

## [2.7.0] - 2025-07-09

* Add timeout support to connector

## [2.6.0] - 2025-06-25

* Upgrade to ntex-compio 0.4

## [2.5.28] - 2025-06-21

* Check for potential date race

## [2.5.27] - 2025-06-11

* Use new io-uring opcode api

## [2.5.26] - 2025-06-09

* Use optimized io-uring submission api

* Use optimized io-uring opcodes

## [2.5.25] - 2025-05-29

* Use inline api for iour

## [2.5.22] - 2025-05-27

* Check io-uring compat

## [2.5.21] - 2025-05-26

* Upgrade to ntex-compio 0.3

## [2.5.20] - 2025-05-19

* iour: Handle POLLRDHUP event

* iour: Do not use zc send for small buffers

## [2.5.19] - 2025-05-15

* Handle uring Close op operation

## [2.5.18] - 2025-05-14

* iour: Use opcode::SendZc for send op

## [2.5.13] - 2025-04-08

* Cleanup io-urign driver

## [2.5.12] - 2025-04-07

* Fix leak in poll driver

## [2.5.11] - 2025-04-05

* Various improvements for polling driver

## [2.5.10] - 2025-03-28

* Better closed sockets handling

## [2.5.9] - 2025-03-27

* Handle closed sockets

## [2.5.8] - 2025-03-25

* Update neon runtime

## [2.5.7] - 2025-03-21

* Simplify neon poll impl

## [2.5.6] - 2025-03-20

* Redesign neon poll support

## [2.5.5] - 2025-03-17

* Add check for required io-uring opcodes

* Handle io-uring cancelation

## [2.5.4] - 2025-03-15

* Close FD in various case for poll driver

## [2.5.3] - 2025-03-14

* Fix operation cancelation handling for poll driver

## [2.5.2] - 2025-03-14

* Fix operation cancelation handling for io-uring driver

## [2.5.1] - 2025-03-14

* Fix socket connect for io-uring driver

## [2.5.0] - 2025-03-12

* Add neon runtime support

* Drop glommio support

* Drop async-std support

## [2.4.0] - 2024-09-25

* Update to glommio v0.9

## [2.3.0] - 2024-09-24

* Update to compio v0.12

## [2.1.0] - 2024-08-29

* Add `compio` runtime support

## [2.0.0] - 2024-05-28

* Use async fn for Service::ready() and Service::shutdown()

## [1.0.2] - 2024-03-30

* Fix glommio compat feature #327

## [1.0.1] - 2024-03-29

* Add Connect::map_addr() helper method

* Add `Address` support for ByteString

## [1.0.0] - 2024-03-25

* Move to separate crate
