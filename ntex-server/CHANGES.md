# Changes

## [4.10.1] - 2026-12-28

* Fix a graceful server stop waiting for the whole `graceful_shutdown_timeout`,
  30 seconds by default, when a worker panics or fails before it handles the
  stop

* `Worker::stop()` completes when another stop of the worker is in progress

## [4.10.0] - 2026-12-17

* On Linux and Android, `LoadBalancing::Reuseport` attaches a classic BPF
  program (`SO_ATTACH_REUSEPORT_CBPF`) to each `SO_REUSEPORT` listener group
  when worker placement spans multiple CPUs. The program steers incoming
  connections by `SKF_AD_CPU` directly to the worker placed on that CPU (or an
  unclaimed SMT sibling of the same core), spreads shared placements and
  unmapped CPUs by `SKF_AD_RXHASH`, and works on Linux 4.6+ without requiring
  Linux 6.1's `SO_INCOMING_CPU` lookup. Workers bind deterministic listener
  slots across startup and restarts; if attaching fails or a group shrinks on
  stop/error, it detaches and falls back to `SO_INCOMING_CPU` and kernel hash

## [4.9.0] - 2026-12-15

* `ServerBuilder::bind_uds`, `Listeners::bind_uds` and `Listeners::bind_uds_cfg`
  work on Windows 10 1803 or later with the neon runtime; with tokio or compio
  they fail with `io::ErrorKind::Unsupported` before touching the path. On
  Windows the socket uses the builder's backlog, its path must be valid UTF-8
  and shorter than 108 bytes, and connections have no peer address.
  `listen_uds` stays Unix-only

## [4.8.1] - 2026-12-13

* `LoadBalancing::IncomingCpu` treats every worker placed on the physical core
  of the incoming CPU as local and uses the least loaded of them. Before, only
  the worker on the incoming CPU itself was local. Windows uses one CPU of each
  core for RSS, so with the default worker count, the workers on the other SMT
  siblings got about a quarter of the connections of the worker on the RSS CPU

* On Windows, `create_tcp_listener`, and with it `ServerBuilder::bind` and
  `bind_addr`, requests a backlog above 200 with `SOMAXCONN_HINT`. Windows
  silently limits a plain backlog to 200, so the default backlog of 2048
  queued only 200 pending connections

## [4.8.0] - 2026-12-08

* Add `cpu_count()`, the number of logical CPUs the process may use and the
  default worker count. Unlike `std::thread::available_parallelism()`, it
  counts all processor groups on Windows

## [4.7.0] - 2026-12-03

* `ServerConfiguration` is replaced by `Endpoint`: a source of items with its
  own service on every worker. A `ServerPool` runs any number of endpoints:
  `ServerPool::endpoint()` registers one and returns its `EndpointHandle`,
  and `ServerPool::start()` starts the workers and returns the server;
  `run()` is removed

* Rename `WorkerPool` to `ServerPool`

* `Server` is no longer generic over the item type, and `net::Server` is the
  same type. `Server::process()` is replaced by `EndpointHandle::process()`;
  an endpoint receives its handle in `Endpoint::start()`

* `Worker` is no longer generic: `Worker::start()` takes the pool and starts
  a worker for its endpoints, and `Worker::send()` is replaced by
  `EndpointHandle::send()`

* `ServerConfiguration::local_items()` is replaced by `Endpoint::source()`
  and the `Source` trait, `StreamSource` adapts a `Stream`.
  `Endpoint::create()` receives the worker's `WorkerCtx`, which shares state
  between the endpoints of a worker

* Network servers register one endpoint for each `bind()`, `bind_uds()`,
  `listen()` and `listen_uds()` call and for each service name of
  `configure()`. `net::StreamServer` is removed, and `AcceptLoop::start()`
  takes an `EndpointHandle<Connection>`

* Add `net::Listeners` to serve TCP and Unix domain socket listeners with one
  endpoint and one service per worker: `ServerBuilder::listeners()` and
  `ServiceConfig::listeners()` register a set. A listener added with
  `bind_cfg()`, `listen_cfg()`, `bind_uds_cfg()` or `listen_uds_cfg()` has its
  own I/O configuration, the others use the set's, see
  `Listeners::with_cfg()`

* Add `ServerBuilder::endpoint()` to serve other endpoints, e.g. UDP sockets
  or jobs, on the workers of a network server. `max_connections()` does not
  apply to them

* A worker runs the service of each endpoint separately: an endpoint whose
  service is not ready, or is busy with an item, does not delay the items of
  other endpoints. Items are sent only to workers ready for their endpoint.
  The accept loop pauses only the listeners of an endpoint that has no ready
  worker, and new connections for them wait in the kernel listen backlog

* `LoadBalancing::Reuseport`: a worker accepts on a listener only while the
  service of the listener's endpoint is ready, and pauses the listener
  otherwise; at the `max_connections` limit or while the server is paused it
  pauses every listener. Requires ntex-net 4.14.0

* The server status is `Ready` while it is not paused and some endpoint is
  ready. `Endpoint::pause()` and `resume()` are called per endpoint: an
  endpoint is paused while the server is paused or no worker is ready for
  it. `WorkerStatus::Available` means the worker has created its services;
  an endpoint of the worker may still be not ready

* When a worker stops being ready for an endpoint, only its queued items of
  that endpoint are moved, to another worker ready for the endpoint or to the
  server's queue; its items of other endpoints stay

* When a service fails its readiness check, only the service of that
  endpoint is re-created. A network server keeps the worker's application
  state, and runs the `ServiceConfig::on_worker_start()` callbacks again for
  a configured name

* Add `ServerMetrics::endpoints` with `EndpointMetrics`,
  `WorkerMetrics::endpoints` with `WorkerEndpointMetrics`, and
  `ListenerMetrics::endpoint`. Add `ListenerMetrics::pauses`,
  `paused_duration` and `backlog` for the accept pauses of a single listener.
  `WorkerMetrics::not_ready` counts only the periods in which the worker is
  ready for no endpoint

## [4.6.5] - 2026-11-30

* Workers skip the socket setup of accepted connections: streams are accepted
  non-blocking and close-on-exec on Linux, and listeners set `SO_NOSIGPIPE`
  on Apple platforms so accepted streams inherit it; saves 2 syscalls per
  connection on Linux, 3 on macOS. Requires ntex-net 4.13.3

* Accepted connections of listeners without a linger timeout are closed
  without querying it; saves 1 syscall per closed connection on Linux

* The accept loop registers listeners level-triggered where the poller
  supports it and accepts only from listeners whose event fired; saves a
  re-arm and an empty `accept` per listener per wake

* Workers on Windows skip the socket setup of accepted connections and take
  the peer address from the accept; saves 2 socket calls per connection.
  Requires ntex-net 4.13.3

## [4.6.4] - 2026-11-30

* The blocked-worker reschedule check sleeps while no item was dispatched and
  every worker is idle with deferred or disabled latency sampling, so an idle
  server no longer wakes every 50 ms on the native runtime

* An idle worker whose runtime defers latency samples to turn starts is not
  marked blocked because its last sample is old

* A task that blocks a worker's runtime between two load samples no longer
  counts as worker load on the native and compio runtimes

## [4.6.3] - 2026-11-25

* `LoadBalancing::Reuseport` workers accept connections without querying the
  peer address, which saves a `getpeername` call per connection on io-uring

## [4.6.1] - 2026-11-16

* Enable `TCP_NODELAY` on TCP listeners; on Linux and Apple platforms accepted
  streams inherit it, so workers skip the `setsockopt` call per connection

* Workers keep the server queue receive future across items instead of
  registering a new listener per connection

## [4.6.0] - 2026-11-12

* Add `LoadBalancing::Reuseport`: on Linux, each worker accepts TCP connections
  on its own `SO_REUSEPORT` socket, bound to the worker's CPU with
  `SO_INCOMING_CPU`, instead of receiving them from the accept thread

* Add `ServerConfiguration::local_items()` for items a worker produces itself

## [4.5.2] - 2026-11-12

* Least loaded balancing no longer counts the time a worker's runtime is
  blocked by a task as utilization; a recovered worker receives connections
  again right away instead of after up to ~600 ms

## [4.5.1] - 2026-11-09

* The accept loop's error back-off timer is created on the system thread, as
  `ntex-util` timer futures are no longer `Send`

* `WorkerPool::workers(0)` and `ServerBuilder::workers(0)` now panic; previously
  the server started no workers and stayed in `ServerStatus::Starting` forever

* `ServerBuilder::max_connections()` now configures only the server being built;
  previously it set a process-wide limit immediately, so a dropped builder or
  another server changed the limit for every server started later

## [4.5.0] - 2026-11-07

* Delete listeners from the accept poller before closing them, as the poller
  requires; Windows IOCP could otherwise keep polling closed sockets

* Add `ServerBuilder::acceptors()` and `AcceptLoop::acceptors()`, on Linux TCP listeners
  are replicated with `SO_REUSEPORT` and served by several accept threads, defaults to
  a single accept thread; other platforms always use a single accept thread

* Fix paused accept loop accepting connections after a wakeup

## [4.4.0] - 2026-11-04

* Change `test_server` and `TestServerBuilder` service factories to receive
  worker state, matching production server factories. Replace `async || service`
  with `async |_| service`; state-initialization closures remain zero-argument.

## [4.3.0] - 2026-10-21

* Move items queued at a failed, unavailable or blocked worker to other workers,
  add `ServerMetrics::rescheduled`

* `LoadBalancing::RoundRobin` skips blocked workers while another worker is available

* Add `Server::metrics()` with per-worker (`WorkerMetrics`), per-listener (`ListenerMetrics`)
  and accept-loop statistics (`ServerMetrics`)

* Add `WorkerMetrics::io`, I/O backpressure, buffered, read and written bytes, eager
  writes and close reasons of the worker's connections, one entry per listener
  configuration, and `WorkerMetrics::io_other` for the worker's other connections

* Add `WorkerMetrics::page_cache`, statistics of the worker thread's buffer page cache

* Add `WorkerMetrics::runtime` (`RuntimeMetrics`), the worker runtime's busy time,
  polls, self-wakes, poll durations, current turn and task, scheduling latency and
  stalls. Totals are kept across worker restarts

* Re-export `ServerMetrics`, `WorkerMetrics`, `ListenerMetrics` and `RuntimeMetrics`
  from `ntex_server::net`

* Add `WorkerPool::load_balancing()` and `ServerBuilder::load_balancing()`.
  `LoadBalancing::LeastLoaded` sends each item to the less loaded of two random
  workers, by runtime utilization, then open connections and queued items, and
  skips workers blocked by a task. `LoadBalancing::IncomingCpu`, the default,
  sends a connection to the worker placed on the CPU that receives its network
  packets (the RSS CPU on Windows, `SO_INCOMING_CPU` on Linux and Android),
  unless that worker is busier than the `LeastLoaded` choice, and works like
  `LeastLoaded` otherwise. Use `LoadBalancing::RoundRobin` for the previous
  behavior

* Add `ServerConfiguration::incoming_cpu()`, the incoming CPU of an item used by
  `LoadBalancing::IncomingCpu`, and `ServerMetrics::{incoming_cpu_hits,
  incoming_cpu_misses}`

* Add `WorkerPool::affinity()` and `ServerBuilder::affinity()` with
  `Affinity::{Disabled, Cpu, Core, Soft}`. `enable_affinity()` is deprecated
  and does nothing.
  Workers are placed on physical cores first, spread across NUMA nodes and L3
  caches, then on SMT siblings, instead of taking CPUs from the highest number
  down. `Soft` sets the Windows ideal processor without pinning, and is group
  aware. Affinity is now enabled by default: `Soft` on Windows, `Core` (pin to
  the CPUs of one physical core) on other platforms. Affinity is supported on
  Windows, Linux and Android, other platforms ignore it

* Remove the `core_affinity` dependency. `Worker::start()` takes the index of a
  logical CPU (`Option<usize>`) instead of `core_affinity::CoreId`

* The default number of workers counts the CPUs of all processor groups on
  Windows, it was limited to 64 before

* Worker affinity is set before the worker's runtime is created, so runtime
  memory is allocated on the NUMA node of the worker's CPU

* On Windows, worker placement honors the job object group affinity and the
  default CPU sets of the process

* `Server::process()` and the accept thread send items to workers on the calling
  thread, instead of passing them through the server's command loop. Connections
  are no longer delayed by tasks on the thread that started the server.
  `ServerConfiguration::incoming_cpu()` is called on the submitting thread

* A stop caused by a worker failure with `stop_on_panic` also stops the other
  workers

* Use the `ntex-polling` fork of `polling` for the accept loop, the same crate as
  `ntex-net`

* Fix a data race between workers cloning a service factory that is `Send` but
  not `Sync`, each worker gets its own copy of the factory

* Stop all workers when the server stops, including workers that are not ready
  or still creating their service

* Add `Server::status()` and `Server::status_changed()`. `ServerStatus` reports
  `Starting`, `Ready`, `Paused`, `Unavailable`, `Stopping` and `Stopped`, it replaces
  the previous `Ready` and `NotReady` statuses and is exported from the crate root

* Remove `ServerBuilder::status_handler()` and `AcceptLoop::set_status_handler()`,
  use `Server::status_changed()`

* `Server::process()` accepts items only while the server is `Ready`. A server paused
  with `Server::pause()` stays paused when workers become available or restart, and
  resuming a server without available workers no longer resumes the listeners

* Fix `Worker::wait_for_status()` missing status changes when several clones of a
  worker wait at the same time. Each clone now observes every change

* Fix the signal handling task keeping a stopped server and its factory alive

* Fix a deadlock when `ServerConfiguration::incoming_cpu()` submits an item to the same
  server. The callback no longer runs under the server's routing lock, an item submitted
  while the callback runs, by itself or by another thread, is sent without its CPU

* Fix `Server::process()` returning `Ok` for an item submitted while the server starts
  stopping. The item was dropped, now it is returned as `Err`

## [4.2.0] - 2026-10-01

* Fix worker restart after a service panic on runtimes that catch task panics (compio, tokio);
  avoid process abort on compio when a worker panics

* Rename `ServerBuilder::maxconn()` to `max_connections()`; the old name is deprecated

* Replace `ntex-polling` with the upstream `polling` crate

* Rename `WorkerPool::shutdown_timeout()` and `ServerBuilder::shutdown_timeout()`
  to `graceful_shutdown_timeout()`, to distinguish the worker level timeout from
  the per connection `IoConfig::set_shutdown_timeout()`

* Remove `ServerStatus::WorkerFailed`, it was never reported

* Fix awaiting a `Server` that hangs when it is awaited during or after the stop,
  including a stop caused by a worker failure with `stop_on_panic`

## [4.1.1] - 2026-09-18

* Api docs improvements

## [4.1.0] - 2026-09-14

* Move ServerAppConfig to root

* Rename `build_with_config()` helper

## [4.0.0] - 2026-09-14

* Refactor server state creation process

## [4.0.0-beta.1] - 2026-08-26

* Shutdown on SIGTERM is always graceful

## [4.0.0-beta.0] - 2026-08-24

* Add app state management

* Migrate to ntex-service 5

## [3.11.0] - 2026-08-09

* Stop server when one of worker panics (stop_on_panic)

* Allow to enable graceful shutdown for signals

## [3.10.4] - 2026-06-22

* Fix lost of wakes in accept loop, partial fix for #911

## [3.10.3] - 2026-06-22

* Do not immediately retry ErrorKind::InvalidInput

## [3.10.2] - 2026-06-19

* Do not delay server stop for testing mode

## [3.10.1] - 2026-06-19

* Fix server ready notification

* Better signals handling

## [3.10.0] - 2026-06-15

* Move signals management to ntex-rt

## [3.9.0] - 2026-02-17

* Use new ntex-rt api

## [3.8.0] - 2026-02-16

* SharedCfg is not Copy

## [3.7.0] - 2026-02-12

* Allow to set multiple ServiceConfig::on_worker_start() callbacks

## [3.6.0] - 2026-01-28

* Use system name for workers

## [3.5.0] - 2026-01-03

* Use updated System api

## [3.4.0] - 2025-12-17

* Upgrade to ntex-service v4

* Improve test servers shutdown process

## [3.3.0] - 2025-12-05

* Use AsyncFn for on-accept callback

* Use AsyncFn for on-worker-start callback

## [3.2.0] - 2025-12-04

* Stop testing server faster

## [3.1.0] - 2025-12-03

* ServiceRuntime::service() and ServiceRuntime::config() returns self

## [3.0.0-pre.3] - 2025-12-01

* Use async fn for test server

## [3.0.0-pre.2] - 2025-11-30

* Fix config usage for registered service

## [3.0.0-pre.1] - 2025-11-28

* Use async factories for server configuration

## [3.0.0-pre.0] - 2025-11-27

* New configuration subsystem

## [2.8.1] - 2025-05-27

* Clear events list for accept loop

## [2.8.0] - 2025-04-08

* Add ServerBuilder::on_accept() callback

## [2.7.3] - 2025-03-28

* Better worker availability handling

## [2.7.2] - 2025-03-27

* Handle paused state

## [2.7.1] - 2025-02-28

* Fix set core affinity out of worker start #508

## [2.7.0] - 2025-01-31

* Cpu affinity support for workers

## [2.6.2] - 2024-12-30

* Fix error log

## [2.6.1] - 2024-12-26

* Tune shutdown logging

## [2.6.0] - 2024-12-04

* Use updated Service trait

## [2.5.0] - 2024-11-04

* Use updated Service trait

## [2.3.0] - 2024-07-16

* Add Server to TestServer

## [2.2.0] - 2024-07-16

* Expose TetServer::stop() method

## [2.1.0] - 2024-06-27

* Shutdown service on error and on worker shutdown

## [2.0.0] - 2024-05-28

* Use async fn for Service::ready() and Service::shutdown()

## [1.0.5] - 2024-04-02

* Fix external configuration handling

## [1.0.4] - 2024-03-30

* Fix signals support #324

## [1.0.3] - 2024-03-29

* Fix windows signals support #322

## [1.0.2] - 2024-03-25

* Add basic signals support

## [1.0.1] - 2024-03-24

* Re-add Server::build() method

## [1.0.0] - 2024-03-24

* Release
