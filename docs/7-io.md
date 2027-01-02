# I/O Abstraction Layer

You can write protocol and service code without tying it to a runtime or
reactor such as Tokio, Compio, or Neon. The ntex I/O layer gives that code a
common interface to the connection. It also handles buffered reads and
writes, backpressure, timeouts, and graceful shutdown.

## Socket abstractions

Protocol code works with [`Io`] rather than a concrete socket type. A runtime
adapter moves bytes between its socket and buffers owned by `Io`. The I/O
subsystem does not call Tokio, Compio, or Neon socket APIs directly.

Each direction has an in-memory buffer owned by `Io`. The read half carries
bytes from the transport to the application, and the write half carries them
back. Owning the buffers lets `Io` apply backpressure and run filters as
bytes pass through.

You normally pass an `Io` to a protocol service such as
[`ntex::http::HttpService`] or `ntex_mqtt::Server`. The service decodes input
into protocol messages and encodes responses into the write buffer. It does
not depend on the concrete socket type. The [`ntex-net`] crate provides the
runtime-specific implementations for Tokio, Compio, and Neon.

You only need to work below this interface when integrating a transport. If
you use an existing backend, you can move on to
[configuration and timeouts](#configuration-and-timeouts).

To integrate a socket type, implement [`IoStream`]. `Io::new()` calls its
`start()` method once with an [`IoContext`]. `start()` starts the transport
tasks and returns a [`Handle`] for controlling or querying the transport.

The work on an active connection falls into these roles:

1. A protocol or dispatcher task consumes decoded input and queues encoded
   output through `Io` or [`IoRef`]. It runs the protocol service and,
   through it, application code.
2. A transport read task waits for read readiness, reads bytes from the
   socket, and hands them to `IoContext`.
3. A transport write task takes queued bytes from `IoContext` and writes
   them to the socket.

The adapter decides how to schedule this work. Built-in adapters usually run
separate read and write tasks, but `IoStream` does not require it.

The read task first waits for [`IoContext::poll_read_ready`] to permit more
input. This keeps socket reads in step with ntex backpressure. Poll it again
after every wake-up, also while reads are paused, or the task misses the end
of a pause.

Use [`IoContext::take_read_buf`] to obtain the buffer for a read. After the
read, pass the buffer and result to [`IoContext::release_read_buf`], also
when the read fails. ntex then runs the filters, wakes the dispatcher, and
pauses further reads once the read high-water mark is reached. A transport
whose read completes without awaiting can use [`IoContext::with_read_buf`]
instead, which reads into the buffer in place.

The write task waits for [`IoContext::poll_write_ready`] before working on
output. Use [`IoContext::with_write_dst`] to access the queued data, then
report how many bytes were written through
[`IoContext::update_write_status`]. ntex uses that report to manage write
backpressure, wake waiting producers, and finish graceful shutdown.

A transport can also take pages out of the write buffer and write them
later, as completion-based backends do. ntex counts those bytes as
outstanding output until the transport reports them written or puts them
back. Flush completion, write backpressure, and the shutdown drain all
include them.

### Readiness and transport teardown

An adapter must distinguish queued work from a socket that is ready to do it.
`release_read_buf`, `with_read_buf`, and `update_write_status` return an
[`IoTaskStatus`]. `Io` means work remains, not that the socket is ready, so
re-arm socket readiness before the next operation. `Pause` means wait until
the context wakes the task. `Stop` means the connection has ended.

On writes, the status is `Io` while the transport has output to write, even
if the last attempt made no progress. Pages the transport already holds do
not keep the task running; their completion wakes it again.

The two readiness methods return a [`Readiness`] value instead.
`Readiness::Ready` lets the task perform its next operation; the other values
tell it how to tear down the connection.

`Readiness::Close` tells the task to close both directions and release the
socket, cancelling any operations still in flight. It covers graceful
shutdown, transport or filter failure, and an expired shutdown deadline. Do
not flush again: after a graceful shutdown the output is already drained,
and after a failure it is discarded.

For a socket, closing means `shutdown(SHUT_RDWR)` followed by `close()`.
Discard any data left in the receive queue first. Closing with unread input
aborts the connection with an RST and loses the output that was just drained.

`Readiness::Terminate` follows a force close through [`IoRef::terminate`],
or dropping `Io` while output is still outstanding. Buffered output is
discarded. Abort the connection: do not drain the receive queue or call
`shutdown(SHUT_RDWR)`. For a socket, set `SO_LINGER` to zero before
`close()`. The peer then sees an RST and cannot mistake a truncated stream
for a complete one.

If the transport learns that the peer closed its sending side before it reads
EOF, for example while reads are paused, call [`IoContext::read_closed`]. The
connection stays open and queued input can still be read. It lets a dispatcher
that paused reads find out that the peer may be gone.

To end the connection from the transport side, for example after an error,
call [`IoContext::stop`]. Buffered output is not written, and the tasks then
see `Readiness::Close`.

Once transport teardown finishes, call [`IoContext::stopped`], whichever side
started it. Only that call completes [`Io::shutdown`]; filter shutdown and
flushing alone do not.

The following example sketches a Tokio-style adapter. Real adapters use their
runtime's native readiness and buffer APIs. Only the adapter accesses the
socket; application and protocol code use `Io` and `IoRef`.

```rust,ignore
impl IoStream for TcpStream {
    fn start(self, ctx: IoContext) -> Box<dyn Handle> {
        let socket = Rc::new(self);

        tokio::task::spawn_local(read_task(socket.clone(), ctx.clone()));
        tokio::task::spawn_local(write_task(socket.clone(), ctx));

        Box::new(SocketHandle(socket))
    }
}

async fn read_task(socket: Rc<TcpStream>, ctx: IoContext) {
    loop {
        // resolves `IoContext::poll_read_ready`
        match wait_for_read_readiness(&ctx).await {
            Readiness::Ready => {}
            Readiness::Close | Readiness::Terminate => break,
        }

        let mut buf = ctx.take_read_buf();
        let result = read_from_socket(&socket, &mut buf);

        match ctx.release_read_buf(buf, result) {
            IoTaskStatus::Io => {}
            IoTaskStatus::Pause => wait_for_read_resume(&ctx).await,
            IoTaskStatus::Stop => break,
        }
    }
}

async fn write_task(socket: Rc<TcpStream>, ctx: IoContext) {
    let terminate = loop {
        // resolves `IoContext::poll_write_ready`
        match wait_for_write_readiness(&ctx).await {
            Readiness::Ready => {}
            Readiness::Close => break false,
            Readiness::Terminate => break true,
        }

        let result = ctx.with_write_dst(|buf| {
            write_to_socket(&socket, buf)
        });

        // `result` carries the number of bytes written to the socket
        match ctx.update_write_status(result) {
            // after `Stop`, the readiness check reports how to close
            IoTaskStatus::Io | IoTaskStatus::Stop => {}
            IoTaskStatus::Pause => wait_for_queued_output(&ctx).await,
        }
    };

    if terminate {
        // force close, abort so that the peer sees an RST
        abort_socket(&socket);
    } else {
        // close both directions
        shutdown_socket(&socket).await;
    }
    // report teardown as complete
    ctx.stopped(None);
}
```

[`Handle`]: https://docs.ntex.rs/api/ntex/io/trait.Handle.html
[`Io`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html
[`IoContext`]: https://docs.ntex.rs/api/ntex/io/struct.IoContext.html
[`IoContext::poll_read_ready`]: https://docs.ntex.rs/api/ntex/io/struct.IoContext.html#method.poll_read_ready
[`IoContext::poll_write_ready`]: https://docs.ntex.rs/api/ntex/io/struct.IoContext.html#method.poll_write_ready
[`IoContext::read_closed`]: https://docs.ntex.rs/api/ntex/io/struct.IoContext.html#method.read_closed
[`IoContext::stop`]: https://docs.ntex.rs/api/ntex/io/struct.IoContext.html#method.stop
[`IoContext::stopped`]: https://docs.ntex.rs/api/ntex/io/struct.IoContext.html#method.stopped
[`IoContext::with_read_buf`]: https://docs.ntex.rs/api/ntex/io/struct.IoContext.html#method.with_read_buf
[`IoContext::take_read_buf`]: https://docs.ntex.rs/api/ntex/io/struct.IoContext.html#method.take_read_buf
[`IoContext::release_read_buf`]: https://docs.ntex.rs/api/ntex/io/struct.IoContext.html#method.release_read_buf
[`IoContext::update_write_status`]: https://docs.ntex.rs/api/ntex/io/struct.IoContext.html#method.update_write_status
[`IoContext::with_write_dst`]: https://docs.ntex.rs/api/ntex/io/struct.IoContext.html#method.with_write_dst
[`IoRef`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html
[`IoStream`]: https://docs.ntex.rs/api/ntex/io/trait.IoStream.html
[`IoTaskStatus`]: https://docs.ntex.rs/api/ntex/io/enum.IoTaskStatus.html
[`Readiness`]: https://docs.ntex.rs/api/ntex/io/enum.Readiness.html
[`ntex::http::HttpService`]: https://docs.ntex.rs/api/ntex/http/struct.HttpService.html

[`ntex-net`]: https://docs.ntex.rs/api/ntex_net/index.html

### Transport handles and metadata

You may need transport information even though `Io` hides the socket. The
[`Handle`] returned by `IoStream::start()` answers typed metadata queries. It
can also start or resume transport writes on request.

Each backend chooses which query types to support. The built-in network
backends expose the remote socket address as [`PeerAddr`]. Use
[`IoRef::query`] to request it; `Io` dereferences to `IoRef`, so you can call
it on `Io` too. The returned [`QueryItem`] provides the value through `get()`:

```rust
use ntex::io::{Io, types::PeerAddr};

fn log_peer_addr(io: &Io) {
    if let Some(addr) = io.query::<PeerAddr>().get() {
        println!("Peer address {:?}", addr.into_inner());
    }
}
```

A query passes through the filter stack before it reaches the transport
handle. Filters can answer with their own typed metadata along the way.

[`IoRef::query`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.query
[`PeerAddr`]: https://docs.ntex.rs/api/ntex/io/types/struct.PeerAddr.html
[`QueryItem`]: https://docs.ntex.rs/api/ntex/io/types/struct.QueryItem.html

## Configuration and timeouts

Start with the default buffering and timeouts, then use [`IoConfig`] when a
workload needs different limits. You normally add it to a [`SharedCfg`]. When
you create a connection, `Io::new()` reads the `IoConfig` from that shared
configuration, or uses defaults if it is absent.

This example combines the settings in one place; you rarely need to change
all of them:

```rust
use ntex::{
    SharedCfg,
    io::IoConfig,
    time::{Millis, Seconds},
    util::BytePageSize,
};

let cfg = SharedCfg::new("my-protocol")
    .add(
        IoConfig::new()
            .set_connect_timeout(Millis(5_000))
            .set_keepalive_timeout(Seconds(30))
            .set_shutdown_timeout(Seconds(2))
            .set_frame_read_rate(Seconds(2), Seconds(10), 1_024)
            .set_write_timeout(Seconds(10))
            .set_read_size(BytePageSize::Size4, BytePageSize::Size32)
            .set_read_backpressure(32 * 1024)
            .set_write_backpressure(32 * 1024)
            .set_write_buf_threshold(8 * 1024),
    )
    .build();
```

### Timeouts

Timeouts protect different stages of a connection. The `ntex-net` connector
applies the connect timeout to address resolution and the connect together.
Once connected, protocol dispatchers handle the keep-alive timeout and frame
read-rate limits. Keep-alive bounds idle time between frames. A read-rate
limit protects a decoder from peers that send an incomplete frame too
slowly. It also covers the first frame, so a peer that connects and stays
silent is closed when the limit expires.

An I/O dispatcher can change these two limits for one connection without
touching its configuration. [`Dispatcher::keepalive_timeout`] replaces the
keep-alive timeout, and `Seconds::ZERO` disables it.
[`Dispatcher::skip_first_frame_timeout`] lets the peer stay silent after
connection setup; the read-rate limit applies once data arrives. Use them for
protocols where the server speaks first or the peer may stay idle, as
`web::ws` does for WebSocket connections.

A peer can also stop reading your output. The write timeout bounds how long
write backpressure can stay enabled before the dispatcher stops with a write
timeout. Each backpressure period gets a fresh timeout, and keep-alive and
read-rate timers do not run during it. After backpressure is disabled, only
keep-alive bounds any remaining output. Set a write timeout for untrusted
peers: without one, a peer that stops reading can hold a backpressured
connection and its output forever.

By default, new frames wait during write backpressure. If both peers send to
each other at once, both can stop reading and the connection stalls. For such a
protocol, use [`Dispatcher::read_during_backpressure`] to keep dispatching
frames until a limit of additional output is reached.

The service receives `Control::WBackPressureEnabled` and
`Control::WBackPressureDisabled` once it is ready. Backpressure that starts and
ends while the service is not ready may not be reported.

If the dispatcher stops during write backpressure, the service receives
`DispatchItem::Stop` but no `Control::WBackPressureDisabled`. A handler that
waits only for that event never finishes and keeps the dispatcher running. To
pause a handler until more output fits, await `IoRef::write_ready()` instead.

A peer can also close its sending side while the service is not ready and reads
are paused. It may be gone, or it may still wait for responses. The service then
has the read-closed timeout to become ready, 15 seconds by default. After that
the dispatcher stops and drops the input it has not handled. Each time the
service becomes ready, the timeout starts over. Raise it with
`set_read_closed_timeout()` if single calls take longer and clients half-close
after sending. `Seconds::ZERO` disables it, but then a client that is gone can
hold the connection until the service is ready.

When you use `Io` directly, the write timeout also bounds each wait in
`send()`, `flush()`, and `write_ready()`. If it expires, the wait fails with
`TimedOut` and leaves the connection open for you to close.

The HTTP/1 dispatcher has its own keep-alive, read-rate, and write timeout
settings. Configure those through [`HttpServiceConfig`], including its own
`set_write_timeout()`, rather than the corresponding `IoConfig` settings.
Unlike `IoConfig`, `HttpServiceConfig` enables a ten-second write timeout
by default.

Finally, the graceful-shutdown timeout covers filter shutdown and the
transport drain of pending output together. It defaults to one second and
cannot be disabled: `set_shutdown_timeout()` panics on zero. Connect,
keep-alive, and write timeouts and frame read-rate limits are all disabled
by default.

### Buffer limits

Buffering has two separate controls. Page sizes govern allocation.
High-water marks tell producers and transports when to pause. A watermark is
not a hard memory limit, because one socket read or encoded item can cross
it. By default the read mark is the capacity of a 32 KiB page and the write
mark that of a 256 KiB page; a page's capacity is its size minus a small
buffer header. Use [`IoConfig::set_read_backpressure`] and
`set_write_backpressure()` to change them.

Backpressure ends when buffered input, or outstanding output, falls to half
its high-water mark. Outstanding output includes bytes the transport has
taken but not yet written to the peer.

The minimum and maximum read page sizes bound the adaptive size of new read
buffers. They control allocation and read-call frequency, not how much unread
data a connection can queue. Increase the maximum for sustained large frames
or bodies; keep the minimum small for many mostly idle connections.

On the write side, new write pages use the write page size, 16 KiB by
default. The write threshold, about 8 KiB by default, tells supported
transports when to start an early direct write. It is a latency hint, not a
flush or a replacement for write backpressure.

### Reconfiguring a connection

A protocol upgrade may change a connection's timeout or buffer requirements.
If only the keep-alive timeout or the first-frame read limit must change,
set them on the dispatcher instead, as described in [Timeouts](#timeouts).
Otherwise use [`Io::set_config`] to switch an established connection to
another shared configuration.

The method is `unsafe`. Replacing the configuration may free the memory
behind references returned by [`IoRef::cfg`]. No such reference may be live
during the call or used after it.

[`Dispatcher::keepalive_timeout`]: https://docs.ntex.rs/api/ntex/io/struct.Dispatcher.html#method.keepalive_timeout
[`Dispatcher::skip_first_frame_timeout`]: https://docs.ntex.rs/api/ntex/io/struct.Dispatcher.html#method.skip_first_frame_timeout
[`Dispatcher::read_during_backpressure`]: https://docs.ntex.rs/api/ntex/io/struct.Dispatcher.html#method.read_during_backpressure
[`Io::set_config`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.set_config
[`IoRef::cfg`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.cfg
[`SharedCfg`]: https://docs.ntex.rs/api/ntex/struct.SharedCfg.html

## Filter subsystem

A protocol service may need a transformed byte stream rather than raw socket
bytes. TLS decrypts incoming records and encrypts outgoing data. A protocol
can also run inside another framing layer, as MQTT does over WebSocket.

Use [`FilterLayer`] for these transformations. Filters work on in-memory
buffers and do not perform socket I/O. You can use the same filter with any
supported runtime backend.

[`FilterLayer::process_read_buf`] transforms bytes received from the next
inner layer. [`FilterLayer::process_write_buf`] transforms application output
before passing it toward the transport.

You can compose filters with [`Io::add_filter`]. It adds a layer and allocates
the intermediate read and write buffers between adjacent layers. Input that
is already buffered passes through the new layer. For example, an MQTT
service can use either of these stacks:

```text
socket <-> TLS <-> MQTT

socket <-> TLS <-> WebSocket <-> MQTT
```

Read bytes move from the socket through the inner filters toward the
application. Write bytes move in the opposite direction. In the second stack,
the WebSocket filter removes and creates WebSocket framing. The TLS filter
decrypts and encrypts the resulting stream.

The MQTT service still reads and writes MQTT bytes. It does not need to know
which filters sit below it. The [TLS chapter](10-tls.md) shows this model in
HTTP clients, WebSocket clients, and servers. It also covers backend
configuration and peer certificate authentication.

Filters can keep protocol state and expose typed metadata through `query()`.
A TLS filter, for example, can expose the negotiated protocol or peer
certificate. Filters also take part in graceful shutdown; a WebSocket filter
can send its close frame then.

A filter can emit output while processing input, such as a TLS handshake
record. ntex pushes that output toward the transport as soon as read
processing finishes, without waiting for the application to write.

[`FilterLayer`]: https://docs.ntex.rs/api/ntex/io/trait.FilterLayer.html
[`FilterLayer::process_read_buf`]: https://docs.ntex.rs/api/ntex/io/trait.FilterLayer.html#tymethod.process_read_buf
[`FilterLayer::process_write_buf`]: https://docs.ntex.rs/api/ntex/io/trait.FilterLayer.html#tymethod.process_write_buf
[`Io::add_filter`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.add_filter

Most byte transformations need only `FilterLayer`. To observe or control the
whole chain, wrap it with a lower-level [`Filter`] through
[`Io::map_filter`].

`Filter` handles buffer processing, queries, and shutdown. Its `poll_ready()`
can also pause transport reads, for example to throttle input, until the
filter wakes the read task. A pause does not stop writes, and it does not stop
reads during filter shutdown. A wrapper can also observe buffer processing for
metrics or accounting without changing bytes.

A custom `Filter` normally stores the filter it wraps. Delegate each operation
you do not intend to override. The `forward_ready!`, `forward_query!`, and
`forward_shutdown!` macros generate the delegating methods.

[`Filter`]: https://docs.ntex.rs/api/ntex/io/trait.Filter.html
[`Io::map_filter`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.map_filter

### Typed versus erased filter stacks

Keep a concrete filter stack type while building a connection. At a service
boundary, you may need one I/O type for connections with different stacks.
Type erasure gives you that common type without changing connection behavior.

[`Io`] stores the stack in its type parameter. A new connection starts as
`Io<Base>`, with the [`Base`] filter. Calling `add_filter(layer)` consumes the
value and returns `Io<Layer<U, F>>`. The [`Layer`] marker pairs the new outer
layer `U` with the previous stack `F`.

The concrete type provides static dispatch. [`Io::filter`] can also return
the concrete outer filter:

```rust,ignore
let io: Io<Base> = create_io();
let io: Io<Layer<MyFilter, Base>> = io.add_filter(MyFilter::new());
```

Use [`Io::seal`] to erase the stack type and get `Io<Sealed>`, using the
[`Sealed`] marker. [`Io::boxed`] returns the [`IoBoxed`] convenience wrapper.
Both consume the original `Io` and keep the same connection state and filter
behavior behind a dynamically dispatched `Filter`.

```rust,ignore
let io: IoBoxed = io.boxed();
start_protocol(io);
```

You can add typed layers to a sealed stream and erase the result again.
Normally, erase the type where a protocol or service needs uniform I/O,
rather than while you are building the stack.

[`Base`]: https://docs.ntex.rs/api/ntex/io/struct.Base.html
[`Io::boxed`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.boxed
[`Io::filter`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.filter
[`Io::seal`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.seal
[`IoBoxed`]: https://docs.ntex.rs/api/ntex/io/struct.IoBoxed.html
[`Layer`]: https://docs.ntex.rs/api/ntex/io/struct.Layer.html
[`Sealed`]: https://docs.ntex.rs/api/ntex/io/struct.Sealed.html

## Read/write streams

Choose read and write APIs based on how your protocol handles messages.
Incoming and outgoing bytes follow separate buffer paths. Queuing bytes and
waiting for transport progress are separate operations.

### Reading

A codec or protocol service reads from the application-facing buffer. The
transport adapter fills a [`BytesMut`] with socket input, then the bytes pass
through the filter chain into that buffer.

Choose the highest-level read API that fits your protocol:

- Use `recv(codec)` for framed messages. It decodes buffered input and waits
  when the codec reports an incomplete frame.
- Use [`Io::recv_batch`] when a peer pipelines many small frames. It decodes
  up to `max` buffered frames into a `Vec` in one buffer access and checks
  timeouts and write backpressure once per batch. Items decoded before a
  codec error stay in the vector.
- Use `read_exact()` for a fixed-size header or field.
- For a custom parser, inspect or consume the buffer through `IoRef`. Call
  [`Io::read_more`] only when you have decided that you need more bytes.
  It resumes transport reads and releases read backpressure, even if the
  buffer is still large. Use [`IoRef::read_dst_size`] for a passive size
  check. Input that [`IoRef::with_read_dst`] leaves in the buffer counts as
  seen: a transport read may take the buffer over, and the input is
  unavailable until that read completes or, if the connection closes first,
  until its shutdown has finished. To look at input that you decode later,
  for example after an `.await`, use [`IoRef::with_buf`], which keeps it
  reported.

Read backpressure depends on the size of the application-facing buffer.
When it reaches the configured high-water mark, ntex pauses the transport
read task. Consuming input through these methods wakes the task once the
buffer falls to half that mark:

- [`IoRef::decode`]
- [`IoRef::decode_item`]
- [`IoRef::decode_items`]
- [`IoRef::with_buf`]
- [`IoRef::with_read_src`]
- [`IoRef::with_read_dst`]

[`Io::recv`], [`Io::recv_batch`] and [`Io::read_exact`] wait for more input.
They release backpressure however much input remains buffered.

`BytesMut` is contiguous and growable. A decoder can split immutable [`Bytes`]
values from it without copying larger payloads. Short values are copied into
the `Bytes` handle itself. A decoded message can therefore retain part of the
input while the decoder continues with later data.

The remaining read-buffer details matter when tuning allocation. Read
buffers use `ntex-bytes` pages. Each connection picks the page size of new
buffers between the minimum and maximum set by [`IoConfig::set_read_size`].
The defaults are `Size4` and `Size64`. A connection starts at the minimum, so
idle and light connections pin small pages.

Consecutive reads that fill their buffer form a batch, together with the read
that ends the sequence. If a batch is larger than the page, the page size
grows to fit it, up to the maximum.

Once traffic becomes lighter, the page size shrinks by one step after four
consecutive batches fit in half of the next smaller page. It never shrinks
below the minimum. [`Io::set_config`] restarts it at the minimum. If you want
a fixed page size instead, set equal minimum and maximum sizes. Page size
does not affect read backpressure.

An empty buffer returns to the per-thread page cache for its size. Write
pages and other pooled `BytesMut` buffers share that cache; configure it with
[`set_page_cache_size`]. A frame split from the read buffer keeps the page
alive. The page returns to the cache when the last frame is dropped.

Before each socket read, ntex calls [`BytesMut::reserve_more`] on the read
buffer. It grows the buffer only when less than [`BytePageSize::low`] of the
page remains free. If the page can hold the data plus half a page more, at
most 16 KiB, the page size stays the same: the data is compacted in place, or
moves to a new page if split frames still share the old one. Otherwise the
buffer moves to the next page size. Beyond the largest page size, it uses a
plain allocation. That allocation is freed rather than cached.

### Writing

Queue output first, then decide how long to wait for it. Encoding methods make
bytes available to the transport write task; they do not wait for every byte
to reach the socket.

Use [`IoRef::encode`] to queue codec-encoded output. [`IoRef::encode_slice`]
and [`IoRef::encode_bytes`] queue raw bytes. Queueing schedules the transport
write task when it needs to resume. `encode` returns only codec errors: once
the connection is closing, it drops the item and returns `Ok`. The other two
return an error instead.

On transports that support direct writes, the write threshold can trigger a
write while your application is still producing output. This can reduce
latency for large responses.

Use [`Io::flush`] to choose the write wait policy:

- `flush(false)` waits for backpressure to ease, rather than draining all
  output. It returns immediately below the high-water mark. Once that mark
  is reached, it waits until outstanding output falls to half the mark.
- `flush(true)` waits until the transport has written all queued data. This
  includes bytes owned by the transport but not yet written. The peer may not
  have received the data yet.

[`Io::send`] combines codec encoding with a full flush.

Write backpressure is advisory. The `encode` methods keep accepting output
after the high-water mark is reached. Refusing half of a protocol message
would be difficult to recover from.

If a dispatcher does not manage your producer, await [`IoRef::write_ready`]
before queueing each next chunk. You can also use `flush(false)` between
batches:

```rust
use ntex::{
    io::Io,
    util::Bytes,
};

async fn queue_chunk(io: &Io, chunk: Bytes) -> std::io::Result<()> {
    io.write_ready().await?;
    io.encode_bytes(chunk)
}
```

This keeps normal streaming output around the configured watermark. It does
not split a large chunk or make the watermark a strict per-connection memory
cap.

These APIs all queue output in [`BytePages`], a growable collection of byte
pages. Newly allocated pages use the size configured by [`IoConfig`].
`IoRef::encode_bytes` adds its data without a copy when it is over 4 KiB or
no output is buffered yet; otherwise it copies the data after that output.

Write filters consume the pages in order. They transform the contents and
place the result in the next buffer toward the transport.

[`BytePages`]: https://docs.ntex.rs/api/ntex/util/struct.BytePages.html
[`BytePageSize::low`]: https://docs.ntex.rs/api/ntex/util/enum.BytePageSize.html#method.low
[`Bytes`]: https://docs.ntex.rs/api/ntex/util/struct.Bytes.html
[`BytesMut`]: https://docs.ntex.rs/api/ntex/util/struct.BytesMut.html
[`BytesMut::reserve_more`]: https://docs.ntex.rs/api/ntex/util/struct.BytesMut.html#method.reserve_more
[`Io::flush`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.flush
[`Io::read_exact`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.read_exact
[`Io::read_more`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.read_more
[`Io::recv`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.recv
[`Io::recv_batch`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.recv_batch
[`Io::send`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.send
[`IoConfig`]: https://docs.ntex.rs/api/ntex/io/struct.IoConfig.html
[`IoConfig::set_read_backpressure`]: https://docs.ntex.rs/api/ntex/io/struct.IoConfig.html#method.set_read_backpressure
[`IoConfig::set_read_size`]: https://docs.ntex.rs/api/ntex/io/struct.IoConfig.html#method.set_read_size
[`HttpServiceConfig`]: https://docs.ntex.rs/api/ntex/http/struct.HttpServiceConfig.html
[`IoRef::decode`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.decode
[`IoRef::decode_item`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.decode_item
[`IoRef::decode_items`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.decode_items
[`IoRef::encode`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.encode
[`IoRef::encode_bytes`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.encode_bytes
[`IoRef::encode_slice`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.encode_slice
[`IoRef::read_dst_size`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.read_dst_size
[`IoRef::write_ready`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.write_ready
[`IoRef::with_read_dst`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.with_read_dst
[`IoRef::with_read_src`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.with_read_src
[`IoRef::with_buf`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.with_buf
[`set_page_cache_size`]: https://docs.ntex.rs/api/ntex_bytes/fn.set_page_cache_size.html

## Connection lifecycle and shutdown

A protocol service needs to notice connection changes even while it waits on
a dependency or a slow response. It also needs to give pending output a
chance to reach the peer when closing. A connection stays usable until the
application closes it, the peer disconnects, or the transport reports an
error.

Use [`Io::poll_status_update`] while waiting on work other than input. It
reports an [`IoStatusUpdate`] value:

- `Timeout` means the dispatcher timer expired, such as the keep-alive timer.
- `WriteBackpressure` means outstanding output reached the write high-water
  mark. Stop producing output and flush.
- `PeerGone` means the connection no longer exchanges data: it failed, was
  terminated, or a local shutdown reached its transport phase. It carries
  the connection error, or `None` after a clean close. A clean peer EOF
  alone does not report it.

Use [`Io::poll_read_pause`] if you also want to stop accepting transport input
while waiting. The pause is cooperative. Decoding, accessing the read buffer
through [`IoRef::with_read_dst`], consuming input through [`IoRef::with_buf`]
or [`IoRef::with_read_src`], or requesting more input resumes reads. Access
that consumes nothing, such as reading buffer sizes, keeps the pause. Use it
while a dispatcher waits on readiness, not to disable the read half
permanently.

A codec-driven service receives the same conditions as [`RecvError`] from
[`Io::poll_recv`], plus decoder failures. Unlike the status update,
`RecvError::PeerGone` also follows a clean peer EOF, once every complete
frame is decoded. If the EOF leaves undecodable bytes, it carries an
`io::ErrorKind::UnexpectedEof` error rather than `None`.

If you only need to wake when the connection goes away, await the [`Waiter`]
returned by [`IoRef::on_disconnect`]. To check whether closing has started,
use [`IoRef::is_active`], which becomes false at that point.
[`IoRef::is_closed`] becomes true only after the backend releases the
transport and finishes teardown.

Clean peer EOF ends the read direction but leaves the write half open. Your
service can finish encoding and flushing its response before closing.

When you have finished the response, call [`IoRef::close`] to request
graceful shutdown and return immediately, or await [`Io::shutdown`] to drive
it to completion. Graceful shutdown gives both filters and the transport time
to finish, in two phases.

During the first phase, both directions stay open. Each filter can emit
closing data through [`FilterLayer::shutdown`], such as TLS `close_notify` or
a WebSocket close frame. Reads continue, so the peer's closing data still
reaches the filters. Input for a filter that is already done is discarded. The
phase ends once every filter is done and the transport has taken all buffered
output. It ends early if a read or a filter fails, or if a filter still waits
for the peer after the peer sent EOF or while unconsumed input keeps reads
paused.

During the second phase, the transport drains any output that is left into
the connection, then closes both directions. The filters are done, so reads
pause and any input that still arrives is discarded. The application
receives no more input in this phase, but input buffered earlier stays
readable.

One deadline covers both phases. If the filters finish early, the transport
gets the remaining time to drain output. If the deadline expires in either
phase, output that has not been written is discarded, and `Io::shutdown`
returns a `TimedOut` error after transport teardown.

[`IoRef::terminate`] skips graceful shutdown and aborts the connection
without flushing pending output.

Dropping the owning `Io` does not replace awaiting shutdown. It skips filter
shutdown, so a TLS peer gets no `close_notify`. If no output is outstanding,
the transport closes normally. Otherwise ntex aborts it, so the peer cannot
mistake a truncated stream for a complete one. Call `shutdown().await` when
delivery and a clean close matter.

[`FilterLayer::shutdown`]: https://docs.ntex.rs/api/ntex/io/trait.FilterLayer.html#method.shutdown
[`Io::poll_recv`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.poll_recv
[`Io::poll_read_pause`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.poll_read_pause
[`Io::poll_status_update`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.poll_status_update
[`Io::shutdown`]: https://docs.ntex.rs/api/ntex/io/struct.Io.html#method.shutdown
[`IoRef::close`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.close
[`IoRef::is_active`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.is_active
[`IoRef::is_closed`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.is_closed
[`IoRef::on_disconnect`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.on_disconnect
[`IoRef::terminate`]: https://docs.ntex.rs/api/ntex/io/struct.IoRef.html#method.terminate
[`IoStatusUpdate`]: https://docs.ntex.rs/api/ntex/io/enum.IoStatusUpdate.html
[`RecvError`]: https://docs.ntex.rs/api/ntex/io/enum.RecvError.html
[`Waiter`]: https://docs.ntex.rs/api/ntex/io/struct.Waiter.html

## Testing

Use [`IoTest`] to test a codec, filter, or protocol service without opening
sockets. It creates two connected in-memory transports. Each endpoint
implements `IoStream`, so you can wrap it in `Io`.

Writing to one endpoint supplies input to the other. `read()` takes the bytes
that have arrived from the peer, and `read_exact()` waits for a whole reply:

```rust
use ntex::codec::BytesCodec;
use ntex::io::{Io, testing::IoTest};
use ntex::util::Bytes;

#[ntex::test]
async fn protocol_io() {
    let (client, server) = IoTest::pair();
    let io = Io::from(server);

    client.write(b"request");
    let request = io.recv(&BytesCodec).await.unwrap().unwrap();
    assert_eq!(request, Bytes::from_static(b"request"));

    io.send(Bytes::from_static(b"response"), &BytesCodec)
        .await
        .unwrap();
    assert_eq!(client.read_exact(8).await.unwrap(), b"response"[..]);
}
```

Wait for a condition instead of sleeping:

- `read_exact()` and `read_until()` wait for a number of bytes or a pattern.
- `consumed()` waits until the peer's transport read everything you wrote.
- `closed()` waits until the peer has shut down.

You can also close either side with `close()`, or inject errors with
`read_error()`, `write_error()`, and `write_zero()`. To exercise backpressure,
limit how much the peer may write with `remote_buffer_cap()`. If the peer aborts
the connection, for example with [`IoRef::terminate`], reads fail with
`ConnectionReset`. For transport-query tests, set a peer address with
`set_peer_addr()`.

[`IoTest`]: https://docs.ntex.rs/api/ntex/io/testing/struct.IoTest.html
