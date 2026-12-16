//! Provided buffer ring for receives that wait for input.
//!
//! A receive that owns its buffer pins a read page for every idle connection
//! until the peer sends something. Receives that select a buffer from the
//! ring take a page only when data arrives, the pages are shared by all
//! connections of the reactor.
//!
//! Ring buffers are regular read pages. A completed receive hands the page
//! over to the connection as its read buffer, without copying, and a fresh
//! page from the page cache takes its slot in the ring.
use std::alloc::{self, Layout};
use std::sync::atomic::{AtomicU16, Ordering};
use std::time::{Duration, Instant};
use std::{io, mem, ptr::NonNull};

use ntex_bytes::{BufMut, BytePageSize, BytesMut};
use ntex_io_uring::types::BufRingEntry;

use super::reactor::ReactorApi;

/// Initial number of ring buffers (256 KiB at 4 KiB pages).
const INITIAL_ENTRIES: u16 = 64;
/// Maximum number of ring buffers (4 MiB at 4 KiB pages).
const MAX_ENTRIES: u16 = 1024;
/// Page size of ring buffers.
const PAGE_SIZE: BytePageSize = BytePageSize::Size4;
/// `io_uring_enter` cycles with `ENOBUFS` required before doubling the ring.
const GROW_ENTERS: u32 = 2;
/// Clean `io_uring_enter` cycles required to clear prior `ENOBUFS` pressure.
const ENOBUFS_RESET_ENTERS: u32 = 16;
/// Minimum `io_uring_enter` cycles between elapsed-time checks for shrinking.
const SHRINK_ENTERS: u64 = 1024;
/// Sustained low-utilization window required before shrinking the ring.
const SHRINK_WINDOW: Duration = Duration::from_secs(30);

pub(super) struct BufRing {
    ring: NonNull<BufRingEntry>,
    layout: Layout,
    /// Buffers by buffer id, the kernel writes into buffers that are
    /// published in the ring
    bufs: Box<[BytesMut]>,
    size: BytePageSize,
    tail: u16,
    published: u16,
    mask: u16,
    bgid: u16,
    /// Armed `RecvRing` operations referencing this ring's `bgid`.
    armed: usize,
    registered: bool,
}

impl BufRing {
    fn with_size(api: &ReactorApi, entries: u16, size: BytePageSize) -> Option<Self> {
        debug_assert!(entries.is_power_of_two());

        // the ring must be page aligned
        // SAFETY: This supported `sysconf` query takes no pointers and accesses no caller memory.
        let page = usize::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
            .ok()
            .filter(|p| p.is_power_of_two())
            .unwrap_or(4096);
        let layout =
            Layout::from_size_align(usize::from(entries) * mem::size_of::<BufRingEntry>(), page)
                .ok()?;
        let bgid = api.alloc_bgid()?;
        // SAFETY: the layout has a non-zero size
        let Some(ring) = NonNull::new(unsafe { alloc::alloc_zeroed(layout) }).map(NonNull::cast)
        else {
            api.release_bgid(bgid);
            return None;
        };

        let mut this = BufRing {
            ring,
            layout,
            size,
            bufs: Box::default(),
            tail: 0,
            published: 0,
            mask: entries - 1,
            bgid,
            armed: 0,
            registered: false,
        };

        // SAFETY: the ring memory is freed only after it is unregistered
        if let Err(e) = unsafe { api.register_buf_ring(ring.as_ptr() as u64, entries, this.bgid) } {
            log::debug!("Cannot register provided buffer ring: {e:?}");
            api.release_bgid(bgid);
            return None;
        }
        this.registered = true;

        this.bufs = (0..entries)
            .map(|_| BytesMut::with_page_size(size))
            .collect();
        for bid in 0..entries {
            this.push(bid);
        }
        this.publish();
        Some(this)
    }

    /// Buffer group id of the ring.
    pub(super) fn bgid(&self) -> u16 {
        self.bgid
    }

    /// Number of buffers in the ring.
    pub(super) fn entries(&self) -> u16 {
        self.mask + 1
    }

    /// Size of every ring buffer.
    pub(super) fn buf_len(&self) -> u32 {
        self.bufs.first().map_or(0, |b| b.remaining_mut() as u32)
    }

    #[cfg(test)]
    /// Kernel-visible ring tail.
    pub(super) fn kernel_tail(&self) -> u16 {
        // SAFETY: `BufRingEntry::tail` points to the aligned `u16` tail in the ring.
        unsafe {
            (*BufRingEntry::tail(self.ring.as_ptr()).cast::<AtomicU16>()).load(Ordering::Acquire)
        }
    }

    /// Takes buffer `bid` with `len` bytes received into it, a fresh page
    /// takes its place in the ring once [`publish`](Self::publish) is called.
    pub(super) fn take(&mut self, bid: u16, len: usize) -> BytesMut {
        let fresh = BytesMut::with_page_size(self.size);
        let mut buf = mem::replace(&mut self.bufs[usize::from(bid)], fresh);
        // SAFETY: the kernel received `len` bytes into the buffer
        unsafe { buf.advance_mut(len) };
        self.push(bid);
        buf
    }

    /// Takes buffer `bid` from a retiring ring without replenishing its slot.
    fn take_retiring(&mut self, bid: u16, len: usize) -> BytesMut {
        let mut buf = mem::take(&mut self.bufs[usize::from(bid)]);
        // SAFETY: the kernel received `len` bytes into the buffer
        unsafe { buf.advance_mut(len) };
        buf
    }

    /// Returns unused buffer `bid` to the ring, it becomes visible to the
    /// kernel once [`publish`](Self::publish) is called.
    pub(super) fn recycle(&mut self, bid: u16) {
        self.push(bid);
    }

    /// Releases unused buffer `bid` from a retiring ring without replenishing.
    fn recycle_retiring(&mut self, bid: u16) {
        self.bufs[usize::from(bid)] = BytesMut::new();
    }

    /// Unregisters the ring, the kernel must not use it afterwards.
    pub(super) fn unregister(&mut self, api: &ReactorApi) -> io::Result<()> {
        if self.registered {
            api.unregister_buf_ring(self.bgid)?;
            self.registered = false;
            api.release_bgid(self.bgid);
        }
        Ok(())
    }

    /// Adds buffer `bid` to the ring, it becomes visible to the kernel once
    /// the tail is published.
    fn push(&mut self, bid: u16) {
        let buf = &mut self.bufs[usize::from(bid)];
        let chunk = buf.chunk_mut();
        let (addr, len) = (chunk.as_mut_ptr() as u64, chunk.len() as u32);

        // SAFETY: the index is masked to the ring size, the setters leave
        // the tail that overlays the first entry untouched
        let entry = unsafe { &mut *self.ring.as_ptr().add(usize::from(self.tail & self.mask)) };
        entry.set_addr(addr);
        entry.set_len(len);
        entry.set_bid(bid);
        self.tail = self.tail.wrapping_add(1);
    }

    /// Publishes pushed buffers to the kernel.
    pub(super) fn publish(&mut self) {
        if self.tail == self.published {
            return;
        }
        self.published = self.tail;
        // SAFETY: the tail is a properly aligned `u16` within the ring, the
        // kernel reads it with acquire ordering
        unsafe {
            let tail = BufRingEntry::tail(self.ring.as_ptr()).cast::<AtomicU16>();
            (*tail).store(self.tail, Ordering::Release);
        }
    }
}

impl Drop for BufRing {
    fn drop(&mut self) {
        if self.registered {
            // the kernel may still use the ring, leak it
            log::error!(
                "Provided buffer ring {} is dropped while registered",
                self.bgid
            );
            mem::forget(mem::take(&mut self.bufs));
        } else {
            // SAFETY: allocated with the same layout in `with_size`
            unsafe { alloc::dealloc(self.ring.as_ptr().cast(), self.layout) };
        }
    }
}

impl std::fmt::Debug for BufRing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufRing")
            .field("bgid", &self.bgid)
            .field("entries", &self.bufs.len())
            .field("size", &self.size)
            .finish()
    }
}

/// Adaptive set of provided buffer rings.
///
/// New receives always arm against `active`. When sustained `ENOBUFS` pressure
/// doubles the ring or sustained low utilization halves it, the replaced ring
/// moves to `retiring`, stops replenishing buffers, and is unregistered once
/// every armed receive referencing its `bgid` has completed or been canceled.
pub(super) struct BufRings {
    active: BufRing,
    retiring: Vec<BufRing>,
    min_entries: u16,
    max_entries: u16,
    shrink_enters: u64,
    shrink_window: Duration,
    /// Takes from `active` during the current completion chunk.
    chunk_takes: u32,
    /// Whether `active` saw `ENOBUFS` during the current completion chunk.
    chunk_enobufs: bool,
    /// Last `ReactorApi::enter_gen` observed in `tick`.
    last_enter: Option<u64>,
    /// Last `ReactorApi::saturated_enter_gen` observed in `tick`.
    last_saturated: u64,
    /// Accumulated takes from `active` in `last_enter`.
    enter_takes: u32,
    /// Whether `active` saw `ENOBUFS` in `last_enter`.
    enter_enobufs: bool,
    /// Enters with `ENOBUFS` on `active` since the last clean reset or resize.
    enobufs_enters: u32,
    /// Consecutive clean enters since the last `ENOBUFS` on `active`.
    clean_enters: u32,
    /// Peak `enter_takes` seen in the current low-utilization shrink window.
    window_peak: u32,
    /// Total takes from `active` in the current low-utilization shrink window.
    window_takes: u64,
    /// Completed enters in the current low-utilization shrink window.
    window_enters: u64,
    /// Next `window_enters` value at which `Instant::now()` is checked.
    next_shrink_check: u64,
    /// Start time of the current low-utilization shrink window.
    window_start: Option<Instant>,
}

impl BufRings {
    /// Registers an initial provided buffer ring with default adaptive bounds.
    pub(super) fn new(api: &ReactorApi) -> Option<Self> {
        Self::with_config(
            api,
            INITIAL_ENTRIES,
            MAX_ENTRIES,
            PAGE_SIZE,
            SHRINK_ENTERS,
            SHRINK_WINDOW,
        )
    }

    pub(super) fn with_config(
        api: &ReactorApi,
        min_entries: u16,
        max_entries: u16,
        size: BytePageSize,
        shrink_enters: u64,
        shrink_window: Duration,
    ) -> Option<Self> {
        debug_assert!(min_entries.is_power_of_two());
        debug_assert!(max_entries.is_power_of_two());
        debug_assert!(min_entries <= max_entries);

        let active = BufRing::with_size(api, min_entries, size)?;
        Some(BufRings {
            active,
            retiring: Vec::new(),
            min_entries,
            max_entries,
            shrink_enters: shrink_enters.max(1),
            shrink_window,
            chunk_takes: 0,
            chunk_enobufs: false,
            last_enter: None,
            last_saturated: api.saturated_enter_gen(),
            enter_takes: 0,
            enter_enobufs: false,
            enobufs_enters: 0,
            clean_enters: 0,
            window_peak: 0,
            window_takes: 0,
            window_enters: 0,
            next_shrink_check: shrink_enters.max(1),
            window_start: None,
        })
    }

    /// Arms a receive against the active ring and returns its `(bgid, buf_len)`.
    pub(super) fn arm(&mut self) -> (u16, u32) {
        self.active.armed += 1;
        (self.active.bgid(), self.active.buf_len())
    }

    /// Disarms a completed or canceled receive referencing `bgid`.
    pub(super) fn disarm(&mut self, bgid: u16) {
        if bgid == self.active.bgid {
            debug_assert!(self.active.armed > 0);
            self.active.armed = self.active.armed.saturating_sub(1);
            return;
        }
        if let Some(ring) = self.retiring.iter_mut().find(|r| r.bgid == bgid) {
            debug_assert!(ring.armed > 0);
            ring.armed = ring.armed.saturating_sub(1);
        } else {
            debug_assert!(false, "disarm called for unknown buffer group id {bgid}");
        }
    }

    /// Takes buffer `bid` with `len` bytes from ring `group`.
    ///
    /// Active ring slots are replenished and published on the next `tick`.
    /// Retiring ring slots are moved out without replenishment so the ring
    /// drains to zero held pages.
    pub(super) fn take(&mut self, group: u16, bid: u16, len: usize) -> BytesMut {
        if group == self.active.bgid {
            self.chunk_takes = self.chunk_takes.saturating_add(1);
            return self.active.take(bid, len);
        }
        if let Some(ring) = self.retiring.iter_mut().find(|r| r.bgid == group) {
            return ring.take_retiring(bid, len);
        }
        debug_assert!(false, "take called for unknown buffer group id {group}");
        BytesMut::new()
    }

    /// Returns unused buffer `bid` to ring `group` (or drops it if retiring).
    pub(super) fn recycle(&mut self, group: u16, bid: u16) {
        if group == self.active.bgid {
            self.active.recycle(bid);
            return;
        }
        if let Some(ring) = self.retiring.iter_mut().find(|r| r.bgid == group) {
            ring.recycle_retiring(bid);
        } else {
            debug_assert!(false, "recycle called for unknown buffer group id {group}");
        }
    }

    /// Records `ENOBUFS` on ring `bgid`.
    ///
    /// Returns `true` when `bgid` is the active ring (caller should fall back
    /// to a direct receive) and `false` when `bgid` is retiring (caller should
    /// re-arm on the active ring without setting `RD_DIRECT`).
    pub(super) fn note_enobufs(&mut self, bgid: u16) -> bool {
        if bgid == self.active.bgid {
            self.chunk_enobufs = true;
            true
        } else {
            false
        }
    }

    /// Publishes replenished active buffers, unregisters drained retiring rings,
    /// and updates adaptive grow/shrink state.
    pub(super) fn tick(&mut self, api: &ReactorApi) {
        self.active.publish();
        self.retire_drained(api);

        let taken = mem::take(&mut self.chunk_takes);
        let enobufs = mem::take(&mut self.chunk_enobufs);
        let enter = api.enter_gen();
        let saturated = api.saturated_enter_gen();

        let mut swapped = false;
        if self.last_enter != Some(enter) {
            let was_saturated = saturated != self.last_saturated;
            self.last_saturated = saturated;
            if self.last_enter.is_some() {
                if was_saturated {
                    // Partial flush while CQ was non-empty: incomplete take
                    // counts must never look like low utilization.
                    self.reset_shrink_window();
                }
                swapped = self.finish_enter(api, !enobufs && !was_saturated);
            }
            self.last_enter = Some(enter);
            self.enter_takes = 0;
            self.enter_enobufs = false;
        }

        if !swapped {
            self.enter_takes = self.enter_takes.saturating_add(taken);
        }
        if enobufs && !self.enter_enobufs {
            self.enter_enobufs = true;
            self.enobufs_enters = self.enobufs_enters.saturating_add(1);
            self.clean_enters = 0;
            self.reset_shrink_window();
            if self.enobufs_enters >= GROW_ENTERS {
                self.try_grow(api);
            }
        }
    }

    /// Unregisters the active ring and every retiring ring.
    pub(super) fn unregister(&mut self, api: &ReactorApi) -> io::Result<()> {
        let mut first_err = self.active.unregister(api).err();
        for ring in &mut self.retiring {
            if let Err(e) = ring.unregister(api)
                && first_err.is_none()
            {
                first_err = Some(e);
            }
        }
        self.retiring.retain(|r| r.registered);
        first_err.map_or(Ok(()), Err)
    }

    fn finish_enter(&mut self, api: &ReactorApi, allow_shrink: bool) -> bool {
        if !self.enter_enobufs {
            self.clean_enters = self.clean_enters.saturating_add(1);
            if self.clean_enters >= ENOBUFS_RESET_ENTERS {
                self.enobufs_enters = 0;
            }
        }

        let entries = self.active.entries();
        if !allow_shrink
            || self.enter_enobufs
            || entries <= self.min_entries
            || !self.retiring.is_empty()
        {
            return false;
        }

        self.window_peak = self.window_peak.max(self.enter_takes);
        self.window_takes = self
            .window_takes
            .saturating_add(u64::from(self.enter_takes));
        self.window_enters = self.window_enters.saturating_add(1);

        // Keep at least a 4x margin so shrinking by half still leaves 2x headroom.
        if self.window_peak > u32::from(entries) / 4 {
            self.reset_shrink_window();
            return false;
        }

        let start = *self.window_start.get_or_insert_with(Instant::now);

        if self.active.armed == 0 {
            if start.elapsed() >= self.shrink_window {
                return self.swap_ring(api, self.min_entries);
            }
            return false;
        }

        if self.window_enters >= self.next_shrink_check && self.window_takes >= u64::from(entries) {
            if start.elapsed() >= self.shrink_window {
                let next = (entries / 2).max(self.min_entries);
                return self.swap_ring(api, next);
            }
            self.next_shrink_check = self.window_enters.saturating_add(self.shrink_enters);
        }

        false
    }

    fn try_grow(&mut self, api: &ReactorApi) {
        let entries = self.active.entries();
        if entries >= self.max_entries {
            return;
        }
        let next = entries.saturating_mul(2).min(self.max_entries);
        self.swap_ring(api, next);
    }

    fn swap_ring(&mut self, api: &ReactorApi, next_entries: u16) -> bool {
        let Some(next) = BufRing::with_size(api, next_entries, self.active.size) else {
            return false;
        };
        log::debug!(
            "Resized io-uring provided buffer ring: {} -> {} entries (bgid {} -> {})",
            self.active.entries(),
            next.entries(),
            self.active.bgid,
            next.bgid,
        );
        let mut old = mem::replace(&mut self.active, next);
        if old.armed == 0 {
            if let Err(e) = old.unregister(api) {
                log::error!(
                    "Cannot unregister replaced provided buffer ring {}: {e:?}",
                    old.bgid
                );
            }
        } else {
            self.retiring.push(old);
        }
        self.enobufs_enters = 0;
        self.clean_enters = 0;
        self.reset_shrink_window();
        true
    }

    fn retire_drained(&mut self, api: &ReactorApi) {
        let mut i = 0;
        while i < self.retiring.len() {
            if self.retiring[i].armed == 0 {
                let mut ring = self.retiring.swap_remove(i);
                if let Err(e) = ring.unregister(api) {
                    log::error!(
                        "Cannot unregister retiring provided buffer ring {}: {e:?}",
                        ring.bgid
                    );
                }
            } else {
                i += 1;
            }
        }
    }

    fn reset_shrink_window(&mut self) {
        self.window_peak = 0;
        self.window_takes = 0;
        self.window_enters = 0;
        self.next_shrink_check = self.shrink_enters;
        self.window_start = None;
    }

    #[cfg(test)]
    pub(super) fn bgid(&self) -> u16 {
        self.active.bgid()
    }

    #[cfg(test)]
    pub(super) fn buf_len(&self) -> u32 {
        self.active.buf_len()
    }

    #[cfg(test)]
    pub(super) fn entries(&self) -> usize {
        usize::from(self.active.entries())
    }

    #[cfg(test)]
    pub(super) fn kernel_tail(&self) -> u16 {
        self.active.kernel_tail()
    }

    #[cfg(test)]
    pub(super) fn retiring_count(&self) -> usize {
        self.retiring.len()
    }

    #[cfg(test)]
    pub(super) fn active_armed(&self) -> usize {
        self.active.armed
    }
}

impl std::fmt::Debug for BufRings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BufRings")
            .field("active", &self.active)
            .field("retiring", &self.retiring.len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::super::reactor::{Handler, Reactor};
    use super::*;

    struct Noop;

    impl Handler for Noop {
        fn completed(&mut self, _: usize, _: u32, _: io::Result<usize>) {}
        fn canceled(&mut self, _: usize) {}
        fn tick(&mut self) {}
        fn cleanup(&mut self) {}
    }

    /// STATEMENT: Debug output shows the buffer group id, the number of buffers and
    /// their page size.
    ///
    /// HOW:
    /// - Register a ring of four pages, skip if provided buffer rings are not
    ///   supported.
    /// - Format it and check the fields, then unregister it.
    #[test]
    fn debug_output() {
        let Ok(reactor) = Reactor::new(4) else {
            return;
        };
        reactor.register(|api| {
            if let Some(mut ring) = BufRing::with_size(&api, 4, BytePageSize::Size4) {
                assert_eq!(
                    format!("{ring:?}"),
                    format!(
                        "BufRing {{ bgid: {}, entries: 4, size: {:?} }}",
                        ring.bgid(),
                        BytePageSize::Size4
                    )
                );
                ring.unregister(&api).unwrap();
            }
            Box::new(Noop)
        });
    }

    /// STATEMENT: `take` and `recycle` push replenished buffers without advancing the
    /// kernel-visible tail until `publish` is called.
    ///
    /// HOW:
    /// - Register a ring of four pages, skip if provided buffer rings are not supported.
    /// - Read `BufRingEntry::tail` and check it starts at `4`.
    /// - Call `take` on buffer `0` and `recycle` on buffer `1`, then check the tail is
    ///   still `4`.
    /// - Call `publish` and check the tail advances to `6`, and a second `publish` leaves
    ///   it unchanged.
    #[test]
    fn publish_batches_replenished_buffers() {
        let Ok(reactor) = Reactor::new(4) else {
            return;
        };
        reactor.register(|api| {
            if let Some(mut ring) = BufRing::with_size(&api, 4, BytePageSize::Size4) {
                assert_eq!(ring.kernel_tail(), 4);
                assert_eq!(ring.published, 4);

                let buf = ring.take(0, 10);
                assert_eq!(buf.len(), 10);
                ring.recycle(1);
                assert_eq!(ring.kernel_tail(), 4);

                ring.publish();
                assert_eq!(ring.kernel_tail(), 6);
                assert_eq!(ring.published, 6);

                ring.publish();
                assert_eq!(ring.kernel_tail(), 6);

                ring.unregister(&api).unwrap();
            }
            Box::new(Noop)
        });
    }

    /// STATEMENT: Internal provided buffer ring ids avoid the low handler-id range and
    /// are recycled once a ring is unregistered.
    ///
    /// HOW:
    /// - Register two rings on the same reactor, skip if provided buffer rings are not
    ///   supported.
    /// - Check both `bgid` values are `>= 0x8000`, distinct from `api.id()`, and
    ///   distinct from each other.
    /// - Unregister the first ring, register a third ring, and check it reuses the
    ///   first ring's `bgid`.
    #[test]
    fn bgid_allocator_avoids_handler_ids_and_recycles() {
        let Ok(reactor) = Reactor::new(4) else {
            return;
        };
        reactor.register(|api| {
            if let Some(mut first) = BufRing::with_size(&api, 4, BytePageSize::Size4) {
                let mut second = BufRing::with_size(&api, 4, BytePageSize::Size4).unwrap();
                let bgid1 = first.bgid();
                let bgid2 = second.bgid();
                assert!(bgid1 >= 0x8000);
                assert!(bgid2 >= 0x8000);
                assert_ne!(bgid1, api.id());
                assert_ne!(bgid2, api.id());
                assert_ne!(bgid1, bgid2);

                first.unregister(&api).unwrap();
                let mut third = BufRing::with_size(&api, 4, BytePageSize::Size4).unwrap();
                assert_eq!(third.bgid(), bgid1);

                second.unregister(&api).unwrap();
                third.unregister(&api).unwrap();
            }
            Box::new(Noop)
        });
    }

    /// STATEMENT: `BufRings` doubles only after `ENOBUFS` on `GROW_ENTERS` enters,
    /// clears prior pressure after `ENOBUFS_RESET_ENTERS` clean enters, and ignores
    /// `ENOBUFS` on retiring rings.
    ///
    /// HOW:
    /// - Create `BufRings` with bounds `4..=16`, skip if provided buffer rings are not
    ///   supported.
    /// - Arm an operation on the initial ring, record `ENOBUFS` on one enter and tick,
    ///   checking `entries` stays `4`.
    /// - Advance `ENOBUFS_RESET_ENTERS` clean enters, then record one `ENOBUFS` enter
    ///   and check `entries` still stays `4` (prior pressure was cleared).
    /// - Record a second `ENOBUFS` enter and check `entries` doubles to `8`, `bgid`
    ///   changes, and `retiring_count` is `1`.
    /// - Check `note_enobufs` on the retiring `bgid` returns `false` and does not
    ///   trigger further growth.
    #[test]
    fn adaptive_grow_hysteresis_and_reset() {
        let Ok(reactor) = Reactor::new(4) else {
            return;
        };
        reactor.register(|api| {
            if let Some(mut bufs) =
                BufRings::with_config(&api, 4, 16, BytePageSize::Size4, 4, Duration::ZERO)
            {
                let (bgid0, _) = bufs.arm();
                api.bump_enter_gen();
                assert!(bufs.note_enobufs(bgid0));
                bufs.tick(&api);
                assert_eq!(bufs.entries(), 4);

                for _ in 0..=ENOBUFS_RESET_ENTERS {
                    api.bump_enter_gen();
                    bufs.tick(&api);
                }
                assert_eq!(bufs.entries(), 4);

                api.bump_enter_gen();
                assert!(bufs.note_enobufs(bgid0));
                bufs.tick(&api);
                assert_eq!(bufs.entries(), 4);

                api.bump_enter_gen();
                assert!(bufs.note_enobufs(bgid0));
                bufs.tick(&api);
                assert_eq!(bufs.entries(), 8);
                assert_ne!(bufs.bgid(), bgid0);
                assert_eq!(bufs.retiring_count(), 1);

                for _ in 0..3 {
                    api.bump_enter_gen();
                    assert!(!bufs.note_enobufs(bgid0));
                    bufs.tick(&api);
                }
                assert_eq!(bufs.entries(), 8);

                bufs.unregister(&api).unwrap();
            }
            Box::new(Noop)
        });
    }

    /// STATEMENT: A retiring ring serves or drops buffers without advancing its kernel
    /// tail and unregisters itself (recycling its `bgid`) on `tick` once its armed
    /// count reaches zero.
    ///
    /// HOW:
    /// - Create `BufRings` (`4..=16`), arm two operations on `bgid0`, and trigger
    ///   growth to `8` (`bgid1`).
    /// - Take buffer `0` and recycle buffer `1` from `bgid0`, checking its kernel tail
    ///   does not advance and its slots drop to zero capacity.
    /// - Disarm one operation and tick, checking `retiring_count` stays `1`.
    /// - Disarm the second operation and tick, checking `retiring_count` drops to `0`
    ///   and a subsequent grow to `16` reuses `bgid0`.
    #[test]
    fn retiring_ring_drains_without_replenish_and_unregisters_at_zero_armed() {
        let Ok(reactor) = Reactor::new(4) else {
            return;
        };
        reactor.register(|api| {
            if let Some(mut bufs) =
                BufRings::with_config(&api, 4, 16, BytePageSize::Size4, 4, Duration::ZERO)
            {
                let (bgid0, _) = bufs.arm();
                let (bgid0_b, _) = bufs.arm();
                assert_eq!(bgid0, bgid0_b);

                for _ in 0..GROW_ENTERS {
                    api.bump_enter_gen();
                    assert!(bufs.note_enobufs(bgid0));
                    bufs.tick(&api);
                }
                assert_eq!(bufs.entries(), 8);
                assert_eq!(bufs.retiring_count(), 1);

                let retiring_tail = bufs.retiring[0].kernel_tail();
                let buf = bufs.take(bgid0, 0, 12);
                assert_eq!(buf.len(), 12);
                bufs.recycle(bgid0, 1);
                bufs.tick(&api);
                assert_eq!(bufs.retiring[0].kernel_tail(), retiring_tail);
                let empty_cap = BytesMut::new().capacity();
                assert_eq!(bufs.retiring[0].bufs[0].capacity(), empty_cap);
                assert_eq!(bufs.retiring[0].bufs[1].capacity(), empty_cap);

                bufs.disarm(bgid0);
                bufs.tick(&api);
                assert_eq!(bufs.retiring_count(), 1);

                bufs.disarm(bgid0);
                bufs.tick(&api);
                assert_eq!(bufs.retiring_count(), 0);

                let bgid1 = bufs.bgid();
                for _ in 0..GROW_ENTERS {
                    api.bump_enter_gen();
                    assert!(bufs.note_enobufs(bgid1));
                    bufs.tick(&api);
                }
                assert_eq!(bufs.entries(), 16);
                assert_eq!(bufs.bgid(), bgid0);

                bufs.unregister(&api).unwrap();
            }
            Box::new(Noop)
        });
    }

    /// STATEMENT: `BufRings` halves an oversized ring after sustained low peak
    /// utilization (`<= entries / 4`), resets the shrink window whenever a single enter
    /// exceeds `entries / 4`, honors `shrink_window` before shrinking, and shrinks
    /// directly to `min_entries` with immediate unregister when idle (`armed == 0`).
    ///
    /// HOW:
    /// - Create `BufRings` (`4..=16`, `shrink_enters = 4`, `shrink_window = 0`) and
    ///   grow it to `16` with one armed op on the active ring and zero retiring rings.
    /// - Run 3 enters of 4 takes, 1 enter of 5 takes (`> 16 / 4`), and 3 more enters of
    ///   4 takes, checking `entries` stays `16` because the 5-take enter reset the
    ///   window.
    /// - Complete one more enter of 4 takes (`window_enters = 4`, `window_takes = 16`,
    ///   `window_peak = 4`) and advance to the next enter, checking `entries` halves to
    ///   `8` with `retiring_count == 1`.
    /// - Drain the retiring ring and disarm the active ring (`active_armed == 0`); set
    ///   a non-elapsed `shrink_window` (60 s) and advance an enter to confirm it does
    ///   not shrink early, then restore `Duration::ZERO` and advance an enter to confirm
    ///   it shrinks directly to `4` with `retiring_count == 0`.
    #[test]
    fn adaptive_shrink_respects_headroom_and_handles_active_and_idle() {
        let Ok(reactor) = Reactor::new(4) else {
            return;
        };
        reactor.register(|api| {
            if let Some(mut bufs) =
                BufRings::with_config(&api, 4, 16, BytePageSize::Size4, 4, Duration::ZERO)
            {
                // Grow 4 -> 8 -> 16 with zero armed ops so old rings unregister at once.
                for target in [8, 16] {
                    let bgid = bufs.bgid();
                    for _ in 0..GROW_ENTERS {
                        api.bump_enter_gen();
                        assert!(bufs.note_enobufs(bgid));
                        bufs.tick(&api);
                    }
                    assert_eq!(bufs.entries(), target);
                    assert_eq!(bufs.retiring_count(), 0);
                }

                let (bgid16, _) = bufs.arm();
                let take_enter = |bufs: &mut BufRings, n: u16| {
                    api.bump_enter_gen();
                    for bid in 0..n {
                        let _ = bufs.take(bgid16, bid, 1);
                    }
                    bufs.tick(&api);
                };

                // 3 enters of 4 takes, then 1 enter of 5 (> 16/4) resets the window.
                for _ in 0..3 {
                    take_enter(&mut bufs, 4);
                }
                take_enter(&mut bufs, 5);
                for _ in 0..3 {
                    take_enter(&mut bufs, 4);
                }
                assert_eq!(bufs.entries(), 16);

                // 4th clean enter after reset finishes on the following enter's tick.
                take_enter(&mut bufs, 4);
                assert_eq!(bufs.entries(), 16);
                api.bump_enter_gen();
                bufs.tick(&api);
                assert_eq!(bufs.entries(), 8);
                assert_eq!(bufs.retiring_count(), 1);

                // Drain retiring 16-entry ring; active 8-entry ring has armed == 0.
                bufs.disarm(bgid16);
                bufs.tick(&api);
                assert_eq!(bufs.retiring_count(), 0);
                assert_eq!(bufs.active_armed(), 0);

                // Non-elapsed shrink_window prevents shrinking even while idle.
                bufs.shrink_window = Duration::from_secs(60);
                api.bump_enter_gen();
                bufs.tick(&api);
                assert_eq!(bufs.entries(), 8);

                // Once the window has elapsed, idle shrinks directly to min (4).
                bufs.shrink_window = Duration::ZERO;
                api.bump_enter_gen();
                bufs.tick(&api);
                assert_eq!(bufs.entries(), 4);
                assert_eq!(bufs.retiring_count(), 0);

                bufs.unregister(&api).unwrap();
            }
            Box::new(Noop)
        });
    }

    /// STATEMENT: Saturated (non-empty-CQ) enters still advance `enter_gen` so
    /// `ENOBUFS` pressure doubles the ring, while resetting and blocking the shrink
    /// window so partial take counts never shrink a saturated ring — even if a
    /// saturated enter occurs without an intervening `tick`.
    ///
    /// HOW:
    /// - Create `BufRings` (`4..=16`, `shrink_enters = 4`, `shrink_window = 0`).
    /// - Trigger `ENOBUFS` across saturated enters (`bump_saturated_enter_gen`) and
    ///   check the ring grows `4 -> 8 -> 16`.
    /// - Arm an operation on the 16-entry ring and run 20 consecutive saturated enters
    ///   with 2 takes each (`<= 16 / 4`), checking `entries` stays `16`.
    /// - Run 3 drained low-utilization enters of 4 takes, then simulate a saturated
    ///   enter followed by a drained enter (4 takes) without ticking in between, then
    ///   2 more drained enters of 4 takes; check `entries` stays `16` because the
    ///   skipped saturated enter reset the shrink window.
    /// - Complete a 4th drained enter of 4 takes and advance once more, checking
    ///   `entries` shrinks to `8`.
    #[test]
    fn saturated_enters_allow_grow_and_block_shrink() {
        let Ok(reactor) = Reactor::new(4) else {
            return;
        };
        reactor.register(|api| {
            if let Some(mut bufs) =
                BufRings::with_config(&api, 4, 16, BytePageSize::Size4, 4, Duration::ZERO)
            {
                // Saturated enters with ENOBUFS grow 4 -> 8 -> 16.
                for target in [8, 16] {
                    let bgid = bufs.bgid();
                    for _ in 0..GROW_ENTERS {
                        api.bump_saturated_enter_gen();
                        assert!(bufs.note_enobufs(bgid));
                        bufs.tick(&api);
                    }
                    assert_eq!(bufs.entries(), target);
                }

                let (bgid16, _) = bufs.arm();

                // Sustained saturated enters with partial takes never trigger shrink.
                for _ in 0..20 {
                    api.bump_saturated_enter_gen();
                    for bid in 0..2u16 {
                        let _ = bufs.take(bgid16, bid, 1);
                    }
                    bufs.tick(&api);
                }
                assert_eq!(bufs.entries(), 16);

                let take_drained = |bufs: &mut BufRings, n: u16| {
                    api.bump_enter_gen();
                    for bid in 0..n {
                        let _ = bufs.take(bgid16, bid, 1);
                    }
                    bufs.tick(&api);
                };

                // 3 drained low-utilization enters, then a saturated enter + drained
                // enter with no tick in between must still reset the shrink window.
                for _ in 0..3 {
                    take_drained(&mut bufs, 4);
                }
                api.bump_saturated_enter_gen();
                api.bump_enter_gen();
                for bid in 0..4u16 {
                    let _ = bufs.take(bgid16, bid, 1);
                }
                bufs.tick(&api);

                // 2 more drained enters (3 total since reset): still 16.
                for _ in 0..2 {
                    take_drained(&mut bufs, 4);
                }
                assert_eq!(bufs.entries(), 16);

                // 4th drained enter after reset finishes on the next enter's tick.
                take_drained(&mut bufs, 4);
                assert_eq!(bufs.entries(), 16);
                api.bump_enter_gen();
                bufs.tick(&api);
                assert_eq!(bufs.entries(), 8);

                bufs.unregister(&api).unwrap();
            }
            Box::new(Noop)
        });
    }
}
