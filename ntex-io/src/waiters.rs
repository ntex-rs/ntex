//! Per-connection waker lists grouped by tag, stored in a slab.
//!
//! Registered wakers are kept as [`LocalWaker`] handles.
use std::{borrow::Cow, cell::Cell, mem, pin::Pin, task::Context, task::Poll, task::Waker};

use ntex_rt::LocalWaker;
use ntex_util::HashMap;

use crate::{IoRef, utils::Extensions};

const NONE: u16 = u16::MAX;

/// Waker tag of the connection disconnect waiters.
pub(crate) const TAG_DISCONNECT: usize = usize::MAX - 1;
/// Waker tag of the write backpressure waiters.
pub(crate) const TAG_WRITE: usize = usize::MAX - 2;

/// Panics in debug builds if the tag is reserved, that is `TAG_WRITE` or above.
pub(crate) fn check_public_tag(tag: usize) {
    debug_assert!(tag < TAG_WRITE, "waker tag {tag} is reserved");
}

/// Identifier of a registered waker.
///
/// The identifier becomes stale once the entry is woken or removed. The slot
/// generation keeps a stale identifier from matching a reused slot.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub(crate) struct WaiterId {
    idx: u16,
    generation: u16,
}

/// Waker registration of a single waiter.
///
/// Holds the id of the registered entry. A wake releases the entry.
#[derive(Debug)]
pub(crate) struct WaiterEntry {
    pub(crate) tag: usize,
    pub(crate) id: Cell<Option<WaiterId>>,
}

impl WaiterEntry {
    pub(crate) const fn new(tag: usize) -> Self {
        Self {
            tag,
            id: Cell::new(None),
        }
    }

    fn take(&self) -> Self {
        Self {
            tag: self.tag,
            id: Cell::new(self.id.take()),
        }
    }
}

struct Entry {
    waker: Option<LocalWaker>,
    prev: u16,
    next: u16,
    generation: u16,
}

#[cfg(target_pointer_width = "64")]
const _: () = assert!(std::mem::size_of::<Entry>() == 24);

/// Wakers grouped by tag.
///
/// Each tag has a doubly linked list of wakers. Entries live in a slab-like
/// vector with a free list that reuses released slots. Only tags with
/// registered wakers are kept in the map.
///
/// Holds up to `u16::MAX` wakers; registration panics above that.
pub(crate) struct Waiters {
    free: u16,
    entries: Vec<Entry>,
    // list head of each non-empty tag
    tags: HashMap<usize, u16>,
}

impl Default for Waiters {
    fn default() -> Self {
        Self::new()
    }
}

impl Waiters {
    pub(crate) fn new() -> Self {
        Self {
            free: NONE,
            entries: Vec::new(),
            tags: HashMap::default(),
        }
    }

    /// Registers the waker for the tag.
    pub(crate) fn register(&mut self, tag: usize, waker: &Waker) -> WaiterId {
        let head = self.tags.get(&tag).copied().unwrap_or(NONE);

        let idx = if self.free == NONE {
            let idx = u16::try_from(self.entries.len()).expect("too many wakers");
            assert!(idx != NONE, "too many wakers");
            self.entries.push(Entry {
                waker: Some(LocalWaker::from_waker(waker)),
                generation: 0,
                prev: NONE,
                next: head,
            });
            idx
        } else {
            let idx = self.free;
            let entry = &mut self.entries[idx as usize];
            self.free = entry.next;
            entry.waker = Some(LocalWaker::from_waker(waker));
            entry.prev = NONE;
            entry.next = head;
            idx
        };

        if head != NONE {
            self.entries[head as usize].prev = idx;
        }
        self.tags.insert(tag, idx);
        WaiterId {
            idx,
            generation: self.entries[idx as usize].generation,
        }
    }

    /// Replaces the waker of a registered entry.
    ///
    /// Returns `None` if the entry is woken or removed, otherwise the
    /// replaced waker unless it wakes the same task.
    #[allow(clippy::option_option)]
    #[inline]
    pub(crate) fn update(&mut self, id: WaiterId, waker: &Waker) -> Option<Option<LocalWaker>> {
        let w = self.get(id)?.waker.as_mut()?;
        if w.will_wake(waker) {
            Some(None)
        } else {
            Some(Some(std::mem::replace(w, LocalWaker::from_waker(waker))))
        }
    }

    /// Removes a registered entry and returns its waker.
    ///
    /// Returns `None` for a woken or removed entry. `tag` must be the tag the
    /// entry was registered with, or the tag lists are corrupted.
    pub(crate) fn remove(&mut self, id: WaiterId, tag: usize) -> Option<LocalWaker> {
        let entry = self.get(id)?;
        let (prev, next) = (entry.prev, entry.next);
        if prev != NONE {
            self.entries[prev as usize].next = next;
        } else if next == NONE {
            self.tags.remove(&tag);
        } else {
            self.tags.insert(tag, next);
        }
        if next != NONE {
            self.entries[next as usize].prev = prev;
        }
        self.release(id.idx)
    }

    /// Removes all entries and moves their wakers to `out`.
    pub(crate) fn take_all(&mut self, out: &mut Vec<LocalWaker>) {
        for (_, idx) in mem::take(&mut self.tags) {
            self.release_list(idx, out);
        }
    }

    /// Removes all entries of the tag and moves their wakers to `out`.
    pub(crate) fn take(&mut self, tag: usize, out: &mut Vec<LocalWaker>) {
        if let Some(idx) = self.tags.remove(&tag) {
            self.release_list(idx, out);
        }
    }

    /// Releases a tag list that is already unlinked from the map.
    fn release_list(&mut self, mut idx: u16, out: &mut Vec<LocalWaker>) {
        while idx != NONE {
            let next = self.entries[idx as usize].next;
            out.extend(self.release(idx));
            idx = next;
        }
    }

    #[cfg(test)]
    fn wake_all(&mut self) {
        let mut wakers = Vec::new();
        self.take_all(&mut wakers);
        wakers.into_iter().for_each(LocalWaker::wake);
    }

    #[cfg(test)]
    fn wake(&mut self, tag: usize) {
        let mut wakers = Vec::new();
        self.take(tag, &mut wakers);
        wakers.into_iter().for_each(LocalWaker::wake);
    }

    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.entries.iter().filter(|e| e.waker.is_some()).count()
    }

    #[cfg(test)]
    fn is_registered(&self, id: WaiterId) -> bool {
        self.entries
            .get(id.idx as usize)
            .is_some_and(|e| e.generation == id.generation && e.waker.is_some())
    }

    fn get(&mut self, id: WaiterId) -> Option<&mut Entry> {
        self.entries
            .get_mut(id.idx as usize)
            .filter(|e| e.generation == id.generation && e.waker.is_some())
    }

    /// Moves the slot to the free list. The caller unlinks it from its tag list.
    fn release(&mut self, idx: u16) -> Option<LocalWaker> {
        let entry = &mut self.entries[idx as usize];
        entry.generation = entry.generation.wrapping_add(1);
        entry.prev = NONE;
        entry.next = self.free;
        self.free = idx;
        entry.waker.take()
    }
}

/// Write backpressure waiter that removes its registration on drop.
pub(crate) struct WriteGuard<'a> {
    ext: &'a Extensions,
    slot: WaiterEntry,
}

impl<'a> WriteGuard<'a> {
    pub(crate) fn new(ext: &'a Extensions) -> Self {
        Self {
            ext,
            slot: WaiterEntry::new(TAG_WRITE),
        }
    }

    pub(crate) fn register(&self, cx: &mut Context<'_>) {
        self.ext.register_waker(&self.slot, cx.waker());
    }
}

impl Drop for WriteGuard<'_> {
    fn drop(&mut self) {
        self.ext.remove_waker(&self.slot);
    }
}

/// A future that waits for a wake of one tag on a connection.
///
/// It completes when [`IoRef::wake`] is called for the tag, which wakes all
/// waiters of the tag, or when the connection is closed.
///
/// The first poll registers the waiter. A registered waiter sees a wake even
/// if it happens between polls; after completing, the next poll registers
/// again. A wake before the first poll is missed. Dropping the waiter removes
/// its registration.
#[derive(Debug)]
#[must_use = "a waiter does nothing unless polled"]
pub struct Waiter<'a> {
    io: Cow<'a, IoRef>,
    waiter: WaiterEntry,
}

impl<'a> Waiter<'a> {
    /// Creates a waiter for the tag.
    ///
    /// # Panics
    ///
    /// Panics in debug builds if the tag is reserved for internal use. Tags
    /// from `usize::MAX - 2` up to `usize::MAX` are reserved.
    pub fn new(io: &'a IoRef, tag: usize) -> Self {
        check_public_tag(tag);
        Self {
            io: Cow::Borrowed(io),
            waiter: WaiterEntry::new(tag),
        }
    }

    pub(crate) fn new_static(io: IoRef, tag: usize) -> Self {
        Self {
            io: Cow::Owned(io),
            waiter: WaiterEntry::new(tag),
        }
    }

    /// Polls until the tag is woken or the connection is closed.
    pub fn poll_ready(&self, cx: &mut Context<'_>) -> Poll<()> {
        let st = &self.io.0;
        if st.flags.is_closed() {
            Poll::Ready(())
        } else {
            st.extensions.poll_waker(&self.waiter, cx.waker())
        }
    }

    /// Converts the waiter into one that owns its [`IoRef`] and keeps its
    /// registration.
    pub fn into_static(self) -> Waiter<'static> {
        let io = Cow::Owned(IoRef::clone(&self.io));

        Waiter {
            io,
            waiter: self.waiter.take(),
        }
    }
}

impl Clone for Waiter<'_> {
    /// Creates an unregistered waiter for the same tag.
    fn clone(&self) -> Self {
        Self {
            io: self.io.clone(),
            waiter: WaiterEntry::new(self.waiter.tag),
        }
    }
}

impl Future for Waiter<'_> {
    type Output = ();

    #[inline]
    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.poll_ready(cx)
    }
}

impl Drop for Waiter<'_> {
    fn drop(&mut self) {
        self.io.0.extensions.remove_waker(&self.waiter);
    }
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, atomic::AtomicUsize, atomic::Ordering};
    use std::task::{Wake, Waker};

    use super::*;

    struct Counter(AtomicUsize);

    impl Wake for Counter {
        fn wake(self: Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    fn waker() -> (Arc<Counter>, Waker) {
        let cnt = Arc::new(Counter(AtomicUsize::new(0)));
        (cnt.clone(), Waker::from(cnt))
    }

    fn count(cnt: &Counter) -> usize {
        cnt.0.load(Ordering::Relaxed)
    }

    /// STATEMENT: Waking a tag removes and notifies only that tag's registrations.
    ///
    /// HOW:
    /// - Register three counting wakers across two tags and wake each tag.
    /// - Check wake counts, registration removal, and that repeated wakes do not notify twice.
    #[test]
    fn wake_by_tag() {
        let mut wakers = Waiters::new();
        let (c1, w1) = waker();
        let (c2, w2) = waker();
        let (c3, w3) = waker();

        let id1 = wakers.register(0, &w1);
        let id2 = wakers.register(1, &w2);
        let id3 = wakers.register(0, &w3);

        wakers.wake(0);
        assert_eq!((count(&c1), count(&c2), count(&c3)), (1, 0, 1));
        assert!(!wakers.is_registered(id1));
        assert!(wakers.is_registered(id2));
        assert!(!wakers.is_registered(id3));

        // woken entries are removed
        wakers.wake(0);
        assert_eq!((count(&c1), count(&c3)), (1, 1));

        wakers.wake(1);
        assert_eq!(count(&c2), 1);
        assert!(!wakers.is_registered(id2));
        assert_eq!(wakers.entries.len(), 3);
        assert_eq!(wakers.len(), 0);
    }

    /// STATEMENT: Waiter tags are created on demand and removed with their final registration.
    ///
    /// HOW:
    /// - Wake an unknown tag, register sparse tags, and remove or wake their entries.
    /// - Check tag-map sizes, surviving registrations, and notification counts.
    #[test]
    fn dynamic_tags() {
        let mut wakers = Waiters::default();
        let (cnt, w) = waker();

        // unknown tag
        wakers.wake(7);
        assert!(wakers.tags.is_empty());

        let id = wakers.register(200, &w);
        assert_eq!(wakers.tags.len(), 1);
        let id3 = wakers.register(3, &w);
        wakers.register(3, &w);
        assert_eq!(wakers.tags.len(), 2);

        wakers.wake(3);
        assert_eq!(count(&cnt), 2);
        assert!(wakers.is_registered(id));
        assert_eq!(wakers.tags.len(), 1);

        // removing the last entry drops the tag
        wakers.remove(id3, 3);
        wakers.remove(id, 200);
        assert!(wakers.tags.is_empty());
        wakers.wake(200);
        assert_eq!(count(&cnt), 2);

        wakers.register(3, &w);
        let id3 = wakers.register(3, &w);
        wakers.remove(id3, 3);
        assert_eq!(wakers.tags.len(), 1);
        wakers.wake(3);
        assert_eq!(count(&cnt), 3);
        assert!(wakers.tags.is_empty());
    }

    /// STATEMENT: Waiters reuse freed slots at capacity and reject registrations beyond capacity.
    ///
    /// HOW:
    /// - Fill all `u16::MAX` slots, remove one, and verify its index is reused.
    /// - Catch the panic from one further registration.
    #[test]
    fn capacity() {
        let mut wakers = Waiters::new();
        let (_, w) = waker();

        let ids: Vec<_> = (0..u16::MAX).map(|_| wakers.register(0, &w)).collect();
        assert_eq!(wakers.len(), usize::from(u16::MAX));

        // a released slot is reused at capacity
        wakers.remove(ids[100], 0);
        assert_eq!(wakers.register(0, &w).idx, 100);

        let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            wakers.register(0, &w);
        }));
        assert!(res.is_err());
    }

    /// STATEMENT: Removing head, middle, and tail waiters leaves only live entries to wake.
    ///
    /// HOW:
    /// - Remove three of five registrations, repeat a removal, then check two wake notifications.
    #[test]
    fn remove() {
        let mut wakers = Waiters::new();
        let (cnt, w) = waker();

        // head, middle and tail of the list
        let ids: Vec<_> = (0..5).map(|_| wakers.register(0, &w)).collect();
        wakers.remove(ids[4], 0);
        wakers.remove(ids[2], 0);
        wakers.remove(ids[0], 0);
        assert_eq!(wakers.len(), 2);

        // a removed entry is ignored while the slot is free
        wakers.remove(ids[0], 0);
        assert_eq!(wakers.len(), 2);

        wakers.wake(0);
        assert_eq!(count(&cnt), 2);
        assert_eq!(wakers.len(), 0);
    }

    /// STATEMENT: Updating a live waiter replaces its waker, while updating a consumed ID fails.
    ///
    /// HOW:
    /// - Replace a counting waker, wake its tag, and verify only the replacement fires.
    /// - Try updating the now-removed registration and expect `None`.
    #[test]
    fn update() {
        let mut wakers = Waiters::new();
        let (c1, w1) = waker();
        let (c2, w2) = waker();

        let id = wakers.register(0, &w1);
        assert!(wakers.update(id, &w2).is_some());
        wakers.wake(0);
        assert_eq!((count(&c1), count(&c2)), (0, 1));
        assert!(wakers.update(id, &w1).is_none());
    }

    /// STATEMENT: Waiter updates preserve registration order and reuse equivalent local handles.
    ///
    /// HOW:
    /// - Update a custom raw waker with itself and verify no replaced handle is returned.
    /// - Replace it with a counting waker, wake the tag, and check reverse registration order.
    #[test]
    fn local_handles_keep_reuse_and_wake_order() {
        use std::task::{RawWaker, RawWakerVTable};

        struct Ordered(usize, Arc<std::sync::Mutex<Vec<usize>>>);

        impl Wake for Ordered {
            fn wake(self: Arc<Self>) {
                self.1.lock().unwrap().push(self.0);
            }
        }

        // Generic waker clones need not retain the original vtable address.
        static VTABLE: RawWakerVTable =
            RawWakerVTable::new(|data| RawWaker::new(data, &VTABLE), |_| {}, |_| {}, |_| {});
        // SAFETY: The static vtable never dereferences its data and all callbacks are thread-safe.
        let noop = unsafe { Waker::from_raw(RawWaker::new(std::ptr::null(), &VTABLE)) };
        let mut wakers = Waiters::new();
        let first = wakers.register(7, &noop);
        assert!(wakers.update(first, &noop).unwrap().is_none());

        let order = Arc::new(std::sync::Mutex::new(Vec::new()));
        for idx in 1..=2 {
            wakers.register(7, &Waker::from(Arc::new(Ordered(idx, order.clone()))));
        }
        let replacement = Waker::from(Arc::new(Ordered(3, order.clone())));
        drop(wakers.update(first, &replacement).unwrap().unwrap());
        wakers.wake(7);
        assert_eq!(*order.lock().unwrap(), [2, 1, 3]);
        assert!(wakers.update(first, &noop).is_none());
    }

    /// STATEMENT: Waking all waiters empties every tag and notifies each registration once.
    ///
    /// HOW:
    /// - Wake an empty collection, add four registrations across tags, then check four notifications.
    #[test]
    fn wake_all() {
        let mut wakers = Waiters::new();
        let (cnt, w) = waker();

        wakers.wake_all();
        for tag in [0, 1, 5, 5] {
            wakers.register(tag, &w);
        }
        wakers.wake_all();
        assert_eq!(count(&cnt), 4);
        assert!(wakers.tags.is_empty());
        assert_eq!(wakers.len(), 0);
    }

    /// STATEMENT: Stale waiter IDs cannot modify registrations that reuse the same slot.
    ///
    /// HOW:
    /// - Wake a registration and reuse its index with a different waker.
    /// - Attempt stale updates/removal and verify the replacement remains registered and wakes once.
    #[test]
    fn stale_ids() {
        let mut wakers = Waiters::new();
        let (c1, w1) = waker();
        let (c2, w2) = waker();

        let stale = wakers.register(0, &w1);
        wakers.wake(0);
        assert_eq!(count(&c1), 1);

        // the slot is reused, the stale id does not touch the new entry
        let id = wakers.register(0, &w2);
        assert_eq!(id.idx, stale.idx);
        assert!(!wakers.is_registered(stale));
        assert!(wakers.update(stale, &w1).is_none());
        wakers.remove(stale, 0);
        assert!(wakers.is_registered(id));

        wakers.wake(0);
        assert_eq!((count(&c1), count(&c2)), (1, 1));
    }

    /// STATEMENT: Released waiter slots are reused without growing storage or losing live entries.
    ///
    /// HOW:
    /// - Free three of four slots by waking and removing entries, then register three replacements.
    /// - Verify unchanged storage length, all live IDs, and the final notification count.
    #[test]
    fn free_list_reuse() {
        let mut wakers = Waiters::new();
        let (cnt, w) = waker();

        let a: Vec<_> = (0..4).map(|i| wakers.register(i % 2, &w)).collect();
        wakers.wake(0);
        wakers.remove(a[1], 1);

        // three released slots are reused
        let b: Vec<_> = (0..3).map(|_| wakers.register(1, &w)).collect();
        assert_eq!(wakers.entries.len(), 4);
        for id in &b {
            assert!(wakers.is_registered(*id));
        }
        assert!(wakers.is_registered(a[3]));

        wakers.wake(1);
        assert_eq!(count(&cnt), 2 + 4);
        assert_eq!(wakers.len(), 0);
    }
}
