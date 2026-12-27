# Changes

## [4.12.2] - 2026-12-28

* `Counter::acquire()` serves waiting tasks in order, later calls could overtake
  them for as long as the counter was busy; a released slot wakes only the next
  waiter

* Fix a panic in `Counter` when a waker drops a counter while it is woken

* Fix a stalled `bstream` when the high watermark is set to zero

* `DefaultRetryPolicy` does not clone a request when no retry is left

* A zero duration disables `KeepAlive`, it used to fail every call

* `Condition::notify()` and `OneRequest` no longer stay slow after a burst of
  waiters

* `Condition::notify_and_lock()` wakes a waiter that registers again while it is
  being woken

## [4.12.1] - 2026-12-08

* Avoid a queue allocation when a `bstream` receiver buffers just one byte chunk

## [4.12.0] - 2026-12-03

* Add `sleep_precise()`, `Sleep::precise()`, `Deadline::precise()`,
  `Interval::precise()`, `Timeout::precise()` and `CallbackTimer::precise()`,
  timers with 1 ms precision on the precise wheel of `ntex-rt`

## [4.11.1] - 2026-11-19

* Fix undefined behavior when a `Debug` formatter of `Condition` reenters the condition

* `select()` and `join()` return their combinator futures directly instead of
  wrapping them in an `async fn`, halving the future size

## [4.11.0] - 2026-11-13

* Breaking: `Ticket::turn()`, `Ticket::poll_turn()` and `Turn::poll_turn()` return
  `Result<(), Canceled>`; `Ordered` requires `A::Error: From<Canceled>`

* `Ticket::pass()` takes `&mut self` and keeps the ticket, add `Ticket::is_passed()`

* Add `Tickets::cancel()` and `Ticket::cancel()` to cancel turn waits of all outstanding
  tickets, `Ticket::is_canceled()`

## [4.10.0] - 2026-11-13

* Timer wheel moved to `ntex_rt::time`; `TimerHandle`, `system_time()` and
  `now()` are re-exported, `CallbackTimer` wraps `ntex_rt::time::CallbackHandle`

* Drop `futures-timer` dependency

## [4.9.0] - 2026-11-09

* Add `services::ordered`: `Ordered` runs one service concurrently and enters
  a second service in ticket order; tickets come from call arrival order or
  from an external system (`Ticket`, `Tickets`, `Sequencer`, `tickets()`)

* Document that `mpsc::Receiver`, `Sender::closed`, `Sleep`, `Deadline` and
  `TimerHandle` wake only the most recently polled task; wait from one task at
  a time

* `TimerHandle` is neither `Send` nor `Sync`, and neither are `Sleep`,
  `Deadline`, `Interval`, and `Timeout`; a handle indexes the current thread's
  timer wheel, so using or dropping it on another thread panicked or touched an
  unrelated timer. To run a timer on another thread, send a future that creates
  it there, e.g. spawn it locally from the sent future

* Add `Counter::acquire()` and `Counter::try_get()`, which take a slot only
  when capacity is free; `Counter::available()` is documented as advisory, and
  `InFlight` now acquires slots atomically so concurrent callers cannot exceed
  the limit

* Channel EOF is terminal: `mpsc::Receiver::sender()` returns a closed sender
  once the channel is closed or every sender was dropped, instead of reopening
  it; `bstream::Sender::feed_data()` drops chunks after EOF or an error, and
  `set_error()` is ignored after EOF

* Document that `services::Timeout` and `TimeoutService` bound only request
  execution, not the wait for readiness; wrap `Pipeline::call` with
  `time::timeout` to bound the whole operation

* `Deadline::is_elapsed()` returns `false` for a disabled
  zero-duration deadline, matching polling, which never completes. It
  previously returned `true`

* `Millis::from(Duration)` rounds sub-millisecond parts up, so a positive duration
  never becomes zero (disabled)

* Negative `i32` conversions to `Millis` and `Seconds` log an error and panic in
  debug builds; release builds still use zero

## [4.8.0] - 2026-11-07

* Use the timer resolution of the current system for the timer wheel, see
  `ntex_rt::Builder::timer_resolution()`. Defaults to 16 ms

## [4.7.0] - 2026-11-04

* `Timeout` and `Retry` use cache-aware `Ctx::call` instead of removed `Ctx::call_nowait`

## [4.6.0] - 2026-11-03

* Add `services::reconnect` with `Reconnect`, `ReconnectService`, and configurable
  error policies for lazy service creation and reconnection. Creation and
  readiness failures use bounded retries and cancellation-safe exponential
  backoff; failed requests are never replayed

## [4.5.1] - 2026-10-31

* Make join_all return impl Future

* Forward .bind() for Either services

## [4.5.0] - 2026-10-27

* Keep owned local wake handles in timer registrations and driver teardown,
  preserving 32-byte timer entries on 64-bit targets and existing in-place
  expiry delivery and callback handling

* Store runtime-local wake handles in `task::LocalWaker`. Add `take_local()` to
  extract the owned local handle; `take()` still returns a standard `Waker` without
  cloning

* Preserve the registered waker if cloning a replacement panics, while keeping
  slot state consistent during reentrant clone, drop, and wake callbacks

## [4.4.0] - 2026-10-21

* Add `bstream::channel_with_notifier()` for notification-invalidated sender
  readiness. Watermark and terminal-state transitions, including receiver drop,
  invalidate subscribed services before waking waiters. Putting data back also
  updates sender backpressure. Plain channels do not allocate a notifier.

* `KeepAliveService` invalidates cached readiness when its idle timer expires.
  Its callback timer is canceled on shutdown or drop and rearms extended deadlines
  without waking readiness. Calls extend the deadline, and an explicit readiness
  bypass can restart an expired service.

* `BufferService` preserves queue/token cleanup when readiness callbacks panic
  and invalidates capacity before waking requests canceled during shutdown.

* `InFlightService` and `OneRequestService` notify readiness changes when capacity
  fills or is released, including on cancellation and errors. Notifications reach
  every pipeline sharing the service. `Counter::bind()` subscribes other
  services to the counter's capacity changes.

* Both limiters keep an independent readiness cache for the wrapped service.
  Capacity notifications preserve that cache; wrapped services must notify their
  own readiness changes. `InFlightService` no longer uses `call_nowait()`.

* Add local `time::CallbackTimer` with reusable one-shot callbacks, reset,
  cancellation and shutdown-safe delivery

* Restore timer wheel storage on unwinding. Wakers run in place without a
  notification buffer and must not reenter the timer wheel. Callback delivery
  runs outside wheel access and refreshes time before processing further timers

## [4.4.0] - 2026-10-20

* `BufferService` is ready while the buffer has room, independent of the inner
  service. Buffered requests are released in order and wait for inner readiness
  themselves, so cached readiness no longer stalls calls. Inner readiness errors
  are returned to the waiting request. The buffer size is a soft limit

* Re-export `ntex_rt::spawn_detached()`

* `time::now()` returns `ntex_rt::now()`, the start of the current runtime turn on
  neon and compio, `Instant::now()` on tokio. The lowres `Instant` cache is removed

## [4.3.0] - 2026-10-06

* `BufferService` uses pipeline readiness of the inner service instead of `call_nowait()`

* `TimeoutService` does not check readiness of the inner service on call, it is covered
  by the outer readiness check

* `RetryService` does not check readiness of the inner service on the first call

* `InFlightService` checks readiness of the inner service once per call, the call
  skips the check if no call entered the service since its last readiness check

## [4.2.1] - 2026-10-03

* The time cached by the timer driver did not expire, `now()` returned a stale
  time until the next timer wakeup, so io timers started meanwhile, e.g. a
  restarted keep-alive timer, expired up to a second early

## [4.2.0] - 2026-10-01

* Timers of a system started after another system stopped on the same thread
  never fired, the timer drivers of the stopped runtime were not dropped and
  the next runtime did not start its own

* `clone_io_error()` uses the error's display output as the message, instead of
  its debug output, so a cloned error displays the same as the original

* Dropping the last `bstream::Sender` wakes a pending read, before the receiver
  could wait forever

* `BufferService` shutdown releases buffered requests one at a time, as
  readiness does, and shuts down the wrapped service after the last one
  completes

* Fix `Counter::unavailable()`, it was never woken once the counter reached
  its capacity

* `mpsc::Receiver` is reported as terminated only after buffered messages are
  received

* Fix `bstream::Sender::poll_ready()`, it now reports `Status::Dropped` after an
  error and `Status::Eof` after EOF instead of `Status::Ready`

* `LocalWaker::register()` no longer clones the waker when the same waker is
  already registered

* Fix `OneRequestService`: a dropped call no longer blocks the service forever,
  every waiting caller is woken, and calls cannot overlap after several callers
  observe readiness

* Fix memory corruption in `mpsc::Receiver` drop when a buffered message sends
  on the same channel from its `Drop`

* Streamline the timer wheel, `now()` and `system_time()` no longer touch the wheel
  when the cached time is valid, and the per-thread wheel is ~4KiB smaller

* `TimerHandle::reset()` no longer adds an extra 16ms tick to short delays

* Fix early timer expiry, a timer was measured from the cached time, which
  goes stale while the thread is blocked; timers now use `Instant::now()`

* The cached `time::now()` and `time::system_time()` values are refreshed every
  150ms instead of 5ms

* Remove `time::query_system_time()`, it was identical to `time::system_time()`

* Fix timer drift, a late wakeup of the timer driver delayed all later timers by
  the same amount; overdue timers now fire in a single pass

* Fix `TimerHandle::reset(0)` not waking the task waiting on the timer

* Dropping the lowres timer driver no longer stops the timer wheel, and dropping
  either driver no longer allows the other one to be spawned twice

* Fix abort when a `TimerHandle` is dropped by a thread-local destructor after
  the timer wheel is destroyed

* Add `mpsc::Sender::poll_closed()` and `mpsc::Sender::closed()` to wait until the receiver
  is dropped or the channel is closed

* `bstream` wakes a sender blocked by backpressure once the buffer is drained
  to the low watermark, instead of after every consumed chunk

* Add `bstream::Receiver::set_watermarks()` to configure the high and low
  watermarks, deprecate `bstream::Receiver::max_buffer_size()`

## [4.1.0] - 2026-09-21

* The first `Interval` tick completes immediately, matching tokio's `interval`

* Round zero delays in `Sleep::reset()` and the `Interval` period up to 1 ms

* Propagate `Buffer::cancel_on_shutdown()` to the created service

* Improve API documentation for channels, timers, futures, and services

* Align service timeout ordering with `time::timeout()`

* Remove unnecessary `Default` bound from `condition::Waiter` future

* Wake pending `mpsc` receive operations when the receiver is closed

* Recompute `bstream` sender readiness when its buffer threshold changes

* Saturate overflowing `Millis` and `Seconds` conversions

* Remove `Clone` from `OneRequestService` to preserve its single-call guarantee

## [4.0.0] - 2026-09-14

* Refactor Condition result

* Removed EitherService in favor of Either<S1, S2>

* Removed Ready

* Removed Variant service

## [4.0.0-beta.1] - 2026-08-25

* Re-export HashMap and HashSet

## [4.0.0-beta.0] - 2026-08-24

* Migrate to ntex-service 5

* Add Variant service

* Use hashbrown HashMap, HashSet

## [3.6.1] - 2026-05-11

* Add helper method bstream::Sender::is_closed()

## [3.6.0] - 2026-05-03

* Use NonZeroUsize for TimerHandle so size of Option<TimerHandle>
  is same as TimerHandle

## [3.5.1] - 2026-04-02

* Update to ntex-error 2.0

## [3.5.0] - 2026-03-14

* Move ErrorMessage to ntex-error

## [3.4.0] - 2025-12-17

* Upgrade to ntex-service v4

## [3.3.0] - 2025-12-14

* Fix nowait handling for Inflight service call, fixes deadlock

## [3.2.0] - 2025-12-07

* More channel::bstream improvements

## [3.1.0] - 2025-11-27

* Implement Middleware2 for services

* channel::bstream improvements

## [3.0.0] - 2025-11-27

* Update ntex-bytes

* Remove deprecated api

## [2.15.0] - 2025-10-10

* Fix readiness check for Variant service

## [2.14.0] - 2025-09-10

* Use ahash instead of fxhash

## [2.13.0] - 2025-07-16

* Add helper methods for ErrorMessage

## [2.12.1] - 2025-07-03

* Fix type for fmt_err and fmt_err_string helpers

## [2.12.0] - 2025-06-13

* Add ErrorMessage helper type

## [2.11.2] - 2025-04-16

* Add bstream::Sender::ready() helper

## [2.11.1] - 2025-04-15

* By default create open byte stream

## [2.11.0] - 2025-04-14

* Add bytes channel

## [2.10.0] - 2025-03-12

* Add "Inplace" channel

* Expose "yield_to" helper

## [2.9.0] - 2025-01-15

* Add EitherService/EitherServiceFactory

* Add retry middleware

* Add future on drop handler

## [2.8.0] - 2024-12-04

* Use updated Service trait

## [2.7.0] - 2024-12-03

* Add time::Sleep::elapse() method

## [2.6.1] - 2024-11-23

* Remove debug print

## [2.6.0] - 2024-11-19

* Use Cell instead of RefCell for timer

## [2.5.0] - 2024-11-04

* Use updated Service trait

* Export Counter type

## [2.4.0] - 2024-09-26

* Remove "must_use" from `condition::Waiter`

* Remove mpsc::Sender::downgrade()

## [2.3.0] - 2024-08-19

* Allow to send clonable value via `Condition`

## [2.2.0] - 2024-07-30

* Add LocalWaker::with() helper

## [2.1.0] - 2024-06-26

* Add task::yield_to() helper

## [2.0.1] - 2024-05-28

* Re-enable BufferService

## [2.0.0] - 2024-05-28

* Use async fn for Service::ready() and Service::shutdown()

## [1.1.0] - 2024-04-xx

* Change Extensions::insert() method according doc #345

## [1.0.1] - 2024-01-19

* Allow to lock readiness for Condition

## [1.0.0] - 2024-01-09

* Release

## [1.0.0-b.1] - 2024-01-08

* Remove unnecessary 'static

## [1.0.0-b.0] - 2024-01-07

* Use "async fn" in trait for Service definition

## [0.3.4] - 2023-11-06

* Add UnwindSafe trait on mpsc::Receiver<T> #239

## [0.3.3] - 2023-11-02

* Add FusedStream trait on mpsc::Receiver<T> #235

## [0.3.2] - 2023-09-11

* Add missing fmt::Debug impls

## [0.3.1] - 2023-06-24

* Changed `BufferService` to maintain order

* Buffer error type changed to indicate cancellation

## [0.3.0] - 2023-06-22

* Release v0.3.0

## [0.3.0-beta.0] - 2023-06-16

* Upgrade to ntex-service 1.2

* Remove unneeded SharedService

## [0.2.3] - 2023-06-04

* Refactor timer driver

## [0.2.2] - 2023-04-20

* Add OneRequest service, service that allows to handle one request at time

## [0.2.1] - 2023-04-14

* Add SharedService, a service that can be checked for readiness by multiple tasks

## [0.2.0] - 2023-01-04

* Release

## [0.2.0-beta.0] - 2022-12-28

* Migrate to ntex-service 1.0

## [0.1.19] - 2022-12-13

* Add `BoxFuture` helper type alias

## [0.1.18] - 2022-11-25

* Add Extensions::extend() and Extensions::is_empty() methods

* Add fmt::Debug impl to channel::Pool

## [0.1.17] - 2022-05-25

* Allow to reset time::Deadline

## [0.1.16] - 2022-02-19

* Add time::Deadline future

## [0.1.15] - 2022-02-18

* Fix update timer handle with 0 millis, do not keep old bucket

## [0.1.14] - 2022-02-18

* time::sleep() always sleeps one tick (16 millis) even for 0 millis

## [0.1.13] - 2022-01-28

* Add Default impl to oneshots pool

## [0.1.12] - 2022-01-27

* Reduce size of Millis

## [0.1.11] - 2022-01-23

* Remove useless stream::Dispatcher and sink::SinkService

## [0.1.10] - 2022-01-17

* Add time::query_system_time(), it does not use async runtime

## [0.1.9] - 2022-01-12

* Add Pool::shrink_to_fit() method

## [0.1.8] - 2022-01-10

* Add pool::Receiver::poll_recv() method

* Add oneshot::Receiver::poll_recv() method

## [0.1.7] - 2022-01-04

* Add time::timeout_checked, if duration is zero then timeout is disabled

## [0.1.6] - 2022-01-03

* Use ntex-rt::spawn

* Move ntex::util services

## [0.1.5] - 2021-12-27

* Fix borrow error when timer get dropped immidietly after start

## [0.1.4] - 2021-12-21

* mpsc: add Receiver::poll_recv() method

## [0.1.3] - 2021-12-18

* move ntex::channel::mpsc

## [0.1.2] - 2021-12-10

* move in ntex::time utils

* replace tokio::time with futures-timer

## [0.1.1] - 2021-04-11

* next renamed to stream_recv

* send renamed to sink_write

## [0.1.0] - 2021-04-04

* Move utils to separate crate
