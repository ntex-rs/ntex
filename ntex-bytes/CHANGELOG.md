# Changes

## [1.18.2] - 2027-01-01

* `BytePages::advance_to()`, `take()` and `move_to()` release the current page once all
  data is consumed.

## [1.18.1] - 2026-12-19

* `io::Write::write_vectored` for `BytePages`, `PageWriter`, `BytesMut` and
  `SpareWriter` writes all slices instead of only the first non-empty one

## [1.18.0] - 2026-12-18

* Add `BytePages::writer()` and `PageWriter` for amortized writes into the
  current page's spare capacity, including `PageWriter::put_separated` for
  delimited lines

## [1.17.0] - 2026-12-15

* The buffer capacity on 32-bit targets is limited to `isize::MAX` minus the
  header size, so growing a large buffer no longer picks a capacity that
  cannot be allocated, and a larger request panics with the capacity limit
  message instead of a `LayoutError`

* `BytePages` panics when its total length overflows `usize`, which shared
  pages can reach on 32-bit targets, instead of wrapping the length around in
  release builds

* `BufMut::advance_mut` on `BytesMut` panics when the count exceeds the spare
  capacity, a count large enough to overflow the length no longer wraps it
  around in release builds and shrinks the buffer

* Allocating a buffer and `BytesMut::resize` write the new bytes through a
  raw pointer instead of creating a `&mut [u8]` that covers uninitialized
  memory, which is undefined behavior

* `BytesMut` and `Bytes` collected from an iterator allocate for the lower
  bound of its size hint instead of the upper bound, an iterator such as
  `filter` over a large range no longer panics or allocates for items it
  does not yield

* Sharing a buffer aborts once its reference count exceeds `i32::MAX`, like
  `Arc`, instead of when the count wraps around past `u32::MAX`; a concurrent
  clone could reuse the wrapped count before the abort and free a buffer that
  is still referenced

## [1.16.4] - 2026-12-07

* `BytePages::try_get_current_from` reclaims the consumed prefix of an empty,
  uniquely owned page so the destination can write to the whole page

## [1.16.3] - 2026-11-30

* `BytesMut` extends from an iterator without a capacity check per byte, so
  bytes from a slice iterator are copied in bulk instead of one `put_u8` call
  per byte

## [1.16.2] - 2026-11-24

* Copying slices into the current page checks the spare capacity once instead
  of once per slice and per copy, so the copy is small enough to inline

* Releasing the last reference of a page uses an `Acquire` load instead of a
  relaxed load and an `Acquire` fence

* `ByteString` conversions check text shorter than 64 bytes with an ASCII scan
  first, `simdutf8` validates such input with the slower `core::str::from_utf8`

## [1.16.1] - 2026-11-22

* Copy short slices in `BytePages::put_slices()`, `BytePages::put_slice()` and
  `BytesMut::put_slice()` with fixed-size moves instead of `memcpy` calls

* `BytePages::put_slices()` inlines into callers: the multi-page path is moved
  out of line, so writes that fit the current page no longer call a function

* Add `SpareWriter::reserve()`, `SpareWriter::spare_capacity_mut()` and
  `SpareWriter::advance()` for serializers that write into uninitialized
  spare capacity directly

* `BytesMut::reserve()` grows the buffer to at least twice its capacity instead
  of twice its length, and to at least 8 bytes, the same policy as `Vec<u8>`

## [1.16.0] - 2026-11-19

* Add `BytesMut::spare_writer()`, which returns a `SpareWriter` that appends
  bytes to the spare capacity without initializing it first

## [1.15.4] - 2026-11-16

* Add `BytePages::put_slices()`, which appends several slices with a single
  capacity check when they fit into the current page

* Fix `BytePages::move_to` overwriting data still shared by a clone or `copy_to`
  when the current page is copied into the destination

## [1.15.3] - 2026-11-15

* Releasing the last reference of a page skips the atomic decrement

* The per-thread page cache is stored inline in the thread-local instead of
  a box taken out and put back on every access

## [1.15.2] - 2026-11-12

* `BytePages::move_to()` copies less than 4 KiB of data from a current page
  of 8 KiB or more (or an unsized buffer with at least 8 KiB capacity) into
  the spare capacity of the destination current page instead of moving a
  mostly empty page; it never allocates

* `BytePages::default()` uses 8 KiB pages

## [1.15.1] - 2026-11-11

* `BytePages` copies a slice that fits into the current page in place

* Inline `Bytes` copies (up to 23 bytes, e.g. from `split_to()`) are built
  with fixed-size loads instead of a `memmove` call on 64-bit little-endian
  targets

## [1.15.0] - 2026-11-09

* `BytesMut::with_page_size()`, `with_page_size_in()` and new `BytePages` pages
  take a cached page of the next smaller size if the page cache has none of
  the requested size; buffer growth still uses pages of the exact size

* Add `PageCacheStats::fallbacks`, a fallback is counted as a miss of the
  requested size and a hit of the smaller size

* Remove the unsound `AsMut<[MaybeUninit<u8>]>` impl for `UninitSlice`, safe
  code could write uninitialized bytes into initialized memory. Use the
  `unsafe` `UninitSlice::as_uninit_slice_mut()` instead

## [1.14.0] - 2026-10-21

* Add `tracker` feature for per-allocation memory attribution: `BytesTracker`, `BytesTrackerSnapshot`, `BytesMut::with_page_size_in()`, `BytesMut::set_tracker()` and `BytesMut::tracker()`. An attributed allocation stays charged until its last `Bytes`/`BytesMut` handle is dropped, on any thread; `set_tracker()` moves the charge, also for shared buffers; cached pages and copies made by `Bytes::trimdown()` are not charged. The feature grows the buffer header from 16 to 32 bytes (20 on 32-bit targets)

* Fix out-of-bounds write in `BytePages::put_u8()` and `put_i8()` after `advance_mut()` filled the current page

* Fix wrong buffer header for views 1 GiB or more into a shared buffer on 32-bit targets

* Release cached pages above the new limit in `set_page_cache_size()` and `set_pages_cache()`

* Copy only the requested range in `Bytes::slice()` of external storage

* Remove `Buf` for `&str`, it panicked on reads that end inside a multi-byte char, use `str::as_bytes()`

* Fix `Buf::advance(0)` panic for `io::Cursor` positioned past the end, check bounds without truncating the position on 32-bit targets

* Remove `overuse` feature

## [1.13.0] - 2026-10-17

* Add `PageCacheMetrics`, per-thread page cache statistics: hits, misses, pages returned
  to the cache, pages freed because the cache was full, cached pages and bytes per page size

## [1.12.0] (2026-10-12)

* Add `BytePages::iter()` and `BytePages::advance_to()`

* `BytePages::move_to()` moves pages as is, small pages are no longer merged into the current page

## [1.11.0] (2026-10-06)

* Add `BytePageSize::Size128` and `BytePageSize::Size256` page sizes, `BytePageSize` is
  `#[non_exhaustive]`

* Add `BytePageSize::for_capacity()`, `BytePageSize::next()` and `BytePageSize::prev()`

* Add `BytesMut::with_page_size()` and `BytesMut::page_size()`, a buffer with a page size returns
  to the page cache when the last reference is dropped

* A buffer with a page size grows into a page of the size that fits the new capacity, above the
  largest page size it becomes a regular buffer. Buffers without a page size grow as before

* The page cache limit depends on the page size, fewer pages are cached for larger sizes, add
  `set_page_cache_size()` to set the limit of a single page size, deprecate `set_pages_cache()`.
  More pages are cached for the 4 KiB to 16 KiB and 64 KiB page sizes, the read start, write and
  read max page sizes of ntex-io

* Remove `BytesMut::reserve_capacity()`, use `BytesMut::reserve_exact()`

* `BytesMut::reserve_exact()` allocates exactly the new capacity plus the buffer header, a buffer
  with a page size is not rounded up to a page

* Add `BytePageSize::low()`, 2/32 of the page size

* Add `BytesMut::reserve_more()`, if less than `BytePageSize::low()` remains, it compacts a buffer
  that has room for half a page after its data, otherwise it grows the buffer to the next page size,
  or by its capacity but at most 64 KiB

## [1.10.0] (2026-10-01)

* Remove deprecated `BufMut::writer()` and `buf::Writer`, `BytesMut` and `BytePages`
  implement `io::Write`

* `BytePages::append()` copies only data of up to 4 KiB, larger data is added as a page without
  copying, and the spare capacity of the current page stays available for later writes

* `BytePages::take()` and `BytePages::num_pages()` skip an empty current page, it keeps its
  spare capacity

* Add `BytesMut::reserve_exact()`, it reclaims or reallocates like `reserve()` but grows
  to exactly the requested capacity

* Fix reversed result of `PartialOrd<Bytes>` for slices, arrays, `str`, `Vec<u8>`
  and `String`

* Generate the shared `Bytes`/`BytesMut` trait impls and the `BufMut::put_*`
  integer methods with macros

* Reduce and narrow `unsafe` blocks in the buffer copy and storage code

* `BytePage` implements `PartialEq` against `[u8]`, `[u8; N]`, `str`, `Vec<u8>`
  and `String`, in both directions

* Add `BytesMut::is_unique()`

* Mark `StorageExt` as an `unsafe` trait, `Bytes` trusts the pointers and lengths
  returned by its vtable

* `Bytes::slice_checked()` returns `None` instead of overflowing for bounds
  at `usize::MAX`

* `BytePages::new()` and `BytePages::set_page_size()` panic on
  `BytePageSize::Unset`, instead of panicking on the first write and disabling
  the page cache of the thread

* Add the `unsafe` `UninitSlice::as_uninit_slice_mut()` and deprecate
  `AsMut<[MaybeUninit<u8>]>` for `UninitSlice`, which is unsound as safe code
  could write uninitialized bytes into initialized memory

* `BufMut::advance_mut()` for `Vec<u8>` panics when advancing past the capacity,
  instead of exposing uninitialized memory

* `BufMut::put()` for `BytesMut` grows the buffer instead of panicking when
  the source is larger than the spare capacity

* The page cache keeps at most 16 pages per page size by default, down from
  128, use `set_pages_cache()` to change it

* Sized pages allocate exactly their category size (4 KiB, 8 KiB, ...), the
  page header is taken from the data capacity, so pages fit allocator size
  classes. `BytePageSize::capacity()` reports the data capacity

* Cached `BytePages` shrink their page list on drop, a large `BytePages` no
  longer keeps its page list allocation in the thread-local cache

* `BufMut` for `BytePages` treats the pages as growable: `remaining_mut()`
  reports `usize::MAX - len`, `chunk_mut()` starts a new page when the current
  one is full, `put()` copies across pages instead of panicking, and
  `advance_mut(0)` no longer panics without a current page

* `BytesMut` grows to at least twice its length when it reallocates, appending
  in small steps no longer reallocates and copies the buffer on every write

* `BytesMut::from(BytePages)` and `Bytes::from(BytePages)` take a single page
  without copying

* `BytePages::copy_to()` and `BytePages::clone()` share the current page instead
  of copying it

* `BytePages::split_to()` and `split_into()` keep the current page writable when
  splitting inside it, the rest of the page is no longer wasted

* Growing a `BytesMut` that is the only handle to an unpooled buffer uses `realloc`
  instead of allocating and copying

* `BytePages::len()` and `is_empty()` are O(1), the length of the pages is
  tracked instead of summed on each call

* `BytesMut::from(Bytes)` reuses the buffer instead of copying when the `Bytes`
  is the only handle to it

* Fix `Bytes::trimdown()` and `ByteString::trimdown()` for views near the end of a shared allocation,
  such views retained the whole allocation

* Add `BytePage::info()` to report the kind of storage backing a page

* Add `BytePage::is_inline()` to report whether page data is stored inline

* Deprecate and hide `BytePages::with_bytes_mut()`, it is not panic safe

* Fix heap overflow in `BytesMut::reserve_capacity()` if capacity is less than length, it does nothing now

* Fix `Buf::get_int()` and `Buf::get_int_le()` sign extension for less than 8 bytes

* Fix missing synchronization when reusing a `BytePage` buffer released by another thread

* Fix storage kind detection on big-endian platforms

* Fix memory corruption with buffers of 4 GiB or more, capacity is limited to just under 4 GiB

* Fix process abort when buffers are released or allocated during thread-local destruction

* Fix `advance_to()` not panicking when advancing past the end of the buffer

* Fix `Bytes::truncate()` and `Bytes::trimdown()` panics, and a data race, for `Bytes` split from a `BytesMut`

* Fix `BytesMut::advance_to()` and `BytePage::advance_to()` truncating counts of 4 GiB or more

* Fix clones of `BytePage` sharing mutable state, a clone is now an immutable view

## [1.9.0] (2026-07-17)

* Mark `BytePage::as_ptr()` as `unsafe`, as it has additional requirements that make it unsafe

## [1.8.0] (2026-07-12)

* Introduce external storage for Bytes and ByteString

* Add support Arc<str> storage

## [1.7.2] (2026-06-12)

* Do not allocate default buffer for ButePages

* Log pages overuse

## [1.7.1] (2026-06-11)

* Deprecate `Writer`

## [1.7.0] (2026-06-03)

* Add From<ByteString> for Bytes impls

* Allow to set pages cache size

## [1.6.8] (2026-05-12)

* Add PagePages::clear() method

## [1.6.7] (2026-05-11)

* Handle buffer re-allocation in BytePages::with_bytes_mut()

## [1.6.6] (2026-05-06)

* Optimize BytePages::freeze()

## [1.6.5] (2026-05-06)

* Add BytePages::split_into() and BytePages::with_bytes_mut() methods

## [1.6.4] (2026-05-05)

* Add BytePages::copy_to() and BytePages::split_to() methods

* Add Clone impl for BytePage

* Add BytePage::split_to() method

## [1.6.3] (2026-05-05)

* Add helper methods for BytePages type

## [1.6.2] (2026-05-04)

* Add Vec<u8> support to BytePage

* Add helper BytePages::try_get_current_from()

## [1.6.0] (2026-05-02)

* Add new type BytesPages and BytePage

* Add io::Read impl for Bytes, BytesMut, BytePage

## [1.5.3] (2026-03-07)

* Update Buf impls for &[u8]

## [1.5.2] (2026-03-01)

* Add io::Write impl to BytesMut

## [1.5.1] (2026-03-01)

* fmt::Write impl does not fail

## [1.5.0] (2026-02-03)

* Add AsMut impl for UninitSlice

## [1.4.1] (2026-01-22)

* Allow only u32 ref counts

## [1.4.0] (2026-01-21)

* Add BytesMut::reserve_capacity() method

* Optimize metadata repr

## [1.3.0] (2026-01-17)

* Replace BytesMut with BytesVec

* Bytes size reduced to 24 bytes

## [1.2.0] (2026-01-04)

* Rename .split() to .take()

* Add .advance_to() method, same as Buf::advance()

* Add .take_bytes() method, same as .take().freeze()

* Add .split_to_bytes() method, same as .split_to(at).freeze()

## [1.1.0] (2025-12-27)

* Use alloc create for BytesVec

## [1.0.0] (2025-11-24)

* Drop memory pool support

## [0.1.31] (2025-11-15)

* Refactor code structure

## [0.1.30] (2025-06-26)

* Add helper PartialEq to ByteString

## [0.1.29] (2025-06-26)

* Add From<&ByteSting> for ByteString impl

## [0.1.28] (2025-04-28)

* Reclaim BytesVec on truncate

## [0.1.27] (2024-04-08)

* Move more code under mpool feature

## [0.1.26] (2024-04-04)

* Make memory pools optional

## [0.1.25] (2024-04-02)

* Fix pool waiters management

## [0.1.24] (2024-02-01)

* Add `checked` api

## [0.1.23] (2024-01-19)

* Revert changes to release shared_vec

## [0.1.22] (2024-01-16)

* Use const generics for helper traits (From, PartialEq, PartialOrd)

## [0.1.21] (2023-11-1)

* Data race in BytesMut #243

## [0.1.19] (2023-01-23)

* Add PollRef::resize_read_buf() and PollRef::resize_write_buf() helpers

## [0.1.18] (2022-12-13)

* Add Bytes<&Bytes> for Bytes impl

* Remove ByteString::TryFrom<&BytesMut> impl

## [0.1.17] (2022-12-09)

* Add TryFrom<&Bytes> and TryFrom<&BytesMut> for ByteString

## [0.1.16] (2022-07-07)

* Add ByteString::clear() method

## [0.1.15] (2022-06-20)

* Add Buf/BufMut impls

* Remove .assume_init usage #106

## [0.1.14] (2022-02-06)

* Restore Buf impl for Cursor

## [0.1.13] (2022-02-04)

* Remove unused impls for BytesMut and BytesVec

* Add some tests for BytesVec #102

## [0.1.12] (2022-01-31)

* Fix conversion from BytesVec to BytesMut and back (BytesVec::with_bytes_mut())

## [0.1.11] (2022-01-30)

* Add BytesVec type

## [0.1.10] (2022-01-26)

* Rename Pool::is_pending() to is_ready()

* Use u32 instead of u16 for read/write params

## [0.1.9] (2022-01-10)

* Add optional simd utf8 validation

## [0.1.8] (2021-12-18)

* Remove futures patch dependency

## [0.1.7] (2021-12-06)

* Fix dealloc for vec representation

## [0.1.6] (2021-12-03)

* Better api usability

## [0.1.5] (2021-12-02)

* Split,freeze,truncate operations produce inline Bytes object if possible

* Refactor Vec representation

* Introduce memory pools

## [0.1.4] (2021-06-27)

* Reduce size of Option<Bytes> by using NonNull

## [0.1.2] (2021-06-27)

* Reserve space for put_slice

## [0.1.1] (2021-06-27)

* Add `ByteString::as_slice()` method

* Enable serde

## [0.1.0] (2021-06-27)

* Add `Bytes::trimdown()` method

* Add `ByteString::slice()`, `ByteString::slice_off()`, `ByteString::slice_to()`

* Remove unused code

* Project fork from 0.4 version
