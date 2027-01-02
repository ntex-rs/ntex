# Changes

## [4.12.0] - 2027-01-01

* Add `IoContext::read_closed()` and `IoRef::is_read_closed()`. A transport can
  report that the peer closed its sending side while reads are paused

* Add `IoConfig::set_read_closed_timeout()`, 15 seconds by default. It limits how
  long a dispatcher waits for a service that is not ready after such a close

* Add `IoContext::is_active()` and `IoContext::is_read_closed()`

* Add `IoTest::watch_close()`

* Implement `Display` and `Error` for `RecvError`

* `FilterCtx::write_dst_size()` takes `&self`

* The tokio `AsyncWrite` implementations support vectored writes

* Input received before a graceful shutdown stays readable while the remaining
  output is written. Previously a late read could discard it, or a read error
  could report it as truncated

* A held `IoRef` no longer keeps an empty write page, 16 KiB by default, after
  its `Io` is dropped

* `IoConfig::set_write_timeout()` and `IoConfig::set_frame_read_rate()` accept
  any type that converts to `Seconds`

* Restarting a timer with a timeout one second shorter no longer expires up to a
  second late

* `CloseReason::PeerGone` is ignored after `Io::shutdown()`, like after
  `IoRef::close()`

* State is updated, and the caller's waker registered, before tasks are woken.
  Previously a waker that runs its task inline could lose input or a wake-up

* `Io::map_filter()` runs filter callbacks once. Previously they ran twice if
  output was queued for a filter, and could count the same bytes twice

* The last input gets to `Decoder::decode_eof()` if a waker that runs its task
  inline reads EOF during a decode attempt. Previously it could be lost

* `IoRef::with_buf()` and `FilterCtx::with_buffer()` pass `&FilterBuf` instead of
  `&mut FilterBuf`

* `IoRef::with_write_dst()` updates the `write_buffered` metric

* The `write_buffered` metric no longer counts discarded output if the transport
  fails during `IoRef::with_write_src()`

* Filter shutdown no longer buffers input without limit for a layer that is
  already done, for example WebSocket over TLS while the peer keeps sending
  instead of closing TLS

* Filter shutdown reads from the peer even if `Filter::poll_ready()` is pending.
  Previously TLS could not receive `close_notify` and shutdown timed out

* Add `IoRef::is_read_backpressure()` and `IoRef::is_write_backpressure()`.
  `is_rd_backpressure()` and `is_wr_backpressure()` are deprecated

## [4.11.1] - 2026-12-28

* Add `IoRef::write_outstanding()`

* Add `IoRef::write_total()` and `IoRef::is_write_blocked()`. They show whether a
  slow peer still reads queued output

* Add `IoTest::pair()`, `read_exact()`, `read_until()`, `closed()` and
  `consumed()`

* `IoTest` behaves more like a socket. `read()` reports a closed peer and read
  errors, an aborted connection fails with `ConnectionReset`, and dropping a
  clone no longer closes the endpoint

## [4.11.0] - 2026-12-25

* Add `IoRef::is_recv_ready()`

* `Io::send` and a full `Io::flush` return an error if the connection is
  terminated before all output is written. Previously they could report success
  for discarded output

* Waking all waiters when a connection ends takes linear time in the number of
  tags

* A filter can start a timer or write to another connection while it processes a
  scheduled write. Previously this could panic with `RefCell already borrowed`

* A filter or transport that panics during a write terminates its own
  connection. Previously other connections with scheduled writes could stop
  sending. With io-uring and IOCP the panic can still abort the process

* A connection closed with `IoRef::close()` or `IoRef::terminate()` and no close
  reason counts as `other`. Previously it counted as `peer_gone`

## [4.10.5] - 2026-12-18

* Fewer buffer borrows on the read, decode and write paths;
  `IoContext::poll_read_ready` skips the filter readiness check when no filter
  is installed

## [4.10.4] - 2026-12-15

* Fix a stalled read when a decoded item leaves complete input in the read
  buffer. A transport that holds the read buffer across a suspension, such as
  an io-uring direct receive, could take that input with it, so the next
  decode found nothing until more data or EOF arrived. Input left behind a
  decoded item, reported before a receive returned early for a timeout or
  write backpressure, or reported while resuming paused reads, now stays in
  place until the decoder sees it. #1279

* Releasing read backpressure through `IoRef::with_buf` or
  `IoRef::with_read_src` no longer clears read readiness, as documented. Input
  left in the read buffer stays reported, so a transport read that holds the
  buffer can no longer take it before the dispatcher decodes it.

* `Io::add_filter` now reports application input that the new filter produces
  from already buffered input to the dispatcher, and sends output the filter
  writes for that input without waiting for the next application write.

* A filter error during `Io::poll_flush`, `Io::flush` or `Io::send` now fails
  the filter chain and stops the connection, as it does when the write task
  sees the error. Previously the error was returned but the connection stayed
  active, and output the filter queued before failing, such as a TLS alert,
  was not scheduled for writing.

* `Io::add_filter` now releases read backpressure when the new filter shrinks
  already buffered input to the low watermark or below, for example a
  WebSocket transport over many small frames sent right after the upgrade.
  Previously reads stayed paused until the next decode, and a shutdown before
  it failed with "filter shutdown blocked by unread buffered data" instead of
  waiting for the peer. The buffered-input metric is updated too.

## [4.10.3] - 2026-12-14

* Raise the default write backpressure watermark from about 64 KiB to 256 KiB

## [4.10.2] - 2026-12-08

* Plain connections no longer allocate a separate base filter. Sealing a filter
  chain or converting it to `IoBoxed` reuses its existing storage.

* Plain connections no longer reserve space for filter-layer buffers. The
  first added layer allocates the extra buffer storage.

## [4.10.1] - 2026-12-04

* A driver can send the writes that connections schedule itself, instead of
  waking the write task: while a `DriverWrites` guard is alive (hidden API
  for runtime drivers), scheduled writes wait for `DriverWrites::flush`

* The I/O timer task sleeps until the first pending timer is due instead of
  waking every second, a long delay is slept in stages of seven eighths so the
  runtime timer's coarser granularity does not delay the expiry. A thread whose
  connections keep renewing their keep-alive timers is woken a few times per
  timeout instead of once a second

* The I/O timer task expires a timer that is already due when the task runs,
  such as one started in a runtime turn that blocked past its deadline, instead
  of sleeping until the next runtime timer tick

## [4.10.0] - 2026-11-30

* Add `IoRef::is_timer_expired()`, the expiry of the dispatcher timer is kept
  until the timer is restarted or stopped, so a dispatcher that ignored the
  timeout notification can tell that its timer handle is no longer armed

* `IoRef::decode()`, `IoRef::decode_item()` and `IoRef::decode_items()` do not
  call the codec while the read buffer is empty before eof, a receive that
  finds no input no longer takes a read buffer from the pool. A codec must
  return a frame while decoding the input that completes it

* `IoRef::encode()` returns the buffered size from the encoder on success and
  handles encoder errors out of line, the encoder result is no longer copied
  through the stack on every call

* Add `IoContext::read_budget()`, the input a transport can read before read
  back-pressure is enabled

* Add `Io::recv_batch()` and `IoRef::decode_items()`, which decode up to `max`
  buffered items into a `Vec` in one buffer access; pipelined protocols pay
  the per-receive cost once per batch instead of once per item

* Add `Io::poll_recv_decode_items()`, the batch form of
  `Io::poll_recv_decode()`; it and `IoRef::decode_items()` return
  `DecodedItems` with the item count and buffer progress for read timers

## [4.9.1] - 2026-11-26

* `IoRef::with_read_src()` and `IoRef::with_buf()` keep a read pause unless the
  access consumed buffered read data or released read back-pressure; before,
  any access, even one that only checks the buffer length, resumed reading

## [4.9.0] - 2026-11-25

* Add `Io::recv_item()`, which receives the next item with its end of stream
  and failures reported as `RecvError`. Its result is cheaper to return than
  that of `Io::recv()`, which helps per-item loops

## [4.8.3] - 2026-11-24

* Encoding into a connection that needs no write started and stays below the
  write back-pressure watermark updates the write state inline, without calling
  the full write state update

* Decoding from a connection without read back-pressure or a read pause
  updates the read state inline, without calling the full read state update

* `IoRef::encode` passes the item to the codec without copying it first, and
  encoding into a closed connection no longer replaces the stored I/O error
  with a copy that loses its payload

## [4.8.2] - 2026-11-24

* Connections without filters or filter callbacks skip filter processing, and
  write status updates read the buffered output sizes under one borrow

* The `read_buffers_held` and `read_buffer_capacity` metrics are updated with
  one atomic operation instead of two, and a snapshot reads them consistently

## [4.8.1] - 2026-11-22

* Encoding reads the buffered output size while the write buffer is still
  borrowed, instead of borrowing the buffers again afterwards

* Restarting a timer reuses the time elapsed since the timer clock base while
  the cached `now()` does not change, instead of recomputing it on every restart

## [4.8.0] - 2026-11-17

* Add hidden `IoRef::is_in_filter_callbacks()`, returns `true` while filter callbacks
  of the connection run

* `Io::set_config()` stores the new configuration itself instead of calling the
  removed `Cfg::replace()`, its behavior and safety contract are unchanged

## [4.7.3] - 2026-11-15

* Reduce write path overhead: compute buffered output once per encode and write status
  update, and keep the connection state touched on every I/O event in the same cache lines

## [4.7.2] - 2026-11-12

* Raise the default write backpressure watermark from about 16 KiB to 64 KiB

## [4.7.1] - 2026-11-09

* Document that `IoRef::encode()` and `Io::send()` silently drop the item and return `Ok`
  on a closing or closed connection

* Filter shutdown fails with an error naming the discarded byte count when a filter layer
  still retains unwritten output after its `shutdown()` completes, instead of silently
  dropping it; `FilterCtx::clear_write_buf()` now returns the number of discarded bytes

* `Io::poll_recv()` and `Io::poll_recv_decode()` report a clean peer EOF that leaves
  undecodable bytes as `RecvError::PeerGone(Some(UnexpectedEof))` instead of
  `PeerGone(None)`, matching `Io::recv()`

## [4.7.0] - 2026-11-06

* Add `tokio` feature, implements tokio `AsyncRead` and `AsyncWrite` for `Io<F>` and `IoBoxed`.
  Writes wait while write backpressure is active, `poll_flush` waits for a full flush

## [4.6.1] - 2026-11-01

* Add `QueryItem::into_inner()` to take ownership of the query result

## [4.6.0] - 2026-10-27

* Store owned runtime-local wake handles in tagged I/O waiters, reusable wake
  buffers, and the persistent write task without growing their storage.

## [4.5.0] - 2026-10-21

* Add `tracker` feature and `IoConfig::set_buf_tracker()`, memory attribution
  of read buffers to a `BytesTracker`, per connection or shared by a configuration

* Add `IoRef::buf_tracker()` and `IoContext::buf_tracker()`, the tracker charged
  with the read buffers of a connection, a per-connection tracker is created on first use.
  `Io::set_config()` moves the read buffers held by the connection to the new tracker

* Enable write backpressure when deferred filter processing grows the output past the
  high watermark, for example a filter that expands its input

* Add `IoMetrics`, per-thread I/O statistics of an I/O configuration: read and write
  backpressure counts, active connections and connection-time under backpressure, bytes
  held in read and write buffers. A configuration has its own metrics in the thread's
  `IoMetricsGroup` if enabled with `IoConfig::set_metrics()` or registered with
  `IoMetricsGroup::register()`, other connections report to `IoMetricsGroup::other()`.
  `IoConfig::metrics()` returns the metrics a configuration reports to, connections move to
  the new configuration's metrics on `Io::set_config()`. `IoMetricsGroup::snapshot()`
  returns one `IoConfigMetrics` per configuration with its own metrics

* Add `CloseReason`, `IoRef::set_close_reason()` and `IoRef::close_reason()`, the first
  reported reason is kept. `IoMetricsSnapshot::closed` counts closed connections by reason,
  `CloseReason::Custom1` to `Custom8` are counted in `CloseStats::custom` for application
  metrics

* Add `IoMetricsSnapshot::read_buffers_held` and `read_buffer_capacity`, connections that
  keep a read buffer allocated for unconsumed input and the memory those buffers keep, a
  whole page for a pooled buffer. Read buffer gauges are cleared once the `Io` is dropped,
  not when the connection state is released

* Add `IoMetricsSnapshot::bytes_read` and `bytes_written`, and the eager write counters
  `eager_writes`, `eager_writes_partial` and `scheduled_writes`

* The I/O timer clock starts at `ntex_util::time::now()`, `TimerHandle::remains()`
  could report an extra second when the clock started in the middle of a runtime turn

* The write task pauses while a filter holds output back, for example application data
  during a TLS handshake, it spun with empty writes before. New output or processed input
  resumes it, in the transport shutdown phase it waits for the shutdown deadline

* `Io::seal()`, `Io::boxed()`, `Io::add_filter()` and `Io::map_filter()` move the connection
  state without allocating a placeholder state, `Io::boxed()` no longer seals twice

* Free output that can no longer be delivered when the transport reports the connection
  stopped or the connection is force-closed, it was kept until `Io` was dropped. Buffered
  input stays readable

* Wakes and waiter registrations made from filter callbacks or wakers are no longer lost,
  and filter callbacks that drop the `Io` no longer keep the connection state alive

* A cancelled full flush no longer suppresses the wake of a later partial flush once
  output drops below the write backpressure threshold

* Breaking: `Filter::poll_ready()` replaces `Filter::poll_read_ready()` and
  `Filter::poll_write_ready()`, the transport read task polls it. A chain that is not ready
  pauses transport reads, transport writes are not paused, eager and scheduled writes could
  bypass the write readiness before. Input and output the chain holds are processed again
  once it is ready, an error ends the connection like any filter error

* A filter error no longer terminates the connection. The chain gets one last write pass,
  then it is not called again and filter shutdown is skipped: output that reached the
  transport, for example a TLS alert, is delivered within the shutdown deadline, it was
  written only as far as the current write went. Application output the chain had not
  encoded is discarded, `Io::shutdown()` reports the filter error

* Breaking: `IoRef::is_filter_paused()` replaces `IoRef::is_read_filter_paused()` and
  `IoRef::is_write_filter_paused()`

* Resuming paused reads and entering the transport shutdown phase update the connection
  state before waking the I/O tasks, a waker that polled the read task inline saw the stale
  pause and the read task stalled

* A panic in `IoStream::start()` no longer leaks the connection state, `Io::new()` owns the
  state before the stream starts

* A transport query that stops the connection no longer reinstalls the transport handle,
  which kept the connection state alive

## [4.4.0] - 2026-10-12

* Add `IoContext::read_buf_size()`, the size of the input the buffer from `take_read_buf()`
  already holds

* Scheduled writes run on a persistent per-thread task, was a task spawned per batch

## [4.3.0] - 2026-10-07

* Read buffers are ntex-bytes pages, empty buffers return to the ntex-bytes page cache shared
  with write pages

* Adaptive read page size: each connection starts at the min read page size, grows to fit read
  batches and shrinks after several small ones, up to the max, `Size4..Size64` by default.
  Read backpressure does not depend on it.

* The default read backpressure watermark is the `Size32` capacity, was `Size16`

* Add `IoConfig::set_read_size(min, max)`, `IoConfig::read_size_min()`,
  `IoConfig::read_size_max()`, `IoConfig::set_read_backpressure()`,
  `IoConfig::read_backpressure()` and `IoConfig::write_backpressure()`

* Breaking: Remove `IoConfig::set_read_buf()`, use `IoConfig::set_read_size()` and
  `IoConfig::set_read_backpressure()`

* Breaking: Rename `IoConfig::set_write_buf()` to `IoConfig::set_write_backpressure()`

* Breaking: Remove `IoConfig::write_buf()`, use `IoConfig::write_backpressure()`

* Breaking: Rename `IoConfig::write_page_size()` to `IoConfig::write_size()` and
  `IoConfig::set_write_page_size()` to `IoConfig::set_write_size()`

* Breaking: Remove `BufConfig` and `IoConfig::read_buf()`

* Breaking: Remove `cfg::set_read_buf_cache_limit()` and `cfg::read_buf_cache_limit()`, use
  `ntex_bytes::set_page_cache_size()`

* Frames split from a read buffer return its page to the cache once the last one is dropped

* Breaking: Remove `IoRef::resize_read_buf()` and `IoContext::resize_read_buf()`, use
  `BytesMut::reserve_more()`, read buffers grow once less than `BytePageSize::low()` of their
  page size remains

## [4.2.1] - 2026-10-05

* Add `IoRef::is_write_filter_paused()`, transport writes stay paused while the filter chain is
  not ready for them although the io state allows writes, the dispatcher is notified when the
  pause starts and ends

* Add `IoRef::is_read_filter_paused()`, transport reads stay paused while the filter chain is
  not ready for them although the io state allows reads, the dispatcher is notified when the
  pause starts and ends

## [4.2.0] - 2026-10-04

* `Io::take()` is unsafe, the filter and `IoRef` borrowed from the `Io` were freed with
  the returned `Io`

* Dropping an `Io` while its filter chain is in use panics, the connection is closed and
  the filter is leaked; previously the filter was freed while in use

* Filter chain buffers are stored inline, a connection without a filter layer no longer
  allocates a buffer list, write buffers are accessed without moving them out

* Add `IoRef::read_dst_size()`, returns the read destination size without changing the read
  state

* `Io::poll_recv_decode()` reports a dispatcher timeout and write back-pressure before
  decoding, the decode result was dropped with the error. Neither is reported once the
  connection is closing, buffered input is decoded before `PeerGone`

## [4.1.0] - 2026-10-01

* The read buffer cache checks only the most recently released buffer instead of
  scanning the whole cache for one that fits

* `Io::send()`, `Io::flush()` and `IoRef::write_ready()` are bounded by
  `IoConfig::write_timeout()` and fail with `TimedOut` when it expires

* `Io::recv()` returns a dispatcher timeout that fires while it waits for write
  back-pressure to be released

* Reading pauses while output a filter produced during read processing, for example
  WebSocket pong replies, keeps the write buffer at the high watermark, until it drains
  to half of it or the dispatcher asks for more input with `read_more()` or `read_notify()`,
  output a filter holds back, for example application data during a TLS renegotiation,
  does not count

* Add `Waiter`, `IoRef::waiter()` and `IoRef::wake()`, tasks wait on a tag of
  the I/O stream until it is woken, waiters complete once the stream is closed

* Disconnect and write back-pressure waiters are stored in a tagged slab based waker list,
  a dropped disconnect waiter releases its registration

* Remove `OnDisconnect`, `IoRef::on_disconnect()` returns `Waiter<'static>`

* Add `IoRef::write_ready()`, waits until write back-pressure is released, any number of
  producers can wait, the write task wakes them without the dispatcher

* Fix busy loop during graceful shutdown, a pending read woke the read task
  while filters were shutting down, until the shutdown deadline

* The I/O timer caches only timer sets for up to 512 streams, a set grown by a burst of timers
  is dropped instead of retaining its capacity

* The I/O timer ticker resets one sleep timer for every tick instead of creating a new one

* Growing a read buffer beyond the high watermark compacts a unique buffer in place or
  reallocates it, before it always allocated a new buffer and copied the data

* A filter added over a sealed `Io` is stored typed, so `Io::filter()` and `Io::map_filter()`
  on it no longer panic with "Filter is sealed", e.g. a TLS handshake over `IoBoxed`

* `Io<Sealed>::map_filter()` no longer panics with "Filter is sealed"

* A panic in the `Io::map_filter()` closure closes the connection, before it stayed open
  without a filter until the peer went away

* The `dyn Filter` pointer of a typed filter is derived from the raw box pointer, the reference
  it was taken from before is invalidated by `Box::into_raw` under Stacked Borrows

* `IoContext` is `#[repr(transparent)]`, making the internal `&IoRef` to `&IoContext` cast sound

* `Io::add_filter` no longer creates a `&mut IoState` that overlaps other accesses

* The filter stack reserves room for two filter layers up front, installing a filter no longer
  reallocates the stack

* Read buffers larger than `high` grow by doubling their capacity, by at most 1 MiB at once,
  instead of in steps of `high`, so buffering a large frame no longer copies it once per step

* The read buffer cache no longer keeps buffers that share their allocation with split off
  data, it neither pins whole allocations for decoded frames nor hands out small leftovers

* The innermost buffer of the filter stack allocates its write pages on demand,
  a connection no longer allocates a write buffer it never uses

* Fix `Io::poll_shutdown()` waking the transport tasks on every poll, which kept the compio
  runtime from polling for I/O completions and stalled the shutdown until its timeout

* Fix dispatcher timers expiring a second late and drifting, the timer ticks
  at whole seconds of the clock; a `t` seconds timer expires after at least `t`
  and less than `t + 1` seconds, or after `t` seconds if no other timers are
  pending

* `TimerHandle::remains()` rounds the remaining time up

* Read buffers are cached in one per-thread cache shared by all configurations
  and bounded by the capacity it holds, 1 MiB by default, see
  `cfg::set_read_buf_cache_limit()`. The least recently released buffers are
  freed first

* Breaking: `IoConfig::set_read_buf()` no longer takes a cache size

* Size the read buffer through `BufConfig::resize_min()` when a read completes
  while earlier input is still unconsumed, so the merged buffer stays cacheable

* Release buffered input and output when `Io` is dropped, instead of keeping it
  until the transport and every `IoRef` let go of the connection state

* `BufConfig::resize()` and `resize_min()` move buffered data into a cached
  buffer of capacity `high` when it fits, instead of allocating a larger buffer
  that could not be cached again

* Fix output written by a filter that fails on read during shutdown being lost when the filter
  is stacked over another filter

* Fix output written by a pending filter shutdown not reaching the transport when the filter
  is stacked over another filter

* Fix a filter shutdown waiting for peer input not being polled again after that input is read

* Rename `IoStatusUpdate::KeepAlive` to `IoStatusUpdate::Timeout`, it reports any
  dispatcher timer expiration

* Keep the I/O manager in a thread local instead of the arbiter storage, it is
  reset when the arbiter shuts down

* Fix filter shutdown waiting for the shutdown timeout when the input it
  needs, such as the peer's TLS close_notify, arrived during the shutdown.
  Reads in the filter shutdown phase now re-poll the shutdown

* Decode with `Decoder::decode_eof()` once the transport reached eof

* Add IoContext::shutdown_timeout() so io backends can bound their own
  socket close by the connection's shutdown timeout

* Add IoConfig::set_write_timeout() for bounding how long write
  backpressure may stay enabled

* IoConfig::set_shutdown_timeout() panics on a zero timeout. A zero timeout
  used to disable the deadline, which let a peer that never reads hold the
  connection open forever during a graceful shutdown

* Read back-pressure blocks filter shutdown even after the dispatcher has
  taken the buffered input. Readiness used to ask for reads that would pause,
  so readiness based transports never re-armed read interest and the shutdown
  waited for the shutdown timeout

* Drop the filter callbacks together with the Io. Callbacks that held an
  IoRef used to keep the connection state alive through a reference cycle

* IoRef::register_filter_callbacks() discards the callbacks once the
  connection is closed or its Io has been dropped

* Add IoRef::is_active(), which reports that the connection is still in its
  active state. It becomes false as soon as any kind of close starts, whether
  it was closed locally, force-terminated, or the transport reported the peer
  as gone

* IoRef::is_closed() now reports that closing has finished and the backend
  released the underlying socket. It used to become true part way through a
  close, so callers that want that meaning should use !IoRef::is_active()

* Readiness::Terminate is reported only for an explicit IoRef::terminate().
  A transport failure, a filter failure or an expired shutdown deadline used
  to abort the connection as well, a graceful close that was already draining
  was turned into a reset. They now report Readiness::Close

* Dropping an Io terminates the connection when output it accepted has not
  reached the transport, a service that returned without shutting down
  discarded whatever it had encoded yet the peer saw a clean end of stream.
  Once everything has been flushed the connection is still closed gracefully,
  so a service that finished its work ends with a normal FIN

* Fix NullFilter reporting Readiness::Terminate unconditionally, which aborted
  every dropped Io regardless of the io state and made a peer see a reset
  where it should have seen a clean end of stream

* Add Readiness::Terminate, reported when a connection is force-closed through
  IoRef::terminate() or aborted by an error. Readiness::Close now means a
  graceful close only, so a transport can tell the two apart

* Wake the write task when the write buffer drains during the transport
  shutdown phase, only poll_write_ready() can report that the phase is over so
  a backend that drives reads and writes from separate tasks could stall until
  the shutdown timeout elapsed

* Io::recv() reports a truncated stream as UnexpectedEof instead of Ok(None),
  a peer that closed its write half while the codec still held a partial item
  is no longer indistinguishable from a clean end of stream. Input left over
  after a locally started shutdown is not treated as truncation

* Add IoContext::with_read_buf(), it hands the read buffer to the transport in
  place instead of handing out a detached buffer that has to be appended back,
  so a readiness based backend no longer pays a buffer swap and a copy for
  every read
* Pause the read side during the transport shutdown phase, the filters are done
  by then so no further input can be used. The receive queue is discarded by the
  transport itself, just before it closes the connection
* Apply read back-pressure during the filter shutdown phase, Io::poll_shutdown()
  cleared the back-pressure flag on every poll, so a peer that kept sending
  could grow the read buffer without bound and the blocked shutdown detection
  could never fire. Only the read pause is cleared now
* Rename IoConfig::disconnect_timeout()/set_disconnect_timeout() to
  shutdown_timeout()/set_shutdown_timeout(), it bounds the graceful shutdown
  process rather than an abrupt disconnect
* Remove Handle::notify(), FilterCtx::notify() and IoContext::notify(), nothing
  triggered that path, read readiness is derived from connection flags and every
  transition that changes it already wakes the read task
* Account for output owned by the transport in the total write buffer size, a
  completion based backend takes pages out of the write buffer and keeps them
  until the operation completes. Those bytes now count towards flush
  completion, write back-pressure and the shutdown drain, previously a full
  flush could report success and back-pressure could be released while output
  had not reached the peer yet
* IoContext::update_write_status() takes the number of bytes written to the
  peer, so that a backend holding write pages can report their progress
* Drain buffered output during graceful shutdown instead of discarding it, the
  transport shutdown phase now writes out whatever the filters produced before
  closing the connection
* Bound both graceful shutdown phases with a single shutdown timeout,
  previously the transport shutdown phase was unbounded
* Do not terminate the connection when a read fails while filters are shutting
  down, the transport shutdown phase still drains buffered output
* Replace Readiness::Shutdown and Readiness::Terminate with a single
  Readiness::Close, io backends handled both identically. It requires closing
  both directions of the connection; buffered output is drained before it is
  reported for a graceful shutdown
* Release read back-pressure and any read pause when IoRef::with_read_src() or
  IoRef::with_buf() drain the application read destination, previously the
  connection could stall permanently
* Remove FilterCtx::new_read_bytes(), it had no consumers
* Remove Io::pause(), the pause it installed could be silently cancelled
* IoContext::update_write_status() takes io::Result<()> instead of io::Result<bool>
* Release the transport handle when a direct write or notify callback terminates the connection
* Io::poll_shutdown() no longer discards the read-ready flag
* Io::poll_status_update() releases write back-pressure without reporting another
  WriteBackpressure update, matching Io::poll_flush()
* Add IoRef::is_rd_backpressure(), the read counterpart of is_wr_backpressure()
* Report a clean read EOF to the filter chain exactly once
* Complete filter shutdown after a clean peer EOF instead of waiting for the disconnect
  timeout, no further input can arrive
* Rename Io::read() to Io::read_exact(), it fills the whole buffer
* Do not discard buffered output when filter shutdown cannot complete, wait for the write
  buffer to drain (bounded by the disconnect timeout) before closing the transport
* Rename buffer accessors to name their side of the chain:
  IoRef::with_read_buf() to with_read_dst(),
      with_write_buf() to with_write_src(),
      with_read_src_buf() to with_read_src(),
      with_write_dst_buf() to with_write_dst(),
  IoContext::with_write_buf() to with_write_dst()
* Remove IoContext::shutdown(), it is unreachable in every transport impl
* Rename IoContext::get_read_buf() to take_read_buf() and
  IoContext::update_read_status() to release_read_buf(), the pair moves the read
  buffer out of the io state and back, the old names did not say so
* Fix api consistency for IoContext::release_read_buf()
* Fix peer EOF force-terminates instead of gracefully closing
* Io::shutdown().await waits until physical transport shutdown
* Added distinct IO_TERMINATING state for force-close and transport failures
* Zero disconnect timeout disables the forced filter-shutdown deadline
* Stopped timer clears any pending timeout notification
* Filter shutdown timeout returns io::ErrorKind::TimedOut
* Disconnect waiters resolve only after the backend closes connection
* Backpressure remains active until the buffer reaches half of the high watermark
* Fix read_notify() can wait forever after EOF with buffered data
* Fix, recalculate buf size after shortcut write

## [4.0.1] - 2026-09-18

* Api docs improvements

## [4.0.0] - 2026-09-14

* Migrate to ntex-service 5

## [3.13.1] - 2026-06-21

* Handle disconnect during Io::read() call

## [3.13.0] - 2026-06-18

* Refactor io callbacks management and add filter callbacks

## [3.12.4] - 2026-06-16

* Add IoRef::with_write_dst_buf() helper method

## [3.12.3] - 2026-06-15

* Do not abort the write-buffer flush during graceful shutdown when filter shutdown has completed but read backpressure is active; this dropped a buffered response tail

## [3.12.2] - 2026-05-22

* Do not use invalid io while adding new filter

## [3.12.0] - 2026-05-15

* Simplify filter api

* Optimize direct write call

* Correct handling filter writes

## [3.11.4] - 2026-05-13

* Fix read status updates api

## [3.11.3] - 2026-05-12

* Do not allow writing to I/O while shutting down filters

## [3.11.2] - 2026-05-11

* Fix bufffers order after .add_filter() call

## [3.11.1] - 2026-05-11

* Fix reading for testing io

## [3.11.0] - 2026-05-08

* Send bytes for all Io in one task

* Refactor timers management

## [3.10.2] - 2026-05-07

* Cleanup read readiness process

* Fix .poll_status_update() registration

## [3.10.1] - 2026-05-05

* Rename IoRef::write() to IoRef::send_buf()

## [3.10.0] - 2026-05-04

* Add support for vectored writes

* Add support for out-of-order writes during data encoding

* Delay processing of write buffer until write task pick work

## [3.9.2] - 2026-04-07

* Fix shutdown handling, could dead lock in edge cases

## [3.9.1] - 2026-03-08

* Resize buffer in blocks

## [3.9.0] - 2026-02-16

* SharedCfg is not Copy

## [3.8.0] - 2026-02-03

* Refactor Io filter management

## [3.7.0] - 2026-01-31

* Fix BufferCfg::resize_min()

* Drop Dispatcher

## [3.6.0] - 2026-01-29

* Deprecated Dispatcher

## [3.5.0] - 2026-01-21

* Set IoConfig ref lifetime

## [3.4.0] - 2026-01-17

* Updates ntex-codec and ntex-bytes usage

## [3.3.2] - 2026-01-08

* Add FilterCtx::io()

## [3.3.1] - 2025-12-18

* Add IoTaskStatus::ready() helper method

## [3.3.0] - 2025-12-17

* Upgrade to ntex-service v4

## [3.2.0] - 2025-12-16

* Shutdown service if readiness fails

## [3.1.1] - 2025-12-14

* Add fmt::Debug impl for RecvError

## [3.1.0] - 2025-12-14

* Remove RecvError::Stop and IoStatusUpdate::Stop

## [3.0.0-pre.0] - 2025-11-27

* New configuration subsystem

* Refactor io layer support

## [2.15.1] - 2025-11-12

* Resolve keep-alive handling for the dispatcher's idle state

## [2.15.0] - 2025-11-06

* Api for forcing keep-alive error

## [2.14.0] - 2025-07-20

* Add .add_filter() support to Io<Sealed>

## [2.13.3] - 2025-06-21

* Check io closed state

## [2.13.2] - 2025-05-22

* Improve buffer stack management

## [2.13.1] - 2025-05-21

* Make Readiness::merge() public

## [2.13.0] - 2025-05-21

* Refine `Filter` trait

* Allow to wrap io's filter

## [2.12.2] - 2025-05-19

* Pause on recv back-pressure

## [2.12.1] - 2025-05-08

* Fix filter shutdown handling

## [2.11.1] - 2025-03-20

* Add readiness check support

## [2.11.0] - 2025-03-10

* Add single io context

## [2.10.0] - 2025-02-26

* Impl Filter for Sealed #506

## [2.9.3] - 2025-01-21

* Allow to access io write destination buffer

## [2.9.2] - 2024-12-05

* Better error handling

## [2.9.1] - 2024-12-04

* Check service readiness for every turn

## [2.9.0] - 2024-12-04

* Use updated Service trait

## [2.8.3] - 2024-11-10

* Check service readiness once per decoded item

* Run un-readiness check in separate task

## [2.8.2] - 2024-11-05

* Do not rely on not_ready(), always check service readiness

## [2.8.1] - 2024-11-04

* Periodically check readiness

## [2.8.0] - 2024-11-04

* Use updated Service trait

## [2.7.1] - 2024-10-15

* Disconnect on error from service readiness check

## [2.7.0] - 2024-10-10

* Do not check readiness for dispatcher call

* Handle service readiness errors during shutdown in dispatcher

## [2.6.1] - 2024-10-07

* Return error for Io::poll_read_ready() if io is closed.

## [2.6.0] - 2024-10-07

* Return error for IoRef::write(), IoRef::with_write_buf(), Io::poll_flush() if io is closed.

## [2.5.0] - 2024-09-10

* Refactor async io support

## [2.3.1] - 2024-09-05

* Tune async io tasks support

## [2.3.0] - 2024-08-28

* Extend io task contexts, for "compio" runtime compatibility

## [2.2.0] - 2024-08-12

* Allow to notify dispatcher from IoRef

## [2.1.0] - 2024-07-30

* Optimize `Io` layout

## [2.0.0] - 2024-05-28

* Use async fn for Service::ready() and Service::shutdown()

## [1.2.0] - 2024-05-12

* Better write back-pressure handling

* Dispatcher optimization for handling first item

## [1.1.0] - 2024-05-01

* Add IoRef::notify_timeout() helper method

* Fix KeepAlive timeout handling in default dispatcher

## [1.0.2] - 2024-03-31

* Add IoRef::is_wr_backpressure() method

## [1.0.1] - 2024-02-05

* Add IoBoxed::take() method

## [1.0.0] - 2024-01-09

* Release

## [1.0.0-b.1] - 2024-01-08

* Remove FilterFactory trait and related utils

## [1.0.0-b.0] - 2024-01-07

* Use "async fn" in trait for Service definition

* Min timeout more than 1sec

## [0.3.17] - 2023-12-25

* Fix filter leak during Io drop

## [0.3.16] - 2023-12-14

* Better io tags handling

## [0.3.15] - 2023-12-12

* Add io tags for logging

* Stop dispatcher timers on memory pool pause

## [0.3.14] - 2023-12-10

* Fix KEEP-ALIVE timer handling

## [0.3.13] - 2023-12-02

* Optimize KEEP-ALIVE timer

## [0.3.12] - 2023-11-29

* Refactor io timers

* Tune logging

## [0.3.11] - 2023-11-25

* Fix keep-alive timeout handling

## [0.3.10] - 2023-11-23

* Refactor slow frame timeout handling

## [0.3.9] - 2023-11-21

* Remove slow frame timer if service is not ready

* Do not process data in Dispatcher from read buffer after disconnect

## [0.3.8] - 2023-11-17

* Remove useless logs

## [0.3.7] - 2023-11-12

* Handle io flush during write back-pressure

## [0.3.6] - 2023-11-11

* Add support for frame read timeout

* Add DispatcherConfig type

## [0.3.5] - 2023-11-03

* Add Io::force_ready_ready() and Io::poll_force_ready_ready() methods

## [0.3.3] - 2023-09-11

* Add missing fmt::Debug impls

## [0.3.2] - 2023-08-10

* Replace `PipelineCall` with `ServiceCall<'static, S, R>`

## [0.3.1] - 2023-06-23

* `PipelineCall` is static

## [0.3.0] - 2023-06-22

* Release v0.3.0

## [0.3.0-beta.3] - 2023-06-21

* Use static ContainerCall for dispatcher

## [0.3.0-beta.0] - 2023-06-16

* Migrate to ntex-service 1.2

## [0.2.10] - 2023-05-10

* ReadBuf::set_dst()/WriteBuf::set_dst() extend existing buffer if exists

## [0.2.9] - 2023-01-31

* Register Dispatcher waker when service is not ready

* Add Io::poll_read_pause() method, pauses read task and check io status

## [0.2.8] - 2023-01-30

* Check for nested io operations

## [0.2.7] - 2023-01-29

* Refactor buffer api

## [0.2.6] - 2023-01-27

* Add IoRef::with_rw_buf() helper

## [0.2.5] - 2023-01-27

* Custom panic message for nested buffer borrow

## [0.2.4] - 2023-01-26

* Refactor write task management

## [0.2.3] - 2023-01-25

* Optimize buffers layout

* Release empty buffers

## [0.2.2] - 2023-01-24

* Process write buffer if filter wrote to write buffer during reading

## [0.2.1] - 2023-01-23

* Refactor Io and Filter types

## [0.2.0] - 2023-01-04

* Release

## [0.2.0-beta.0] - 2022-12-28

* Upgrade to ntex-service 1.0

* Restart timer after runtime stop

## [0.1.11] - 2022-12-02

* Expose IoRef::start_keepalive_timer() and IoRef::remove_keepalive_timer() methods

## [0.1.10] - 2022-10-31

* Fix compilation errors in the openwrt environment #140

## [0.1.9] - 2022-10-03

* Fix on-disconnect never resolving #135

## [0.1.8] - 2022-02-19

* Add HttpProtocol type from ntex-tls

## [0.1.7] - 2022-01-30

* Use BytesVec type for buffers and Filter trait

## [0.1.6] - 2022-01-27

* Optimize Io memory layout

## [0.1.5] - 2022-01-23

* Add Eq,PartialEq,Hash,Debug impls to Io asn IoRef

## [0.1.4] - 2022-01-17

* Add Io::take() method

## [0.1.3] - 2022-01-12

* Refactor Filter trait, fix read buffer processing

## [0.1.2] - 2022-01-10

* Remove unneeded boxed types

* Add Framed::into_inner() helper method

## [0.1.1] - 2022-01-03

* Move tokio support to separate crate

* Move async-std support to separate crate

## [0.1.0] - 2021-12-30

* Unify keep-alive timers

* Add Io::poll_status_update() method to use instead of register_dispatcher()

* Reset DSP_STOP and DSP_KEEPALIVE flags

## [0.1.0-b.10] - 2021-12-30

* IoRef::close() method initiates io stream shutdown

* IoRef::force_close() method terminates io stream

* Cleanup Filter trait, removed closed,want_read,want_shutdown methods

* Cleanup internal flags on io error

## [0.1.0-b.9] - 2021-12-29

* Add `async-std` support

## [0.1.0-b.8] - 2021-12-28

* Fix error handing for nested filters

* Improve tokio streams support

## [0.1.0-b.7] - 2021-12-27

* Do not swallow decoded read bytes in case of filter error

## [0.1.0-b.6] - 2021-12-26

* Rename `RecvError::StopDispatcher` to `RecvError::Stop`

* Better error information for .poll_recv() method.

* Remove redundant Io::poll_write_backpressure() method.

* Add Framed type

* Fix read filters ordering

* Fix read filter root buffer

## [0.1.0-b.5] - 2021-12-24

* Use new ntex-service traits

* Make `IoBoxed` into spearate type

* Add `SealedService` and `SealedFactory` helpers

## [0.1.0-b.4] - 2021-12-23

* Introduce `Sealed` type instead of `Box<dyn Filter>`

## [0.1.0-b.3] - 2021-12-22

* Add .poll_write_backpressure()

* Rename .poll_read_next() to .poll_recv()

* Rename .poll_write_ready() to .poll_flush()

* Rename .next() to .recv()

* Rename .write_ready() to .flush()

* .poll_read_ready() cleanups RD_PAUSED state

## [0.1.0-b.2] - 2021-12-20

* Removed `WriteRef` and `ReadRef`

* Better Io/IoRef api separation

* DefaultFilter renamed to Base

## [0.1.0-b.1] - 2021-12-19

* Remove ReadFilter/WriteFilter traits.

## [0.1.0-b.0] - 2021-12-18

* Refactor ntex::framed to ntex-io
