/// Implements [`Filter::poll_ready`](crate::Filter::poll_ready) by forwarding
/// to a field. `std::task::Poll` must be in scope.
#[macro_export]
macro_rules! forward_ready {
    ($field:ident) => {
        #[inline]
        fn poll_ready(&self, cx: &mut std::task::Context<'_>) -> Poll<std::io::Result<()>> {
            self.$field.poll_ready(cx)
        }
    };
}

#[macro_export]
/// Implements [`Filter::query`](crate::Filter::query) by forwarding to a field.
macro_rules! forward_query {
    ($field:ident) => {
        #[inline]
        fn query(&self, id: std::any::TypeId) -> Option<Box<dyn std::any::Any>> {
            self.$field.query(id)
        }
    };
}

#[macro_export]
/// Implements [`Filter::shutdown`](crate::Filter::shutdown) by forwarding to a
/// field.
macro_rules! forward_shutdown {
    ($field:ident) => {
        #[inline]
        fn shutdown(
            &self,
            ctx: &mut $crate::FilterCtx<'_>,
        ) -> std::io::Result<std::task::Poll<()>> {
            self.$field.shutdown(ctx)
        }
    };
}
