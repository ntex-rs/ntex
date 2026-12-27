# Server Pool Design

This chapter describes how `ntex-server` runs a pool of workers: how items
reach a worker, how readiness is tracked, and how workers fail, restart and
stop. It covers the generic layer: `ServerPool`, `Endpoint`, `EndpointHandle`,
`Server` and `Worker`. A network server registers its listeners as endpoints
of this layer and is not described here.

User-facing behavior is documented in the API docs and in
[Server](5-server.md). This chapter explains the mechanisms behind it.

## Overview

```text
submitting thread       server thread                 worker thread
-----------------       -------------                 -------------
EndpointHandle::process
  |  router: pick a worker --------------------------> queue per endpoint
  |                                                        |
  +- no worker -> command loop                             v
                    backlog per endpoint ------------> runner per endpoint:
                    status, open endpoints               service.call(item)
                    hooks: pause / resume                <- source items
                       ^                                    |
                       |                         status, endpoint bits
                       +------ supervisor task <------------+
```

| Component | Runs on | Role |
|---|---|---|
| `ServerPool` | caller | Builder; registers endpoints, `start()` starts the server and returns a `Server`. |
| `Endpoint` | see [Endpoint contract](#endpoint-contract) | User type; creates its service on each worker and receives lifecycle hooks. |
| `EndpointHandle` | any submitting thread | Submits the items of one endpoint. |
| Command loop | thread that called `start()` | Owns the server state: worker set, per-endpoint backlog, status, open endpoints, stop. |
| Supervisor | same thread, one task per worker | Reports worker changes to the command loop, restarts failed workers. |
| Router | any submitting thread | Chooses a worker for an item and queues the item there. |
| Worker | its own arbiter thread | Runs one runner per endpoint: the endpoint's service, queue and source. |

The command loop and the supervisors are tasks on the runtime of the thread
that calls `start()`. That runtime must keep running while the server runs.

Items flow from submitters to workers:

1. A submitter calls `EndpointHandle::process(item)`. The router picks a
   worker ready for the endpoint on the calling thread and pushes the item to
   that worker's queue of the endpoint.
2. The worker's runner of the endpoint takes the item and calls the
   endpoint's service.
3. If no worker can take the item, it is refused and returned to the caller,
   or kept in the command loop's backlog of the endpoint until a worker can
   take it.

A worker can also produce items itself, from the endpoint's source. They go
to the endpoint's service on that worker and do not pass through the server.

Readiness flows the other way. Each worker publishes the endpoints it is
ready for. Supervisors report changes to the command loop, which derives each
endpoint's readiness and the server status from them and calls the
endpoints' hooks.

## Endpoints

An endpoint is a kind of item with its own service on every worker. Every
worker runs every endpoint of its pool. Endpoints are registered with
`ServerPool::endpoint` before the pool starts and are numbered in
registration order. The number indexes the worker queues, the readiness bits,
the backlogs and the metrics. A pool without endpoints does not start.

Endpoints are isolated from each other:

- A worker passes the items of an endpoint only to that endpoint's service.
- A service that is not ready, is being re-created, or is busy with a call
  delays only its own endpoint's items on that worker.
- The server keeps a backlog and an open state per endpoint.

`ServerPool::endpoint` returns a typed `EndpointHandle<E::Item>`; the `Server`
controller is untyped. Handles submit items once the pool has started and
refuse them before. A clone of a `ServerPool` gets new handles, so a handle
always belongs to one pool.

### Endpoint contract

`Endpoint` is `Send + Clone + 'static`. The server clones it: each worker
gets a clone per endpoint, and the router keeps one for `incoming_cpu`. The
service it creates stays on its worker thread, so it does not need to be
`Send`.

| Method | Called on | When |
|---|---|---|
| `name` | any | logs and metrics |
| `create` | worker | when the worker starts, in registration order; after a readiness error of the endpoint's service |
| `source` | worker | once per worker start, after every service of the worker is created |
| `start` | server thread | once, when the pool starts, before the command loop handles a command |
| `incoming_cpu` | submitting thread | `EndpointHandle::process`, only for CPU-aware balancing |
| `pause` / `resume` | server thread | the endpoint closes or opens; not while stopping |
| `stop` | server thread | once, when a stop starts, before the workers stop |
| `terminate` | server thread | when the command loop exits |

`start` receives the endpoint's handle. An endpoint that produces items
outside the workers keeps it and submits with it.

Calls of `incoming_cpu` are not concurrent. The router keeps each endpoint's
function behind its own lock and calls it with `try_lock`, outside the
router's lock. An item submitted while the function runs, for example by the
function itself, is sent without its incoming CPU.

`create` and `source` receive the worker's `WorkerCtx`, which is shared by
the endpoints of the worker. Besides the worker's name and CPU it holds
values shared between the endpoints' services on the worker, keyed by type
and id, for example a connection limit common to several endpoints. The
values live as long as the worker.

### Example

The `Squares` endpoint below squares numbers on a pool of two workers. Each
worker creates its own `Square` service, which sends its results to the
application through an `async_channel` channel. The items and the endpoint
must be `Send`; the services are not. `ServerPool` is exported by the
`ntex-server` crate, so the application depends on `ntex-server` and
`async-channel` as well as `ntex`.

```rust,no_run
use std::io;

use ntex::{Ctx, Service};
use ntex_server::{Endpoint, ServerPool, ServerStatus, WorkerCtx};

/// Squares numbers on the workers and sends the results back.
#[derive(Clone)]
struct Squares {
    results: async_channel::Sender<(String, u64)>,
}

/// The service of `Squares` on one worker.
struct Square {
    worker: String,
    results: async_channel::Sender<(String, u64)>,
}

impl Service<(), u64> for Square {
    type Res = ();
    type Error = ();

    async fn call(&self, n: u64, _: Ctx<'_, Self, ()>) -> Result<(), ()> {
        let _ = self.results.send((self.worker.clone(), n * n)).await;
        Ok(())
    }
}

impl Endpoint for Squares {
    type Item = u64;
    type Service = Square;

    fn name(&self) -> &str {
        "squares"
    }

    async fn create(&self, wrk: &WorkerCtx) -> io::Result<Square> {
        Ok(Square {
            worker: wrk.name().to_string(),
            results: self.results.clone(),
        })
    }
}

#[ntex::main]
async fn main() -> io::Result<()> {
    let (tx, rx) = async_channel::unbounded();

    let mut pool = ServerPool::new().name("squares").workers(2);
    let squares = pool.endpoint(Squares { results: tx });
    let server = pool.start();

    // the pool has one endpoint, so `Ready` means a worker is ready for it;
    // items submitted before are refused
    while server.status() != ServerStatus::Ready {
        server.status_changed().await;
    }

    let mut sent = 0;
    for n in 1..=10 {
        match squares.process(n) {
            Ok(()) => sent += 1,
            Err(n) => println!("{n} refused"),
        }
    }
    for _ in 0..sent {
        let (worker, square) = rx.recv().await.unwrap();
        println!("{worker}: {square}");
    }

    server.stop(true).await;
    Ok(())
}
```

`EndpointHandle::process` sends each number to a worker ready for the
endpoint, chosen by the pool's load balancing. It returns the number instead
while the server is not `Ready` or no worker is ready for the endpoint, see
[Submitting items](#submitting-items). The handle is `Send` and `Clone`, so
items can be submitted from any thread. The application waits for every
result before it stops the pool, because items still queued on a worker are
dropped when the worker stops, see [Stop](#stop).

A network server runs such an endpoint on its own workers when it is
registered with `ServerBuilder::endpoint()`, see
[Custom endpoints](5-server.md#custom-endpoints).

## Server status

`ServerStatus` is computed by the command loop from its own flags, in this
order of priority:

| Status | Condition |
|---|---|
| `Stopped` | the stop finished, or the command loop exited |
| `Stopping` | a stop is in progress |
| `Paused` | `Server::pause` was called and not undone by `resume` |
| `Ready` | some endpoint is ready, see [Readiness](#readiness) |
| `Unavailable` | no endpoint is ready, but one was ready before |
| `Starting` | no endpoint has been ready yet |

`Paused` does not depend on the workers: the server stays paused while
workers fail, restart or become ready.

On a change, the command loop publishes the new status first and then opens
or closes the endpoints, see [Readiness](#readiness).

The status is stored in one `AtomicU64`, with a change counter in the high
bits, together with an `Event`. `Server::status_changed` compares the whole
word, so a change that is undone before the waiter runs, such as
`Ready -> Unavailable -> Ready`, is still reported, with the latest status.

## Readiness

Readiness is tracked at two levels.

1. **Worker endpoint bit.** Each worker publishes one bit per endpoint. Bit e
   is set while the worker is `Available` and endpoint e's service on the
   worker is ready. While a call of the endpoint is in flight, the bit keeps
   its last value. The worker has no readiness of its own: a worker whose
   services are all not ready stays `Available`, with no bits set.
2. **Server endpoint.** Endpoint e is ready while some routed worker has bit
   e set and the command loop's backlog of e is empty. The command loop
   publishes one bit per endpoint, which `EndpointHandle::process` reads.

An endpoint is **open** while it is ready and the server is neither paused
nor stopping. The server is `Ready` while it is not paused and some endpoint
is ready.

Endpoints hear about it through `resume` and `pause`. Endpoints start closed;
for each endpoint the two calls alternate, starting with `resume`. A
`Server::pause` closes every open endpoint, and `Server::resume` reopens the
ready ones. A stop calls neither. The server bit is set and the status
published before `resume` runs, so a producer that resumes on `resume` sees
`EndpointHandle::is_ready` return `true`. An endpoint uses the hooks to stop
producing items at their origin while it is closed, instead of having them
refused.

## Submitting items

`EndpointHandle::process(item)` runs on the submitting thread:

1. If the pool has not started, refuse the item.
2. If the status is not `Ready`, refuse the item.
3. If the server endpoint is not ready, refuse the item.
4. Lock the router. If it is closed, the server is stopping: refuse the item.
5. Release the lock and get the incoming CPU of the item if the balancing mode
   uses it. Lock again, choose a worker ready for the endpoint and push the
   item to its queue of the endpoint.
6. If no worker is eligible, the last worker ready for the endpoint lost its
   bit or failed after step 3. The item is queued to the command loop, which
   sends it once a worker is ready for the endpoint, see
   [Backlog](#backlog).

`process` returns `Err(item)` only for the refusals in steps 1 to 4, or if
the command loop is gone in step 6. Once it returns `Ok`, the server owns the
item. The server does not retry refused items; the caller decides whether to
drop them, retry them, or wait for `resume` or `status_changed`.
`EndpointHandle::is_ready` reports the checks of steps 1 to 3 without
submitting.

`EndpointHandle::send(worker, item)` bypasses the server. It pushes the item
to the worker's queue of the endpoint even if the worker is not ready for it,
and fails only if the worker has stopped, or if the worker's endpoint with
that number has another item type or does not exist, for example a worker
started for another pool. The item waits until the worker's service for the
endpoint is ready. It works with workers started by `Worker::start`, without
starting the pool.

## Routing

The router is a `Mutex` around the list of routed workers, sorted by name,
the balancer state and a closed flag. All endpoint handles and the command
loop share it.

Worker membership:

- A worker joins when it first reports `Available`. By then its services are
  created and its CPU placement is known, which incoming CPU balancing needs.
- It stays while it is not ready for some or all endpoints. Eligibility is
  checked per item with an atomic load of the worker's endpoint bit.
- It leaves when it fails, or when a send to it fails because its queues are
  closed. The router then tries the next choice.
- A restarted worker, with the same name on a new thread, replaces its old
  entry and starts with a fresh load state.
- When the server stops, the router is closed and emptied.

A worker is eligible for an item of endpoint e while it is routed and its bit
e is set. Among eligible workers, the balancer prefers workers that are not
blocked.

### Load balancing modes

- **`RoundRobin`**: the next eligible worker after the last one used, skipping
  blocked workers while another eligible worker is not blocked.
- **`LeastLoaded`**: power of two choices. Draw two random workers that are not
  blocked and take the less loaded one if both are eligible. After a second
  draw that fails, draw from the eligible workers that are not blocked, or
  from all eligible workers if each of them is blocked. The less loaded of
  two workers is the one with lower utilization if the two differ by more
  than 0.1, and otherwise the one with fewer open connections, as reported
  to the worker's metrics, plus queued items of all endpoints.
- **`IncomingCpu`** (default): take the `LeastLoaded` choice, then look for a
  local worker for the item's incoming CPU: the workers placed on the
  physical core that contains it. The local candidate is the least loaded of
  the eligible workers that are not blocked, comparing two workers like
  `LeastLoaded` does. It is used if its utilization is at most 0.2 higher
  than the other choice's and its load is at most 1.5 times the other's plus
  16. Applies only when some workers are placed on CPUs and the item has an
  incoming CPU; otherwise it works like `LeastLoaded`.
- **`Reuseport`**: the router handles it like `IncomingCpu`.

### Load samples

The balancer samples each worker's runtime at most every 10 ms, during
dispatch in the load-based modes and during the reschedule check.

- **Utilization** is an exponential moving average, with a time constant of
  250 ms, of the runtime's busy time per wall time. A runtime turn counts once
  it ends. Intervals in which the worker was blocked, or in which a long turn
  ended, are not counted, so blocked time is not load.
- **Blocked** means the current runtime turn has run for 100 ms or more, or the
  runtime's latency sampler reports a stall or a sample overdue by 100 ms.

`RoundRobin` does not sample during dispatch. It sees blocked workers through
the reschedule check, which runs only with two or more workers.

## Command loop

The command loop is a single task that handles commands in order:

| Command | Sent by | Handling |
|---|---|---|
| `Item(endpoint, item)` | `EndpointHandle::process`, step 6 | dispatch, or append to the endpoint's backlog |
| `Worker(update)` | supervisor | update the router, move items, recompute the endpoints |
| `Pause` / `Resume` | `Server` | set the paused flag, close or open the endpoints, reply |
| `Stop` | `Server::stop` | run the stop sequence |
| `Signal` | signal task | stop, see [Shutdown](#shutdown) |
| `NotifyStopped` | awaiting `Server` | reply once stopped |

Items in commands have their type erased. The command loop keeps one backlog
per endpoint, which knows the endpoint's item type.

It also runs the reschedule check on a timer. While the server is stopping,
the loop only answers commands that wait for a reply; new items are dropped.

### Backlog

The command loop keeps one FIFO backlog per endpoint. It holds items that no
worker could take: items queued by `EndpointHandle::process` after a race,
and items taken from failed, not ready or blocked workers.

- A new item of endpoint e is dispatched directly only while backlog e is
  empty; otherwise it is appended. Items of an endpoint leave the server in
  the order they reached the command loop.
- While backlog e is not empty, endpoint e is not ready, so
  `EndpointHandle::process` refuses new items of e instead of letting them
  overtake.
- The backlog is sent in order when a worker becomes ready for the endpoint,
  stopping at the first item no worker takes.
- Items moved from a worker are dispatched without their incoming CPU and are
  not counted again in the incoming CPU metrics.

The backlog is unbounded, but only items the server already accepted reach it,
because new items of an endpoint are refused while its backlog is not empty.

### Worker updates

Each supervisor waits for a change of its worker's status or endpoint bits
and then sends `Update(worker)`, unless an update for the worker is already
queued. An `AtomicBool` per worker tracks this. The command loop clears the
flag before it reads the worker's state, so one update covers every change
made before it is handled, and a change made after the read sends a new one.
A flapping worker has at most one queued update.

The command loop handles an update in these steps:

1. Update the router's membership, see [Routing](#routing).
2. Under the router's lock, take the queued items the worker cannot process:
   every item of a failed worker, closing its queues so later sends fail, or
   the items of each endpoint whose bit is clear. Dispatch reads the bits
   under the same lock, so no item of such an endpoint is sent to the worker
   afterwards until it sets the bit again.
3. Append the taken items to their endpoints' backlogs.
4. For each endpoint, send its backlog while some worker is ready for the
   endpoint, then set the server endpoint bit to "some worker is ready and the
   backlog is empty".
5. Set the server status from "some endpoint is ready", publish it, then open
   or close each endpoint whose open state changed, calling its `resume` or
   `pause`.

A router may send an item to a worker just before the worker clears the
endpoint's bit. The item waits in the worker's queue until the worker sets
the bit again or the update moves it.

### Rescheduling blocked workers

With two or more workers, the command loop checks the workers every 50 ms.
If some workers are blocked and others are not, it takes the queued items of
the blocked workers for each endpoint that has an eligible worker that is not
blocked, and dispatches each item for its endpoint, or appends it to the
endpoint's backlog if the backlog is not empty or no worker takes it. Moved
items are counted in `ServerMetrics::rescheduled`.

The check goes dormant when no item was sent since the previous check and
every worker is idle: no queued items, no runtime turn in progress, and no
latency sampling on a timer. The next dispatch wakes it.

## Worker

### Start and placement

`Worker::start_with` creates one queue per endpoint and the status cell, then
starts a new arbiter thread. The CPU placement is applied in the arbiter's
init hook, before the runtime is created, so the runtime's memory is
allocated on the NUMA node of the worker's CPU. On success, the worker records
its CPU and the CPU's SMT siblings for incoming CPU balancing. The arbiter's
stop hook marks the worker `Failed`.

On its thread, the worker installs its metrics slot and spawns the worker
task. The task creates the services of the endpoints one after another, in
registration order, then takes the endpoints' sources and runs the loop.
When the task ends, normally or by a panic, the worker stops its arbiter, so
a panicking service ends the worker also on runtimes that catch task panics.

The placement plan puts workers on one logical CPU of each physical core
first, spread across NUMA nodes and shared L3 caches, then on the remaining
SMT siblings. Performance cores come before efficiency cores, and the plan
starts over when there are more workers than CPUs. A worker whose placement
cannot be applied runs unplaced and is never chosen as a local worker. See
`Affinity` for the pinning modes.

The public `Worker::start(name, pool, cpu)` runs a worker for the endpoints
of a pool without a server; the pool does not need to be started. The caller
sends items with `EndpointHandle::send`, watches `wait_for_status`, and stops
the worker with `stop`.

### Status and endpoint bits

| `WorkerStatus` | Meaning |
|---|---|
| `Unavailable` | initial; the services are being created, or the worker is stopping |
| `Available` | the services are created; each endpoint is gated by its bit |
| `Failed` | terminal; the worker panicked, a service could not be created at start, or the worker stopped |

The status is one `AtomicU64` with a change counter in the high bits and the
status in the low two bits. The endpoint bits are a `KeySet` of `AtomicU64`
words with their own change counter. One `Event` wakes the waiters of both.

- The worker publishes its bits in its first loop pass and then reports
  `Available`. It clears them before it leaves `Available`. A worker that is
  not `Available` has no bits.
- `Failed` clears the bits. It is set when the worker's status sender is
  dropped and by the arbiter's stop hook. The sender does not wake waiters
  while the thread is panicking, because some runtimes abort the process when
  a task on another thread is woken during unwinding; the stop hook wakes
  them instead.
- `wait_for_status` is per handle: each handle remembers the last state it
  reported, so every clone observes every change, and several changes between
  calls are reported once. The supervisors also wake on bit changes.

### Runners

A worker runs one runner per endpoint. A runner owns:

- the endpoint's service, in one of four states: being created, waiting
  before the next attempt to create it, running, or stopped;
- the receiving end of the worker's queue of the endpoint;
- the endpoint's source, if any, and at most one item held from it;
- at most one call of the service in flight.

A runner passes its items to the service one at a time: it takes the next
item only once the previous call has completed. Calls of different endpoints
run concurrently on the worker thread, so a long call of one endpoint does
not delay the items of the others. A service that works on an item for long
should spawn that work and return, or later items of its endpoint wait on
that worker.

### Queues

Each worker has one unbounded `async_channel` per endpoint. Every `Worker`
handle holds the queues; the runner receives from its endpoint's queue. A
runner closes its queue when it is dropped, so sends to a stopped worker fail
and return the item.

Items stay in the queues until a runner takes them, which keeps them visible
to the server: the command loop can take back the items of any endpoint the
worker is not ready for, or of a blocked or failed worker. Parking items in
the worker's own memory would hide them from rescheduling.

### Loop

The worker polls its runners in one future, raced against its stop command.
A pass polls every runner once, starting one runner later than the previous
pass, so one busy endpoint does not starve the others. Passes repeat while
some runner passed an item to its service. A runner's poll:

1. If a call is in flight, poll it. While it is pending, the runner reports
   no readiness change and stops here; its queue and source are not polled.
2. Poll the service's readiness. An `Err` re-creates the service, see
   [Service re-creation](#service-re-creation). A service that is being
   created is not ready.
3. If the service is not ready, poll the source with `ready = false`, unless
   an item is already held. The source may pause its input; an item it
   returns anyway is held. Report not ready.
4. Otherwise, take the next item: the held item, then a queued item, then an
   item from the source, polled with `ready = true`. With none, register the
   waker on the queue and report ready. The queue checks again after
   registering, so an item sent in between is not missed. The queue comes
   before the source, so a busy source cannot starve items sent by the
   server.
5. Call the service with the item. If the call does not complete at once, it
   stays in flight.

After each pass the worker sets each endpoint's bit from its runner's
readiness, reports a bit change to the supervisor, and after the first pass
becomes `Available`. Readiness, queues, sources and calls register the same
waker, so any change wakes the loop.

If a queue is closed while the worker runs, every `Worker` handle is gone:
the server is gone, and the worker stops itself with the default timeout.

### Sources

`Endpoint::source` returns an optional `Source` of items the worker produces
itself. The worker calls it on its thread once every service of the worker
is created, and passes the source's items to the endpoint's service on the
same worker. These items do not pass through the router or the server, so
balancing, the backlog and rescheduling do not apply to them.

The `ready` argument of `Source::poll_item` tells the source whether the
endpoint's service is ready. A source polled with `ready = false` should
return no item and can pause its input, so that items wait outside the
worker, for example in a kernel queue. An item returned anyway is held and
passed to the service first once it is ready; the source is not polled again
until then. `StreamSource` adapts a stream and polls it only while the
service is ready.

A source is kept when the service is re-created, and dropped when it ends or
when the worker stops, before the services shut down.

### Service re-creation

A readiness error re-creates the service of that endpoint only. The runner
shuts the old service down in a background task and calls `create` again; if
that fails, it retries every second until it succeeds or a stop arrives.
Until then the endpoint's bit is clear, so the server moves the endpoint's
queued items as for any lost bit. The queue and the source are kept, as are
the worker's status, its other endpoints and its metrics.

A `create` failure when the worker starts makes the worker `Failed` instead;
the supervisor restarts it.

### Stop

`Worker::stop(timeout)` sends a stop command and returns a `WorkerStop`
future. It resolves to `true` if the services shut down in time or the worker
is gone, and to `false` on timeout or if the worker was stopped before its
services were created. A zero timeout means the default of 3 s.

A worker can end without handling a stop command, if it panics or handles
another stop first. `WorkerStop` therefore also watches the worker's status
and resolves to `true` once it is `Failed`.

On the stop command the worker:

1. becomes `Unavailable`, which clears its bits, and ends its not-ready
   metrics periods;
2. drops every runner's source and held item, and stops re-creating
   services that are not running;
3. waits for the calls in flight, then awaits the `shutdown` of every
   running service concurrently, all within the timeout.

Then the worker task ends, the arbiter stops and the worker is `Failed`.
Items still queued are dropped with it.

## Failure and restart

A worker fails when one of its services panics, when a service cannot be
created at start, or when it stops. Its supervisor then:

- exits, if the server is stopping;
- otherwise stops the server if `stop_on_panic` is set, gracefully only with
  `graceful_shutdown`;
- otherwise sends an update, which removes the worker from the router and
  moves its queued items to other workers or the backlogs, waits 250 ms, and
  starts a new worker with the same name, id, placement and metrics slot.

The delay keeps a worker whose service fails at once from restarting in a
tight loop. The new worker starts `Unavailable` with no endpoint bits, creates
the services of every endpoint again, and joins the router when it becomes
`Available`. Its metrics continue those of the failed worker, with the
restart counted and the runtime totals carried over.

The items in the failed worker's calls are lost with it. Items still in its
queues are moved.

## Shutdown

A stop is requested with `Server::stop(graceful)`, by a signal, or by a
worker failure with `stop_on_panic`. A stop runs once; later requests wait
for it to finish.

1. Set the status to `Stopping`. The endpoints' `pause` hooks are not called,
   and their pause metrics periods end.
2. Close and empty the router. `EndpointHandle::process` now refuses items.
3. Await each endpoint's `stop`, one after another in registration order.
4. Stop every running worker, including unavailable and starting ones:
   - graceful with a non-zero `graceful_shutdown_timeout`: stop each worker
     with that timeout and wait for all of them, at most for the timeout;
   - otherwise: send each worker a stop with a zero timeout, so its services
     still get up to 3 s to shut down, without waiting.
5. Wait 250 ms, except in tests.
6. Set the status to `Stopped`, wake the waiters, close the command channel
   and, with `stop_runtime`, stop the runtime's system.
7. The command loop exits and calls each endpoint's `terminate`. It drops
   the endpoints' `incoming_cpu` functions, since an endpoint may hold its
   own handle, which refers to the router.

The graceful timeout bounds each worker's shutdown as a whole, not single
items. Items in the backlogs are dropped. If the command loop ends without a
stop, for example because its runtime stops, the status still becomes
`Stopped` and `terminate` still runs.

Unless signals are disabled, a task forwards process signals to the command
loop until the server stops:

| Signal | Stop |
|---|---|
| `SIGINT` | immediate |
| `SIGTERM` | graceful |
| `SIGQUIT`, `SIGSEGV`, `SIGABRT`, application panic | graceful with `graceful_shutdown`, immediate otherwise |
| `SIGHUP` | ignored |

Awaiting a `Server` sends `NotifyStopped` and resolves once the server has
stopped.

## Metrics

The server keeps one metrics slot per worker id and one entry per endpoint. A
restarted worker continues its slot. Each value has one writer:

| Values | Writer |
|---|---|
| items per endpoint, open connections, worker and endpoint not-ready periods | worker thread |
| I/O and page cache statistics | worker thread, through thread-local registration |
| runtime statistics | read from the worker's arbiter; totals of earlier arbiters kept |
| incoming CPU hits and misses | router, on the submitting thread |
| rescheduled items, endpoint pauses | command loop |

- A worker is counted as not ready while it is ready for no endpoint. An
  endpoint is counted as not ready on a worker while its runner last reported
  it not ready; a call in flight keeps the last state. A stopped worker ends
  all of its periods. The worker's item count is the sum over its endpoints.
- An endpoint's pause is counted from the first `resume`, since endpoints
  start closed. A server pause counts as a pause of every open endpoint; a
  stop ends the periods without counting.

`Server::metrics` takes a snapshot from any thread.

## Synchronization

| State | Written by | Read by | Mechanism |
|---|---|---|---|
| server status | command loop | any thread | `AtomicU64` with change counter, `Event` |
| server endpoint bits | command loop | submitters | `KeySet`, release / acquire |
| worker status | worker thread, arbiter stop hook | router, supervisor, command loop | `AtomicU64` CAS with change counter, `Event` |
| worker endpoint bits | worker thread | router, command loop | `KeySet`, change counter, `Event` |
| routed workers, balancer | command loop, submitters | same | `Mutex` |
| incoming CPU functions | submitters | – | `Mutex` per endpoint with `try_lock` |
| item queues | submitters, command loop (take back) | worker | `async_channel` per endpoint |
| update pending flag | supervisor | command loop | `AtomicBool` swap |
| a handle's server | server thread, once at start | submitters | `OnceLock` |

The design relies on these ordering rules:

1. A worker publishes its endpoint bits before it reports `Available` and
   clears them before it leaves `Available`.
2. The command loop sets a server endpoint bit and publishes the status
   before it calls the endpoint's `resume`. A producer that resumes on it
   sees the endpoint ready.
3. Items are taken back from a worker under the router's lock, the same lock
   dispatch holds while it reads the worker's bits.
4. The update flag is cleared before the worker's state is read, so no change
   goes unreported.
5. A queue is checked again after the worker registers its waker, so no send
   is missed.
6. The handles are connected and `Endpoint::start` runs before the command
   loop handles its first command, so `start` precedes every `resume`.

## Guarantees

- Items of an endpoint that is not ready never delay items of other
  endpoints, on a worker or in the server. A long call of one endpoint does
  not delay the calls of other endpoints on the same worker.
- `EndpointHandle::process` does not block on workers: the queues are
  unbounded and the router's lock is held only to choose a worker and push
  the item.
- Backpressure is expressed by refusals, status changes, the endpoint hooks
  and the `ready` argument of sources, not by queue capacity.
- Each backlog and each worker queue is FIFO. Items of one endpoint that are
  sent to different workers, or moved between workers, have no order, nor do
  source items relative to queued items.
- An item accepted by `EndpointHandle::process` reaches a worker's service,
  unless the server stops first or the worker that took the item fails.

## Source map

| File | Contents |
|---|---|
| `ntex-server/src/lib.rs` | crate root, re-exports |
| `ntex-server/src/endpoint.rs` | `Endpoint`, `Source`, `StreamSource`, `WorkerCtx`, `EndpointHandle`, type-erased endpoints and queues |
| `ntex-server/src/pool.rs` | `ServerPool` |
| `ntex-server/src/server.rs` | `Server`, item submission, server status word |
| `ntex-server/src/status.rs` | `ServerStatus` |
| `ntex-server/src/manager.rs` | command loop, supervisors, router, per-endpoint backlog, open endpoints, stop, signals |
| `ntex-server/src/balance.rs` | `LoadBalancing`, balancer, load samples |
| `ntex-server/src/wrk.rs` | `Worker`, worker status and endpoint bits, runners, worker loop |
| `ntex-server/src/affinity.rs` | `Affinity`, CPU topology, placement plan |
| `ntex-server/src/metrics.rs` | server, worker and endpoint metrics |
