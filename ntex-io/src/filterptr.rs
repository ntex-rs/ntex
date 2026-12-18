use std::{any, ptr};

use crate::{Base, Filter, IoRef, Sealed, filter::NullFilter, io::IoState};

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum FilterKind {
    Unset,
    // Both `Io<Base>` and its sealed form can borrow the caller's `IoRef`.
    Base,
    Typed,
    Sealed,
}

impl IoRef {
    #[inline]
    pub(crate) fn filter(&self) -> &dyn Filter {
        match self.0.filter_kind.get() {
            FilterKind::Unset => NullFilter::get(),
            FilterKind::Base => Base::from_ref(self),
            FilterKind::Typed | FilterKind::Sealed => self.0.boxed_filter(),
        }
    }
}

impl IoState {
    /// Checks whether the filter chain is the base filter, sealed or not.
    #[inline]
    pub(crate) fn is_base_filter(&self) -> bool {
        self.filter_kind.get() == FilterKind::Base
    }

    fn boxed_filter(&self) -> &dyn Filter {
        // SAFETY: the owner or the stack borrow keeps the filter alive throughout
        // the call. A reentrant drop overwrites the slot without dropping the box.
        unsafe { &*self.filter.as_ptr() }
            .as_deref()
            .expect("Filter is not set")
    }

    /// Borrows the typed filter chain of an `Io<Layer<..>>`.
    pub(crate) fn typed_filter<F: Filter>(&self) -> &F {
        match self.filter_kind.get() {
            FilterKind::Typed => {
                // SAFETY: The owning `Io<F>` supplies the stored concrete type and keeps it live.
                unsafe { &*ptr::from_ref(self.boxed_filter()).cast::<F>() }
            }
            FilterKind::Unset => panic!("Filter is not set"),
            _ => panic!("Filter has no typed layer"),
        }
    }

    pub(crate) fn seal_filter(&self) {
        match self.filter_kind.get() {
            FilterKind::Typed => self.filter_kind.set(FilterKind::Sealed),
            FilterKind::Unset => panic!("Filter is not set"),
            FilterKind::Base | FilterKind::Sealed => (),
        }
    }

    /// Unsets the filter chain and leaks it.
    ///
    /// The filter is neither read nor dropped, because running code may still
    /// use it.
    pub(crate) fn leak_filter(&self) {
        self.filter_kind.set(FilterKind::Unset);
        // SAFETY: overwrite the slot without reading or dropping the borrowed box.
        unsafe { ptr::write(self.filter.as_ptr(), None) }
    }

    pub(crate) fn drop_filter(&self) {
        self.filter_kind.set(FilterKind::Unset);
        drop(self.filter.take());
    }
}

impl IoRef {
    pub(crate) fn replace_filter<F: Filter, R: Filter>(&self, f: impl FnOnce(F) -> R) {
        fn cast<T: Filter, F: Filter>(value: T) -> F {
            (&mut Some(value) as &mut dyn any::Any)
                .downcast_mut::<Option<F>>()
                .and_then(Option::take)
                .expect("Unexpected filter type")
        }

        // Keep the chain unset while user code owns the old one, also on unwind.
        let st = &self.0;
        let old = match st.filter_kind.replace(FilterKind::Unset) {
            FilterKind::Base if any::TypeId::of::<F>() == any::TypeId::of::<Base>() => {
                cast(Base::new(self.clone()))
            }
            FilterKind::Base => cast(Sealed(Box::new(Base::new(self.clone())))),
            FilterKind::Sealed => cast(Sealed(st.filter.take().expect("Filter is not set"))),
            FilterKind::Typed => {
                let b = st.filter.take().expect("Filter is not set");
                // SAFETY: `Io<F>` supplies the boxed type; `take` transferred sole ownership.
                unsafe { *Box::from_raw(Box::into_raw(b).cast::<F>()) }
            }
            FilterKind::Unset => panic!("Filter is not set"),
        };
        st.filter.set(Some(Box::new(f(old))));
        st.filter_kind.set(FilterKind::Typed);
    }
}

#[cfg(test)]
mod tests {
    use std::{cell::Cell, io, mem, rc::Rc, task::Context, task::Poll};

    use ntex_bytes::Bytes;
    use ntex_codec::BytesCodec;

    use super::*;
    use crate::{
        FilterBuf, FilterCtx, FilterLayer, Handle, Io, IoContext, IoStream, Layer, testing::IoTest,
    };

    const BIN: &[u8] = b"GET /test HTTP/1\r\n\r\n";
    const TEXT: &str = "GET /test HTTP/1\r\n\r\n";

    #[derive(Debug)]
    struct DropFilter {
        p: Rc<Cell<usize>>,
    }

    impl Drop for DropFilter {
        fn drop(&mut self) {
            self.p.set(self.p.get() + 1);
        }
    }

    impl FilterLayer for DropFilter {
        fn process_read_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
            buf.with_read_buffers(|src, dst| {
                if let Some(src) = src.take() {
                    dst.extend_from_slice(&src);
                }
                Ok(())
            })
        }

        fn process_write_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
            buf.with_write_buffers(|src, dst| {
                src.move_to(dst);
                Ok(())
            })
        }
    }

    struct IoTestWrapper;

    impl IoStream for IoTestWrapper {
        fn start(self, _: IoContext) -> Box<dyn Handle> {
            Box::new(TestHandle)
        }
    }

    struct TestHandle;

    impl Handle for TestHandle {}

    /// STATEMENT: Taking and boxing a live filter chain transfers ownership without double-dropping filters.
    ///
    /// HOW:
    /// - Exchange data through a drop-counting filter, take and box the connection, then take it again.
    /// - Drop every wrapper and verify the filter destructor ran exactly once.
    #[ntex::test]
    async fn drop_filter() {
        let p = Rc::new(Cell::new(0));

        let (client, server) = IoTest::create();
        let f = DropFilter { p: p.clone() };
        let _ = format!("{f:?}");
        let io = Io::from(server).add_filter(f);

        client.remote_buffer_cap(1024);
        client.write(TEXT);
        let msg = io.recv(&BytesCodec).await.unwrap().unwrap();
        assert_eq!(msg, Bytes::from_static(BIN));

        io.send(Bytes::from_static(b"test"), &BytesCodec)
            .await
            .unwrap();
        let buf = client.read().await.unwrap();
        assert_eq!(buf, Bytes::from_static(b"test"));

        // SAFETY: No references into `io` survive the move; the stopped placeholder is only dropped.
        let io2 = unsafe { io.take() };
        let mut io3: crate::IoBoxed = io2.into();
        let io4 = io3.take();

        drop(io);
        drop(io3);
        drop(io4);

        assert_eq!(p.get(), 1);
    }

    /// STATEMENT: A sealed connection supports adding and dropping a typed outer filter.
    ///
    /// HOW:
    /// - Seal a manual transport, add `DropFilter`, and let the typed layered connection leave scope.
    #[test]
    fn miri_sealed_filter() {
        let p = Rc::new(Cell::new(0));
        let f = DropFilter { p: p.clone() };

        let io = Io::from(IoTestWrapper).seal();
        let _io: Io<Layer<DropFilter, Sealed>> = io.add_filter(f);
    }

    /// STATEMENT: Typed filter access survives mapping and layering over a sealed connection.
    ///
    /// HOW:
    /// - Add and map drop-counting layers, checking their shared counter identity after each conversion.
    /// - Verify no premature drops and exactly two filter drops when the connection is released.
    #[test]
    fn miri_sealed_layer_typed_access() {
        let p = Rc::new(Cell::new(0));

        let io = Io::from(IoTestWrapper).seal();
        let io = io.add_filter(DropFilter { p: p.clone() });
        assert!(Rc::ptr_eq(&io.filter().p, &p));

        let io = io.map_filter(|layer| layer);
        assert!(Rc::ptr_eq(&io.filter().p, &p));
        let io = io.add_filter(DropFilter { p: p.clone() });
        assert!(Rc::ptr_eq(&io.filter().p, &p));
        assert_eq!(p.get(), 0);

        drop(io);
        assert_eq!(p.get(), 2);
    }

    /// STATEMENT: Mapping a sealed chain can retain its type or introduce an accessible typed layer.
    ///
    /// HOW:
    /// - Map the sealed filter unchanged, then wrap it in a drop-counting layer.
    /// - Check typed counter access and exactly one destructor call after dropping the connection.
    #[test]
    fn miri_sealed_map_filter() {
        let p = Rc::new(Cell::new(0));

        let io = Io::from(IoTestWrapper).seal();
        let io: Io<Sealed> = io.map_filter(|sealed| sealed);
        let io = io.map_filter(|sealed| Layer::new(DropFilter { p: p.clone() }, sealed));
        assert!(Rc::ptr_eq(&io.filter().p, &p));

        drop(io);
        assert_eq!(p.get(), 1);
    }

    /// STATEMENT: Panicking during filter mapping makes the connection inactive.
    ///
    /// HOW:
    /// - Queue output, map the filter with a panicking closure, and catch the panic.
    /// - Check a retained connection reference no longer reports active state.
    #[ntex::test]
    async fn map_filter_panic_closes_connection() {
        let (client, server) = IoTest::create();
        client.remote_buffer_cap(1024);
        let io = Io::from(server);
        let ioref = io.get_ref();
        io.encode_slice(b"out").unwrap();

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            io.map_filter(|_: Base| -> Base { panic!("map failed") })
        }));
        assert!(res.is_err());
        assert!(!ioref.is_active());
        drop(client);
    }

    type Hook = Rc<std::cell::RefCell<Option<Box<dyn FnOnce()>>>>;

    fn run(hook: &Hook) {
        let hook = hook.borrow_mut().take();
        if let Some(hook) = hook {
            hook();
        }
    }

    struct QueryTransport(u8, Hook);

    impl IoStream for QueryTransport {
        fn start(self, _: IoContext) -> Box<dyn Handle> {
            Box::new(self)
        }
    }

    impl Handle for QueryTransport {
        fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
            run(&self.1);
            (id == any::TypeId::of::<u8>()).then(|| Box::new(self.0) as _)
        }
    }

    /// STATEMENT: A plain or sealed base taken by `map_filter` still queries its original transport.
    ///
    /// HOW:
    /// - Move the base between two connections that report different values, replacing it with `NullFilter` on the source.
    /// - Query through the destination before and after dropping the original transport.
    #[test]
    fn miri_mapped_base_keeps_its_transport() {
        fn check<F: Filter>(src: Io<F>, dst: Io<F>) {
            assert_eq!(src.query::<u8>().get(), Some(1));
            assert_eq!(dst.query::<u8>().get(), Some(2));
            let mut saved = None;
            let src = src.map_filter(|base| {
                saved = Some(base);
                NullFilter
            });
            let dst = dst.map_filter(|_| saved.unwrap());
            assert_eq!(dst.query::<u8>().get(), Some(1));
            drop(src);
            assert_eq!(dst.query::<u8>().get(), None);
        }

        let io = |id| Io::from(QueryTransport(id, Hook::default()));
        check(io(1), io(2));
        check(io(1).seal(), io(2).seal());
    }

    /// STATEMENT: Dropping plain `Io` during a transport query invalidates the filter without leaking the state.
    ///
    /// HOW:
    /// - Drop `Io` inside its handle's query, catch the borrow-check panic, and finish the active query.
    /// - Verify the next query sees no filter and releasing the last `IoRef` frees the state.
    #[test]
    fn miri_drop_during_base_query() {
        let hook = Hook::default();
        let io = Io::from(QueryTransport(1, hook.clone()));
        let ioref = io.get_ref();
        let state = Rc::downgrade(&ioref.0);
        let panicked = arm(io, Change::Drop, &hook);
        assert_eq!(ioref.query::<u8>().get(), Some(1));
        assert_eq!(panicked.get(), Some(true));
        assert!(!ioref.is_active());
        assert_eq!(ioref.query::<u8>().get(), None);
        drop(ioref);
        assert!(state.upgrade().is_none());
    }

    /// Where `HookFilter` runs its hook.
    #[derive(Clone, Copy, PartialEq)]
    enum At {
        /// From every callback.
        Any,
        /// From write processing only, read processing produces output.
        Write,
    }

    /// Runs a hook from its callbacks, to change the filter chain while it
    /// is in use.
    struct HookFilter {
        hook: Hook,
        at: At,
    }

    impl std::fmt::Debug for HookFilter {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("HookFilter")
        }
    }

    impl FilterLayer for HookFilter {
        fn query(&self, _: any::TypeId) -> Option<Box<dyn any::Any>> {
            if self.at == At::Any {
                run(&self.hook);
            }
            None
        }

        fn process_read_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
            if self.at == At::Any {
                run(&self.hook);
            } else {
                buf.with_write_buffers(|_, dst| dst.extend_from_slice(b"reply"));
            }
            buf.with_read_buffers(|src, dst| {
                if let Some(src) = src.take() {
                    dst.extend_from_slice(&src);
                }
                Ok(())
            })
        }

        fn process_write_buf(&self, buf: &FilterBuf<'_>) -> io::Result<()> {
            run(&self.hook);
            buf.with_write_buffers(|src, dst| {
                src.move_to(dst);
                Ok(())
            })
        }
    }

    /// Runs a hook when the read task polls the filter readiness.
    struct PollHook<F> {
        inner: F,
        hook: Hook,
    }

    impl<F: Filter> Filter for PollHook<F> {
        fn query(&self, id: any::TypeId) -> Option<Box<dyn any::Any>> {
            self.inner.query(id)
        }

        fn shutdown(&self, ctx: &mut FilterCtx<'_>) -> io::Result<Poll<()>> {
            self.inner.shutdown(ctx)
        }

        fn process_read_buf(&self, ctx: &mut FilterCtx<'_>) -> io::Result<()> {
            self.inner.process_read_buf(ctx)
        }

        fn process_write_buf(&self, ctx: &mut FilterCtx<'_>) -> io::Result<()> {
            self.inner.process_write_buf(ctx)
        }

        fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            run(&self.hook);
            self.inner.poll_ready(cx)
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Change {
        AddFilter,
        MapFilter,
        Seal,
        Drop,
    }

    impl Change {
        const ALL: [Change; 4] = [
            Change::AddFilter,
            Change::MapFilter,
            Change::Seal,
            Change::Drop,
        ];

        /// The result is leaked: without the check it would be dropped while
        /// the filter is in use.
        fn apply<F: Filter>(self, io: Io<F>) {
            match self {
                Change::AddFilter => mem::forget(io.add_filter(HookFilter {
                    hook: Hook::default(),
                    at: At::Any,
                })),
                Change::MapFilter => mem::forget(io.map_filter(|f| f)),
                Change::Seal => mem::forget(io.seal()),
                Change::Drop => drop(io),
            }
        }

        fn message(self) -> &'static str {
            if let Change::Drop = self {
                "Io is dropped while its filter is in use"
            } else {
                "filter chain is changed while it is in use"
            }
        }
    }

    /// Installs a hook in `slot` applying `change` to `io`, returns whether
    /// the change panicked once the hook ran.
    fn arm<F: Filter>(io: Io<F>, change: Change, slot: &Hook) -> Rc<Cell<Option<bool>>> {
        let panicked = Rc::new(Cell::new(None));
        let result = panicked.clone();
        *slot.borrow_mut() = Some(Box::new(move || {
            let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                change.apply(io);
            }));
            if let Err(e) = &res {
                let msg = e.downcast_ref::<String>().unwrap();
                assert!(msg.contains(change.message()), "{msg}");
            }
            result.set(Some(res.is_err()));
        }));
        panicked
    }

    /// STATEMENT: Borrowed filter chains reject reentrant mutation and dropping their owning `Io`.
    ///
    /// HOW:
    /// - Attempt adding, mapping, sealing, and dropping from buffer-access and query callbacks.
    /// - Check each operation panics with its expected message and dropping makes the connection inactive.
    #[test]
    fn change_while_lent_panics() {
        type Enter = fn(&crate::IoRef, &Hook);
        let entries: [(&str, Enter); 6] = [
            ("with_read_src", |io, f| io.with_read_src(|_| run(f))),
            ("with_read_dst", |io, f| io.with_read_dst(|_| run(f))),
            ("with_write_src", |io, f| {
                io.with_write_src(|_| run(f)).unwrap();
            }),
            ("with_write_dst", |io, f| io.with_write_dst(|_| run(f))),
            ("with_buf", |io, f| io.with_buf(|_| run(f)).unwrap()),
            ("query", |io, _| assert!(io.query::<u8>().get().is_none())),
        ];

        for change in Change::ALL {
            for (name, enter) in entries {
                let slot = Hook::default();
                // only `query` runs the filter's hook
                let filter_hook = if name == "query" {
                    slot.clone()
                } else {
                    Hook::default()
                };
                let io = Io::from(IoTestWrapper).add_filter(HookFilter {
                    hook: filter_hook,
                    at: At::Any,
                });
                let ioref = io.get_ref();
                let panicked = arm(io, change, &slot);
                enter(&ioref, &slot);
                assert_eq!(panicked.get(), Some(true), "{change:?} from {name}");
                if let Change::Drop = change {
                    assert!(!ioref.is_active(), "{name}");
                }
            }
        }
    }

    /// STATEMENT: Filter callbacks reject reentrant chain changes and dropping their owning `Io`.
    ///
    /// HOW:
    /// - Trigger adding, mapping, sealing, and dropping from read, write, read-reply, and readiness hooks.
    /// - Verify every hook observes the expected panic and drop attempts deactivate the connection.
    #[ntex::test]
    async fn change_from_filter_panics() {
        for change in Change::ALL {
            for trigger in ["read", "write", "read-reply", "ready"] {
                let (client, server) = IoTest::create();
                client.remote_buffer_cap(1024);
                let slot = Hook::default();
                let poll = trigger == "ready";
                let io = Io::from(server).add_filter(HookFilter {
                    hook: if poll { Hook::default() } else { slot.clone() },
                    at: if trigger == "read-reply" {
                        At::Write
                    } else {
                        At::Any
                    },
                });
                let ioref = io.get_ref();
                let panicked = if poll {
                    let hook = slot.clone();
                    arm(
                        io.map_filter(|inner| PollHook { inner, hook }),
                        change,
                        &slot,
                    )
                } else {
                    arm(io, change, &slot)
                };

                if trigger.starts_with("read") || poll {
                    client.write(TEXT);
                } else {
                    let _ = ioref.encode_slice(b"out");
                }
                for _ in 0..100 {
                    if panicked.get().is_some() {
                        break;
                    }
                    ntex_util::time::sleep(ntex_util::time::Millis(10)).await;
                }
                assert_eq!(panicked.get(), Some(true), "{change:?} from {trigger}");
                if let Change::Drop = change {
                    assert!(!ioref.is_active(), "{trigger}");
                }
            }
        }
    }

    /// STATEMENT: Dropping a borrowed chain deliberately leaks its filters and prevents further callbacks.
    ///
    /// HOW:
    /// - Drop the owning connection inside a query hook and check the panic and inactive state.
    /// - Query again and release the final reference, verifying neither hooks nor filter destructors run.
    #[test]
    fn drop_while_lent_leaks_filter() {
        let p = Rc::new(Cell::new(0));
        let slot = Hook::default();
        let io = Io::from(IoTestWrapper)
            .add_filter(HookFilter {
                hook: slot.clone(),
                at: At::Any,
            })
            .add_filter(DropFilter { p: p.clone() });
        let ioref = io.get_ref();
        let panicked = arm(io, Change::Drop, &slot);
        assert!(ioref.query::<u8>().get().is_none());
        assert_eq!(panicked.get(), Some(true));
        assert!(!ioref.is_active());
        assert_eq!(p.get(), 0);

        let ran = Rc::new(Cell::new(false));
        let r = ran.clone();
        *slot.borrow_mut() = Some(Box::new(move || r.set(true)));
        assert!(ioref.query::<u8>().get().is_none());
        assert!(!ran.get());

        drop(ioref);
        assert_eq!(p.get(), 0);
    }

    /// STATEMENT: Dropping a borrowed connection during unwinding preserves the original panic.
    ///
    /// HOW:
    /// - Panic in a query hook that owns the connection, then catch the unwind.
    /// - Verify the original panic payload and inactive connection rather than a second-panic abort.
    #[test]
    fn drop_while_lent_unwinding() {
        let slot = Hook::default();
        let io = Io::from(IoTestWrapper).add_filter(HookFilter {
            hook: slot.clone(),
            at: At::Any,
        });
        let ioref = io.get_ref();
        *slot.borrow_mut() = Some(Box::new(move || {
            let _io = io;
            panic!("hook failed");
        }));

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            ioref.query::<u8>().get().is_none()
        }));
        let err = res.unwrap_err();
        assert_eq!(err.downcast_ref::<&str>(), Some(&"hook failed"));
        assert!(!ioref.is_active());
    }

    /// STATEMENT: Typed access through a null filter pointer is rejected.
    ///
    /// HOW:
    /// - Drop the owner and request a typed filter from the retained `IoRef`.
    #[test]
    #[should_panic(expected = "Filter is not set")]
    fn miri_filter_access() {
        let io = Io::from(IoTestWrapper);
        let ioref = io.get_ref();
        drop(io);
        ioref.0.typed_filter::<Base>();
    }
}
