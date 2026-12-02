# Worker pool design

This document describes how `ntex-server` runs a pool of workers: how items
reach a worker, how readiness is tracked, and how workers fail, restart and
stop. It covers the generic layer: `WorkerPool`, `ServerConfiguration`,
`Server` and `Worker`. A network server is one `ServerConfiguration`
implementation built on this layer and is not described here.

User-facing behavior is documented in the API docs and in the
[server guide](../docs/5-server.md). This document explains the mechanisms
behind it.

## Overview

```text
submitting thread       server thread                 worker thread
-----------------       -------------                 -------------
Server::process
  |  router: pick a worker --------------------------> queue per key
  |                                                        |
  +- no worker -> command loop                             v
                    backlog per key -----------------> service.call(item)
                    status, key readiness
                    hooks: pause / resume,               status, key bits
                           pause_key / resume_key           |
                       ^                                    |
                       +------ supervisor task <------------+
```

| Component | Runs on | Role |
|---|---|---|
| `WorkerPool` | caller | Builder; `run()` starts the server and returns a `Server`. |
| Command loop | thread that called `run()` | Owns the server state: worker set, per-key backlog, status, stop. |
| Supervisor | same thread, one task per worker | Reports worker changes to the command loop, restarts failed workers. |
| Router | any submitting thread | Chooses a worker for an item and queues the item there. |
| Worker | its own arbiter thread | Runs one service instance and feeds it items. |

The command loop and the supervisors are tasks on the runtime of the thread
that calls `run()`. That runtime must keep running while the server runs.

Items flow from submitters to workers:

1. A submitter calls `Server::process(item)`. The router picks a worker on the
   calling thread and pushes the item to that worker's queue for the item's
   readiness key.
2. The worker takes the item from its queue and calls its service.
3. If no worker can take the item, it is refused and returned to the caller,
   or kept in the command loop's backlog until a worker can take it.

Readiness flows the other way. Each worker publishes the keys it is ready
for. Supervisors report changes to the command loop, which derives the
server's key readiness and status from them and calls the configuration's
hooks.

## Configuration contract

`ServerConfiguration` is `Send + Clone + 'static`. The server clones it: each
worker and the router's key and incoming CPU functions get their own clone.
The service it creates stays on its worker thread, so it does not need to be
`Send`.

| Method | Called on | When |
|---|---|---|
| `create` | worker | when the worker starts, and after a readiness error |
| `local_items` | worker | once per worker start, after the first service is created |
| `keys` | server thread | when the server and each worker start; at least 1, constant |
| `key` | submitting thread | `Server::process` and `Worker::send`, only with more than one key |
| `incoming_cpu` | submitting thread | `Server::process`, only for CPU-aware balancing |
| `poll_key_ready` | worker | on every loop pass, after the service is ready |
| `pause_key` / `resume_key` | server thread | a key's readiness changes; not while stopping |
| `pause` / `resume` | server thread | the status leaves or enters `Ready`; not while stopping |
| `stop` | server thread | once, when a stop starts, before the workers stop |
| `terminate` | server thread | when the command loop exits |

Calls of `incoming_cpu` are not concurrent. The router keeps the function
behind a lock and calls it with `try_lock`, outside the router's own lock. An
item submitted while the function runs, for example by the function itself,
is sent without its incoming CPU.

`key` runs under a reentrant lock on a configuration clone, so a `key` that
submits items on the same thread does not deadlock. With a single key it is
never called and every item has key 0. A key out of range is a bug: it trips
a debug assertion and is clamped to the last key in release builds.

## Server status

`ServerStatus` is computed by the command loop from its own flags, in this
order of priority:

| Status | Condition |
|---|---|
| `Stopped` | the stop finished, or the command loop exited |
| `Stopping` | a stop is in progress |
| `Paused` | `Server::pause` was called and not undone by `resume` |
| `Ready` | some key is ready, see [Readiness](#readiness) |
| `Unavailable` | no key is ready, but one was ready before |
| `Starting` | no key has been ready yet |

`Paused` does not depend on the workers: the server stays paused while workers
fail, restart or become ready.

On a change, the command loop publishes the new status first and then calls
the configuration: `resume` when the status becomes `Ready`, `pause` when it
leaves `Ready` for `Paused` or `Unavailable`. Neither is called when the server
stops; the configuration gets `stop` instead.

The status is stored in one `AtomicU64`, with a change counter in the high
bits, together with an `Event`. `Server::status_changed` compares the whole
word, so a change that is undone before the waiter runs, such as
`Ready -> Unavailable -> Ready`, is still reported, with the latest status.

## Readiness

Readiness is tracked at three levels.

1. **Worker gate.** The service's own `poll_ready`. While it is not ready, the
   worker takes no item of any key. The gate is reported as
   `WorkerStatus::Available` or `Unavailable`.
2. **Worker key.** `poll_key_ready(svc, key)`, polled only while the gate is
   open. The worker publishes one bit per key. Bit k is set while the gate is
   open, key k is ready and the worker is not stopping.
3. **Server key.** Key k is ready while some routed worker has bit k set and
   the command loop's backlog of key k is empty. The command loop publishes
   one bit per key, which `Server::process` reads.

The server is `Ready` while it is not paused and some server key is ready.

Keys exist so that items of different keys never wait for each other. A worker
that is not ready for key A still takes and processes items of key B. Items of
A go to workers that are ready for A, or wait in the server. With
`keys() == 1` and the default `poll_key_ready`, the key level is the same as
the gate, and each worker has a single readiness.

The configuration hears about server keys through `resume_key(k)` and
`pause_key(k)`. Keys start not ready; for each key the two calls alternate,
starting with `resume_key`. The bit is set before `resume_key` runs and cleared
before `pause_key` runs, so a source that resumes on `resume_key` sees its key
ready. A configuration uses these hooks to stop producing items of a key at
their source while the key is not ready, instead of having them refused.

## Submitting items

`Server::process(item)` runs on the submitting thread:

1. Compute the item's key with `key`.
2. If the status is not `Ready`, refuse the item.
3. If the server key is not ready, refuse the item.
4. Lock the router. If it is closed, the server is stopping: refuse the item.
5. Release the lock and get the incoming CPU of the item if the balancing mode
   uses it. Lock again, choose a worker and push the item to its key queue.
6. If no worker is eligible, the last worker ready for the key lost its bit or
   failed after step 3. The item is queued to the command loop, which sends it
   once a worker is ready for the key, see [Backlog](#backlog).

`process` returns `Err(item)` only for the refusals in steps 2 to 4, or if
the command loop is gone in step 6. Once it returns `Ok`, the server owns the
item. The server does not retry refused items; the caller decides whether to
drop them, retry them, or wait for `status_changed` or `resume_key`.

`Worker::send(item)` bypasses the server. It pushes the item to the worker's
queue for its key even if the worker is not ready, and fails only if the
worker has stopped. The item waits until the worker is ready for its key.

## Routing

The router is a `Mutex` around the list of routed workers, sorted by name,
the balancer state and a closed flag. All `Server` clones and the command loop
share it.

Worker membership:

- A worker joins when it first reports `Available`. By then its CPU placement
  is known, which incoming CPU balancing needs.
- It stays while it is `Unavailable` or not ready for some keys. Eligibility
  is checked per item with an atomic load of the worker's key bit.
- It leaves when it fails, or when a send to it fails because its queues are
  closed. The router then tries the next choice.
- A restarted worker, with the same name on a new thread, replaces its old
  entry and starts with a fresh load state.
- When the server stops, the router is closed and emptied.

A worker is eligible for an item of key k while it is routed and its bit k
is set. Among eligible workers, the balancer prefers workers that are not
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
  to the worker's metrics, plus queued items.
- **`IncomingCpu`** (default): take the `LeastLoaded` choice, then look for a
  local worker for the item's incoming CPU: the workers placed on that CPU, or
  if there are none, the workers whose physical core contains it. The local
  candidate is the eligible, not blocked one with the lowest utilization,
  then the lowest load. It is used if its utilization is at most 0.2 higher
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
| `Item(item, key)` | `Server::process`, step 6 | dispatch, or append to the backlog |
| `Worker(update)` | supervisor | update the router, move items, recompute keys |
| `Pause` / `Resume` | `Server` | set the paused flag, reply |
| `Stop` | `Server::stop` | run the stop sequence |
| `Signal` | signal task | stop, see [Shutdown](#shutdown) |
| `NotifyStopped` | awaiting `Server` | reply once stopped |

It also runs the reschedule check on a timer. While the server is stopping,
the loop only answers commands that wait for a reply; new items are dropped.

### Backlog

The command loop keeps one FIFO backlog per key. It holds items that no
worker could take: items queued by `Server::process` after a race, and items
taken from failed, not ready or blocked workers.

- A new item of key k is dispatched directly only while backlog k is empty;
  otherwise it is appended. Items of a key leave the server in the order they
  reached the command loop.
- While backlog k is not empty, server key k is not ready, so
  `Server::process` refuses new items of k instead of letting them overtake.
- The backlog is sent in order when a worker becomes ready for the key,
  stopping at the first item no worker takes.
- Items moved from a worker are dispatched without their incoming CPU and are
  not counted again in the incoming CPU metrics.

The backlog is unbounded, but only items the server already accepted reach it,
because new items of a key are refused while its backlog is not empty.

### Worker updates

Each supervisor waits for a change of its worker's status or key bits and
then sends `Update(worker)`, unless an update for the worker is already
queued. An `AtomicBool` per worker tracks this. The command loop clears the
flag before it reads the worker's state, so one update covers every change
made before it is handled, and a change made after the read sends a new one.
A flapping worker has at most one queued update.

The command loop handles an update in these steps:

1. Update the router's membership, see [Routing](#routing).
2. Under the router's lock, take the queued items the worker cannot process:
   every item of a failed worker, closing its queues so later sends fail, or
   the items of each key whose bit is clear. Dispatch reads the bits under the
   same lock, so no item of such a key is sent to the worker afterwards until
   it sets the bit again.
3. Append the taken items to their keys' backlogs.
4. For each key, send its backlog while some worker is ready for the key, then
   set the server key to "some worker is ready and the backlog is empty".
   Call `resume_key` or `pause_key` if it changed.
5. Set the server status from "some server key is ready".

A router may send an item to a worker just before the worker clears the
item's key bit. The item waits in the worker's queue until the worker sets the
bit again or the update moves it.

### Rescheduling blocked workers

With two or more workers, the command loop checks the workers every 50 ms.
If some workers are blocked and others are not, it takes the queued items of
the blocked workers for each key that has an eligible worker that is not
blocked, and dispatches each item for its key, or appends it to the key's
backlog if the backlog is not empty or no worker takes it. Moved items are
counted in `ServerMetrics::rescheduled`.

The check goes dormant when no item was sent since the previous check and
every worker is idle: no queued items, no runtime turn in progress, and no
latency sampling on a timer. The next dispatch wakes it.

## Worker

### Start and placement

`Worker::start_with` creates the key queues and the status cell, then starts
a new arbiter thread. The CPU placement is applied in the arbiter's init hook,
before the runtime is created, so the runtime's memory is allocated on the
NUMA node of the worker's CPU. On success, the worker records its CPU and the
CPU's SMT siblings for incoming CPU balancing. The arbiter's stop hook marks
the worker `Failed`.

On its thread, the worker installs its metrics slot and spawns the service
task. When that task ends, normally or by a panic, the worker stops its
arbiter, so a panicking service ends the worker also on runtimes that catch
task panics.

The placement plan puts workers on one logical CPU of each physical core
first, spread across NUMA nodes and shared L3 caches, then on the remaining
SMT siblings. Performance cores come before efficiency cores, and the plan
starts over when there are more workers than CPUs. A worker whose placement
cannot be applied runs unplaced and is never chosen as a local worker. See
`Affinity` for the pinning modes.

The public `Worker::start` runs a worker without a server. The caller sends
items with `Worker::send`, watches `wait_for_status`, and stops the worker
with `stop`.

### Status and key bits

| `WorkerStatus` | Meaning |
|---|---|
| `Unavailable` | initial; the service is being created, or its gate is closed |
| `Available` | the gate is open; keys are gated separately |
| `Failed` | terminal; the worker panicked, its first service could not be created, or it stopped |

The status is one `AtomicU64` with a change counter in the high bits and the
status in the low two bits. The key bits are a `KeySet` of `AtomicU64` words
with their own change counter. One `Event` wakes the waiters of both.

- The worker sets its key bits before it reports `Available` and clears them
  before it leaves `Available`. A worker that is not `Available` has no bits.
- `Failed` clears the bits. It is set when the worker's status sender is
  dropped and by the arbiter's stop hook. The sender does not wake waiters
  while the thread is panicking, because some runtimes abort the process when
  a task on another thread is woken during unwinding; the stop hook wakes
  them instead.
- `wait_for_status` is per handle: each handle remembers the last state it
  reported, so every clone observes every change, and several changes between
  calls are reported once. `wait_for_change` also wakes on key bit changes.

### Queues

Each worker has one unbounded `async_channel` per key. Every `Worker` handle
holds the senders; the worker owns the receivers. When the worker drops its
end, it closes every channel, so sends to a stopped worker fail and return
the item.

Items stay in the channels until the worker takes them, which keeps them
visible to the server: the command loop can take back the items of any key
the worker is not ready for, or of a blocked or failed worker. Parking items
in the worker's own memory would hide them from rescheduling.

### Loop

The worker waits for its next item with one future, raced against its stop
command:

1. Poll the service's `poll_ready`.
   - `Err`: become `Unavailable` and re-create the service.
   - `Pending`: become `Unavailable`, which clears the key bits, and wait.
2. Poll `poll_key_ready` for each key and set or clear its bit. An `Err`
   re-creates the service.
3. Become `Available`.
4. Take a queued item of a ready key. Keys are tried in turn, starting after
   the key of the last item taken, so one busy key does not starve the others.
5. Poll the local item source, see [Local items](#local-items).
6. Register the waker on the queues of the ready keys that were empty, and
   wait. A queue checks again after registering, so an item sent between
   steps 4 and 6 is not missed.

The service's `poll_ready` and `poll_key_ready` register the same waker, so a
readiness change wakes the loop. The queues are checked before the local
source, so local items cannot starve items sent by the server.

The worker calls its service with each item and awaits the call before it
takes the next item. A service that works on an item for long should spawn
that work and return. A stop command is noticed between items.

If the queues are closed while the worker runs, the server is gone: the
worker stops itself with the default timeout.

### Local items

`local_items` returns a stream of items the worker produces itself. The worker
calls it on its thread after the first service is created, and passes its
items to the same service. The source is polled only while the service is
ready, after the queues, and is not subject to key readiness. It is kept when
the service is re-created, and dropped when it ends or when the worker stops,
before the service shuts down.

A source inside this crate can follow key readiness itself. Before calling
`local_items`, the worker offers its key bits through a crate-private
thread-local handle. If the source takes it, the worker also polls the source
while the gate is closed, so the source sees the cleared bits and can pause
its own inputs. User sources cannot take the handle.

### Service re-creation

A readiness error, from the gate or from a key, makes the worker
`Unavailable`, which clears its bits. It shuts the old service down in a
background task and calls `create` again every second until it succeeds or a
stop arrives. The queues, the local source, the status cell and the metrics
are kept, so the server moves the queued items as for any lost key bit.

A `create` failure when the worker starts makes the worker `Failed` instead;
the supervisor restarts it.

### Stop

`Worker::stop(timeout)` sends a stop command and returns a `WorkerStop`
future. It resolves to `true` if the service shut down in time or the worker
was already gone, and to `false` on timeout or if the worker was stopped
before its service was created. A zero timeout means the default of 3 s.

On the stop command the worker becomes `Unavailable`, which clears its bits,
drops its local source, ends its not-ready metrics periods, and awaits the
service's `shutdown` within the timeout. Then the service task ends, the
arbiter stops and the worker is `Failed`. Items still queued are dropped with
it.

## Failure and restart

A worker fails when its service panics, when its first service cannot be
created, or when it stops. Its supervisor then:

- exits, if the server is stopping;
- otherwise stops the server if `stop_on_panic` is set, gracefully only with
  `graceful_shutdown`;
- otherwise sends an update, which removes the worker from the router and
  moves its queued items to other workers or the backlog, waits 250 ms, and
  starts a new worker with the same name, id, placement and metrics slot.

The delay keeps a worker whose service fails at once from restarting in a
tight loop. The new worker starts `Unavailable` with no key bits and joins the
router when it becomes `Available`. Its metrics continue those of the failed
worker, with the restart counted and the runtime totals carried over.

An item the failed worker had already taken is lost with it. Items still in
its queues are moved.

## Shutdown

A stop is requested with `Server::stop(graceful)`, by a signal, or by a
worker failure with `stop_on_panic`. A stop runs once; later requests wait
for it to finish.

1. Set the status to `Stopping`. The `pause` hook is not called.
2. Close and empty the router. `Server::process` now refuses items, and the
   key hooks are no longer called.
3. Await the configuration's `stop`.
4. Stop every running worker, including unavailable and starting ones:
   - graceful with a non-zero `graceful_shutdown_timeout`: stop each worker
     with that timeout and wait for all of them, at most for the timeout;
   - otherwise: send each worker a stop with a zero timeout, so each service
     still gets up to 3 s to shut down, without waiting.
5. Wait 250 ms, except in tests.
6. Set the status to `Stopped`, wake the waiters, close the command channel
   and, with `stop_runtime`, stop the runtime's system.
7. The command loop exits and calls `terminate`.

The graceful timeout bounds each worker's shutdown as a whole, not single
items. Items in the backlog are dropped. If the command loop ends without a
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

The server keeps one metrics slot per worker id. A restarted worker continues
its slot. Each value has one writer:

| Values | Writer |
|---|---|
| items, open connections, gate and key not-ready periods | worker thread |
| I/O and page cache statistics | worker thread, through thread-local registration |
| runtime statistics | read from the worker's arbiter; totals of earlier arbiters kept |
| incoming CPU hits and misses | router, on the submitting thread |
| rescheduled items | command loop |

A key's not-ready period is measured only while the gate is open. While the
gate is closed, a key keeps the state of its last check. A key readiness
error counts as ready, since it re-creates the service, and a stopped worker
ends all of its periods. `Server::metrics` takes a snapshot from any thread.

## Synchronization

| State | Written by | Read by | Mechanism |
|---|---|---|---|
| server status | command loop | any thread | `AtomicU64` with change counter, `Event` |
| server key bits | command loop | submitters | `KeySet`, release / acquire |
| worker status | worker thread, arbiter stop hook | router, supervisor, command loop | `AtomicU64` CAS with change counter, `Event` |
| worker key bits | worker thread | router, command loop | `KeySet`, change counter, `Event` |
| routed workers, balancer | command loop, submitters | same | `Mutex` |
| incoming CPU function | submitters | – | `Mutex` with `try_lock` |
| item queues | submitters, command loop (take back) | worker | `async_channel` per key |
| update pending flag | supervisor | command loop | `AtomicBool` swap |

The design relies on these ordering rules:

1. A worker sets its key bits before it reports `Available` and clears them
   before it leaves `Available`.
2. The command loop sets a server key bit before it calls `resume_key`, and
   publishes the status before it calls `resume`. A source that resumes on
   either sees the key or the status ready.
3. Items are taken back from a worker under the router's lock, the same lock
   dispatch holds while it reads the worker's bits.
4. The update flag is cleared before the worker's state is read, so no change
   goes unreported.
5. A queue is checked again after the worker registers its waker, so no send
   is missed.

## Guarantees

- Items of a key that is not ready never delay items of other keys, on a
  worker or in the server.
- `Server::process` does not block on workers: the queues are unbounded and
  the router's lock is held only to choose a worker and push the item.
- Backpressure is expressed by refusals, status changes and the key hooks,
  not by queue capacity.
- Each backlog and each worker key queue is FIFO. Items of one key that are
  sent to different workers, or moved between workers, have no order.
- An item accepted by `Server::process` reaches a worker's service, unless the
  server stops first or the worker that took the item fails.

## Source map

| File | Contents |
|---|---|
| `src/lib.rs` | `ServerConfiguration` |
| `src/pool.rs` | `WorkerPool` |
| `src/server.rs` | `Server`, item submission, server status word |
| `src/status.rs` | `ServerStatus` |
| `src/manager.rs` | command loop, supervisors, router, backlog, stop, signals |
| `src/balance.rs` | `LoadBalancing`, balancer, load samples |
| `src/wrk.rs` | `Worker`, key queues, worker status, worker loop |
| `src/affinity.rs` | `Affinity`, CPU topology, placement plan |
| `src/metrics.rs` | server, worker and key metrics |
