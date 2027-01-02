# Changes

## [4.12.2] - 2027-01-01

* Windows x64: Stall backtraces end at a caller without unwind data, instead of
  guessing further frames from its stack

* Linux: Capture stall backtraces only if the unwinder is safe to use in a signal
  handler, otherwise a stall is reported without one. This turns them off with an
  older libgcc (Debian 11, Ubuntu 20.04, RHEL 8), with dynamically linked musl or
  static glibc, and on targets other than x86_64 and aarch64

* Linux: Stall backtraces start at the interrupted function. Without debug info
  the frames of the signal handler used up most of the report. Static musl on
  x86_64 is not fixed, its unwinder stops at the signal handler

* Deprecate the `syscall!` macro and hide it from the docs, it runs the caller's
  expression in a hidden `unsafe` block

## [4.12.1] - 2026-12-19

* `spawn()` and `spawn_detached()` store the spawned future once instead of
  twice, so each task allocation is smaller by at least the future's size

## [4.12.0] - 2026-12-14

* `spawn()`, `spawn_detached()`, `rt::spawn()`, `rt::spawn_detached()` and
  `spawn_sendable()` no longer panic without a runtime on the current thread.
  They drop the future without running it and log a warning, and the returned
  handle resolves to `JoinError`. With the `tokio` feature this applies outside
  any Tokio runtime; inside one, spawning outside a `LocalSet` still panics

## [4.11.0] - 2026-12-03

* Add a precise timer wheel with 1 ms precision at any delay,
  `TimerHandle::precise()` and `CallbackHandle::precise()` arm timers on it

* Fix short timers armed after no timer expired for a while landing on a
  coarse wheel level and firing late, the wheel clock now moves forward when a
  timer is armed

* `spawn_blocking()` runs the work in place when called from a thread-local
  destructor after the thread's system storage was destroyed, instead of
  panicking, which aborts the process

* `System::try_current()` returns `None` when called from a thread-local
  destructor after the thread's system storage was destroyed, instead of
  panicking

## [4.10.3] - 2026-11-30

* Add hidden `Runtime::next_deadline()`, the instant the timeout returned by
  `Runtime::poll()` ends at

## [4.10.2] - 2026-11-30

* Expire timers as of the start of the runtime turn, saves a clock read per
  turn

* The native runtime takes latency samples at the start of runtime turns
  instead of waking an idle arbiter, see `LatencyMetrics::deferred`

* The watchdog thread parks while every arbiter is idle, otherwise it wakes
  when a stall can start instead of every latency interval

## [4.10.1] - 2026-11-24

* Fix use-after-free when a native runtime's notifier drops the runtime during
  local task scheduling or cancellation

* Document that the native runtime cancels a detached pending task once no
  clone of its waker is stored

## [4.10.0] - 2026-11-17

* Each arbiter has its own blocking thread pool, `spawn_blocking()` on an
  arbiter thread no longer contends with other arbiters for one shared queue

* The blocking thread pool limit applies per arbiter and defaults to 64

* `System::pool_metrics()` sums the pools of all arbiters, add
  `Arbiter::pool_metrics()`

* Blocking pool threads on Linux and Android no longer inherit the CPU
  affinity of a pinned server worker, they use the affinity of the thread that
  created the pool

## [4.9.2] - 2026-11-16

* The blocking thread pool limit defaults to 64 threads per available CPU
  instead of 256

* Add `PoolMetrics::max_queue_depth` and `PoolMetrics::saturated_tasks` to
  detect a blocking pool with too few worker threads

## [4.9.1] - 2026-11-16

* The latency sampler and arbiter pings sleep on the runtime timer wheel
  instead of the `futures-timer` thread. Lateness is measured from the wheel
  deadline, and stalls from the deadline of the pending sample

## [4.9.0] - 2026-11-13

* Add `time` module with the timer wheel moved from `ntex-util`: `TimerHandle`,
  `CallbackHandle` and `system_time()`; delays are in milliseconds (`u64`)

* The native `Runtime` owns its timer wheel: `Runtime::poll()` expires due
  timers, no driver tasks are spawned. Handles created on a runtime are stale
  after it is dropped, they report elapsed and ignore reset

* `PollResult::Pending` holds the time until the next timer batch,
  drivers must not wait longer

* Add `RuntimeBuilder::timer_resolution()`

* Timer drivers sleep with the Tokio timer on the `tokio` runtime instead of
  the `futures-timer` thread, the Tokio runtime must have timers enabled

* Timer drivers sleep with the compio timer on the `compio` runtime instead of
  the `futures-timer` thread

## [4.8.1] - 2026-11-12

* Fatal signal handling is optional and disabled by default; `SIGSEGV` and
  `SIGABRT` handlers are no longer installed by `System::enable_signals()`.
  Use `Builder::fatal_signals(true)` to report them as `Signal::Panic`,
  servers stop on fatal signals only when it is enabled

## [4.8.0] - 2026-11-11

* Add `Runtime::run_ready()`, it runs ready tasks within the current turn,
  so drivers can run tasks between chunks of events without ending the turn

* `Runtime::poll_histogram()` records whole runtime turns, including driver-event
  processing before `poll()`, instead of the time spent inside `poll()`

## [4.7.0] - 2026-11-10

* Replace process-wide `task_callbacks()` and `task_opt_callbacks()`
  with per-system `TaskCallbacks` of plain `fn` pointers. `Builder::task_callbacks()`
  takes a `fn() -> TaskCallbacks` factory that is called on the system thread
  and each of its arbiter threads; `SystemConfig::task_callbacks()` returns it

## [4.6.0] - 2026-11-07

* Add `AbortOnUnwind` guard, it aborts the process if dropped before it is disarmed

* Add `Builder::timer_resolution()` to set the timer wheel resolution, a power
  of two between 1 and 16 ms, and `System::timer_resolution()` and
  `SystemConfig::timer_resolution()` accessors

* Fix lost timer wakeups on macOS. Remote wakes no longer consume the waking
  thread's `thread::park` token while waiting for the runtime registry lock

* Update `parking_lot` to 0.13, which fixes the Linux futex syscall argument
  type reported as undefined behavior by Miri

## [4.5.1] - 2026-10-28

* Change `spawn_sendable()` to return `SendableJoinHandle`. Dropping the handle
  now detaches the task by default. Use `cancel()` or `cancel_on_drop()` to
  request cancellation, and `is_finished()` to check completion

## [4.5.0] - 2026-10-28

* Add `spawn_sendable()` to spawn a local future and receive its `Send` output
  on another thread. Dropping the returned future requests cancellation

* Add `JoinHandle::cancel_on_drop()` to request cancellation when the handle is
  dropped, without waiting for cleanup. Supported by the native, Tokio, and
  Compio runtimes; handles still detach on drop by default

* Deprecate `JoinHandle::detach()` and `RemoteJoinHandle::detach()`. Drop the
  handle instead unless cancellation-on-drop is enabled. The deprecated
  `JoinHandle::detach()` still overrides cancellation-on-drop for compatibility.
  `spawn_blocking()` and `BlockingResult::detach()` are unchanged

## [4.4.0] - 2026-10-27

* Keep fatal signal handlers minimal to avoid hangs when another thread aborts or
  faults. Forward best-effort server shutdown notifications through a nonblocking
  pipe instead of capturing backtraces or updating the signal queue in the handler. #1152

* Retire a running task during reentrant shutdown and cancel it after its poll,
  rather than registering it again or leaving a self-wake queued after shutdown

* Abort the process on a panic during shutdown while an earlier panic is unwinding or
  held to be resumed, instead of suppressing it or replacing the original panic

* Unregister an arbiter and run its `on_shutdown` callbacks when its event loop panic
  unwinds through the runner, as for runners that return the panic as an error

* Add `LocalWaker`, a thread-confined owned wake handle with native owner-thread
  operations and a standard-waker fallback for other runtimes and wrapped
  wakers.

* Release `LocalWaker` and join handle references directly while remote wake
  commands are pending, instead of queueing each release of a remotely woken
  task behind them

## [4.3.0] - 2026-10-21

* Replace `async-task` with a custom task implementation

* Separate the remote task queue's producer tail and consumer head onto
  different cache lines to reduce contention without growing task allocations

* Keep raw task stage and join-waker accesses inside Loom tracking scopes,
  with coverage for reentrant callbacks and panic cleanup

* Track scheduler closure and notification flags in Loom, with parked-driver
  and concurrent-shutdown regression models

* Coordinate remote task publication with shutdown so late spawns, wakes and
  releases cannot leave tasks queued after the final drain

* Retry interrupted scheduler notifications; log and abort on other notification
  errors instead of silently leaving queued tasks stranded. Explicit
  `Handle::notify()` calls continue to return errors to the caller

* Abort if a scheduler notifier panics, like a notification error, instead of
  leaving later remote submissions without a wakeup. Explicit `Handle::notify()`
  calls continue to propagate panics to the caller

* Finish runtime shutdown even if task cleanup panics, closing remote admission
  and cancelling remaining tasks before resuming the first panic. Log and
  suppress secondary cleanup panics, preserving any already-unwinding panic

* Skip the thread-local owner lookup when spawning through `Runtime`,
  while `Handle` spawning still selects the local or remote queue dynamically

* Add `spawn_detached()` and `Handle::spawn_detached()`, spawn a task without
  a join handle, the output is dropped on completion

* Drop the output of a finished neon task when its `JoinHandle` is dropped or
  cancelled, instead of when the last waker is dropped

* Release the reserved join reference if a notifier panics during neon task
  spawning, instead of leaking the task output and runtime queue

* Do not wake the waiting waker of a dropped or cancelled neon `JoinHandle`,
  the waker is dropped right away on the runtime thread, or when the task
  completes or is freed if the handle is dropped on another thread

* Drop the futures of pending neon tasks when the runtime is dropped, a task
  waiting on a waker kept its future and the runtime queue alive

* Cancel a neon task spawned after its runtime is dropped, the future is
  dropped right away instead of being queued on the dropped runtime

* Require `F::Output: Send` for neon `Handle::spawn()`, a remote task could
  return a non-`Send` value to the spawning thread

* Keep neon queue fields read or written by other threads on separate cache
  lines from fields written by the runtime thread, speeds up remote waker
  clone/drop and remote wakes

* Use a zero-sized schedule function for neon tasks, avoids a waker
  reference count increment and decrement on every wake

* Fix compio `JoinHandle` never completing when it is polled on another thread
  and the task finishes while the handle registers its waker

* Add `Histogram::merge()`, sum of two histograms

* Add `Arbiter::with_init()`, runs a callback on the arbiter's thread before
  its runtime is created

* Add `Runtime::now()`, cached start of the current runtime turn

* Add `ntex_rt::now()`, start of the current runtime turn on neon and compio,
  `Instant::now()` on tokio

* Add `Runtime::busy_duration()` and `Handle::busy_duration()`, total time
  the runtime spent running tasks and handling driver events, for measuring
  utilization. `Handle::busy_duration()` returns `Option<Duration>` on all
  backends; on tokio it reports `worker_total_busy_duration` and returns `None`
  unless the arbiter runs on a current-thread runtime. On neon and compio it
  includes the current busy period, so other threads see a runtime that is
  stuck in a long task as busy

* Add `Runtime::current_turn()` and `Handle::current_turn()`, how long the
  current runtime turn has been running, for detecting stalled runtimes.
  Always `None` on tokio

* Add `Runtime::poll_count()`, `Runtime::poll_again_count()` and the
  `Handle` counterparts, number of polls and polls that left scheduled tasks,
  for detecting task backlog. The `Handle` methods return `None` on tokio

* Add `Runtime::self_wake_count()` and `Handle::self_wake_count()`, number of
  times a task woke itself while being polled. On neon, a task that keeps
  waking itself for `RuntimeBuilder::self_wake_threshold()` wakes and duration,
  10000 wakes over one second by default, is logged once as a possible busy
  loop. `Handle::self_wake_count()` returns `None` on tokio and compio

* Avoid a use-after-free when self-wake warning logging reenters the runtime,
  and suppress duplicate warnings from nested task polls

* Skip per-task self-wake streak and timestamp bookkeeping on neon when
  warnings are disabled with `RuntimeBuilder::self_wake_threshold(0, ...)`,
  while preserving the aggregate `self_wake_count()`

* Add `Runtime::poll_histogram()` and `Handle::poll_histogram()`, log2
  histogram of poll durations. The `Handle` method returns `None` on tokio

* Add arbiter scheduling latency sampling, `Arbiter::latency()` and
  `Builder::latency_interval()` (default 100ms, 0 disables)

* Detect stalled arbiters on a dedicated watchdog thread, `LatencyMetrics`
  reports `stalls`, `stall_duration` and `stalled`. The stall backtrace is
  captured by the watchdog instead of the ping task, `ping_threshold` is the
  stall threshold

* Add `Handle::current_task()`, spawn location of the running task, the stall
  log names the task that blocks the arbiter. `Runtime::spawn()`,
  `Handle::spawn()` and `spawn()` record the caller location. Returns `None`
  on tokio and compio

* `System::set_latency_callback()` callback receives the spawn location of the
  stalled task, the stall backtrace log names it

* Capture stalled arbiter backtraces on Windows (x86_64 and aarch64), the
  watchdog suspends the arbiter thread and walks its stack.
  `System::set_latency_callback()` is available on all platforms

* Start the latency sampler before `Arbiter::new()` returns, `Arbiter::latency()`
  returned `None` for a new arbiter

* Require tokio 1.45

* Add `ThreadPool::metrics()` and `System::pool_metrics()`, blocking thread pool
  threads, active and queued tasks, total queue wait and execution time

* Neon `Runtime` is no longer `Send`, its tasks must stay on the thread that
  created it. Use `Handle` to spawn tasks from other threads

## [4.2.1] - 2026-10-11

* Notify the driver once per poll for tasks scheduled from other threads

## [4.2.0] - 2026-10-08

* Spawn a single future type with or without task callbacks to reduce
  generated code

## [4.1.0] - 2026-10-01

* Add `Runtime::awake()`, tasks woken on the runtime thread while the driver
  is awake do not notify the driver

* Fix local tasks scheduled by tasks from other threads not being polled until
  the next driver event

## [4.0.0] - 2026-10-01

* Cache the thread id for task scheduling, `thread::current()` cloned the thread handle on every wake

* Release signal handling if the system's future panics, other systems could not enable signals

* Do not wake the signal handler task from the panic hook, compio aborted the process on panic

* Remove the deprecated `neon` feature, it had no effect

* Drop ping records of stopped arbiters, record late pongs in their own round

* Fix blocking pool exceeding its thread limit, blocking the caller, panicking
  when a thread cannot be started and stranding tasks when idle workers exit

* Panic handling calls the previous panic hook, the hook is installed once and
  delivers `Signal::Panic` only while signal handling is enabled

* Dispatch unix signals from a dedicated thread instead of the signal handler,
  fix data race and lost signals in the signal queue

* Capture stalled arbiter backtraces without locking or allocating in the
  SIGUSR2 handler

* Make `System::set_latency_callback()` thread-safe, the callback must be
  `Send + Sync`

* Fix data race when signal handling is enabled or disabled by systems on
  different threads

* Release signal handling when a system stops, so a later system can handle
  signals, `System::enable_signals()` has no effect while another system
  handles signals

* Fix `Arbiter::new()` name not matching the arbiter id

* Fix `System::with_config()` ignoring the `name` argument

* Fix endless loop after `SIGSEGV` when signal handling is enabled, the previous
  handler is restored after the signal is reported

* Fix panic when signal handling is enabled again on Windows

* Fix data race when task callbacks are set on another thread

* Fix `RuntimeBuilder::event_interval()` values 0 and 1, and run up to
  `event_interval` tasks from the overflow queue of remote tasks

* Fix undefined behavior when a task schedules another task while the task
  queue is run or cleared, tasks woken during shutdown are dropped as well

* compio: `spawn()` drops the future while the runtime shuts down, a task that
  spawned from its destructor corrupted the task queue being cleared

* Fix use-after-free in `with_item()` when the callback replaces or removes
  the stored value

* Fix panic when a value in arbiter storage accesses the storage from its
  destructor while the storage is cleared

* Add `Arbiter::on_shutdown()`, registers a callback that runs when the current
  arbiter shuts down

* Fix use-after-free in `with_item()` when the item was replaced or removed
  while `f` was running. `with_item()` now requires `T: Clone` and passes a
  clone of the item to `f`

* Fix process abort when arbiter storage is accessed during thread-local destruction

* Update compio to 0.19

## [3.17.3] - 2026-09-18

* Api docs improvements

## [3.17.2] - 2026-08-27

* Fix arbiter storage cleanup logic

## [3.17.1] - 2026-08-10

* Add panic handling support

## [3.17.0] - 2026-08-09

* Better handling for worker panics

* Add Arbiter::on_close() callback

## [3.16.1] - 2026-08-06

* Fix panic in arbiters pings

## [3.16.0] - 2026-08-03

* Allow to detach spawn blocking future

* Do not panic with BorrowMut in Arbiter::with_item()

## [3.15.7] - 2026-07-21

* Do not log tight loop stacktrace if signals handler is not installed

## [3.15.6] - 2026-07-21

* Fix System::list_arbiter_pings() api

## [3.15.5] - 2026-07-14

* `remove_all_items()` no longer holds refcell for duration of removal.

## [3.15.4] - 2026-06-25

* Disable arbiter pings is interval is set to 0

* Add a separate ping `threshold` parameter, wait this amount of time before
  checking the arbiter stack trace.

## [3.15.3] - 2026-06-21

* Add arbiter latency callback

## [3.15.2] - 2026-06-19

* Improve signals handling

## [3.15.0] - 2026-06-15

* Try to log stacktraces for arbiters in tight loop

## [3.14.0] - 2026-05-11

* Add System::get_value() API for system-wide storage access.

## [3.13.1] - 2026-05-09

* Add remove_all_items() helper, removes all arbiter's items

## [3.13.0] - 2026-05-08

* Add with_item() helper method

## [3.12.1] - 2026-04-02

* Update to ntex-error 2.0

## [3.12.0] - 2026-03-21

* Changes `ThreadPool::execute` behavior to not err on an exhausted threadpool

## [3.11.0] - 2026-03-21

* Expose `ThreadPool` type as part of the public api

## [3.10.0] - 2026-03-07

* Set start backtrace code line for ntex-error

## [3.9.0] - 2026-03-02

* Make task callbacks process wide

## [3.8.0] - 2026-02-16

* Export `get_item()` and `set_item()` methods

* Deprecate Arbiter's spawn related helpers

## [3.7.1] - 2026-02-13

* Export JoinHandle for neon runtime

## [3.7.0] - 2026-02-04

* Unify JoinHandle for all runtimes

## [3.6.0] - 2026-02-02

* Update compio to 0.18

## [3.5.0] - 2026-01-28

* Use system name for arbiters

* Add testing flag for system

## [3.4.0] - 2026-01-03

* Refactor io driver management

* Add thread pool for blocking operations

## [3.3.0] - 2025-12-15

* Upgrade neon to 0.2

## [3.2.0] - 2025-12-02

* Upgrade compio to 0.17

## [3.1.0] - 2025-12-01

* Add spawn_cbs_try helper method, returns bool and does not panics

## [3.0.0] - 2025-11-27

* Update MSRV

## [0.4.33] - 2025-11-12

* Upgrade to compio 0.16

## [0.4.32] - 2025-06-25

* Export Handle type

* Upgrade to compio 0.15

## [0.4.31] - 2025-05-26

* Upgrade to compio 0.14

## [0.4.29] - 2025-03-26

* Add Arbiter::get_value() helper method

## [0.4.27] - 2025-03-14

* Add arbiters pings ttl

* Retrieves a list of all arbiters in the system

* Add "neon" runtime support

* Drop glommio support

* Drop async-std support

## [0.4.26] - 2025-03-12

* Add Arbiter::spawn_with()

## [0.4.25] - 2025-03-11

* Adds Send bound to arbiter exec (#514)

## [0.4.24] - 2025-01-03

* Relax runtime requirements

## [0.4.23] - 2024-12-10

* Remove Unpin requirements for Arbiter::spawn()

## [0.4.22] - 2024-12-01

* Depend on individual compio packages

## [0.4.21] - 2024-11-25

* Update to compio 0.13

## [0.4.20] - 2024-10-17

* Allow to skip runtime feature for clippy run

## [0.4.19] - 2024-10-11

* Force runtime feature selection

## [0.4.18] - 2024-09-24

* Update to glommio v0.9

## [0.4.17] - 2024-09-24

* Update to compio v0.12

## [0.4.16] - 2024-09-02

* Allow to override block_on function

* Add stack size configuration

## [0.4.15] - 2024-08-30

* No runtime compatibility

## [0.4.14] - 2024-08-29

* Add `compio` runtime support

## [0.4.13] - 2024-04-04

* Use tokio Handle if available

## [0.4.12] - 2024-03-25

* Relax Arbiter::exec() generic param

## [0.4.11] - 2023-11-22

* Replace async-oneshot with oneshot

## [0.4.10] - 2023-11-02

* Upgrade async-channel to 2.0

## [0.4.9] - 2023-04-11

* Chore upgrade glommio to 0.8

## [0.4.8] - 2023-04-06

* Add enter/exit fn for spawn_cbs #195

## [0.4.7] - 2023-01-03

* Add callback for task spawning

## [0.4.6] - 2022-09-20

* Add System::block_on() helper method

* Fix async-std cannot find function block_on on windows

## [0.4.5] - 2022-06-20

* Add spawn_blocking stub

## [0.4.4] - 2022-02-20

* Upgrade to glommio 0.7

## [0.4.3] - 2022-01-17

* Add glommio runtime support

## [0.4.2] - 2022-01-11

* Enable all features for tokio runtime

## [0.4.1] - 2022-01-03

* Refactor async runtimes support

## [0.4.0] - 2021-12-30

* 0.4 release

## [0.4.0-b.3] - 2021-12-28

* Add `async-std` support

## [0.4.0-b.1] - 2021-12-22

* Fix lifetimes for unix_connect/unix_connect_in

## [0.3.2] - 2021-12-10

* Set spawn fn to ntex-util

## [0.3.1] - 2021-08-28

* Re-export time as different module

## [0.3.0] - 2021-08-27

* Do not use/re-export tokio::time::Instant

## [0.2.2] - 2021-04-03

* precise futures crate dependency

## [0.2.1] - 2021-02-25

* Drop macros

## [0.2.0] - 2021-02-23

* Migrate to tokio 1.x

## [0.1.2] - 2021-01-25

* Replace actix-threadpool with tokio's task utils

## [0.1.1] - 2020-04-15

* Api cleanup

## [0.1.0] - 2020-03-31

* Remove support to spawn futures with stopped runtime

* Fork to ntex namespace

## [1.0.0] - 2019-12-11

* Update dependencies

## [1.0.0-alpha.3] - 2019-12-07

### Fixed

* Fix compilation on non-unix platforms

### Changed

* Migrate to tokio 0.2


## [1.0.0-alpha.2] - 2019-12-02

Added

* Export `main` and `test` attribute macros

* Export `time` module (re-export of tokio-timer)

* Export `net` module (re-export of tokio-net)


## [1.0.0-alpha.1] - 2019-11-22

### Changed

* Migrate to std::future and tokio 0.2


## [0.2.6] - 2019-11-14

### Fixed

* Fix arbiter's thread panic message.

### Added

* Allow to join arbiter's thread. #60


## [0.2.5] - 2019-09-02

### Added

* Add arbiter specific storage


## [0.2.4] - 2019-07-17

### Changed

* Avoid a copy of the Future when initializing the Box. #29


## [0.2.3] - 2019-06-22

### Added

* Allow to start System using exsiting CurrentThread Handle #22


## [0.2.2] - 2019-03-28

### Changed

* Moved `blocking` module to `actix-threadpool` crate


## [0.2.1] - 2019-03-11

### Added

* Added `blocking` module

* Arbiter::exec_fn - execute fn on the arbiter's thread

* Arbiter::exec - execute fn on the arbiter's thread and wait result


## [0.2.0] - 2019-03-06

* `run` method returns `io::Result<()>`

* Removed `Handle`


## [0.1.0] - 2018-12-09

* Initial release
