# Changes

## [4.8.0] - 2026-12-31

* Stop a paused dispatcher if its service does not become ready within
  `IoConfig::read_closed_timeout()` after the peer closed its sending side. Such a
  connection stayed open for as long as the service was paused

## [4.7.0] - 2026-12-28

* Add `Dispatcher::read_during_backpressure()`. It keeps dispatching frames during
  write backpressure until a limit of additional output is reached, so two peers
  that send to each other do not stall

* Add `Dispatcher::stop_on_notify_timeout()`. `IoRef::notify_timeout()` then stops
  the dispatcher at any time, not only when no service call is in flight

## [4.6.1] - 2026-12-25

* Fix a stall when the stop call outlives the shutdown timeout while other
  calls are in flight: the task that finished the stop call took over the
  dispatcher's waker, so the dispatcher was not woken during the io shutdown.
  The native runtime cancelled the dispatcher, tokio and compio hung. The stop
  call and the in-flight drain now run in the dispatcher during the io shutdown

* Deliver `Control::WBackPressureDisabled` while the service is paused at
  `max_inflight` or not ready. It was delivered only after a call completed, so
  a handler that waited for it never finished. The write timeout now stops on
  this release, a later backpressure period no longer keeps its deadline

* Fix a connection leak when the peer is gone while the service is paused and
  input is still buffered. An incomplete frame is dropped at once; complete
  frames are dropped if the service takes none of them within the shutdown
  timeout

* Stop at once when a call or response encoding fails while the service is
  paused. The dispatcher waited until the service was ready again

* Fix a lost timeout when a service calls `IoRef::notify_timeout()` before its
  call first waits. Keep-alive did not work until the next frame arrived. This
  was broken in 4.6.0

* Do not cut off a running stop call after the shutdown timeout when it takes
  the service's last in-flight slot. Its response or error was lost, and a
  request still in progress was dropped. The timeout now applies only until the
  service receives the stop

* Deliver write backpressure events in order and never after `DispatchItem::Stop`.
  A service that was not ready could get `Control::WBackPressureDisabled` first,
  or `Control::WBackPressureEnabled` after the stop. It now gets only the current
  state once it is ready; backpressure that ended before that may not be reported

## [4.6.0] - 2026-11-30

* Use valid pipeline readiness without `Pipeline::poll_ready()`, which
  registered the dispatcher for readiness changes on every pass; invalidated
  readiness is checked and registered on the next pass

* Check for errors of completed calls with a flag instead of moving the error
  out on every pass

* Decode buffered frames in batches with `Io::poll_recv_decode_items()`: after
  one readiness check the dispatcher decodes up to 16 frames, limited by the
  free in-flight capacity, and calls the service for them in order while it
  stays ready and write backpressure is off; frames left wait for readiness or
  for the output to drain

* Skip the receive pass after dispatched frames emptied the read buffer: the
  dispatcher waits for input directly while the service stays ready and
  in-flight capacity is free

* Skip read timer bookkeeping while neither keep-alive nor a frame read rate
  is configured, and the readiness re-check after the last frame of a batch

* Keep the armed keep-alive timer when a frame ends within the timer second in
  which a restarted timer would get the same deadline, instead of restarting
  it after every frame; a stopped, restarted or expired timer is restarted

* Count a service call as in flight only when it does not complete on its
  first poll, and decode frames into the frame queue in place

## [4.5.0] - 2026-11-17

* Add `Dispatcher::keepalive_timeout()` to override the transport's keep-alive
  timeout for one dispatcher, `Seconds::ZERO` disables keep-alive

* Add `Dispatcher::skip_first_frame_timeout()` to let the peer stay silent after
  connection setup, the frame read rate applies once data arrives

## [4.4.1] - 2026-11-09

* Rely on ntex-io 4.7.1 to report frames truncated by peer EOF

* Document classifying dispatcher termination with `IoRef::close_reason()`,
  since codec, I/O, and timeout failures can complete as `Ok(())`

## [4.4.0] - 2026-10-21

* Release in-flight call counts on cancellation, and cancel the dispatcher-held
  response when Stop is handed off to background shutdown, so a stale count
  cannot retain the service after Stop completes

## [4.4.0] - 2026-10-19

* Report the stop reason to `IoRef::set_close_reason()`

* Use `IoRef::is_filter_paused()`, a filter chain that is not ready pauses reads only

## [4.3.0] - 2026-10-06

* Service calls, including stop and control items, wait for service readiness

* A stop item that waits for service readiness longer than the shutdown timeout is
  delivered in the background and io is closed

## [4.2.1] - 2026-10-05

* Suspend the write timeout while the filter chain pauses writes, it starts over once writes
  resume

* Suspend keep-alive and frame read timers while the filter chain pauses reads, the peer is
  not charged for the pause

## [4.2.0] - 2026-10-04

* Keep the keep-alive timer armed while a frame is read or handled instead of
  registering it again for every frame

* Decode input received together with a read timer expiry before handling the timeout, the
  frame is dispatched and frame read progress is counted

* Check for buffered input with `IoRef::read_dst_size()`, the check no longer cancels a read
  pause

## [4.1.0] - 2026-10-01

* Add `Dispatcher::max_inflight()`, limits concurrent service calls

* Dispatch frames already in the read buffer when the connection fails while the service
  is not ready, they were dropped

* Return the service error from the `DispatchItem::Stop` call, it was dropped and the dispatcher
  resolved to `Ok(())`

* Rename `Reason::KeepAliveTimeout` to `Reason::KeepAlive`

* Internal cleanup, drop `bitflags` and `pin-project-lite` dependencies

* Report `Reason::Io(Some(UnexpectedEof))` when the peer closes cleanly while
  undecodable bytes remain in the read buffer, instead of a clean disconnect

* Simplify internal state

* Enforce the IoConfig write timeout from the moment write backpressure is
  enabled until it is disabled; a peer that does not release backpressure in
  time is stopped with the new Reason::WriteTimeout. Backpressure released while
  the service is not ready also ends the timeout

* Stop the frame read timer when a frame completes

* Stop keep-alive and frame read timers during write backpressure when no write
  timeout is configured, as frames are not decoded then

* Count bytes consumed by the codec as frame read progress

* Restart frame read-rate tracking with a fresh period and `max_timeout` budget
  when the service is not ready

* Start frame read-rate tracking for the first frame when the connection arrives

* Run the keep-alive timer only while the connection is idle; it is stopped
  while a frame is read or handled and starts once the last response is done

* Handle external timeouts (`IoRef::notify_timeout()`) the same way while the
  service is paused: an idle dispatcher, with no frames in flight, is stopped
  with Reason::KeepAlive, otherwise the timeout is ignored. Pausing no
  longer discards a pending external timeout

* Transport failures and force-closes cancel the dispatcher-held pending response future

## [4.0.1] - 2026-09-18

* Api docs improvements

## [4.0.0] - 2026-09-14

* Migrate to ntex-service 5

## [3.2.1] - 2026-06-15

* Send `Control::WBackPressureEnabled` control message only once per back-pressure

## [3.2.0] - 2026-05-08

* Do not use deprecated methods

## [3.1.0] - 2026-02-12

* Ignore spurious DSP_TIMEOUT when keep-alive is disabled #756

## [3.0.0] - 2026-01-27

* Move ntex_io::Dispatcher to separate crate
