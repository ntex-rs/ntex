use std::{
    cell, fmt, future::Future, marker, mem, ops, pin, pin::Pin, rc::Rc, task::Context, task::Poll,
    task::Waker,
};

use crate::readiness::{Generation, ReadyScope, RunCheck, ScopeStore};
use crate::{BindCtx, Service, ServiceFactory, ready_call::ReadyThenCall};

/// Waiter index of contexts of individual pipeline calls.
///
/// Calls do not register a waiter slot; their readiness checks insert one
/// only when they need the pipeline gate.
pub(crate) const NO_SLOT: u32 = u32::MAX - 1;

/// Context provided to [`Service`] lifecycle methods.
///
/// A context gives a service access to pipeline state and coordinates calls to
/// inner services with the pipeline's readiness and shutdown machinery.
/// It borrows the current readiness scope from a pipeline or service binding.
/// Copying or mapping the context preserves that scope; calling a binding
/// selects the binding's own scope without changing the caller's context.
/// Existing dependencies must be registered in [`Service::bind`] using
/// [`BindCtx`]. Lazily created children can be initialized with [`Ctx::create`];
/// readiness checks, calls, and shutdown never register dependencies implicitly.
pub struct Ctx<'a, Svc: ?Sized, St = ()> {
    idx: u32,
    st: &'a St,
    waiters: &'a WaitersRef,
    scope: &'a ReadyScope,
    // Readiness checks made while handling a call don't wait for the pipeline gate.
    in_call: bool,
    _t: marker::PhantomData<Rc<Svc>>,
}

#[derive(Debug)]
pub(crate) struct WaitersRef {
    scope: ReadyScope,
    inner: Rc<WaitersInner>,
}

#[derive(Debug)]
pub(crate) struct WaitersInner {
    pub(crate) scopes: ScopeStore,
    cur: cell::Cell<u32>,
    running: cell::Cell<bool>,
    shutdown: cell::Cell<bool>,
    wakers: cell::UnsafeCell<Vec<u32>>,
    /// Reused buffer for wakers collected by `notify`.
    scratch: cell::RefCell<Vec<Waker>>,
    indexes: cell::UnsafeCell<slab::Slab<Option<Waker>>>,
    /// Wakers of pending call-time checks that bypass the gate owner.
    calls: cell::UnsafeCell<slab::Slab<Option<Waker>>>,
}

impl WaitersRef {
    pub(crate) fn new() -> Self {
        let mut waiters = slab::Slab::with_capacity(4);
        waiters.insert(None);
        let inner = Rc::new(WaitersInner {
            scopes: ScopeStore::default(),
            cur: cell::Cell::new(u32::MAX),
            running: cell::Cell::new(false),
            shutdown: cell::Cell::new(false),
            indexes: cell::UnsafeCell::new(waiters),
            calls: cell::UnsafeCell::new(slab::Slab::new()),
            wakers: cell::UnsafeCell::new(Vec::default()),
            scratch: cell::RefCell::default(),
        });
        WaitersRef {
            scope: ReadyScope::root(inner.clone()),
            inner,
        }
    }

    #[allow(clippy::mut_from_ref)]
    pub(crate) fn get(&self) -> &mut slab::Slab<Option<Waker>> {
        // SAFETY: `WaitersRef` is `!Sync`, and callers do not hold the returned
        // reference across calls that access `indexes` again.
        unsafe { &mut *self.indexes.get() }
    }

    #[allow(clippy::mut_from_ref)]
    fn get_calls(&self) -> &mut slab::Slab<Option<Waker>> {
        // SAFETY: `WaitersRef` is `!Sync`, and callers do not hold the returned
        // reference across calls that access `calls` again.
        unsafe { &mut *self.calls.get() }
    }

    #[allow(clippy::mut_from_ref)]
    pub(crate) fn get_wakers(&self) -> &mut Vec<u32> {
        // SAFETY: `WaitersRef` is `!Sync`, and callers do not hold the returned
        // reference across calls that access `wakers` again.
        unsafe { &mut *self.wakers.get() }
    }

    fn queue_wake(&self, idx: u32) {
        let wakers = self.get_wakers();
        if !wakers.contains(&idx) {
            wakers.push(idx);
        }
    }

    pub(crate) fn insert(&self) -> u32 {
        self.get().insert(None) as u32
    }

    pub(crate) fn remove(&self, idx: u32) {
        self.get().remove(idx as usize);

        if self.cur.get() == idx {
            self.notify();
        }
    }

    pub(crate) fn notify(&self) {
        // Collect before waking, wakers can re-enter. Both buffers keep their capacity.
        let mut wakers = self.scratch.take();
        let indexes = self.get();
        for idx in self.get_wakers().drain(..) {
            if let Some(item) = indexes.get_mut(idx as usize)
                && let Some(waker) = item.take()
            {
                wakers.push(waker);
            }
        }
        self.take_calls(&mut wakers);

        self.cur.set(u32::MAX);
        self.wake_all(wakers);
    }

    fn take_calls(&self, wakers: &mut Vec<Waker>) {
        let calls = self.get_calls();
        if !calls.is_empty() {
            wakers.extend(calls.iter_mut().filter_map(|(_, waker)| waker.take()));
        }
    }

    fn wake_all(&self, mut wakers: Vec<Waker>) {
        for waker in wakers.drain(..) {
            waker.wake();
        }
        // A reentrant notify may have stored its own buffer, keep the larger one.
        let mut scratch = self.scratch.borrow_mut();
        if wakers.capacity() > scratch.capacity() {
            *scratch = wakers;
        }
    }

    /// Wakes the gate owner and pending call-time checks after a call-time
    /// check that bypassed the owner completes or is dropped.
    ///
    /// The check may have replaced their wakers in a shared service. Nothing to
    /// do without an owner: pending call-time checks were woken when the owner
    /// released the gate, and later polls take the free gate.
    fn wake_checks(&self) {
        let cur = self.cur.get();
        if cur == u32::MAX {
            return;
        }
        let mut wakers = self.scratch.take();
        // Clone outside the slab borrow, cloning can re-enter and modify it.
        if let Some(waker) = self.get().get_mut(cur as usize).and_then(Option::take) {
            wakers.push(waker.clone());
            if let Some(slot @ None) = self.get().get_mut(cur as usize) {
                *slot = Some(waker);
            }
        }
        self.take_calls(&mut wakers);
        self.wake_all(wakers);
    }

    /// Stores `waker` in the slab slot `key` unless the slot already holds an
    /// equivalent waker. Returns `false` if the slot does not exist.
    ///
    /// Cloning and dropping wakers runs user code that can re-enter and modify
    /// the slab, so no reference into the slab is held across either.
    fn store_waker(
        &self,
        slab: fn(&Self) -> &mut slab::Slab<Option<Waker>>,
        key: u32,
        waker: &Waker,
    ) -> bool {
        match slab(self).get(key as usize) {
            None => return false,
            Some(Some(w)) if w.will_wake(waker) => return true,
            Some(_) => {}
        }
        let waker = waker.clone();
        let old = match slab(self).get_mut(key as usize) {
            Some(slot) => slot.replace(waker),
            // removed by re-entrant code
            None => Some(waker),
        };
        drop(old);
        true
    }

    fn remove_call(&self, key: &mut Option<u32>) {
        if let Some(key) = key.take() {
            self.get_calls().remove(key as usize);
        }
    }

    /// Runs a readiness check made while handling a call.
    ///
    /// Takes the gate if it is free. Otherwise runs without waiting for the
    /// owner, which can wait for resources held by this call.
    fn run_call<F, R>(
        &self,
        idx: &mut u32,
        key: &mut Option<u32>,
        cx: &mut Context<'_>,
        f: F,
    ) -> Poll<R>
    where
        F: FnOnce(&mut Context<'_>) -> Poll<R>,
    {
        let cur = self.cur.get();
        if cur == u32::MAX || cur == *idx {
            self.remove_call(key);
            return self.run(self.slot(idx), cx, f);
        }

        let result = f(cx);
        if result.is_pending() {
            if !key.is_some_and(|key| self.store_waker(Self::get_calls, key, cx.waker())) {
                let waker = cx.waker().clone();
                *key = Some(self.get_calls().insert(Some(waker)) as u32);
            }
        } else {
            self.remove_call(key);
            self.wake_checks();
        }
        result
    }

    pub(crate) fn run<F, R>(&self, idx: u32, cx: &mut Context<'_>, f: F) -> Poll<R>
    where
        F: FnOnce(&mut Context<'_>) -> Poll<R>,
    {
        // store the caller's waker for queued wake-ups,
        // nested readiness checks poll with the same waker
        self.store_waker(Self::get, idx, cx.waker());

        let cur = self.cur.get();
        if cur == u32::MAX {
            self.cur.set(idx);
        } else if cur != idx {
            // Another pipeline binding owns the readiness check.
            self.queue_wake(idx);
            return Poll::Pending;
        }

        // Only the outermost readiness check manages waiters.
        if self.running.replace(true) {
            return f(cx);
        }
        let guard = RunGuard(self);
        let result = f(cx);
        mem::forget(guard);
        if result.is_pending() {
            self.queue_wake(idx);
        } else {
            // The caller receives the result, don't wake it.
            self.get_wakers().retain(|&queued| queued != idx);
            self.notify();
        }
        self.running.set(false);
        result
    }

    /// Returns the waiter slot of a check, inserting one for a pipeline call.
    fn slot(&self, idx: &mut u32) -> u32 {
        if *idx == NO_SLOT {
            *idx = self.insert();
        }
        *idx
    }

    pub(crate) fn shutdown(&self) {
        self.shutdown.set(true);
    }

    pub(crate) fn scope(&self) -> &ReadyScope {
        &self.scope
    }

    pub(crate) fn register(&self) -> WaiterRegistration<'_> {
        WaiterRegistration {
            idx: self.insert(),
            waiters: self,
        }
    }

    pub(crate) fn is_shutdown(&self) -> bool {
        self.shutdown.get()
    }
}

impl ops::Deref for WaitersRef {
    type Target = WaitersInner;

    fn deref(&self) -> &Self::Target {
        &self.inner
    }
}

impl Drop for WaitersRef {
    fn drop(&mut self) {
        // Scope/observer handles can outlive the scheduling owner.
        let indexes = mem::take(self.get());
        let calls = mem::take(self.get_calls());
        let scratch = self.scratch.take();
        self.get_wakers().clear();
        drop((indexes, calls, scratch));
    }
}

/// Releases readiness-check ownership if the check unwinds,
/// so other bindings are woken and can retry.
struct RunGuard<'a>(&'a WaitersRef);

impl Drop for RunGuard<'_> {
    fn drop(&mut self) {
        self.0.running.set(false);
        self.0.notify();
    }
}

pub(crate) struct WaiterRegistration<'a> {
    pub(crate) idx: u32,
    waiters: &'a WaitersRef,
}

impl Drop for WaiterRegistration<'_> {
    fn drop(&mut self) {
        self.waiters.remove(self.idx);
    }
}

impl<'a, Svc, St> Ctx<'a, Svc, St> {
    pub(crate) fn new(idx: u32, waiters: &'a WaitersRef, st: &'a St) -> Self {
        Self {
            idx,
            waiters,
            st,
            scope: &waiters.scope,
            in_call: false,
            _t: marker::PhantomData,
        }
    }

    pub(crate) fn scope(&self) -> &'a ReadyScope {
        self.scope
    }

    pub(crate) fn cast<S>(self) -> Ctx<'a, S, St> {
        self.with_scope(self.scope)
    }

    pub(crate) fn with_scope<S>(self, scope: &'a ReadyScope) -> Ctx<'a, S, St> {
        Ctx {
            idx: self.idx,
            st: self.st,
            waiters: self.waiters,
            scope,
            in_call: self.in_call,
            _t: marker::PhantomData,
        }
    }

    /// Marks a context passed to [`Service::call`].
    pub(crate) fn into_call(mut self) -> Self {
        self.in_call = true;
        self
    }

    #[inline]
    /// Returns the identifier of the current pipeline binding.
    ///
    /// Contexts of calls made through a pipeline or a pipeline binding are not
    /// bound to a waiter slot and share a placeholder identifier.
    pub fn id(&self) -> u32 {
        self.idx
    }

    #[inline]
    /// Returns the pipeline state.
    pub fn st(&self) -> &'a St {
        self.st
    }

    /// Creates a child service and binds it to this context's readiness scope.
    ///
    /// Uses the current pipeline state to create the service, then invokes its
    /// [`Service::bind`] hook before returning it. Successful creation invalidates
    /// this scope's cached readiness and its ancestors. Failed or cancelled
    /// creation does not bind a service or change this scope's dependencies.
    ///
    /// The service is returned unchanged, without checking readiness or adding
    /// a cache. Use [`crate::ready_factory`] for independent child readiness.
    /// Retain the created service for subsequent calls rather than recreating it
    /// on each readiness check. Other scopes must bind it separately before use.
    #[inline]
    pub async fn create<Sf, Req>(&self, factory: &Sf) -> Result<Sf::Service, Sf::InitError>
    where
        Sf: ServiceFactory<St, Req>,
    {
        let service = factory.create(self.st).await?;
        service.bind(BindCtx::new(self.scope));
        self.scope.reset_root();
        Ok(service)
    }

    /// Waits until `svc` is ready to process a request.
    ///
    /// A [`crate::ReadyBinding`] reuses successful readiness until a subscribed
    /// source changes. A raw service is checked on every invocation.
    pub fn ready<'b, S, Req>(
        &self,
        svc: &'b S,
    ) -> impl Future<Output = Result<(), S::Error>> + use<'a, 'b, Svc, St, S, Req>
    where
        S: Service<St, Req>,
    {
        self.ready_call(svc)
    }

    pub(crate) fn ready_generation<'b, S, Req>(
        &self,
        svc: &'b S,
    ) -> impl Future<Output = Result<Generation, S::Error>> + use<'a, 'b, Svc, St, S, Req>
    where
        S: Service<St, Req>,
    {
        self.ready_call(svc)
    }

    fn ready_call<'b, S, Req, O>(
        &self,
        svc: &'b S,
    ) -> impl Future<Output = Result<O, S::Error>> + use<'a, 'b, Svc, St, S, Req, O>
    where
        S: Service<St, Req>,
        O: From<Generation>,
    {
        let ctx = *self;
        ReadyCall {
            check: RunCheck::new(self.scope, move || svc.ready(ctx.cast())),
            waiters: self.waiters,
            idx: self.idx,
            lazy: self.idx == NO_SLOT,
            in_call: self.in_call,
            key: None,
            active: false,
            _t: marker::PhantomData,
        }
    }

    #[inline]
    /// Waits for `svc` to become ready, then calls it.
    ///
    /// Uses the nearest upstream scope carried by this context. A valid cache
    /// allows immediate dispatch; otherwise, only `svc` is checked, without
    /// marking the enclosing scope ready. A [`crate::ReadyBinding`] also
    /// checks its own cache when called directly, independently of this scope.
    /// Calls do not consume cached readiness.
    ///
    /// Calling after an explicit readiness check is cheap: a valid cache avoids
    /// another readiness check or readiness allocation, while invalidation before
    /// dispatch is still observed.
    /// Raw [`Self::ready`] calls do not populate the upstream cache; use
    /// [`crate::ready()`] for independent child caching.
    ///
    /// Readiness checks made while handling a call, including this one, do not
    /// wait for another binding's pipeline-level readiness check, which may itself
    /// be waiting for resources held by the call. They may run concurrently with it.
    ///
    /// ```
    /// use ntex_service::{Ctx, Service};
    ///
    /// struct Forward<S> {
    ///     inner: S,
    /// }
    ///
    /// impl<S: Service<(), usize>> Service<(), usize> for Forward<S> {
    ///     type Res = S::Res;
    ///     type Error = S::Error;
    ///
    ///     ntex_service::forward!((), inner);
    ///
    ///     async fn call(&self, req: usize, ctx: Ctx<'_, Self>) -> Result<S::Res, S::Error> {
    ///         ctx.call(&self.inner, req).await
    ///     }
    /// }
    /// ```
    pub fn call<'b, S, Req>(
        &self,
        svc: &'b S,
        req: Req,
    ) -> impl Future<Output = Result<S::Res, S::Error>> + use<'a, 'b, Svc, St, S, Req>
    where
        S: Service<St, Req>,
    {
        ReadyThenCall::new(
            (svc, self.cast::<S>()),
            req,
            |&(svc, ctx): &(&'b S, Ctx<'a, S, St>)| {
                (!ctx.scope.is_ready()).then(|| ctx.ready_cached(svc))
            },
            |(svc, ctx): (&'b S, Ctx<'a, S, St>), req| svc.call(req, ctx.into_call()),
        )
    }

    #[allow(clippy::manual_async_fn)]
    pub(crate) fn ready_cached<'b, S, Req>(
        self,
        svc: &'b S,
    ) -> impl Future<Output = Result<(), S::Error>> + use<'a, 'b, Svc, St, S, Req>
    where
        S: Service<St, Req>,
    {
        // An `async fn` would store `self` and `svc` twice.
        async move {
            while !self.scope.is_ready() {
                let result = {
                    let observer = self.scope.observer();
                    let mut ready = pin::pin!(self.ready_generation(svc));
                    std::future::poll_fn(|cx| {
                        observer.register(cx.waker());
                        // A queued caller can use success published by another checker.
                        if self.scope.is_ready() {
                            Poll::Ready(Ok(None))
                        } else {
                            ready.as_mut().poll(cx).map(|result| result.map(Some))
                        }
                    })
                    .await
                };
                let generation = result?;
                // Dropping the check or its observer can invalidate its success.
                if self.scope.is_ready()
                    || generation.is_some_and(|generation| self.scope.is_current(generation))
                {
                    return Ok(());
                }
            }
            Ok(())
        }
    }

    #[inline]
    /// Shuts down `svc`.
    pub fn shutdown<'b, S, Req>(
        &self,
        svc: &'b S,
    ) -> impl Future<Output = ()> + use<'a, 'b, Svc, St, S, Req>
    where
        S: Service<St, Req>,
    {
        svc.shutdown(self.cast())
    }

    #[inline]
    /// Returns a context that uses `st` as its state.
    pub fn map_state<NewSt>(&'a self, st: &'a NewSt) -> Ctx<'a, Self, NewSt> {
        Ctx {
            st,
            idx: self.idx,
            waiters: self.waiters,
            scope: self.scope,
            in_call: self.in_call,
            _t: marker::PhantomData,
        }
    }
}

impl<S, St> Copy for Ctx<'_, S, St> {}

impl<S, St> Clone for Ctx<'_, S, St> {
    #[inline]
    fn clone(&self) -> Self {
        *self
    }
}

impl<S, St> ops::Deref for Ctx<'_, S, St> {
    type Target = St;

    #[inline]
    fn deref(&self) -> &St {
        self.st
    }
}

impl<S, St> fmt::Debug for Ctx<'_, S, St> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Ctx")
            .field("idx", &self.idx)
            .field("waiters", &self.waiters.get().len())
            .finish()
    }
}

// Hand-written to keep nested service readiness futures shallow, see `RunCheck`.
pin_project_lite::pin_project! {
    struct ReadyCall<'a, F, Fut, O> {
        #[pin]
        check: RunCheck<'a, F, Fut>,
        waiters: &'a WaitersRef,
        // `NO_SLOT` until a check of a pipeline call inserts its own slot.
        idx: u32,
        // A check of a pipeline call, it removes its inserted slot on drop.
        lazy: bool,
        in_call: bool,
        // Pending call-time check that bypassed the gate owner.
        key: Option<u32>,
        // A started check that has not completed.
        active: bool,
        _t: marker::PhantomData<O>,
    }

    impl<F, Fut, O> PinnedDrop for ReadyCall<'_, F, Fut, O> {
        fn drop(this: Pin<&mut Self>) {
            let this = this.project();
            if this.key.is_some() {
                this.waiters.remove_call(this.key);
                this.waiters.wake_checks();
            } else if *this.active && this.waiters.cur.get() == *this.idx {
                this.waiters.notify();
            }
            if *this.lazy && *this.idx != NO_SLOT {
                this.waiters.remove(*this.idx);
            }
        }
    }
}

impl<F, Fut, E, O> Future for ReadyCall<'_, F, Fut, O>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<(), E>>,
    O: From<Generation>,
{
    type Output = Result<O, E>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        let mut this = self.project();
        let mut restarted = false;
        loop {
            *this.active = true;
            let mut check = this.check.as_mut();
            let mut f = |cx: &mut Context<'_>| check.as_mut().poll(cx);
            let result = if *this.idx == NO_SLOT && this.waiters.running.get() {
                // Nested in the running check, which owns the gate; a call
                // reaches it only from its own check.
                f(cx)
            } else if *this.in_call {
                this.waiters.run_call(this.idx, this.key, cx, f)
            } else {
                this.waiters.run(this.waiters.slot(this.idx), cx, f)
            };
            let Poll::Ready(result) = result else {
                return Poll::Pending;
            };
            *this.active = false;
            match result {
                // Scheduling another waiter can invalidate the completed check.
                Ok(generation) if !this.check.scope().is_current(generation) => {}
                result => return Poll::Ready(result.map(O::from)),
            }
            // Waking other checks can invalidate this one on every pass, see `RunCheck`.
            if restarted {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
            restarted = true;
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/ctx.rs"]
mod tests;
