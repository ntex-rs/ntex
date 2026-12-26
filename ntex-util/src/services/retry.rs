use ntex_service::{Ctx, Middleware, Service};

/// Determines whether and how a failed service call is retried.
pub trait Policy<S: Service<St, Req>, St, Req>: Sized + Clone {
    /// Returns whether the call should be retried.
    async fn retry(&mut self, req: &Req, res: &Result<S::Res, S::Error>) -> bool;

    /// Clones or reconstructs a request for a possible retry.
    ///
    /// Returning `None` prevents retries for this request.
    fn clone_request(&self, req: &Req) -> Option<Req>;
}

#[derive(Clone, Debug)]
/// Middleware that retries service calls according to a [`Policy`].
///
/// The policy is cloned for each request.
pub struct Retry<P> {
    policy: P,
}

#[derive(Clone, Debug)]
/// A service that retries calls according to a [`Policy`].
pub struct RetryService<P, S> {
    policy: P,
    service: S,
}

impl<P> Retry<P> {
    /// Creates retry middleware with the specified policy.
    pub fn new(policy: P) -> Self {
        Retry { policy }
    }
}

impl<P: Clone, S, St> Middleware<S, St> for Retry<P> {
    type Service = RetryService<P, S>;

    fn create(&self, _: &St, service: S) -> Self::Service {
        RetryService {
            service,
            policy: self.policy.clone(),
        }
    }
}

impl<P, S> RetryService<P, S> {
    /// Wraps a service with the specified retry policy.
    pub fn new(policy: P, service: S) -> Self {
        RetryService { policy, service }
    }
}

impl<P, S, St, Req> Service<St, Req> for RetryService<P, S>
where
    P: Policy<S, St, Req>,
    S: Service<St, Req>,
{
    type Res = S::Res;
    type Error = S::Error;

    async fn call(&self, req: Req, ctx: Ctx<'_, Self, St>) -> Result<S::Res, S::Error> {
        let mut policy = self.policy.clone();
        let mut cloned = policy.clone_request(&req);
        let mut result = ctx.call(&self.service, req).await;

        while let Some(r) = cloned.take() {
            if !policy.retry(&r, &result).await {
                break;
            }
            cloned = policy.clone_request(&r);
            result = ctx.call(&self.service, r).await;
        }
        result
    }

    ntex_service::forward!(St, service);
}

#[derive(Copy, Clone, Debug)]
/// A retry policy that retries every service error.
///
/// The default policy permits up to three retries after the initial call.
pub struct DefaultRetryPolicy(u16);

impl DefaultRetryPolicy {
    /// Creates a policy that permits up to `retry` retries.
    pub fn new(retry: u16) -> Self {
        DefaultRetryPolicy(retry)
    }
}

impl Default for DefaultRetryPolicy {
    fn default() -> Self {
        DefaultRetryPolicy::new(3)
    }
}

impl<S, St, Req> Policy<S, St, Req> for DefaultRetryPolicy
where
    S: Service<St, Req>,
    Req: Clone,
{
    async fn retry(&mut self, _: &Req, res: &Result<S::Res, S::Error>) -> bool {
        if res.is_err() && self.0 > 0 {
            self.0 -= 1;
            true
        } else {
            false
        }
    }

    fn clone_request(&self, req: &Req) -> Option<Req> {
        (self.0 > 0).then(|| req.clone())
    }
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unused_async_trait_impl)]
    use std::{cell::Cell, rc::Rc};

    use ntex_service::{Pipeline, apply, fn_factory, fn_service};

    use super::*;

    #[derive(Clone, Debug, PartialEq)]
    struct TestService(Rc<Cell<usize>>);

    impl Service<(), ()> for TestService {
        type Res = ();
        type Error = ();

        async fn call(&self, _r: (), _: Ctx<'_, Self>) -> Result<(), ()> {
            let cnt = self.0.get();
            if cnt == 0 {
                Ok(())
            } else {
                self.0.set(cnt - 1);
                Err(())
            }
        }
    }

    /// STATEMENT: Retries stop at the configured budget or return an earlier success.
    ///
    /// HOW:
    /// - Exhaust the default policy against a counted failing service and check remaining failures.
    /// - Create middleware services that succeed within the retry budget and verify success.
    #[ntex::test]
    async fn test_retry() {
        let cnt = Rc::new(Cell::new(5));
        let svc = Pipeline::new(
            (),
            RetryService::new(DefaultRetryPolicy::default(), TestService(cnt.clone())).clone(),
        );
        assert_eq!(svc.call(()).await, Err(()));
        assert_eq!(svc.ready().await, Ok(()));
        svc.shutdown().await;
        assert_eq!(cnt.get(), 1);

        let factory = apply(
            Retry::new(DefaultRetryPolicy::new(3)).clone(),
            fn_factory(|(): &()| async { Ok::<_, ()>(TestService(Rc::new(Cell::new(2)))) }),
        );
        let srv = factory.pipeline(()).await.unwrap();
        assert_eq!(srv.call(()).await, Ok(()));

        let factory = apply(
            Retry::new(DefaultRetryPolicy::new(3)).clone(),
            fn_factory(|(): &()| async { Ok::<_, ()>(TestService(Rc::new(Cell::new(2)))) }),
        );
        let srv = factory.pipeline(()).await.unwrap();
        assert_eq!(srv.call(()).await, Ok(()));
    }

    #[derive(Clone)]
    struct CloneOnce(Rc<Cell<usize>>);

    impl Policy<TestService, (), ()> for CloneOnce {
        async fn retry(&mut self, (): &(), res: &Result<(), ()>) -> bool {
            res.is_err()
        }

        fn clone_request(&self, (): &()) -> Option<()> {
            let n = self.0.get();
            self.0.set(n + 1);
            if n == 0 { Some(()) } else { None }
        }
    }

    /// STATEMENT: A retry returns its result when the request cannot be cloned again.
    ///
    /// HOW:
    /// - Use a policy that permits only one request clone against a failing service.
    /// - Verify the error, two service calls, and two clone attempts.
    #[ntex::test]
    async fn test_retry_without_clone() {
        // the retried request cannot be cloned again, its result is returned
        let cnt = Rc::new(Cell::new(5));
        let clones = Rc::new(Cell::new(0));
        let svc = Pipeline::new(
            (),
            RetryService::new(CloneOnce(clones.clone()), TestService(cnt.clone())),
        );
        assert_eq!(svc.call(()).await, Err(()));
        assert_eq!(cnt.get(), 3);
        assert_eq!(clones.get(), 2);
    }

    struct CountClones(Rc<Cell<usize>>);

    impl Clone for CountClones {
        fn clone(&self) -> Self {
            self.0.set(self.0.get() + 1);
            Self(self.0.clone())
        }
    }

    /// STATEMENT: The default policy clones a request only while a retry is left.
    ///
    /// HOW:
    /// - Call an always failing service with budgets of zero and two retries.
    /// - Check the number of service calls, and that requests are cloned once per retry.
    #[ntex::test]
    async fn default_policy_clones_per_retry() {
        for retries in [0, 2] {
            let calls = Rc::new(Cell::new(0));
            let calls2 = calls.clone();
            let svc = fn_service(async move |_: CountClones| {
                calls2.set(calls2.get() + 1);
                Err::<(), ()>(())
            });
            let policy = DefaultRetryPolicy::new(retries);
            let svc = Pipeline::new((), RetryService::new(policy, svc));

            let clones = Rc::new(Cell::new(0));
            assert_eq!(svc.call(CountClones(clones.clone())).await, Err(()));
            assert_eq!(calls.get(), usize::from(retries) + 1);
            assert_eq!(clones.get(), usize::from(retries));
        }
    }
}
