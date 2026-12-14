use super::*;

/// STATEMENT: Loom tracks overlapping mutable accesses throughout a shared-cell callback.
///
/// HOW:
/// - Hold one mutable access open in a second thread until the main thread has attempted
///   to write the same cell, in every schedule Loom explores.
/// - Catch the conflicting access's panic and check its write-tracking message.
/// - Join the writer and confirm the cell holds only the writer's value.
#[test]
fn task_loom_shared_cell_access() {
    use loom::sync::atomic::{AtomicBool, Ordering};
    use std::panic::{AssertUnwindSafe, catch_unwind};

    struct Shared(SharedCell<usize>);

    // Deliberately allow conflicting accesses to verify the tracking scope.
    unsafe impl Sync for Shared {}

    loom::model(|| {
        let cell = Arc::new(Shared(SharedCell::new(0)));
        let entered = Arc::new(AtomicBool::new(false));
        let attempted = Arc::new(AtomicBool::new(false));
        let (other, entered2, attempted2) = (cell.clone(), entered.clone(), attempted.clone());
        let writer = loom::thread::spawn(move || {
            other.0.with_mut(|p| {
                entered2.store(true, Ordering::Release);
                while !attempted2.load(Ordering::Acquire) {
                    loom::thread::yield_now();
                }
                unsafe { *p = 1 };
            });
        });
        while !entered.load(Ordering::Acquire) {
            loom::thread::yield_now();
        }

        // The panic is caught here: letting it end the model would unwind the
        // writer's suspended access outside the model, which aborts.
        let err = catch_unwind(AssertUnwindSafe(|| {
            cell.0.with_mut(|p| unsafe { *p = 2 });
        }))
        .expect_err("conflicting write must be rejected");
        let msg = err
            .downcast_ref::<&str>()
            .copied()
            .or_else(|| err.downcast_ref::<String>().map(String::as_str));
        assert_eq!(msg, Some("currently writing to cell"));

        attempted.store(true, Ordering::Release);
        writer.join().unwrap();
        // SAFETY: the writer is joined, so no other access to the cell remains.
        assert_eq!(cell.0.with_mut(|p| unsafe { *p }), 1);
    });
}
