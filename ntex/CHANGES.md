# Changes

## [4.13.6] - unreleased

* client: Open HTTP/1 connections to a host in parallel, starting with one and
  growing up to half of the connection limit, instead of one at a time

* client: Add `ClientConfig::set_h1_connection_limit_per_host()`

* client: When the HTTP/1 connection limit is reached, serve the request that waits
  longest first, so that a busy host does not block requests to other hosts

## [4.13.5] - 2026-12-28

* http: Send a streaming response that rejects an HTTP/1 upgrade or `CONNECT`
  request with chunked framing, and with `Connection: close` for `CONNECT`, see
  RFC 9112 sections 7.1 and 9.6

* http: Keep the HTTP/1 connection after an upgrade is declined, unless either side
  asks to close it, see RFC 9110 section 7.8

* http: Give an HTTP/1 upgrade request without a body an empty payload, the data of
  the new protocol is read from the I/O stream, see RFC 9112 section 6.3

* http: Send `Connection: close` with HTTP/1 error responses that end the
  connection and with responses sent during graceful shutdown, see RFC 9112
  section 9.6

* http: Send the body of an HTTP/1 error response for a malformed or timed out
  request that follows a `HEAD` request, see RFC 9112 section 6.3

* http: Notice an HTTP/1 connection reset while the request payload is held unread
  or dropped, not only once the service call completes

* http: Notify the HTTP/1 control service if the request payload fails while the
  response is being sent or after it, and never send a second response

* http: Pass the I/O error to the HTTP/1 control service if the connection fails
  while a response is being sent

* http: Send no body with an HTTP/1 error response to a malformed or timed out
  `HEAD` request, see RFC 9110 section 9.3.2

* http: Ignore an empty line sent after an HTTP/1 request, it no longer ends an idle
  keep-alive connection with a 408 response, see RFC 9112 section 2.2

* http: Reject HTTP/2 requests without a host, with an empty `:authority` or `Host`,
  or with a repeated or malformed `Host`, see RFC 9110 sections 4.2 and 7.2

* http: Read and discard up to 256 KiB of an HTTP/1 request body that the service
  leaves unread, and keep the connection, see RFC 9112 section 9.3

* http: Keep reading for a limited time before closing an HTTP/1 connection with an
  unfinished or malformed request, so the client does not lose the response to a
  connection reset, see RFC 9112 section 9.6

* http: `Compress` and `Encoder` no longer compress partial content (`206` or
  `Content-Range`), see RFC 9110 section 15.3.7

* http: `Compress` and `Encoder` make a strong `ETag` weak and remove
  `Accept-Ranges` when they compress a response, so a download is not resumed with
  uncompressed bytes. Such a tag does not satisfy `If-Match`, see RFC 9110
  sections 8.8.1 and 13.1.1

* web: `Compress` leaves a response with `Cache-Control: no-transform` uncompressed,
  unless the response selects its encoding, see RFC 9110 section 7.7

* http: Accept an empty body with a `Content-Encoding` header in the web extractors,
  the client and `Decoder`, instead of failing it as truncated

* http: Shut down the application service of a connection if its control service
  cannot be created

* http: Hide `Authorization`, `Proxy-Authorization`, `Cookie` and `Set-Cookie`
  values in the `Debug` output of requests and responses

* http: `Response::cookies()` skips a `Set-Cookie` value that is not valid UTF-8,
  instead of hiding the cookies after it

* http: Show the stream error in the message of `PayloadError::Http2Payload`

* http: Add `Response::Locked`, deprecate the misspelled `Response::Locaked`

* client: Send an HTTP/2 request again, up to two times, if the server did not
  process it: the stream is refused or excluded by `GOAWAY`, or the request was never
  sent. A streaming body is not sent twice, see RFC 9113 sections 6.8 and 8.7

* client: Send an HTTP/1 request on another connection if a pooled connection closes
  before any of the request is written, see RFC 9110 section 9.2.2

* client: Return `ClientError::H2` with the reason if an HTTP/2 stream is reset before
  the response, instead of "Unexpected h2 message"

* client: A failed connect fails all requests waiting for the host if it has no
  other connection, instead of each request trying to connect in turn

## [4.13.4] - 2026-12-21

* client: Wait for a free HTTP/2 stream when the server lowers its stream limit
  after a stream was reserved for the request, instead of failing the request

* http: Complete a sized HTTP/1 response once its declared length is sent under
  write backpressure, without waiting for the body stream to end

* http: Reset an HTTP/2 stream when its response headers cannot be sent

* http: Send exactly the declared length of a sized HTTP/2 response body, and
  reset the stream if the body ends early

* http: Remove `Content-Length` from responses that `Compress` encodes while
  streaming

* http: `HttpMessage::chunked()` checks that `chunked` is the final transfer
  coding across all `Transfer-Encoding` headers

* http: Omit `Content-Length` and `Transfer-Encoding` from 2xx responses to
  `CONNECT`

* http: Send `205 Reset Content` responses with no content

## [4.13.3] - 2026-12-20

* http: `Compress` compresses in-memory response bodies under 16 KiB (`gzip`,
  `deflate`) or 128 KiB (`zstd`) when the response is created, and sends them
  with `Content-Length` instead of chunked encoding

* ws: `WsTransport` unmasks and decompresses binary payloads directly into its
  read buffer, without an intermediate `Bytes` per frame

* ws: permessage-deflate takes its output buffers from the page cache and
  sizes the first one at four times the compressed size

## [4.13.2] - 2026-12-18

* http: Encode HTTP/1 request and response heads through a single
  `ntex_bytes::PageWriter`, using `put_separated` for header lines

* http: Write small HTTP/1 response bodies (up to 4 KiB) directly onto the
  head's `PageWriter` and avoid extra `BytePage` wrapping for small
  `TransferEncoding` chunks

* http: Decode HTTP/1 headers in batches using
  `ntex_httparse::parse_headers_with_state` and fast-path `Connection` header
  parsing (`keep-alive` and `close`)

* http/web: Use `const HeaderValue::from_static` for static content-type and
  upgrade header values in responses, responders, client form/JSON helpers, and
  WebSocket handshakes, avoiding runtime validation and heap allocations

## [4.13.1] - 2026-12-15

* web: `HttpServer::bind_uds` works on Windows 10 1803 or later with the neon
  runtime, with the limits of ntex-server's `bind_uds`; on Windows the socket
  uses the server's `backlog()`

* web: Fix a panic in `ConnectionInfo` with `ForwardedPolicy::trust_proxies`
  or `trust_fn` when a trusted proxy sends no `Forwarded` value that is valid
  UTF-8; connection information then comes from the connection and the request

* web: Fix a panic in `Logger` with `%T` or `%D` when the system clock steps
  backward while a request is served; the request duration is measured on a
  monotonic clock from `time::now()`

* web: The app router queues a cached handler for a readiness recheck once,
  however often its readiness changes before the next check; before, every
  notification added another entry, so the queue grew while the worker served
  no requests

* web: When concurrent requests create the same route or default handler, the
  app router keeps the first created service and shuts down the others;
  before, each creation replaced the cached service and replaced services were
  dropped without `shutdown`

* client: The connection pool removes a host's entry once it has no idle
  http/1 connections left; before, an empty entry stayed for every host whose
  idle connections were all used up or closed

* client: An http/1 response body that ends when the server closes the
  connection releases its connection as soon as it is read to the end; before,
  the connection kept its slot under `h1_connection_limit` until the payload
  stream was dropped

* client: The connection pool closes idle connections in the background, every
  15 seconds, when they pass their keep-alive or lifetime or the server closed
  them; before, they stayed open, or in CLOSE_WAIT, until the next request to
  the same host or until the `Client` was dropped

* ws: Fix an arithmetic overflow when decompressing a `permessage-deflate`
  message with `Codec::max_size(usize::MAX)`; before, a message whose decoded
  payload outgrew the initial output buffer panicked in debug builds

* http: Fix a panic when formatting a `ResponseBuilder` with `Debug` after it
  produced a response or was transferred with `take()`; it is now shown as
  consumed

* web: Fix a memory leak of the resource map of every `App` with a scope, and a
  stack overflow when `HttpRequest::resource_map()` of such an app is formatted
  with `Debug`; before, a scope's resource map and its parent referred to each
  other with strong references

* ws: Fix an arithmetic overflow when parsing a frame on 32-bit targets with
  `Codec::max_size()` or a `Parser::parse()` limit close to `usize::MAX`; a
  frame whose end does not fit in `usize` now fails with
  `ProtocolError::Overflow`, before, its header alone made the parser panic

## [4.13.0] - 2026-12-13

* client: `ClientBuilder::tls(cfg, backend)` configures HTTPS with a
  backend-neutral `ntex::tls::client::TlsClientConfig` and a backend
  (`Openssl`, `Rustls`, `Schannel`); without ALPN protocols in `cfg` it offers
  h2 and http/1.1

* ws: `WsClient::tls(cfg, backend)` configures TLS the same way; without
  ALPN protocols in `cfg` it offers http/1.1

* client, ws: Deprecate `ClientBuilder::openssl`, `ClientBuilder::rustls`,
  `WsClient::openssl` and `WsClient::rustls`; use `tls`, or pass a native
  connector to `ClientBuilder::tls_connector` or `WsClient::connector`

* client: Rename `ClientBuilder::secure_connector` to
  `ClientBuilder::tls_connector`; the old name is deprecated

* http: `http::over_tls(acceptor, service)` serves an HTTP service through any
  TLS acceptor, including `ntex::tls::server::TlsServerAcceptor`; it adds no
  ALPN protocols of its own

* web: `HttpServer::bind_tls(addr, &tls, backend, cfg)` and
  `HttpServer::listen_tls` serve HTTPS with a backend-neutral
  `ntex::tls::server::TlsServerConfig` and a backend (`Openssl`, `Rustls`,
  `Schannel`); without ALPN protocols in `tls` they offer h2 and http/1.1, and
  a client offering only other protocols is rejected unless the config sets
  `AlpnMismatch::Ignore`

* web: `web::test::TestServerConfig::tls(acceptor)` runs the test server
  over TLS with any `Send + Sync` acceptor

* http, web: Deprecate `http::openssl`, `http::rustls`,
  `HttpServer::bind_openssl`, `HttpServer::bind_rustls`,
  `HttpServer::listen_openssl`, `HttpServer::listen_rustls`,
  `TestServerConfig::openssl` and `TestServerConfig::rustls`; use
  `http::over_tls`, `bind_tls`, `listen_tls` or `TestServerConfig::tls`

* http: JSON bodies and payloads are encoded and decoded with `serde_json` by
  default; `sonic-rs` is an optional dependency, enabled with the new
  `sonic-rs` feature. The `ResponseError` and `WebResponseError` impls for
  `sonic_rs::Error` and the `From<sonic_rs::Error>` impls for `JsonError` and
  the client and web `JsonPayloadError` need that feature. The `serde` feature
  has no effect and is kept for compatibility

* ws: Avoid two temporary allocations when validating `Sec-WebSocket-Key` and
  building the `Sec-WebSocket-Accept` response header

* ws: Avoid two temporary strings when a client sends its challenge and
  verifies a successful handshake response

## [4.12.4] - 2026-12-08

* web: Avoid rescanning field names when extracting `Query<T>` from an unescaped query string

* http: Consume HTTP/1 header lines with short values in one step when
  original header names are not requested

## [4.12.3] - 2026-12-08

* web: Reduce the size of multi-argument handler futures so more fit inline
  without a per-request allocation

* http: Stream HTTP/1 request bodies received in full with the request head
  without allocating a receiver or trailer storage

* http: Track live HTTP/1 and HTTP/2 connections by slot to avoid hashing
  the transport on connection setup and teardown

* http: Avoid a per-connection allocation in the HTTP/1 dispatcher by
  sharing the transport only when a request upgrades

* web: Skip readiness setup for the built-in identity filter when creating
  application and scope routers

## [4.12.2] - 2026-12-07

* http: Keep at most one idle gzip compressor per worker to reduce setup
  costs for subsequent responses

* web: `Query<T>` borrows plain query fields without running form decoding
  when the query contains neither `%` nor `+`

## [4.12.1] - 2026-12-04

* web: `HttpServer` serves its plain HTTP listeners, added with `bind`,
  `listen`, `bind_uds` and `listen_uds`, as one server endpoint: each worker
  creates one application for all of them instead of one per listener, and
  each listener keeps the `SharedCfg` of its call. Each TLS call adds one
  endpoint for all its addresses. Endpoints are named `ntex-web-{tag}` after
  the configuration tag, or `ntex-web` with the default configuration

* web: A pooled request's previous head is returned to the head pool without
  being cleared a second time, and returning a request or a message head to
  its pool takes one thread-local lookup

* http: The cached `Date` header is refreshed by the first response after it
  is 500 ms old instead of by a 500 ms timer task, so a worker that serves
  requests is no longer woken by that timer twice a second

## [4.12.0] - 2026-11-30

* http: HTTP/1 requests whose `Host` value has bytes that cannot appear in a
  host and port, such as userinfo (`user@host`), a path, whitespace (a list of
  hosts) or non-ASCII bytes, are rejected with `400 Bad Request` without
  `HttpServiceConfig::set_host_validation`, see RFC 9112 §3.2

* web: The built-in application fallback answers `OPTIONS *` with `200 OK` and
  an empty body, see RFC 9110 §9.3.7. The built-in application and scope
  fallbacks answer an unmatched `CONNECT` with `501 Not Implemented`, see
  RFC 9110 §9.1. Custom fallbacks are unchanged

* `h1::Codec` decodes `h1::CodecMessage` instead of `Request`. The
  codec decodes the request body itself: a request without a body, or whose
  complete body arrived with the head, is returned as `CodecMessage::Request`,
  otherwise as `CodecMessage::RequestStreaming` followed by `PayloadChunk`
  messages and a `PayloadEof` that carries the last body bytes and trailers

* http: A malformed chunked request body received together with the HTTP/1
  request head is answered with `400 Bad Request` and the connection is closed,
  without calling the service

* http: An HTTP/1 request with an empty chunked body received together with its
  head has no payload

* http: HTTP/1 request body bytes received together with the head count toward
  the payload read rate

* http: An HTTP/1 keep-alive timer left armed during a request is kept when
  the next keep-alive wait starts within the timer second in which a restarted
  timer would get the same deadline, instead of restarting it after every
  request

* http: HTTP/1 request and client response payloads end with their last data
  or trailers item, the payload decoder is not called again with an empty
  buffer to report the end

* ws: Masked frames with payloads of up to 4 KiB are masked while they are
  copied into the write buffer, without a temporary copy of the payload

* http: HTTP/1 request decoding recognizes `GET`, `PUT` and `POST` methods and the
  raw request target policy without extra function calls per request

## [4.11.1] - 2026-11-27

* ws: `hash_key()` computes the `Sec-WebSocket-Accept` value about 3x faster

* client: Connections being opened count against the HTTP/1 connection limit,
  so concurrent requests to different hosts no longer open more connections
  than `ClientConfig::set_h1_connection_limit()` allows

## [4.11.0] - 2026-11-26

* http: An HTTP/1 service readiness error while no request is in progress is
  reported to the control service as `h1::control::Reason::NotReady`.
  Acknowledging it closes the connection without a response, so the peer no
  longer reads an unsolicited `500`

* web: The router's readiness callback no longer allocates per connection

## [4.10.1] - 2026-11-24

* http: Dropping a request or response head while the thread's message pool is
  full frees it directly instead of clearing it first

* ws: Text frame payloads shorter than 64 bytes are UTF-8 validated with an
  ASCII scan first, `simdutf8` validates such input with the slower
  `core::str::from_utf8`

* ws: Faster frame encoding and decoding. Data frames are encoded without
  nested calls, small unmasked data frames are written in one copy, frames up
  to 4 KiB are copied together with their header, and payloads that fit inline
  in `Bytes` are decoded with a single advance of the read buffer

* ws: `Codec` and `WsClientConfig` no longer validate single-frame text
  messages (`Frame::Text`) as UTF-8 by default. Enable validation with
  `Codec::validate_utf8(true)` or `WsClientConfig::set_validate_utf8(true)`.
  Fragmented text messages are always validated

## [4.10.0] - 2026-11-22

* http: HTTP/2 request `uri()` is origin-form and holds only `:path`;
  `:scheme` and `:authority` are available from the new `RequestHead::scheme()`
  and `RequestHead::authority()`, which `ConnectionInfo` and `guard::Host` use.
  Building the request no longer assembles an absolute URI from the pseudo-headers

* http: The HTTP/1 request decoder is inlined into the I/O decode path, so the
  decoded request head and payload are no longer copied through an extra return
  slot

* http: HTTP/2 responses scan header names once to find connection-specific,
  `content-length` and `date` headers instead of removing and looking up each
  by name

* http: HTTP/2 requests skip counting header fields when the ntex-h2 decoder
  limit (`Http2ServiceConfig::set_max_headers`) already enforces
  `HttpServiceConfig::max_headers`; requires ntex-h2 4.7.0

* http: HTTP/2 requests are validated and built before the per-stream future is
  created, so that future no longer keeps the h2 message and request target
  and drops from 832 to 504 bytes; the boxed pipeline call drops from 1080 to
  752 bytes and fits allocator small-size caches

* web: Route handler futures are built in place inside the router and route call
  futures instead of being returned by value and copied

* web: The default identity filter is skipped with an inlined direct call instead
  of a stored function pointer, so the request is no longer passed through memory

* web: Route matching is inlined and skips the guard check for routes without
  custom guards

* web: App router readiness no longer stores the context twice and the cached
  service skips its own readiness layer, so the pipeline readiness future drops
  from 1088 to 904 bytes and fits allocator small-size caches

* web: Handler futures with body extractors (`Bytes`, `Json`, `Form`) are smaller,
  so they fit the 32-word inline slot and are no longer boxed (for example
  `(Query, Bytes)` from 336 to 192 bytes on 64-bit)

* web: `Json`, `Form`, `String`, `Payload`, `Path`, `Query`, `HttpRequest` and `()`
  extractors return plain futures instead of `async fn` state machines, so
  extractor futures are smaller (for example `Json<T>` from 152 to 88 bytes and a
  `Json` handler future from 240 to 176 bytes on 64-bit). Config and content-type
  checks now run when the extractor future is created

* web: The app and app router call futures no longer store the request and
  context twice, and the app builds the web request before the inner call
  instead of inside an `async` block, so the boxed HTTP/1 pipeline call drops
  from 728 to 504 bytes and fits allocator small-size caches

* ws: Masking processes payloads in unaligned 8-byte words, so it no longer
  branches on alignment; small packed frames mask about twice as fast

* http: The cached `date` header is read and written without `unsafe` code,
  and the unused hidden `DateService::bset_date_header()` is removed

* http: JSON bodies (`HttpResponse::json()`, the `web::types::Json` responder,
  client `send_json()`) and JSON payloads (the `web::types::Json` extractor, client
  `ClientResponse::json()`, `web::test::read_response_json()`) are encoded and
  decoded with `sonic-rs` by default; `web::test::TestRequest::json()` uses the
  same path instead of copying a `String`. Both backends serialize directly into
  a `BytesMut` with 256 bytes of initial capacity instead of a `Vec<u8>` that is
  copied into `Bytes`; requires ntex-bytes 1.16.1

* Add `serde` feature that encodes and decodes JSON bodies with `serde_json`
  instead of `sonic-rs`. `serde_json` remains a dependency, and
  `serde_json::Error` and `sonic_rs::Error` both keep `ResponseError` and
  `WebResponseError` impls that render 500

* `http::error::JsonError` and `web::error::JsonError` are an opaque
  ntex type instead of an alias for `serde_json::Error`, and the client and web
  `JsonPayloadError::Deserialize` variants hold it. It provides `line()`,
  `column()`, `is_io()`, `is_syntax()`, `is_data()`, `is_eof()` and `From` impls
  for both backend errors. Custom error domains must implement
  `WebResponseError` for `JsonError` instead of `serde_json::Error` to use the
  `Json<T>` responder

## [4.9.3] - 2026-11-19

* web: Handler futures are stored using `ntex_service::dev::InlineFuture`, futures
  of up to 32 machine words stay inline, larger futures are boxed, both are built
  in place

* http: The per-request HTTP/2 service future is smaller (1328 to 992 bytes on
  64-bit), so its allocation stays under 1 KB

## [4.9.2] - 2026-11-17

* http: `RequestHead::take_io()` returns `None` when called from filter callbacks of
  the connection, instead of taking the I/O while the dispatcher borrows it

* web: `web::ws::start()` and `web::ws::start_with()` keep the connection's I/O
  configuration, including its tag, metrics, buffer settings and tracker. Only
  keep-alive and the first-frame read timer are disabled, so the server's write
  timeout, shutdown timeout and frame read rate now apply to WebSocket
  connections instead of `IoConfig` defaults

## [4.9.1] - 2026-11-17

* http: Faster decoding of small HTTP/1 chunks; at most 1024 chunks are merged
  into one payload item

* http: The HTTP/1 request payload reader yields to the runtime after decoding
  8192 merged small chunks in one poll, large chunks are decoded without a yield

* http: The HTTP/1 decoder rejects a request with `Connection: upgrade` and
  `Upgrade: websocket` that does not use the `GET` method with `400 Bad Request`

* http: `HttpServiceConfig` enables a ten-second write timeout by default, HTTP/1
  connections that stay write-backpressured longer are closed; use
  `set_write_timeout(Seconds::ZERO)` to disable it

## [4.9.0] - 2026-11-15

* http: Add `Payload::take_trailers()` to take trailer fields without copying them

* http: Return unread HTTP/2 trailer maps to the `ntex-h2` header map pool

* client: HTTP/2 requests build their header map from the `ntex-h2` header map pool,
  and the response head returns its unused map to it

* ws: Unmask payloads shorter than 8 bytes, and unaligned payload edges, without `memcpy`

* http: The HTTP/2 control service is not set by default; without one the default
  action is applied to each control event without a service call

* http: The HTTP/1 decoder rejects request targets with raw non-ASCII bytes with
  `400 Bad Request` (RFC 9112 §3.2)

* http: The HTTP/1 decoder rejects HTTP/1.1 requests without a `Host` header with
  `400 Bad Request` (RFC 9112 §3.2)

* http: The HTTP/1 decoder rejects requests with more than one `Host` header with
  `400 Bad Request` regardless of `HttpServiceConfig::set_host_validation()`
  (RFC 9112 §3.2)

* http: The HTTP/1 decoder rejects requests with an empty `Host` header with
  `400 Bad Request` unless the request target is in absolute or authority form
  (RFC 9110 §4.2.1)

* http: HTTP/1 and HTTP/2 reject asterisk-form (`*`) request targets for methods other
  than `OPTIONS` with `400 Bad Request` regardless of the request-target settings
  (RFC 9112 §3.2.4, RFC 9113 §8.3.1)

* http: The HTTP/1 decoder rejects a request method longer than the start-line limit
  with `400 Bad Request` instead of `414 URI Too Long`

## [4.8.0] - 2026-11-12

* http: Skip UTF-8 validation and the query search of ASCII request targets, and UTF-8
  validation of `Content-Length` values, in the HTTP/1 decoder

* ws: Add server-side `permessage-deflate` negotiation with `DeflateConfig::negotiate()`

* web: `web::ws::start()` and `web::ws::start_with()` accept `permessage-deflate` if it is
  enabled with `HttpServiceConfig::set_ws_deflate()`

## [4.7.1] - 2026-11-11

* Add `RequestHead::stream` to enable stream view in http services

* HTTP/1 server writes a response body of up to 4 KiB together with the
  response head, for `Bytes` and `Body::Bytes` bodies

## [4.7.0] - 2026-11-09

* Security: the default OpenSSL HTTP client (`Client::new()`, `ClientBuilder::new()`) now
  verifies server certificates against the system trust store and checks the hostname;
  previously it accepted any certificate. To trust a private root or a self-signed test
  certificate, pass your own `SslConnector` to `ClientBuilder::openssl()`

* Fix client connection pool ignoring `ClientRequest::address()`: pooled
  connections are now keyed by authority and address override, so a request
  with another address (or none) no longer reuses a connection to a
  different server

* Fix client dropping header values when merging: every value of a
  multi-value `ClientConfig::set_header()` default is now sent (previously
  only the first), and `ClientRequest::cookie()` merges all raw `Cookie`
  headers into the single `Cookie` header instead of keeping only the first

* HTTP/1 client requests now honor settings that were silently ignored:
  `version(Version::HTTP_10)` is sent as `HTTP/1.0` (other versions are sent
  as `HTTP/1.1`; HTTP/2 connections always use `HTTP/2`); the `close`,
  `keep-alive` and `upgrade` options of a raw `Connection` header set the
  connection type like `set_connection_type()`; and a streaming body with a
  `Content-Length` header is sent with that length instead of chunked coding.
  A request body longer than its declared length now fails with
  `EncodeError::InvalidLength` instead of being cut off

* Client `body()` and `json()` no longer check `Content-Length` for bodiless
  responses (`HEAD` requests, `204`, `304`). They now return an empty body
  instead of failing with `Overflow` or `UnknownLength`. With response
  decompression enabled, such responses also keep their `Content-Encoding` and
  `Content-Length` headers

* Document that `HttpService` application and control factories are
  instantiated per connection; build expensive or shared state per worker

* `web::types::Form` decodes percent-encoded and raw bytes with the request
  charset (`caf%E9` with `charset=windows-1252` is `café`) and fails with
  `UrlencodedError::Parse` on bytes invalid in that charset, including invalid
  UTF-8, instead of substituting replacement characters

* `web::error::PayloadError::Payload(Overflow)` renders
  `413 Payload Too Large`, so `Bytes` and `String` extractors over the
  `PayloadConfig` limit answer 413 instead of 400

* `HttpServiceConfig::set_max_headers` is enforced for HTTP/2 requests: a
  stream with too many header fields (repeated names count separately) is
  answered with `431 Request Header Fields Too Large` and the connection stays
  open. `h2::Http2ServiceConfig::set_max_headers` still applies first

* HTTP/1 streaming bodies sent without chunked coding (`no_chunking()` or
  HTTP/1.0) are framed by a declared `Content-Length`: extra bytes are dropped,
  a short body fails with `EncodeError::UnexpectedEof`, and keep-alive is
  preserved. Repeated or non-numeric values fail with the new
  `EncodeError::InvalidLength`. Applies to server responses and client requests

* `ws::WsClient` rejects `wss` and `https` URIs with the new
  `WsConfigError::TlsRequired` when no TLS or custom connector is installed;
  previously the handshake silently ran over plain TCP

* With request-target normalization enabled, absolute-form targets lose the
  scheme's default port (`https://h:443/` becomes `https://h/`) and escapes of
  reserved characters such as `%3B` are no longer decoded (urly 1.3.0)

* `middleware::DefaultHeaders` no longer implements `Clone`, and configuring it
  after creating a middleware from it no longer panics. A header set several
  times now emits all its values when the response lacks that name; previously
  only the first value was sent

* `ResponseBuilder::cookie()` and `del_cookie()` identify cookies by name, path,
  and domain, so same-name cookies with different scopes are all sent; cookies
  are emitted in insertion order. `del_cookie()` keeps the cookie's path and
  domain, which must match the ones it was set with. `HttpMessage::cookies()`
  skips malformed request cookie pairs and `ClientResponse` skips malformed
  `Set-Cookie` headers instead of failing all cookies

* `ResponseBuilder::from(&ResponseHead)` keeps the connection type and moves the
  head's extensions into the builder. `InternalError::from_response()` renders the
  stored response on every call; in-memory bodies are repeated, a streaming body
  is sent once and later renders get an empty body

* web: `ConnectionInfo` ignores `Forwarded` and `X-Forwarded-*`
  headers by default; configure them with `WebAppConfig::set_forwarded()` and
  `ForwardedPolicy::{ignore, trust_all, trust_proxies, trust_fn}`. Trusted-proxy
  policies use the headers only from a trusted peer and pick the nearest
  untrusted hop. `Forwarded` values are parsed per RFC 7239 and unquoted. To
  restore the previous behavior use `ForwardedPolicy::trust_all()`

* web: `Compress` adds `Vary: Accept-Encoding` to responses whose encoding it
  negotiates, and picks `identity` when the client weights it (explicitly or
  via `*`) strictly above every supported compression

* `HttpRequest::url_for()` validates elements against their path segment patterns
  (`{id:[0-9]+}`, non-empty for `{id}`) and fails with
  `UrlGenerationError::InvalidElement`, and rejects unused elements with
  `UrlGenerationError::TooManyElements`; `UrlGenerationError` is now
  `#[non_exhaustive]`. Registering a resource name twice within the same scope or
  application panics. Requires `ntex-router` 2.3.0.

* `web::ws::start()` and `WsConnection::start()` answer a ping with a pong and
  echo the peer's close when the frame service returns `None`; a pong already sent
  through the sink is not repeated, and nothing is answered after a close was sent.
  `WsConnection::receiver()` now also answers pings. `start_with()` still sends no
  automatic replies.

* `ws::Codec` validates incoming text messages as UTF-8, including
  characters split between fragments, and limits the total payload of a message
  to 4 MiB, both failing the connection with `ProtocolError::InvalidUtf8` or
  `ProtocolError::Overflow`. Configure with `Codec::validate_utf8()` and
  `Codec::max_message_size()`, or `WsClientConfig::set_validate_utf8()` and
  `set_max_message_size()`. A codec with `max_size()` above 4 MiB needs a larger
  message limit to accept single-frame messages of that size.

* `guard::Host(..).scheme(..)` fails closed. A request that carries no
  scheme (origin-form target without a scheme in `Host`, or a `CONNECT` authority)
  no longer matches a guard that requires one.

* HTTP/1 server reports a peer close in the middle of a request head or body as
  `PeerGone` with an `UnexpectedEof` error and `CloseReason::Io`, instead of a clean
  disconnect; request and client response payloads cut off while undecodable bytes
  remain (for example a partial chunk header) fail with
  `PayloadError::Incomplete(Some(UnexpectedEof))`

* `web::test::TestRequest::to_request()` now keeps the configured peer address;
  `param()`, `state()`, and `app_value()` are documented as not applying to it

* Add `HttpServer::acceptors()` to set the number of accept threads

* Breaking: `App::with_config()` and `WsClient::new()` no longer accept a borrowed
  config (`&WebAppConfig`, `&WsClientConfig`), which silently discarded its settings;
  pass it by value or as a `SharedCfg` (ntex-service 5.8.0).

* web: Document that `Option<T>` extractors turn malformed and oversized input
  into `None` and run the handler, and show how `Result<T, T::Error>` can
  accept missing input while still rejecting invalid input

* client: Document the phase each timeout covers. `disable_timeout()` and
  `ClientRequest::timeout()` bound only the wait for the response head, the
  payload timeout stays active, and waiting for a pooled connection and
  sending the request body have no client timeout

* add `http::error::PayloadError::AlreadyTaken`. Client
  `ClientResponse::body()`, `json()` and the response stream now report it
  when the payload was already taken, including by a dropped, unpolled body
  future, instead of returning an empty body. Responses without a body still
  read as empty bytes

* web: Document that a failed body extractor wrapped in `Option<T>` or
  `Result<T, E>` may have consumed the body, and the single-read `Bytes`
  fallback pattern

* web: Fix `App::route()`, `Scope::route()` and `ServiceConfig::route()` for
  routes with several methods; they were promoted as conjunctive resource
  guards, so a GET-or-POST route never matched

* web: Document that `Responder::with_status()` and `(T, StatusCode)` also
  override error statuses of a `Result`; map the `Ok` value to set a success
  status only

* web: A `JsonConfig::content_type()` predicate now replaces the built-in JSON
  content-type check instead of extending it; include `*/json` and `*/*+json`
  in the predicate to keep accepting them

* web: Rename `WebAppConfig::set_state()`/`state()` to `set_value()`/`value()`
  and `HttpRequest::app_state()`, `WebRequest::app_state()` and
  `TestRequest::app_state()` to `app_value()`; the old names are deprecated.
  Extractor configs (`JsonConfig`, `FormConfig`, `PayloadConfig`) are read only
  from this store, not from `AppState`

* http: Add `HttpServiceConfig::set_request_target_validation()` to reject
  malformed request targets without normalizing valid ones

* client: Return an error from `send` instead of panicking when
  `ClientRequest::query` makes the URI longer than 65535 bytes

* http: A zero keep-alive timeout passed to `HttpServiceConfig::set_keepalive()`
  (`0`, `Seconds::ZERO` or `KeepAlive::Timeout(Seconds::ZERO)`) now disables
  persistent connections, like `set_keepalive_timeout(Seconds::ZERO)`; use
  `KeepAlive::Os` for persistent connections without an idle timeout

* http: Saturate `usize` keep-alive conversions at `u16::MAX` seconds instead
  of wrapping

* web: Add `CustomResponder::set_header()` to replace header values; repeated
  `with_header()` calls keep adding values

* web: Re-export `CustomResponder` as `web::CustomResponder`

## [4.6.1] - 2026-11-07

* http: Fix HTTP/1 not shutting down per-connection application and control services

* http: Add fast path for payload parsing

* web: Fix resource shutdown not reaching its filter, routes, and default service

* web: Use resource id indexed vec for route service cache

* web: Fix request pool aliasing when a request extension drops another
  request, and a panic when a request is dropped during thread-local teardown

* web: Bypass default identity filter

* web: Dispatch routes of resources without middleware, filter, or fallback directly from the router

* web: Do not clone app config for pooled requests

* web: Store small handler futures inline

## [4.6.0] - 2026-11-04

* server: Test-server service factories now receive worker state. Replace
  `async || service` with `async |_| service`; state-initialization closures
  remain zero-argument.

* web: Add compiler diagnostics for invalid handlers, extractors, error types,
  and application state

* web: Add `middleware::from_fn()` for closure middleware with inferred types,
  `async |req, next| next.call(req).await`

* web: Default `ServiceConfig` state to `()`, `fn config(cfg: &mut web::ServiceConfig)`

* Hide `forward_bind!`, `forward_ready!`, and `forward_shutdown!` re-exports from
  docs, use `forward!`

## [4.5.0] - 2026-10-31

* web: Make request-target validation and normalization opt-in with
  `HttpServiceConfig::set_request_target_normalization(true)`. HTTP/1 and HTTP/2
  validate and normalize during decoding, before application middleware, filters
  and routing. Both are disabled by default. Mandatory protocol/representation
  checks remain enabled. Test request builders preserve unvalidated targets;
  `urly::Url::validate_target()` and `urly::Url::normalize()` remain available
  for explicit processing.

* http: Disable HTTP/1 Host-header validation by default. Enable it independently
  of request-target validation with `HttpServiceConfig::set_host_validation(true)`.

* http: Wait for application readiness before reading HTTP/1 request heads,
  pausing transport reads and read deadlines while preserving active payload delivery.

* service: Rename `ServiceBinding` and `ServiceBindingMiddleware` to
  `ReadyBinding` and `ReadyBindingMiddleware`, retaining both old names as
  deprecated compatibility aliases.

* web: Share one readiness callback across each router's cached handlers, filter,
  and default service, identifying handlers through per-scope callback data.

* service: Expose `ReadyLink` and explicit cross-pipeline readiness subscriptions.
  `ReadyBinding` scopes are now allocated in their first pipeline; share a
  `Pipeline` or `PipelineState` rather than a binding across separate pipelines.

* web: Aggregate readiness across the filter and all cached route and default
  handlers. Give each cached service its own readiness scope and recheck
  notified handlers while retaining constant-time cached readiness.

* Add `web::service::method` for allowed method restrictions on web services

## [4.4.2] - 2026-10-30

* Attempt to fix docs.rs build

## [4.4.1] - 2026-10-27

* Fix builds with the ws feature disabled - #1153

## [4.4.0] - 2026-10-21

* Expose `service::ReadyCallback` and `on_notify` registration on `BindCtx`,
  pipelines, and bindings for observing explicit readiness notifications.
  Delivery reuses registered storage and coalesces nested callbacks on active
  scopes without skipping readiness invalidation.

* Deprecate `Ctx::call_nowait` in favor of cache-aware `Ctx::call`. The legacy
  method retains its readiness bypass during compatibility.

* Forward initialization-time readiness binding through service adapters.
  Lazy web routes and default services use `Ctx::create` to bind their
  dependencies to the current scope before first use.

* Add `tracker` feature, memory attribution of read buffers with
  `IoConfig::set_buf_tracker()`. Re-export `BytesTracker` and
  `BytesTrackerSnapshot` in `ntex::util`

* Add `HttpServer::load_balancing()`. New connections go to the worker on the
  CPU that receives their packets (the RSS CPU on Windows, `SO_INCOMING_CPU`
  on Linux) unless it is busier, and to the least loaded worker otherwise
  (`LoadBalancing::IncomingCpu`, the default). Use `LoadBalancing::RoundRobin`
  for the previous behavior

* Add `HttpServer::affinity()`, `enable_affinity()` is deprecated and does
  nothing. Workers are
  placed on physical cores first. Affinity is now enabled by default:
  `Affinity::Soft` (preferred CPU, no pinning) on Windows, `Affinity::Core` on
  other platforms

* http: The HTTP/1 dispatcher reports the connection close reason to
  `IoRef::set_close_reason()`

* The default number of workers counts the CPUs of all processor groups on
  Windows, it was limited to 64 before

* Replace `nanorand` with `fastrand` for WebSocket keys and frame masks, and
  update to ntex-h2 4.3.0, which does the same. `nanorand` does not link
  `advapi32` on Windows (unresolved `SystemFunction036`), it was only linked
  through `core_affinity` before

* http/1: Use `IoRef::is_filter_paused()`, a filter chain that is not ready pauses reads only

## [4.3.0] - 2026-10-15

* ws: Add `permessage-deflate` extension support (RFC 7692) to the client and
  the codec, enabled with `WsClientConfig::set_deflate()` and the `compress`
  feature #1062

## [4.2.0] - 2026-10-10

* http: Reduce the `zstd` encoder of a streaming response from 2MiB to 1.5MiB,
  text compresses about 1% larger. Document encoder memory usage

* http: Use the `zlib-rs` backend for `gzip` and `deflate`. Decoding is
  1.4-2.8 times faster and encoding 20-35% faster than with `miniz_oxide`.
  Text compresses about 7% larger, incompressible data grows by up to 5.5%

* http: Encode `zstd` chunks of 128KiB and larger on the blocking thread pool,
  up to 384KiB per task. A 512KiB chunk took about 1.5ms on the I/O thread

* http: Limit the `zstd` encoder window to 512KiB. A response body of unknown
  size no longer allocates 3.6MiB of encoder state

* http: Release the encoder state once a compressed body ends, not after all
  of its output is sent

* web: Document that `web::types::Payload` yields the request body without
  decompressing it

* web: Bodies read by the `Json`, `Form` and `Bytes` extractors, and client
  response bodies, no longer keep unused buffer space alive

## [4.1.0] - 2026-10-09

* Fix build of `rustls` feature without `openssl`, restore `webpki-roots` dependency

* http/2: Avoid two redundant authority splits when building request URLs

* web: Type-erase the app factory in `test::server_with()` to reduce test
  compile time

* http: Add `zstd` content encoding and decoding to the `compress` feature

* client: Send `zstd` in the default `Accept-Encoding` header

* http: Encode chunks on the current thread below 16KiB for gzip and deflate
  and 512KiB for zstd, and decode below 128KiB and 512KiB respectively. Larger
  chunks go to the blocking thread pool

* web: Honour `q` values in `Accept-Encoding` in the `Compress` middleware.
  Encodings with `q=0` are no longer used, `*` covers unlisted encodings,
  repeated headers are combined, and `x-gzip` is treated as `gzip`

* http: Limit the memory of all `zstd` decoders to 512MiB. Windows up to 512KiB
  are not counted, a frame that needs more memory than is left fails to decode

* http: Pass a known body size to the `zstd` encoder, which then uses a smaller
  window and stores the size in the frame

* http: Send response bodies with a known size below 1KiB uncompressed

* http: Encode large response chunks on the blocking thread pool in parts of
  256KiB for gzip and deflate and 1MiB for zstd, and send the output of each
  part before encoding the next, instead of buffering the whole output

* http: Decode up to 256KiB of output per blocking task instead of a single
  32KiB chunk, so a large payload needs about 8 times fewer pool tasks

* http: Compress and decompress directly into the output buffer. The `flate2`
  and `zstd` writers kept a 32KiB buffer per stream and copied it again into
  the output. Encoded and decoded chunks are now at most 32KiB each

* http: A truncated or empty `deflate` body now fails to decode, as `gzip` and
  `zstd` bodies already did

* Require `flate2` 1.1.3 or newer

* http: Flush the compressed output when a streamed response body has no
  data ready, so the client gets what was sent so far, for example server-sent
  events. Bodies that are always ready are not flushed

* http: Refactor the content encoder and decoder to share one compression
  loop for all encodings, no behavior change

## [4.0.0] - 2026-10-08

* web: Percent-encode values substituted by `HttpRequest::url_for()` so they
  cannot change the generated URL structure

## [4.0.0-beta.18] - 2026-10-06

* http: h1 dispatcher calls services with readiness check, `call_nowait()` is removed

## [4.0.0-beta.17] - 2026-10-05

* web: The authority of an absolute-form request target takes precedence over the `Host`
  header in `ConnectionInfo::host()` and the `Host` guard, RFC 9112 section 3.2.2

* web: `ConnectionInfo::host()` skips `Forwarded`, `X-Forwarded-Host` and `Host` values that
  are not a valid `host[:port]`, and omits userinfo of the request target

* http: Reject userinfo in an absolute-form request target and in the http/2 `:authority`,
  and an empty http/2 `:authority` host

* client: The http/2 `:authority` omits the scheme's default port, like the `Host` header

* http/1: Suspend keep-alive, request-head and payload read timers while the filter chain
  pauses reads, and the write timeout while it pauses writes, the peer is not charged for
  the pause

## [4.0.0-beta.16] - 2026-10-05

* http/2: Pooled request header maps are handed back to the h2 decoder, one allocation less
  per request

* Use `urly::Url` instead of `http::Uri` for `RequestHead::uri`, `HttpRequest::uri()`,
  the HTTP client and the WebSocket client. Client connectors use `Connect<Url>`

* HTTP client and WebSocket client report an invalid url as `InvalidUrl::Parse` and
  `WsConfigError::Parse`, replaces `InvalidUrl::Http` and `WsConfigError::Http`

* http/1, http/2: Request-target is normalized, dot segments are removed and a fragment
  is dropped. An origin-form path starting with `//` is a path, not an authority

* http/1: Validate `Host` header with `urly`, out of range ports, invalid IPv4/IPv6
  addresses and IPv6 zone ids are rejected

* http/2: The last chunk of a sized response body ends the stream, no empty `DATA` frame
  is sent

* http/2: Build request uri, `content-length` and `date` response headers without
  per-request formatting allocations

* http/2: Response headers are sent from the pooled response head, the header map is
  not reallocated per response

* http/2: Build absolute-form and CONNECT request urls without an intermediate `String`

* Pooled request heads and web requests release the request uri and headers, so they
  do not keep the connection read buffer alive

* http/1: Request heads are not decoded during write back-pressure, request payload is
  still read

* http/1: Fix headers read rate undercounting bytes consumed by a partial request head
  decode

* http/1: Check for buffered input with `IoRef::read_dst_size()` in the server and client,
  the check no longer changes the read state

* http/1: A response with a declared length is complete once its last byte is encoded, the
  body is not polled for its end. A response without body bytes, for example to a `HEAD`
  request, does not poll its body

* http/1: Response output is flushed only during write back-pressure

* Check for buffered input with `IoRef::read_dst_size()` in the http/1 server and client,
  the check no longer changes the read state

* http/1: A response with a declared length is complete once its last byte is encoded, the
  body is not polled for its end. A response without body bytes, for example to a `HEAD`
  request, does not poll its body

* http/1: Response output is flushed only during write back-pressure

## [4.0.0-beta.14] - 2026-10-01

* Use `urly` for URL generation and cookie encoding, `HttpRequest::url_for()`
  returns `urly::Url`. Remove the `url` feature, `urly` is re-exported as
  `ntex::url`

* Migrate to `ntex-service` 5 and its typed service state model. Service
  factories and middleware now receive state instead of a configuration
  parameter, `Service::poll()` is removed, and services use asynchronous
  `ready()` and `shutdown()` lifecycle methods

* Refactor `Pipeline` and middleware APIs around state binding and lifecycle
  management

* Redesign web application state. Add the `State` trait, `AppState<T>`,
  `WebAppConfig`, request-local state, and support for constructing web
  applications with server-created state

* Refactor web error handling around state-aware `WebResponseError` and
  `WebError` types. Error rendering no longer receives an `HttpRequest`, and
  service initialization errors use `Failure` and `IntoFailure`

* Redesign the HTTP client, including its builder, configuration, connectors,
  connection pool, request sender, and HTTP/2 integration

* Refactor HTTP server service construction, control handling, shutdown, and
  application-state creation

* `web::ResourceMap::url_for()` on a nested scope map resolves names of parent and sibling
  scopes, parent names were prefixed with the nested scope path and sibling names were not found

* `web::test::TestServerConfig::listener()` does not bind the configured port, the web test
  server bound it anyway and panicked if the port was in use

* Add `Payload::trailers()`, HTTP/1 chunked and HTTP/2 request trailers and HTTP/2 client
  response trailers are available after the payload is complete, they were dropped;
  `h1::Payload` is a struct that dereferences to `bstream::Receiver`, new
  `PayloadItem::Trailers` item, chunked trailer fields must be `name: value` lines

* HTTP/2 payload read that returns a chunk does not register the reader waker, new data woke
  a reader that was not waiting

* HTTP/2 payload read does not wake the client payload task when no data is available,
  the task was polled for nothing on every pending read

* HTTP/2 `304 Not Modified` response has no body, it was sent with `content-length: 0` or
  with the body `DATA` frames

* `CustomResponder` returns `500` for an invalid `with_header()` name or value, it was
  silently ignored; repeated `with_header()` calls for the same name keep all values, only
  the last one was kept

* HTTP/2 response body error resets only its stream with `INTERNAL_ERROR`, it closed the whole
  connection with `GOAWAY`, a failed send on a closed stream no longer fails the connection

* Remove unused `H2Error::Stream`, `H2Error::Operation`, `H2Error::MissingPseudo` and
  `H2Error::Uri`, stream-level failures are not connection errors

* HTTP/2 request with a malformed uri is answered with `400 Bad Request`, it closed the whole
  connection with `GOAWAY`, see RFC 9113 section 8.1.1

* HTTP/2 payload keeps the first error, a stream reset was reported as
  `PayloadError::Incomplete` when the sender was dropped

* HTTP/2 payload ends after an error, the next read returned `Pending` forever instead of `None`

* HTTP/2 request payload ignores empty non-final `DATA` frames, they are not flow controlled
  and each one was queued as an empty body chunk without bound

* HTTP/2 connection is closed with `GOAWAY` `ENHANCE_YOUR_CALM` after 10 consecutive empty non-final `DATA` frames,
  new `H2Error::EmptyDataFrames` error

* Remove the deprecated `neon` feature, it had no effect

* Remove the `neon-iocp` feature, it had no effect, Windows always uses IOCP

* `Client::request_from` copies every value of multi-value headers, only the first value
  was copied

* HTTP/1 dispatcher closes the connection when a response body stream fails, an error
  response was written into the incomplete response body

* `Json` extractor rejects a request with an invalid `Content-Length` header with
  `JsonPayloadError::Payload(PayloadError::UnknownLength)`, the header was ignored and the body
  was read up to the limit

* Reduce per-request allocations in `Logger`, `Compress`, `ConnectionInfo` and `Form`
  content-type check, `Logger` no longer clones its format for every request

* HTTP/1 dispatcher stops polling a response body once the connection is closed or failed,
  an always ready body was polled without bound and its chunks discarded

* HTTP/1 dispatcher stops polling a response body once its declared length is sent or the
  response has no body, such as a `HEAD` response, the rest of the body was polled and discarded

* Response body encoder stops after the end of the body stream, an empty final chunk left it
  unfused and the next poll went back to the finished body

* `Compress::default()` negotiates only encodings the encoder supports, a browser
  `Accept-Encoding` listing `br` selected brotli and the response was sent uncompressed

* `Bytes`, `String`, `Json` and `Form` extractors return a single-chunk body without copying
  and size the buffer from `Content-Length` instead of a fixed 8 KiB allocation

* HTTP/1 server keeps reading the request payload after the response is sent until the payload
  completes, a payload that was still held by the application was decoded as the next request
  once its first part was received

* HTTP/1 response carries `connection: close` if the request payload was dropped unread while
  the service was running, the connection was closed without announcing it

* HTTP/1 server rejects an asterisk-form request target for methods other than `OPTIONS`

* HTTP/1 server accepts an authority-form request target only for `CONNECT`, and requires it for `CONNECT`

* HTTP/1 dispatcher drops an idle streaming response body and closes the connection when the client
  half-closes it and has no pipelined requests; `HttpServiceConfig::set_half_close(true)` keeps
  the previous behavior

* `h1::Codec::upgrade()` is removed, use `Request::upgrade()` of the decoded request

* HTTP/1 dispatcher observes a connection failure while the response body is pending, a streaming
  response kept the connection and its body until the body produced the next chunk

* HTTP/1 `101 Switching Protocols` response body is sent without framing, a body of a response to
  a request without upgrade was chunk encoded or cut at its length

* HTTP/2 client stops sending the request body when the stream is reset or the connection closes,
  a streaming body that waited for data kept the upload task and the connection busy

* HTTP/2 server passes `Expect: 100-continue` requests to the control service as
  `h2::Control::Expect`, the default ack sends `100 Continue`, the client waited for the expect timeout

* HTTP/2 server replaces an informational (`1xx`) application response with `500`, the response
  ended the stream with an interim status

* HTTP/2 payload releases the flow-control capacity of the final DATA frame when the data is read

* `ws::WsSink::on_disconnect()` returns `io::Waiter<'static>`, `io::OnDisconnect` is removed

* WebSocket client handshake errors carry the client's service name, before it was only set on
  configuration errors

* `ws::WsSink::send()` waits while write back-pressure is enabled before queueing a data message,
  a fast sender grew the write buffer without bound

* HTTP/1 encoder writes the status line and each header line with one copy and skips the
  extra headers lookup when there are none

* HTTP/1 decoder splits header names and values off the read buffer directly, without splitting
  each header line first

* WebSocket client sends every value of a multi-valued handshake header, before only the first
  one was sent

* HTTP client `JsonBody` returns `PayloadError::UnknownLength` for an invalid `Content-Length`
  header, as `MessageBody` does

* HTTP client `ClientRequest::timeout(Millis::ZERO)` disables the response timeout for the request,
  as `ClientConfig::set_response_timeout(Millis::ZERO)` does, it used the client-wide timeout

* Web renders HTTP client `ClientError::Timeout` as `504 Gateway Timeout`

* HTTP client reports an invalid request URI as `ClientError::Url(InvalidUrl::Http)`

* Remove unused HTTP client error variants `ClientError::TunnelNotSupported`,
  `ConnectError::Timeout`, `ConnectError::SslError` and `ConnectError::SslHandshakeError`

* WebSocket handshake accepts only version 13, a rejected version is answered with
  `Sec-WebSocket-Version: 13`

* `web::ws::start()` sends the handshake error response and closes the connection when the
  handshake of an upgrade request fails, before the handler's response was sent

* HTTP client `TestResponse` adds a separate `Set-Cookie` header per cookie, including cookie
  attributes

* HTTP client `basic_auth()`, `bearer_auth()` and `content_length()` replace an existing header,
  `ClientConfig::set_basic_auth()` and `set_bearer_auth()` replace a configured `Authorization` header

* HTTP client removes `Content-Encoding` and `Content-Length` headers of a decompressed response

* HTTP/1 validates a partially received chunk-size line incrementally, the line was parsed
  from the start on every read

* HTTP/1 writes the chunk size line without `fmt` formatting

* Remove unused `EncodeError::Fmt`

* HTTP/1 applies the default control actions without calling a control service, unless one
  is provided with `H1Service::control()` or `HttpService::h1_control()`

* HTTP/1 does not restart the keep-alive timer for every request of a persistent connection

* HTTP/1 client does not add a `Date` header to requests

* HTTP/1 client does not use chunked coding for HTTP/1.0 requests, a streaming request body
  without chunked coding and `Content-Length` header fails with new `EncodeError::UnknownLength`,
  the body was sent without framing

* HTTP/1 client sends `content-length: 0` for `POST`, `PUT` and `PATCH` requests without a body

* HTTP/1 client treats a `2xx` response to `CONNECT` as a tunnel, framing headers are ignored,
  the payload is read until connection close and the connection is not reused, the connection
  was returned to the pool

* HTTP/2 client does not send connection-specific headers `Upgrade`, `Keep-Alive`, `Proxy-Connection`
  and `TE` other than `trailers`, extra headers are filtered too, a `Host` header is not sent,
  `:authority` of the connection is used

* HTTP/2 client omits the userinfo from `:authority`, credentials of the request uri were sent

* HTTP/2 client skips interim `1xx` responses, an interim response was returned as the
  final response

* HTTP/1 client sends `CONNECT` requests in authority-form (`host:port`), the path
  was sent instead

* HTTP/1 parses `Transfer-Encoding` as a list of codings. A request with codings other than
  final `chunked` is rejected with `501 Not Implemented` (new `DecodeError::UnsupportedTransferCoding`),
  a response with final `chunked` is framed by chunked coding and a response without final
  `chunked` is delimited by connection close, such messages were rejected

* HTTP/1 parses an incomplete start line incrementally, an invalid start line is
  rejected as soon as the bad byte arrives instead of after the line end

* HTTP/1 treats every '101 Switching Protocols' response as an upgrade, a response without
  `.upgrade()` kept the connection reading HTTP/1 requests

* `ResponseHead::reason()` returns an empty reason phrase for a status code without a
  canonical reason, HTTP/1 sent `<unknown status code>` as the reason phrase

* HTTP/1 matches `Expect: 100-continue` case-insensitively, any value starting with `100-`
  was taken as `100-continue`

* HTTP/1 merges small chunks of a chunked payload into payload chunks of up to 16KiB, a
  payload of tiny chunks was buffered as a separate item per chunk

* HTTP/1 sends `content-length: 0` for responses without a body size, such responses
  were sent without framing headers

* HTTP/1 does not send `transfer-encoding: chunked` in `101 Switching Protocols` responses

* HTTP/1 sends responses to HTTP/1.0 requests with the `HTTP/1.1` status line, as
  RFC 9110 section 2.5 recommends, and a non-persistent response includes `connection: close`.
  Chunked coding is still not used for HTTP/1.0 clients

* HTTP/1 replaces informational (1xx) service responses, except `101 Switching Protocols`,
  with `500 Internal Server Error`, an interim response was sent as the final response

* HTTP/1 limits the trailer section of chunked payloads to 4KiB, trailer fields were
  skipped without limit

* HTTP/1 rejects requests with `Transfer-Encoding: identity`, the obsolete coding was
  accepted and a request with `Content-Length` was framed by its length

* HTTP/1 upgrades the connection only if the request contains both `Upgrade` and
  `Connection: upgrade`, otherwise the upgrade is ignored

* HTTP/1 rejects chunk extensions that contain control characters other than HTAB, a bare
  LF in a chunk extension was accepted

* HTTP/1 rejects requests with `400 Bad Request` if they contain multiple or invalid `Host`
  headers, and HTTP/1.1 requests without `Host`, use `HttpServiceConfig::set_host_validation()`
  to disable

* Payload decoder limits decompressed chunks to less than 96KiB, before a single compressed
  chunk was decompressed at once and a small gzip or deflate body could allocate
  gigabytes before payload size limits applied, the decoder ends the stream after
  a decoding error

* `Response::take()` copies the response head without extensions, before both responses
  shared the head and modifying either of them panicked

* HTTP/1 limits the request or status line to 16KiB, configurable with
  `HttpServiceConfig::set_max_start_line_size()`, a longer request line is rejected with
  `414 URI Too Long`, add `DecodeError::StartLineTooLong`

* HTTP/1 parses an incomplete request or status line again only when new data contains
  a line end, and drops leading empty lines, before a start line sent in small pieces was
  re-parsed on every read

* Response body encoder ends the stream after an encoding error, before polling it again
  sent the remaining body uncompressed

* HTTP/2 resets the request stream when a request body held by the application is
  dropped after the response is complete, before the stream was kept until the next
  data frame or the connection closed

* Dropping a request or response that holds another request or response in its
  extensions, or dropping one during thread-local teardown, no longer panics

* HTTP services unregister an in-flight connection even if creating the control
  service fails or the connection future is dropped, before graceful shutdown waited
  for the leaked connection until the shutdown timeout

* HTTP/1 fails an unfinished request payload with `PayloadError::Incomplete` when the
  dispatcher stops, before a detached payload reader could wait forever or see a truncated
  payload as complete

* HTTP/1 ignores `Expect` and `Upgrade` in HTTP/1.0 requests, no `100 Continue` is
  sent to HTTP/1.0 clients

* HTTP/1 closes the connection after a non-persistent response, pipelined requests
  that follow it are not processed

* HTTP/1 limits chunk extensions to 16KiB per payload, an endless chunk-size line
  was buffered without limit

* HTTP/2 server resets the stream with `NO_ERROR` if the response is complete and the request
  payload is dropped unread, or is dropped later and more request data arrives, the stream
  does not keep the stream slot

* HTTP/2 server accepts `CONNECT` requests without `:path`, the request uri is the authority

* JSON bodies of `web::types::Json`, `ResponseBuilder::json()` and client JSON requests are
  serialized directly into the body buffer instead of being copied from a `String`

* HTTP client cookies are appended to a `Cookie` header set on the request or client, instead of
  replacing it

* `web::ws::start()` sends a protocol error close frame (1002) on invalid input

* `ws::WsSink` implements `Encoder` and `Decoder`, WebSocket dispatchers use the sink as codec, so
  sinks cannot send messages after the service returned a close message. `web::ws::start_with()`
  service handles `DispatchItem<WsSink>` instead of `DispatchItem<ws::Codec>`

* `ws::WsConnection::start()` sends a protocol error close frame (1002) on invalid input. The
  dispatcher and the connection's sinks share codec state

* `ws::Codec` discards input received after the peer's close frame

* WebSocket client and `web::ws::start()` treat a clean disconnect as the end of the connection,
  instead of `WsError::Disconnected(None)`

* WebSocket client cookies are appended to a `Cookie` header set in `ws::WsClientConfig`, instead
  of replacing it

* WebSocket client `Host` header no longer includes the URI's userinfo, and omits the scheme's
  default port, like the HTTP client

* `ws::WsConnection::receiver()` answers the peer's close frame, echoing its close code, unless
  a close frame was already sent; sinks returned by `ws::WsConnection::sink()` share state

* `ws::WsTransport` echoes the peer's close code when it answers a close frame, and rejects text
  frames with close code 1003 (`Unsupported`) instead of 1002

* Dropping the receiver returned by `ws::WsConnection::receiver()` sends a close frame and
  closes the connection, instead of keeping it open until the peer sends another frame

* `ws::WsTransport` sends a protocol error close frame (1002) before closing the connection on
  invalid input, output written after the close frame is discarded

* `ws::WsTransport` shutdown waits for the peer's close frame, until read EOF or the shutdown
  timeout, instead of closing the connection right after sending its own

* WebSocket client codec accepts a received close code 1010 (`Extension`), servers still cannot
  send it

* Fix HTTP client pool keeping an HTTP/2 connection that cannot open new streams, for example
  after the peer sends GOAWAY; requests waited or failed until the peer closed the connection

* Fix `ws::Codec::encode_page()` writing a final binary frame in the middle of a fragmented
  message, it now returns `ProtocolError::ContinuationStarted`

* WebSocket client frame masks and handshake keys use nanorand's thread-local generator instead
  of seeding a new one from system entropy every time

* Fix HTTP/1 `max_headers` limit counting distinct header names, repeated header names
  are counted separately

* Fix HTTP client requests failing when their HTTP/2 connection reaches `h2_lifetime` after
  the connection is acquired but before the request is sent

* Fix HTTP client requests waiting for HTTP/2 stream capacity not being woken when the
  connection releases a stream after the request completes, the peer raises its stream
  limit, or the connection closes

* `ClientConfig::set_h1_keepalive(Seconds::ZERO)` and `set_h1_lifetime(Seconds::ZERO)` disable
  the idle and lifetime checks, as for the HTTP/2 settings; previously pooled connections were
  never reused

* `web::test::server()` client uses the default `ClientConfig`, as `http::test::server()` does

* Fix HTTP client pool shutdown leaving requests waiting for a connection pending forever,
  keeping idle connections open and accepting new requests

* Rename `ClientConfig::set_keepalive()`, `set_lifetime()`, `set_connection_limit()` and
  `connection_limit()` to `set_h1_keepalive()`, `set_h1_lifetime()`,
  `set_h1_connection_limit()` and `h1_connection_limit()`

* Add separate HTTP/2 settings to the HTTP client pool: `ClientConfig::set_h2_keepalive()`,
  `set_h2_lifetime()`, `set_h2_connection_limit()` and `set_h2_max_streams()`.
  The pool can open several HTTP/2 connections per host when existing ones are saturated,
  HTTP/2 idle time is measured from completion of the last request, and HTTP/2 requests
  no longer count against `set_h1_connection_limit()`

* Fix HTTP client pool not closing expired HTTP/2 connections

* Fix HTTP client pool keeping connections released after the pool is stopped

* Fix HTTP client pool with connection limit `0` never waking requests
  waiting for a connection

* Fix HTTP/1 client losing an early response, such as `413`, when the server
  closes the connection before the request body is sent

* Fix HTTP/1 client returning interim `1xx` responses instead of the final
  response

* Fix HTTP/1 client reusing connections after HTTP/1.0 responses without
  `Connection: keep-alive`

* Fix HTTP/1 client omitting non-default ports 80 and 443 from the `Host` header

* Fix HTTP/1 client response payload panic when polled after completion

* Fix HTTP/1 client dropping the body of HTTP/1.1 responses delimited by
  connection close, and accepting truncated HTTP/1.0 response bodies

* Fix HTTP/1 client waiting for a body of `1xx`, `204`, or `304` responses
  with `Content-Length` or `Transfer-Encoding` headers

* Fix HTTP/1 websocket upgrade requests depending on header order to ignore
  `Content-Length: 0`, and dropping a non-zero `Content-Length`

* Accept and discard HTTP/1 chunked request and response trailer fields
  instead of rejecting the payload

* Fix HTTP/1 `Connection` header parsing ignoring tokens after the first
  5 bytes, matching tokens by prefix, and letting a later header override
  an earlier one

* Fix an empty HTTP/1 chunked response body chunk terminating the body and
  dropping the remaining chunks

* Fix HTTP/1 streaming responses using chunked transfer coding for HTTP/1.0
  requests, and keeping the connection alive for responses delimited by
  connection close

* Fix HTTP/1 responses with `1xx` (except `101`), `204`, or `304` status
  writing body bytes and `304` responses writing a length header

* Fix undefined behavior in the HTTP/1 encoder number formatting, which
  created an uninitialized buffer

* Fix HTTP/1 decoder panic on header names longer than 65535 bytes, the
  request is rejected with a header decode error

* Continue the interrupted HTTP/1 payload read-rate interval when payload
  timing resumes after backpressure, instead of starting a new interval, and
  check an interval that expired before the pause

* Add WsError::WriteTimeout for WebSocket dispatchers stopped by the write
  backpressure timeout

* Fix pooled web requests keeping the resource map of another application,
  which made `HttpRequest::url_for()` resolve against the wrong routes

* Render `serde_json` and `serde_urlencoded` serialization errors as
  `500 Internal Server Error` instead of `400 Bad Request` in the default web
  error domain

* Apply `web::test::TestRequest::peer_addr()` to generated requests

* Resolve relative paths in `web::test::TestServer::request()` against the test
  server url

* Use `timeout + 15s` as the cumulative request-head limit when
  `HttpServiceConfig::set_client_timeout()` re-enables header-read timing

* Rename API methods for consistency; the old names are deprecated:
  * `ClientConfig::timeout()`, `payload_limit()`, `payload_timeout()` to
    `response_timeout()`, `response_payload_limit()`, `response_payload_timeout()`
  * `ClientConfig::set_limit()` to `set_connection_limit()`, and add
    `connection_limit()`
  * `ClientConfig::set_keep_alive()` to `set_keepalive()`
  * `WsClientConfig::set_header_if_unset()` to `set_header_if_none()`
  * `HttpServiceConfig::set_enable_headers_vec()` to `set_headers_vec(bool)`
  * `HttpServer::maxconn()` to `max_connections()`, and `maxconnrate()` to
    `max_tls_handshakes()`

* Add `PayloadConfig::content_type()` predicate, matching `JsonConfig::content_type()`

* Add `HttpServiceConfig::set_write_timeout()` to bound HTTP/1 write
  backpressure, a client that stops reading responses could hold a connection
  open indefinitely. An unfinished request payload fails with a timed-out
  `PayloadError::Io`

* Decode already received HTTP/1 request payload before failing a paused
  payload read-rate timer without budget left

* Start the HTTP/1 payload read-rate timer for `Expect: 100-continue` requests
  only after `100 Continue` is sent, so slow expectation handling no longer
  causes a `408 Request Timeout`

* Start the HTTP/1 request-head read-rate timer of the first request with its
  first byte, a new connection waits for that byte for the client timeout only

* Keep the HTTP/1 keep-alive timer running for a partially received request
  head when request-head timing is disabled, previously the first byte of the
  next request stopped it and the connection could stay open forever

* Stop test servers when all server handles are dropped

* Fix a keep-alive readiness deadlock when less than one millisecond remains

* Fix a rate limiting handling for http1 codec

* Update the minimum supported Rust version to 1.97

* Improve crate and public API documentation

## [3.13.0] - 2026-08-09

* Stop server when one of worker panics (stop_on_panic)

* Allow to enable graceful shutdown for signals

## [3.12.3] - 2026-08-06

* Remove sha1 dependency

## [3.12.2] - 2026-08-06

* Allow to get raw headers items

## [3.12.1] - 2026-08-05

* Allow storing the original header name strings.

## [3.12.0] - 2026-07-30

* Add support for *QUERY* http method #943

* Enforce `max_buf_size` for complete message heads; previously the limit was only
  checked while a message head was still partial, so a head that fit in a single
  read could exceed it

* Respond with "431 Request Header Fields Too Large" instead of "400 Bad Request"
  when a message head exceeds `max_buf_size`

## [3.11.0] - 2026-07-24

* Replace httparse with ntex-httparse

* Use transfer-encoding size parsing from ntex-httparse #944

* Trasfer-encoding is not supported by HTTP/1.0 #945

## [3.10.1] - 2026-07-04

* Fix keep-alive handling if headers timeout is enabled

## [3.10.0] - 2026-06-22

* Allow to override `SharedCfg` test server and client configs #910

## [3.9.8] - 2026-06-11

* Reset method of pooled `RequestHead` on release; ws client could send a recycled
  non-GET method (e.g. POST) in the handshake request after the worker thread served
  an HTTP request with that method

* Include the received status code in `WsClientError::InvalidResponseStatus` display
  message

## [3.9.7] - 2026-06-11

* HTTP/1 client silently truncates the auto-generated Host header #894

## [3.9.6] - 2026-05-19

* Revert changes related to headers parsing #889

## [3.9.4] - 2026-05-12

* Fix handling h2 disconnect error in client

## [3.9.2] - 2026-05-11

* http: Add "connection: close" if request payload is not consumed #867

## [3.9.1] - 2026-05-07

* Fix httparse::Error compat

## [3.9.0] - 2026-05-07

* Allow to configure MAX_HEADERS/MAX_BUFFER_SIZE #611

## [3.8.0] - 2026-05-03

* Enable vectored writes for tokio runtime

* Enable vectored writes for compio runtime

* Update http and ws codec, use BytePages buffer

* Upgrade WsTransport

## [3.7.2] - 2026-04-08

* Configure web test server listener #831

## [3.7.1] - 2026-04-02

* Update to ntex-error 2.0

## [3.7.0] - 2026-03-26

* Rename client::error::SendRequestError to ClientError

## [3.6.2] - 2026-03-19

* Fix UnsupportedVersion http error

* Move http types to ntex-http

## [3.6.1] - 2026-03-14

* Re-export more types from ntex-error

## [3.6.0] - 2026-03-08

* Include ntex-error

* web: Configure web test server port #790

## [3.5.1] - 2026-02-19

* Fix http client request version

## [3.5.0] - 2026-02-17

* Use new ntex-rt api

## [3.4.0] - 2026-02-17

* Propagate shutdown to user service from `ws::start` #765

* SharedCfg is not Copy

## [3.3.0] 2026-02-12

* Ignore spurious DSP_TIMEOUT when keep-alive is disabled #756

## [3.2.0] 2026-02-11

* client: Add `middlewares` support for http client

* web: Rename wrap() to middleware()

## [3.1.0] 2026-02-06

* Fix apply_fn/apply_fn_factory usage

## [3.0.1] 2026-02-03

* Clippy warnings

* Tune apis

## [3.0.0] 2026-02-02

* Refactor http control messages

* Change naming for WebSocketBuilder

* WebSocket subprotocol support #734

* Remove the need for mut in h2::Payload

* Remove the need for mut in ClientResponse::json() and ClientResponse::body()

## [3.0.0-pre.15] 2026-01-29

* Use ntex_dispatcher::Dispatcher instead of ntex-io

## [3.0.0-pre.14] 2026-01-28

* MSRV 1.88

## [3.0.0-pre.12] 2026-01-17

* Update codec and bytes

## [3.0.0-pre.11] 2026-01-08

* Update ntex-bytes

* Add DateService.bset_date_header()

## [3.0.0-pre.10] 2026-01-03

* Refactor io driver management

## [3.0.0-pre.9] 2025-12-17

* Upgrade to ntex-service v4

## [3.0.0-pre.8] 2025-12-17

* Better test servers drop handling

## [3.0.0-pre.6] 2025-12-07

* Update bstream

## [3.0.0-pre.5] 2025-12-04

* Naming for ClientBuilder

## [3.0.0-pre.3] 2025-12-04

* Use Middleware2 trait

## [3.0.0-pre.2] 2025-11-28

* Use async factories for server configuration

## [3.0.0-pre.1] 2025-11-27

* Update service definitions for ntex::web

## [3.0.0-pre.0] 2025-11-27

* New io configuration subsystem

* Move http client to top level

* Update MSRV 1.85

## [2.17.0] 2025-11-12

* Update to compio 0.16

## [2.16.0] 2025-09-10

* Use ahash instead of fxhash

## [2.15.2] 2025-09-02

* Remove connection headers for h2 client #628

## [2.15.1] 2025-07-20

* Remove client `br` encoding from accept-encoding header

## [2.15.0] 2025-07-08

* Make http error clonable

## [2.14.0] 2025-06-25

* Upgrade to ntex-compio 0.4

## [2.13.2] 2025-06-13

* Update docs to use `variadics_please`

* Update array imples to const generic impls

## [2.13.1] - 2025-06-13

* Re-export ErrorMessage from util

## [2.13.0] - 2025-06-13

* Use `ntex_util::channel::bstream` instead of h1 payload

## [2.12.4] - 2025-03-28

* http: Return PayloadError::Incomplete on server disconnect

* web: Expose WebStack for external wrapper support in downstream crates #542

## [2.12.3] - 2025-03-22

* web: Export web::app_service::AppService #534

* http: Add delay for test server availability, could cause connect race

## [2.12.2] - 2025-03-15

* http: Allow to run publish future to completion in case error

* http: Remove brotli support

## [2.12.1] - 2025-03-14

* Allow to disable test logging (no-test-logging features)

## [2.12.0] - 2025-03-12

* Add neon runtime support

* Check test server availability before using it

* Drop glommio support

* Drop async-std support

## [2.11.0] - 2025-01-31

* Cpu affinity support for server

## [2.10.0] - 2024-12-04

* Use updated Service trait

## [2.9.0] - 2024-11-30

* Fix handling unconsumed payload in h1 dispatcher #477

* Move body to ntex-http

## [2.8.0] - 2024-11-04

* Use updated Service trait

* Don't swallow error when calling panic for read_response_json #443

## [2.7.0] - 2024-10-16

* Better handling for h2 remote payload

## [2.6.0] - 2024-09-25

* Disable default features for rustls

## [2.5.0] - 2024-09-24

* Allow to set io tag for web server

## [2.4.0] - 2024-09-05

* Add experimental `compio` runtime support

## [2.3.0] - 2024-08-13

* web: Allow to use generic middlewares #390

## [2.2.0] - 2024-08-12

* Http server gracefull shutdown support

## [2.1.0] - 2024-07-30

* Better handling for connection upgrade #385

## [2.0.3] - 2024-06-27

* Re-export server signals api

## [2.0.2] - 2024-06-22

* web: Cleanup http request in cache

* http: Fix handling of connection header

## [2.0.1] - 2024-05-29

* http: Fix handling payload timer after payload got consumed

* http: Fix handling not consumed request's payload

## [2.0.0] - 2024-05-28

* Use "async fn" for Service::ready() and Service::shutdown()

## [1.2.1] - 2024-03-28

* Feature gate websocket support #320

* Feature gate brotli2 encoder

## [1.2.0] - 2024-03-24

* Refactor server workers management

* Move ntex::server to separate crate

* Use ntex-net

## [1.1.2] - 2024-03-12

* Update ntex-h2

## [1.1.1] - 2024-03-11

* http: Replace EncodeError::Internal with Fmt error

## [1.1.0] - 2024-02-07

* http: Add http/1 control service

* http: Add http/2 control service

## [1.0.0] - 2024-01-09

* web: Use async fn for Responder and Handler traits

## [1.0.0-b.1] - 2024-01-08

* web: Refactor FromRequest trait, use async fn

* Refactor io tls filters

* Update cookie related api

## [1.0.0-b.0] - 2024-01-07

* Use "async fn" in trait for Service definition

## [0.7.17] - 2024-01-05

* Allow to set default response payload limit and timeout

## [0.7.16] - 2023-12-15

* Stop timer before handling UPGRADE h1 requests

## [0.7.15] - 2023-12-14

* Better io tags handling

## [0.7.14] - 2023-12-12

* Add io tag support for server

## [0.7.13] - 2023-11-29

* Refactor h1 timers

## [0.7.12] - 2023-11-22

* Replace async-oneshot with oneshot

## [0.7.11] - 2023-11-20

* Refactor http/1 timeouts

* Add http/1 payload read timeout

## [0.7.10] - 2023-11-12

* Start http client timeout after sending body

## [0.7.9] - 2023-11-11

* Update ntex io

## [0.7.8] - 2023-11-06

* Stopping Server does not release resources #233

* Drop num_cpu dep

## [0.7.7] - 2023-10-23

* Fix rust tls client TLS_SERVER_ROOTS #232

## [0.7.6] - 2023-10-16

* Upgrade ntex-h2 to 0.4

## [0.7.5] - 2023-10-01

* Fix compile error for 'compress' feature with async-std & glommio #226

## [0.7.4] - 2023-09-11

* Add missing fmt::Debug impls

## [0.7.3] - 2023-08-10

* Update ntex-service

## [0.7.1] - 2023-06-23

* `PipelineCall` is static

## [0.7.0] - 2023-06-22

* Release v0.7.0

## [0.7.0-beta.2] - 2023-06-21

* Remove unsafe from h1 dispatcher

## [0.7.0-beta.1] - 2023-06-19

* Rename Ctx to ServiceCtx

## [0.7.0-beta.0] - 2023-06-16

* Migrate to ntex-service 1.2

## [0.6.7] - 2023-04-14

* Remove Rc<Service> usage, update service and util deps

## [0.6.6] - 2023-04-11

* http: Better http2 config handling

## [0.6.5] - 2023-03-15

* web: Proper handling responses from ws web handler

## [0.6.4] - 2023-03-11

* http: Add `ClientResponse::headers_mut()` method

* http: Don't stop h1 dispatcher on upgrade handler with await #178

* web: `AppConfig` can be created with custom parameters via `new()`

## [0.6.2] - 2023-01-24

* Update ntex-io, ntex-tls deps

## [0.6.1] - 2023-01-23

* Refactor io subsystem

## [0.6.0] - 2023-01-04

* Upgrade to ntex-service 1.0

## [0.6.0-beta.0] - 2022-12-28

* Upgrade to ntex-service 0.4

* web: Refactor FromRequest trait, allow to borrow from request

* web: Remove useless Responder::Error

## [0.5.31] - 2022-11-30

* http: Don't require mutable self reference in `Response::extensions_mut()` method

## [0.5.30] - 2022-11-25

* Change `App::state()` behaviour

* Remove `App::app_state()` method

## [0.5.29] - 2022-11-03

* Handle io disconnect during h1/h2 server handling

* Cleanup internal h2 client data on request future drop, potential leak

## [0.5.28] - 2022-11-03

* Drop direct http crate dependency

## [0.5.27] - 2022-09-20

* server: Fix ServerBuilder::configure_async() helper method

## [0.5.26] - 2022-09-20

* server: Add ServerBuilder::configure_async() helper, async version of configure method

* web: Fix incorrect wordin for State extractor #134

## [0.5.25] - 2022-08-22

* http: Fix http2 content-length handling

* http: Fix parsing ambiguity in Transfer-Encoding and Content-Length headers for HTTP/1.0 requests

## [0.5.24] - 2022-07-14

* ws: Do not encode pong into binary message (#130)

## [0.5.23] - 2022-07-13

* http: Use new h2 client api

## [0.5.22] - 2022-07-12

* http: Handle h2 connection disconnect

## [0.5.21] - 2022-07-07

* http: fix h2 client, send scheme and authority

## [0.5.20] - 2022-06-27

* http: replace h2 crate with ntex-h2

## [0.5.19] - 2022-06-23

* connect: move to separate crate

* http: move basic types to separeate crate

## [0.5.18] - 2022-06-03

* http: Refactor client pool management

* http: Add client response body load timeout

## [0.5.17] - 2022-05-05

* http: Fix handling for zero slow-request timeout

## [0.5.16] - 2022-04-05

* ws: Add keep-alive timeout support to websockets client

* web: Disable keep-alive timeout for websockets endpoint

## [0.5.15] - 2022-02-18

* web: Fix unsupported web ws handling

## [0.5.14] - 2022-01-30

* Update ntex-io to 0.1.7

## [0.5.13] - 2022-01-28

* http: Refactor client pool support for http/2 connections

## [0.5.12] - 2022-01-27

* Replace derive_more with thiserror

## [0.5.11] - 2022-01-23

* web: Refactor ws support

* web: Rename data to state

* web: Add types::Payload::recv() and types::Payload::poll_recv() methods

## [0.5.10] - 2022-01-17

* rt: Add glommio runtime support

* http: Use Io::take() method for http/1 dispatcher

* http: Add Payload::recv() and Payload::poll_recv() methods

## [0.5.9] - 2022-01-12

* Update ws::WsTransport

## [0.5.8] - 2022-01-10

* Remove usage of ntex::io::Boxed types

* Remove unneeded re-exports

## [0.5.7] - 2022-01-05

* http: fix rustls feature

## [0.5.6] - 2022-01-03

* web: Restore `App::finish()` method

## [0.5.5] - 2022-01-03

* Disable default runtime selection

* Move ntex::util services to ntex-util

## [0.5.4] - 2022-01-02

* http1: Unregister keep-alive timer after request is received

* web: Add option to use default `AppConfig` for App type factory

## [0.5.3] - 2021-12-31

* Fix WsTransport shutdown, send close frame

## [0.5.2] - 2021-12-30

* Introduce new WsTransport implementation

## [0.5.1] - 2021-12-30

* Drop WsTransport

## [0.5.0] - 2021-12-30

* Upgrade to ntex-io 0.1

* Updrade to cookie 0.16

## [0.5.0-b.7] - 2021-12-30

* Update ntex-io to 0.1.0-b.10

## [0.5.0-b.6] - 2021-12-29

* Add `async-std` support

## [0.5.0-b.5] - 2021-12-28

* http: proper send payload, if request payload is not consumed

* ws: Fix handling for ws transport nested errors

## [0.5.0-b.4] - 2021-12-26

* Allow to get access to ws transport codec

* Move http::client::handshake to ws::handshake

## [0.5.0-b.3] - 2021-12-24

* Use new ntex-service traits

* Remove websocket support from http::client

* Add standalone ws::client

* Add websockets transport (io filter)

## [0.5.0-b.2] - 2021-12-22

* Refactor write back-pressure for http1

## [0.5.0-b.1] - 2021-12-20

* Refactor http/1 dispatcher

* Refactor Server service configuration

## [0.5.0-b.0] - 2021-12-19

* Migrate io to ntex-io

* Move ntex::time to ntex-util crate

* Replace mio with polling for accept loop

## [0.4.13] - 2021-12-07

* server: Rename .apply/.apply_async to .on_worker_start()

## [0.4.12] - 2021-12-06

* http: Use memory pools

## [0.4.11] - 2021-12-02

* framed: Use memory pools

## [0.4.10] - 2021-11-29

* Fix potential overflow sub in timer wheel

## [0.4.9] - 2021-11-20

* Update rustls to 0.20
* Update webpki to 0.22
* Update webpki-roots to 0.22
* Update tokio-rustls to 0.23
* Adapt code for rustls breaking changes

## [0.4.8] - 2021-11-08

* Add Clone impl for connect::ConnectError

## [0.4.7] - 2021-11-02

* h1: allow to override connection type in on-request handler

## [0.4.6] - 2021-10-29

* time: fix wheel time calculations

## [0.4.5] - 2021-10-20

* framed: Do not poll service for readiness if it failed before

## [0.4.4] - 2021-10-13

* Use wrapping_add for usize

* Better handling ws control frames

## [0.4.3] - 2021-10-06

* Do not modify lowres time outside of driver task

## [0.4.2] - 2021-10-06

* Update to nanorand 0.6.1

## [0.4.1] - 2021-09-27

* server: Send `ServerStatus::WorkerFailed` update if worker is failed

* server: Make `ServerBuilder::status_handler()` public

* framed: Read::resume() returns true if it was paused before

* http::client: Do not add content-length header for empty body #56

## [0.4.0] - 2021-09-17

* Refactor web middlewares/filters registration and management

* Use fxhash instead of ahash

## [0.4.0-b.13] - 2021-09-12

* Fix update timer wheel bucket calculation

## [0.4.0-b.12] - 2021-09-07

* Fix race in low res timer

## [0.4.0-b.11] - 2021-09-01

* Decrease lowres timer resolution to 5ms

## [0.4.0-b.10] - 2021-09-01

* Fix lowres timer restart

## [0.4.0-b.9] - 2021-09-01

* More timer wheel cleanups on driver drop

## [0.4.0-b.8] - 2021-09-01

* Add `ntex::time::now()` helper, returns low res time.

* Add `ntex::time::system_time()` helper, returns low res system time.

* Removed `LowResTime` and `SystemTime` services

## [0.4.0-b.7] - 2021-08-31

* Remove From<u64> for Millis impl

## [0.4.0-b.6] - 2021-08-30

* More timer wheel cleanups on driver drop

## [0.4.0-b.5] - 2021-08-28

* Cleanup timer wheel on driver drop

## [0.4.0-b.4] - 2021-08-28

* Reduce timer resolution

## [0.4.0-b.3] - 2021-08-27

* Add timer service

* Add helper time types Millis and Seconds

* Add sleep, interval, timeout helpers

* Use ntex-rt 0.3

* Use ntex-service 0.2

## [0.4.0-b.2] - 2021-08-14

* potential HTTP request smuggling vulnerabilities

## [0.4.0-b.1] - 2021-06-27

* use ntex-bytes instead of bytes

* drop direct tokio dependency

* rustls connector - fix rustls connect to work around a port in hostname (giving invalid DNS) #50

## [0.3.18] - 2021-06-03

* server: expose server status change notifications

## [0.3.17] - 2021-05-24

* framed: add read/write bytes pool

## [0.3.16] - 2021-05-17

* framed: process unhandled data on disconnect

* add "http-framework" feature

## [0.3.15] - 2021-04-11

* Move various utils to ntex-util crate

## [0.3.14] - 2021-04-03

* server: prevent double socket registration if accept loop is in back-pressure state

* util: add custom Ready, Either future and several helper functions

* drop trust-dns, use blocking calls

* reduce futures crate dependencies

* make url crate optional

## [0.3.13] - 2021-03-26

* framed: add socket disconnect notification

* http: wake up reader on h1 payload error

* ws: add sink disconnect notification

* fix wrong api docs

## [0.3.12] - 2021-03-18

* http: add per request handler service for http1

## [0.3.11] - 2021-03-16

* web: use patterns for scope's prefix definitions

* web: allow case-insensitive request matching on scope level

* web: add helper method `App::finish()`, creates service factory with default `AppConfig`

* web: add `.filter()` method, allows to register request filters

## [0.3.10] - 2021-03-15

* add buffer_params() api

## [0.3.9] - 2021-03-15

* framed: refactor api

* update socket2 0.4

## [0.3.8] - 2021-03-11

* http: fix expect/continue support, wake up write task

* framed: wakeup write task if write buf has new data

## [0.3.7] - 2021-03-10

* http: Fix service error handling for h1 proto

## [0.3.6] - 2021-03-06

* http.client: Fix WsConnection::start() definition

* http.client: Introduce WsConnection::start_default() method

* web: TestServer::ws() returns WsConnection

* util: Add `SinkService` service

## [0.3.5] - 2021-03-04

* framed: add high/low watermark for read/write buffers

* framed: write task could panic if receives more that 512 bytes during shutdown

* http/web: add high/low watermark for read/write buffers

## [0.3.4] - 2021-03-02

* Allow to use async fn for server configuration

## [0.3.3] - 2021-02-27

* Remove unneeded set_nonblocking() call from server accept loop

* Do not set `reuse_address` for tcp listener on window os

* Set nodelay to accept/connect sockets

* Update ntex-router v0.4.1

* Update cookie v0.15.0

## [0.3.2] - 2021-02-25

* Re-export various types

* Use `main` and `test` proc macro from ntex-macros

## [0.3.1] - 2021-02-24

* server: Make TestServer::connect() async

## [0.3.0] - 2021-02-24

* Migrate to tokio 1.x

## [0.2.1] - 2021-02-22

* http: Fix http date header update task

* http: Add ClientResponse::header() method

* framed: Refactor write back-pressure support

## [0.2.0] - 2021-02-21

* 0.2 release

## [0.2.0-b.14] - 2021-02-20

* connect: Allow to access to inner type of Connect

## [0.2.0-b.13] - 2021-02-20

* http: Refactor date service

* http: Do not leak request/response pools

* server: Rename ServerBulder::system_exit to stop_runtime

* util: Drop Either service, use Variant instead

## [0.2.0-b.12] - 2021-02-18

* http: Fix KeepAlive::Os support for h1 dispatcher

* Handle EINTR in server accept loop

* Fix double registation for accept back-pressure

## [0.2.0-b.11] - 2021-02-02

* framed: fix wake write method dsp_restart_write_task

## [0.2.0-b.10] - 2021-01-28

* framed: Allow to wake up write io task

* framed: Prevent uneeded read task wakeups

* framed: Cleanup State impl

## [0.2.0-b.7] - 2021-01-25

* Fix error handling for framed disaptcher

* Refactor framed disaptcher write back-pressure support

* Replace actix-threadpool with tokio utils

## [0.2.0-b.6] - 2021-01-24

* http: Pass io stream to upgrade handler

## [0.2.0-b.5] - 2021-01-23

* accept shared ref in some methods of framed::State type

## [0.2.0-b.4] - 2021-01-23

* http: Refactor h1 dispatcher

* http: Remove generic type from `Request`

* http: Remove generic type from `Payload`

* Rename FrameReadTask/FramedWriteTask to ReadTask/WriteTask

## [0.2.0-b.3] - 2021-01-21

* Allow to use framed write task for io flushing

## [0.2.0-b.2] - 2021-01-20

* Fix flush framed write task

## [0.2.0-b.1] - 2021-01-19

* Introduce ntex::framed module

* Upgrade to ntex-codec 0.2

* Drop deprecated ntex::util::order

## [0.1.29] - 2021-01-14

* Revert http/1 disapatcher changes

## [0.1.28] - 2021-01-14

* Flush and close io after ws handler exit

* Deprecate ntex::util::order

## [0.1.27] - 2021-01-13

* Use ahash instead of fxhash

* Use pin-project-lite instead of pin-project

## [0.1.26] - 2020-12-22

* Update deps

* Optimize set_date_header

## [0.1.25] - 2020-11-30

* Better names for Variant service

* Add Debug impl for FrozenClientRequest

* Add mpsc::WeakSender<T> type

## [0.1.24] - 2020-09-22

* Fix ws::stream::StreamDecoder, decodes buffer before reading from io #27

* Drop deprecated ntex::framed mod

## [0.1.23] - 2020-09-04

* Fix http1 pipeline requests with payload handling

## [0.1.22] - 2020-08-27

* Wake http client connection pool support future on drop, prevents memory leak.

* Make `Counter` non clonable.

* Fix `Address` trait usage for `net::SocketAddr` type

## [0.1.21] - 2020-07-29

* Optimize http/1 dispatcher

## [0.1.20] - 2020-07-06

* ntex::util: Add `Buffer` service

* ntex::framed: Deprecate

## [0.1.19] - 2020-06-12

* ntex::framed: Deprecate `Connect` and `ConnectResult`

* ntex::http: Move `Extensions` type to `ntex::util`

## [0.1.18] - 2020-05-29

* ntex::connect: Add `connect` helper function

* ntex::connect: Add `Address` impl for `SocketAddr`

## [0.1.17] - 2020-05-18

* ntex::util: Add Variant service

## [0.1.16] - 2020-05-10

* ntex::http: Remove redundant BodySize::Sized64

* ntex::http: Do not check h1 keep-alive during response processing

* ntex::channel: Split pooled oneshot to separate module

## [0.1.15] - 2020-05-03

* ntex::util: Refactor stream dispatcher

* ntex::http: Drop camel case headers support

* ntex::http: Fix upgrade service readiness check

* ntex::http: Add client websockets helper

* ntex::ws: Add stream and sink wrappers for ws protocol

* ntex::web: Add websockets helper

## [0.1.14] - 2020-04-27

* ntex::http: Stop client connections pool support future

* ntex::http: Removed IntoHeaderValue trait, use TryFrom instead

* ntex::ws: Fix wrong opcode for ws text and binary continuation frames

## [0.1.13] - 2020-04-21

* ntex::http: Refactor client connection pool

## [0.1.12] - 2020-04-20

* ntex::channel: Add mpsc close checks

* ntex::channel: Add oneshot close checks

## [0.1.11] - 2020-04-15

* ntex::web: Allow to add multiple routes at once

* ntex::web: Add `App::with_config` method, simplifies app service factory.

* ntex::web: Fix error type for Either responder

## [0.1.10] - 2020-04-13

* ntex::channel: mpsc::Sender::close() must close receiver

## [0.1.9] - 2020-04-13

* ntex::util: Refcator framed dispatcher

* ntex::framed: Use framed dispatcher instead of custom one

* ntex::channel: Fix mpsc::Sender close method.

## [0.1.8] - 2020-04-12

* ntex::web: Fix definition of `ok_service` and `default_service`.

* ntex::web: Add default error impl for `http::PayloadError`

* ntex::web: Add default error impl for `http::client::SendRequestError`

* ntex::web: Move `web::Data` to `web::types::Data`

* ntex::web: Simplify Responder trait

* ntex::web: Simplify WebResponse, remove `B` generic parameter

## [0.1.7] - 2020-04-10

* ntex::http: Fix handling of large http messages

* ntex::http: Refine read/write back-pressure for h1 dispatcher

* ntex::web: Restore proc macros for handler registration

## [0.1.6] - 2020-04-09

* ntex::web: Allow to add multiple services at once

* ntex::http: Remove ResponseBuilder::json2 method

## [0.1.5] - 2020-04-07

* ntex::http: enable client disconnect timeout by default

* ntex::http: properly close h1 connection

* ntex::framed: add connection disconnect timeout to framed service

## [0.1.4] - 2020-04-06

* Remove unneeded RefCell from client connector

* Add trace entries for http1 disaptcher

* Properly set timeout for test http client

## [0.1.3] - 2020-04-06

* Add server ssl handshake timeout

* Simplify server ssl erroor

## [0.1.2] - 2020-04-05

* HTTP1 dispatcher refactoring

* Replace net2 with socket2 crate

## [0.1.1] - 2020-04-01

* Project fork
