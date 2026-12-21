# Changes

## [5.10.3] - 2026-12-21

* A readiness check completed by the caller's own poll, through
  `Pipeline::ready()`, a binding's `ready()` or a `ReadyBinding`, no longer
  wakes the caller's task for a result it already received.

## [5.10.2] - 2026-12-09

* Readiness notifications scan empty observer slots without borrowing the slot
  table for each one. Pipeline shutdown and drop skip a redundant root-scope
  lookup.

## [5.10.1] - 2026-11-25

* A pipeline's `poll_ready` no longer wakes its caller when the caller's own poll
  completes the readiness check, so the caller is not polled again for a result
  it already received

* Add `ReadyCallback::from_rc()` and the `ReadyHandler` trait, a callback can
  share an existing `Rc` handler instead of allocating a closure

* `PipelineFactory` reuses the memory of finished create futures

* A pipeline's readiness scope table starts with room for four scopes, so binding
  the first dependencies no longer reallocates it

## [5.10.0] - 2026-11-22

* Add `InlineFuture::empty()` and `InlineFuture::set_with()`, `set_with()` drops
  the current future and builds the new one directly in pinned storage, so callers
  can construct large futures in place instead of moving them

* `ReadyBinding::ready()` and the readiness scope check return plain futures
  instead of `async fn` futures, which stored the context twice, so readiness
  futures of bound services are smaller

* The default `Service::ready()`, `BoxService`, `Ready`, `MapState`, `FnReadiness`
  and multi-field `forward!` readiness return plain futures instead of `async fn`
  futures, so they no longer store their arguments twice. The default
  `Service::ready()` is now declared as `fn ready(..) -> impl Future`; existing
  `async fn ready` implementations are unaffected

* `call()` and `shutdown()` of `ReadyBinding`, `BoxService`, `Ready`, `MapState`,
  `Then`, `Apply`, `FnReadiness`, `FnShutdown` and `forward!`, the default
  `Service::shutdown()`, `Pipeline::shutdown()` and `PipelineState::shutdown()`
  return plain futures instead of `async fn` futures, so they no longer store their
  arguments twice. These are now declared as `fn ..(..) -> impl Future`; existing
  `async fn shutdown` implementations are unaffected

* `Pipeline::ready()`, `PipelineBinding::ready()` and `PipelineState::ready()`
  return plain futures instead of `async fn` futures, so pipeline readiness futures
  are smaller

* Reduce the cost of `Pipeline::call()`, `PipelineBinding::call()`,
  `Pipeline::call_static()`, `PipelineState::call()` and `PipelineStateBinding::call()`:
  calls no longer register a waiter slot, a readiness check inserts one only while
  it runs. `Ctx::id()` of these calls returns a shared placeholder identifier

* Checking whether the root readiness scope is ready reads a single flag

* `Pipeline::call()`, `Pipeline::call_static()`, `PipelineBinding::call()` and
  `PipelineBinding::call_static()` futures no longer store the call context, so
  they are 32 bytes smaller

* `Ctx::call()` no longer ties the called service to the context lifetime and its
  future does not borrow the context, so a plain `fn call(..) -> impl Future` can
  return it without an `async` block

* Boxed pipeline call futures whose size fills a mimalloc size class that is
  not a power of two get 8 bytes of padding, so `mimalloc`'s aligned
  allocation keeps its fast path

* Experimental: `Pipeline::call()`, `Pipeline::call_static()`, `PipelineBinding::call()`
  and `PipelineBinding::call_static()` reuse the allocations of finished call
  futures, as do `PipelineState::call()` and the calls of its bindings. Each
  pipeline keeps up to 4 of them, so warm calls do not allocate

## [5.9.0] - 2026-11-18

* Add `InlineFuture`, a type-erased future that stores futures of up to
  `WORDS` machine words inline and boxes larger ones, `InlineFuture::new_with()`
  builds the future directly in its inline slot or box

* `BoxService` and `BoxServiceFactory` can store `ready()`, `call()` and `shutdown()`
  futures of up to `WORDS` machine words inline instead of boxing them, use
  `new_inline()` to pick the size; the default `WORDS = 0` boxes as before

* Reduce the size of `Ctx::call()`, `Pipeline::call()`, `PipelineBinding::call()`,
  `Pipeline::call_static()`, `PipelineState::call()` and `PipelineStateBinding::call()`
  futures, the request is no longer stored twice

* Reduce the polling overhead of `Ctx::call()`, `Pipeline::call()` and
  `PipelineState::call()` futures

* Reduce the size and creation cost of `Pipeline::call()`, `PipelineBinding::call()`,
  `Pipeline::call_static()`, `PipelineState::call()` and `PipelineStateBinding::call()`
  futures, calls register their waiter slot without cloning the binding

* `Pipeline::call()`, `PipelineBinding::call()`, `PipelineState::call()` and
  `PipelineStateBinding::call()` bind the pipeline and prepare the call when invoked
  instead of on the first poll, the service's `call()` still runs on the first poll

## [5.8.0] - 2026-11-17

* Remove `Cfg::replace()`, assign an owned `Cfg<T>` instead

* `CfgContext::shared()` panics while the shared configuration is being
  built, as `CfgContext::get()` already did

* Fix use-after-free when a default value created by `CfgContext::get()` panics in
  `Default` or `Configuration::set_ctx()`: the panic released a reference owned by
  another handle

* Fix use-after-free when a context outlives its shared configuration, for example
  in a cached default value: `CfgContext::get()` and `CfgContext::shared()` panic
  after the shared configuration or an unfinished builder is dropped, while `id()`,
  `tag()` and `service()` keep working

* `CfgContext::service()` returns the tag while the shared configuration is being
  built, the service name is published by `SharedCfgBuilder::build()`

* The `cfg` module no longer uses unsafe code

* The default shared configuration always has id 0

## [5.7.5] - 2026-11-17

* Fix use-after-free when a configuration value created by `Default` on a
  thread that has exited reads its context. The default shared configuration
  is now process-wide, so `SharedCfg::default()` has the same id on every
  thread

* Fix use-after-free when a `Configuration::set_ctx` implementation ignores
  its argument: `Cfg` now holds its own reference to the shared configuration
  instead of releasing the one returned by `Configuration::ctx()`

## [5.7.4] - 2026-11-17

* Fix use-after-free when cloning or dropping a waker re-enters the readiness
  waiter list

## [5.7.3] - 2026-11-16

* `Pipeline::call()` skips the readiness future when the pipeline is already
  ready

## [5.7.2] - 2026-11-09

* Document how to wrap services: a wrapper implementing only `call` skips its
  child's binding, readiness and shutdown; use `fn_layer`, `apply_fn` or
  `forward!`. Add tests showing these wrappers preserve child readiness
  invalidation

* Document pipeline shutdown as advisory: calls after `shutdown()` are still
  forwarded to the service. `PipelineState::ready()` and `poll_ready()` now
  return `Ok(())` once shutdown has started, like `Pipeline`, instead of
  `poll_ready()` panicking; `PipelineBinding::ready()` does the same. Add
  `is_shutdown()` to `PipelineState`, `PipelineBinding` and
  `PipelineStateBinding`

* Remove `From<&T> for Cfg<T>`. The conversion looked up `T` in the
  value's context and, for a standalone value, returned a default and silently
  dropped the passed settings. Pass the value by value or as a `SharedCfg`,
  clone an existing `Cfg`, or use `value.ctx().get::<T>()` for a registered value.

## [5.7.1] - 2026-11-05

* Prune `ReadyNotifier` subscriptions and pipeline links of dropped scopes,
  releasing their waiter stores; long-lived notifiers no longer grow with every
  subscribed connection

## [5.7.0] - 2026-11-04

* Require matching error types when constructing `ServiceChain::and_then` and
  `ServiceChain::then`, rejecting incompatible chains at composition and
  inferring the error type of unannotated `Ok` results. Generic wrappers must
  carry the corresponding `Error` equality bounds

* Remove deprecated `ServiceBinding` and `ServiceBindingMiddleware` aliases,
  use `ReadyBinding` and `ReadyBindingMiddleware`

* Remove deprecated `Ctx::call_nowait`, use `Ctx::call`

* Remove `forward_pl_bind!`, `forward_pl_ready!`, and `forward_pl_shutdown!`
  macros, call `Pipeline::bind_to()`, `Pipeline::ready()`, and
  `Pipeline::shutdown()` directly

* Make missing-bind and cross-pipeline panic messages describe the fix

* Add `forward!` macro that forwards `bind`, `ready`, and `shutdown` to one or
  several service fields. Common misuse, such as a missing state type or
  `self.field`, reports a compile error describing the fix

* Add `#[diagnostic::on_unimplemented]` hints to `Service`, `ServiceFactory`,
  `IntoService`, `IntoServiceFactory`, `Middleware`, and `RequestState`

* Document `fn_layer()` as the recommended way to write middleware

## [5.6.0] - 2026-11-03

* Add `ReadyBinding::get_ref()` to access the wrapped service

* Add `ReadyBinding::map()` to transform a service while preserving its readiness
  scope, cached readiness, pipeline owner, and callback data. The transformation
  must preserve readiness dependencies, notification sources, and cache validity

## [5.5.0] - 2026-10-31

* Rename `ServiceBinding` to `ReadyBinding` and `ServiceBindingMiddleware` to
  `ReadyBindingMiddleware`, retaining both old names as deprecated aliases.
  The middleware alias also preserves its value constructor and unit-struct patterns

* Change `ReadyCallback` to accept the receiving scope's `usize` data.
  Configure data with `ReadyBinding::with_data(service, data)`; unconfigured
  scopes and pipeline roots pass zero. Cloned bindings preserve their data

* Store readiness scopes by monotonically allocated local IDs in the pipeline's
  waiter store, reserving ID zero for the root and retiring resources without
  reusing IDs

* Keep notifier subscriptions as append-only endpoint lists without
  deduplication or reverse indexes; retired endpoints are ignored

* Deliver readiness notifications directly through scope IDs without traversal
  or notification-waker buffers. Each scope is delivered before later
  subscribers; callback panics leave unvisited scopes untouched. Nested
  notifications and conflicting scope-storage mutations panic

* Replace the readiness store registry with reference-counted store endpoints.
  Checker wakers enforce owner-thread wakes and final destruction

* Add `ReadyLink`, `readiness_link()` on pipelines and bindings, and
  `BindCtx::subscribe_pipeline()` for explicit cross-pipeline readiness
  subscriptions; `bind_to()` remains shorthand

* Allocate `ReadyBinding` scopes on first binding. Sharing a binding is limited
  to one pipeline; use a shared `Pipeline` or `PipelineState` and readiness links
  for cross-pipeline gates. Cloning a binding creates a fresh unbound scope

## [5.4.0] - 2026-10-30

* Add `ServiceBindingMiddleware` to wrap factory-created services in fresh
  `ServiceBinding` instances with independent readiness caches

## [5.3.1] - 2026-10-30

* Allow to use `self.` for service forward macros

## [5.3.0] - 2026-10-21

* Reduce the initial readiness waiter reservation for small pipelines

* Keep up to two readiness notification wakers inline to avoid wake-buffer allocations

* Fix deadlock when a readiness check inside a service call waited for another binding's
  pipeline readiness check that was itself waiting for resources held by the call

* Reuse readiness observers across check retries, and avoid allocating and redundant self-wakes when waking pipeline readiness checks

* Reuse readiness waiter buffers when waking queued readiness checks

* Avoid allocations when notifying a single readiness scope without dependents, and avoid hashing small dependency graphs

* Yield instead of spinning when a service readiness check keeps invalidating its own readiness

* Remove `Ctx::poll_fn()` and `Ctx::poll_once()`

* Release readiness-check ownership when a service readiness check panics, so other bindings do not wait forever

* Add `Pipeline::is_ready()` and `PipelineState::is_ready()`, report valid shared readiness without running a check

* Share notification-invalidated readiness across all pipeline calls and bindings,
  including `PipelineState` handles with different state values. Calls no longer
  consume readiness. Retain one pending checker with cancellation handoff, and
  let callers continue pipeline-owned checks when the original poller stops.

* Add `ServiceBinding`. `Ctx::call` consults its nearest
  upstream cache; a miss checks only the target service without marking that
  scope ready. Direct binding calls check their own cache, including through
  transparent adapters.

* Deprecate `Ctx::call_nowait` in favor of cache-aware `Ctx::call`, including
  after an explicit readiness check. The deprecated method retains its
  signature and readiness-bypass semantics during compatibility; it is not
  silently changed to wait. Primitive `Service::call` is not deprecated.

* Add `ready(svc)` and `ready_factory(fac)` for explicit per-service readiness
  caching and call-time checks. `AndThen`, `Then`, and `Apply` store raw children
  without adding bindings. Their calls forward directly; wrap children with
  `ready` to revalidate their independent readiness after an await or another
  call. Wrapper clones and factory-created services get fresh bindings.

* Add `ReadyNotifier` sources and internal readiness scopes with persistent
  subscriptions, generation-checked caching, and dependency invalidation.

* Add reusable `ReadyCallback` handles and `on_notify` registration on `BindCtx`,
  pipelines, and their bindings. Callbacks run only when `ReadyNotifier::notify`
  reaches the registered scope, including through children, after all affected
  scopes are invalidated. Registrations persist for the scope's lifetime and
  deduplicate the same callback identity. Delivery reuses registered storage
  without a callback snapshot allocation or handle cloning. Nested notifications
  still invalidate all affected scopes but coalesce callback delivery on scopes
  already invoking callbacks; new registrations are retained.

* Add synchronous `Service::bind` and a borrowed `BindCtx<'_>`.
  Register all notifier sources with `BindCtx::subscribe` and all children
  with `BindCtx::bind` during service initialization. Runtime `Ctx` cannot
  register dependencies directly. The default hook is a no-op for leaves; composites
  must forward binding explicitly, using `forward_bind!` or `forward_pl_bind!`
  where appropriate. An unregistered `ServiceBinding` panics rather than
  lazily wiring itself. Readiness callbacks continue to receive only `&St`.

* Add `Ctx::create` to create and bind lazy children to the current scope.
  Successful creation invalidates the scope and its ancestors; factory errors
  and cancellation do not bind a service. Created services are returned
  unchanged, with independent readiness caching remaining opt-in.

* Expose `bind_to(&BindCtx)` on pipelines and their runtime handles for explicit
  readiness dependency binding. `forward_pl_bind!` uses this public API.

* Avoid boxed readiness futures on valid cached `ready()` calls for pipelines,
  bindings, and state-taking pipelines. Cached calls add no readiness
  allocations; call dispatch and type-erasure boxing remain unchanged.
  Deduplicate queued wake-ups so repeated pending polls do not grow the waiter
  list.

## [5.2.0] - 2026-10-06

* Do not check readiness for inner services calls, readiness
  is checked before call and cover inner service.

* Remove `Pipeline::call_nowait()` and `PipelineBinding::call_nowait()`

* A pipeline call skips the readiness check if the last pipeline readiness check succeeded
  and no other call consumed it

* `AndThen` and `Apply` skip the inner service readiness check only if no call entered
  the inner service since its readiness was checked

## [5.1.1] - 2026-10-06

* Do not re-clone the readiness waker on every poll

## [5.1.0] - 2026-09-30

* Fix use-after-free when a pipeline is dropped with pending readiness or shutdown future

* Fix use-after-free when a pending `PipelineCall` outlives its pipeline and is dropped

## [5.0.1] - 2026-09-18

* Api docs improvements

## [5.0.0] - 2026-09-13

* Introduce service state management.

* Replace `Cfg` paramater in ServiceFactory with `St`

* Replace `Cfg` paramater in Middleware with `St`

* Added .readiness() callback

* Added .shutdown() callback

* Added PipelineFactory, PipelineState, PipelineStateBinding

* Remove Service::poll() method

## [4.6.0] - 2026-03-05

* Add `service` name to `SharedCfg`

## [4.5.1] - 2026-02-18

* Handle thread local mapping destruction

## [4.5.0] - 2026-02-16

* Do not leak SharedCfg, use ref counting

## [4.4.0] - 2026-02-11

* Add fn_layer() helper

* Change service type for apply_fn() helper

## [4.3.0] - 2026-02-07

* Add .inspect() combinator

* Add .inspect_err() combinator

## [4.2.0] - 2026-02-06

* Refactor apply_fn/apply_fn_factory helpers

## [4.1.0] - 2026-02-06

* Add Middleware::apply() helper method

* Add ServiceFactory::boxed() helper method

## [4.0.0] - 2025-12-17

* Replace Middleware with Middleware2

## [3.8.0] - 2025-12-16

* Add Service impl for Pipeline, PipelineSvc

## [3.7.3] - 2025-12-14

* Fix handling nested readiness checks

## [3.7.2] - 2025-12-05

* Use asyncfn for fn_shutdown service

## [3.7.1] - 2025-12-04

* Add ServiceChainFactory::apply2() builder method

## [3.7.0] - 2025-12-03

* Add Middleware2 trait with config parameter

## [3.6.3] - 2025-11-30

* Fix missing config log

## [3.6.2] - 2025-11-27

* Fix default config context

## [3.6.0] - 2025-11-26

* MSRV 1.85

* Drop support for rust without AsyncFn

* Add shared configuration system

## [3.5.0] - 2025-06-14

* Use AsyncFn for fn-services

## [3.4.0] - 2024-12-04

* Added Service::poll() method

## [3.3.3] - 2024-11-10

* Add Pipeline::is_shutdown() helper

## [3.3.2] - 2024-11-10

* Fix un-needed wakeups for unready future

## [3.3.1] - 2024-11-04

* Optimize readiness handling

## [3.3.0] - 2024-11-04

* Added Service::not_ready() method

## [3.2.1] - 2024-10-31

* Fix shared readiness notification

## [3.2.0] - 2024-10-19

* Introduce `PipelineTag`, which allows to notify pipeline binding

## [3.1.0] - 2024-09-29

* Notify readiness waiters if ready call get dropped

## [3.0.0] - 2024-05-28

* Use "async fn" for Service::ready() and Service::shutdown() methods

## [2.0.2] - 2024-03-20

* Add boxed rc service factory

## [2.0.1] - 2024-02-07

* Add fmt::Debug impl for PipelineCall

## [2.0.0] - 2024-01-09

* Release

## [2.0.0-b.0] - 2024-01-07

* Use "async fn" in trait for Service definition

## [1.2.7] - 2023-09-19

* Use From<T::Error> for apply_fn util

## [1.2.6] - 2023-09-11

* Add fmt::Debug impls

## [1.2.5] - 2023-08-14

* Use Pipeline<T> instead of ApplyService<T>

## [1.2.4] - 2023-08-12

* Forward readiness check for Apply service

* Add .apply_fn() for chain and chanin factory

## [1.2.3] - 2023-08-10

* Check readiness for pipeline calls

## [1.2.2] - 2023-06-24

* Added `ServiceCall::advance_to_call`

## [1.2.1] - 2023-06-23

* Make `PipelineCall` static

## [1.2.0] - 2023-06-22

* Rename Container to Pipeline

* Link apply_fn service readiness with parent

## [1.2.0-beta.3] - 2023-06-21

* Add custom ContainerCall future

* Allow to turn ContainerCall to static

## [1.2.0-beta.2] - 2023-06-19

* Remove Deref for Container<T>

## [1.2.0-beta.1] - 2023-06-19

* Rename Ctx to ServiceCtx

## [1.2.0-beta.0] - 2023-06-16

* Enforce service readiness during call

* Introduce service sharable readiness

* Remove boxed rc service

## [1.0.2] - 2023-04-14

* Remove Rc<S> where S: Service as it brakes readiness check validity

## [1.0.1] - 2023-01-24

* Add `FnShutdown` service to provide on_shutdown callback

## [1.0.0-beta.0] - 2022-12-28

* Rename Transform to Middleware

* Drop FnService's shutdown helper

* Simplify Service::poll_shutdown() method

* Add forward_poll_ready and forward_poll_shutdown macros

## [0.3.3] - 2022-07-08

* Revert cleanups

## [0.3.2] - 2022-07-07

* Add ?Sized to Rc service #125

* Make AndThenFactory::new() public

* Cleanups

## [0.3.1] - 2022-01-03

* Do not depend on ntex-util

## [0.3.0] - 2021-12-30

* Remove fn_transform

## [0.3.0-b.0] - 2021-12-24

* Service takes request type as a type parameter instead of an associated type

* ServiceFactory takes config type as a type parameter instead of an associated type

## [0.2.1] - 2021-09-17

* Simplify fn_transform

## [0.2.0] - 2021-09-15

* Refactor Transform trait

## [0.2.0-b.0] - 2021-08-26

* Simplify Transform trait

* Add PipelineFactory::apply() combinator

## [0.1.9] - 2021-06-03

* Add rc wrapped service, `RcService`

## [0.1.8] - 2021-04-11

* Move utils to ntex-util crate

## [0.1.7] - 2021-04-03

* drop futures-util dependency

* add custom Ready,Lazy,Either futures

## [0.1.6] - 2021-03-26

* Add .on_shutdown() callback to fn_service

## [0.1.5] - 2021-01-13

* Use pin-project-lite instead of pin-project

## [0.1.4] - 2020-09-24

* Add `fn_transform` fn, allows to use function as transform service

## [0.1.3] - 2020-04-15

* Upgrade pin-project

## [0.1.2] - 2020-04-27

* Check ready state for map_config_service

## [0.1.1] - 2020-04-22

* Add `map_config_service`, replacement for `apply_cfg`

## [0.1.0] - 2020-03-31

* Fork to ntex namespace

* Change Service trait to use `&self` instead of `&mut self`

* Add `fn_mut_service` for `FnMut` functions
