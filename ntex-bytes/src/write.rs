use std::{fmt, io, mem::MaybeUninit, ptr, slice};

use crate::stvec::{copy_small, slices_len};
use crate::{BufMut, BytePages, BytesMut};

/// Appends bytes to the spare capacity of a [`BytesMut`].
///
/// Created by [`BytesMut::spare_writer`]. Bytes are written into the spare
/// capacity, which is not initialized first, and the writer reserves more
/// capacity when it is full, at least doubling the buffer capacity. The
/// buffer length is updated when the writer is dropped. If the writer is
/// leaked, the buffer may not include all of the written bytes.
pub struct SpareWriter<'a> {
    buf: &'a mut BytesMut,
    /// Buffer length when the writer was created.
    base: usize,
    /// Position of the first written byte, at `base` in the buffer.
    ptr: *mut u8,
    /// Number of bytes that fit at `ptr`.
    cap: usize,
    /// Number of written bytes.
    len: usize,
}

// SAFETY: The writer exclusively borrows the buffer, `ptr` points into its
// spare capacity.
unsafe impl Send for SpareWriter<'_> {}
// SAFETY: A shared reference only reads the written length.
unsafe impl Sync for SpareWriter<'_> {}

impl<'a> SpareWriter<'a> {
    #[inline]
    pub(crate) fn new(buf: &'a mut BytesMut, additional: usize) -> Self {
        buf.reserve(additional);
        let base = buf.len();
        let spare = buf.storage.spare_mut();
        let (ptr, cap) = (spare.as_mut_ptr(), spare.len());
        SpareWriter {
            buf,
            base,
            ptr,
            cap,
            len: 0,
        }
    }
}

// Serializers call these per value through a writer wrapper in another crate,
// a missed inline turns each call into a function call.
#[allow(clippy::inline_always)]
impl SpareWriter<'_> {
    /// Appends a byte.
    #[inline(always)]
    pub fn push(&mut self, byte: u8) {
        if self.len == self.cap {
            self.grow(1);
        }
        // SAFETY: `len < cap`, the byte is in the spare capacity of the buffer
        unsafe { self.ptr.add(self.len).write(byte) };
        self.len += 1;
    }

    /// Appends a byte slice.
    #[inline(always)]
    pub fn extend_from_slice(&mut self, src: &[u8]) {
        if src.len() > self.cap - self.len {
            self.grow(src.len());
        }
        // SAFETY: `src` fits in the spare capacity after the written bytes
        unsafe { ptr::copy_nonoverlapping(src.as_ptr(), self.ptr.add(self.len), src.len()) };
        self.len += src.len();
    }

    /// Returns the number of written bytes.
    #[inline]
    pub fn len(&self) -> usize {
        self.len
    }

    /// Returns `true` if no bytes have been written.
    #[inline]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Reserves capacity for at least `additional` more bytes after the
    /// written bytes.
    ///
    /// # Panics
    ///
    /// Panics if the new capacity exceeds `u32::MAX` minus the buffer
    /// header size, just under 4 GiB. On 32-bit targets the limit is
    /// `isize::MAX` minus the header size, just under 2 GiB.
    #[inline(always)]
    pub fn reserve(&mut self, additional: usize) {
        if additional > self.cap - self.len {
            self.grow(additional);
        }
    }

    /// Returns the spare capacity after the written bytes.
    ///
    /// Bytes written into it are added to the writer with
    /// [`advance`](Self::advance).
    ///
    /// # Examples
    ///
    /// ```
    /// use ntex_bytes::BytesMut;
    ///
    /// let mut buf = BytesMut::new();
    /// let mut w = buf.spare_writer(0);
    /// w.reserve(2);
    /// let spare = w.spare_capacity_mut();
    /// spare[0].write(b'o');
    /// spare[1].write(b'k');
    /// // SAFETY: The first two bytes of the spare capacity are initialized
    /// unsafe { w.advance(2) };
    /// drop(w);
    ///
    /// assert_eq!(&buf[..], b"ok");
    /// ```
    #[inline(always)]
    pub fn spare_capacity_mut(&mut self) -> &mut [MaybeUninit<u8>] {
        // SAFETY: `cap - len` bytes after the written bytes are spare capacity
        // of the buffer, exclusively borrowed by the writer
        unsafe { slice::from_raw_parts_mut(self.ptr.add(self.len).cast(), self.cap - self.len) }
    }

    /// Adds `cnt` bytes of the spare capacity to the written bytes.
    ///
    /// # Safety
    ///
    /// The first `cnt` bytes of [`spare_capacity_mut`](Self::spare_capacity_mut)
    /// must be initialized.
    #[inline(always)]
    pub unsafe fn advance(&mut self, cnt: usize) {
        debug_assert!(cnt <= self.cap - self.len);
        self.len += cnt;
    }

    #[inline]
    fn grow(&mut self, additional: usize) {
        let (ptr, spare) = grow_spare(self.buf, self.base + self.len, additional);
        // SAFETY: The written bytes are the last `len` bytes of the buffer, right
        // before its spare capacity
        self.ptr = unsafe { ptr.sub(self.len) };
        self.cap = self.len + spare;
    }
}

/// Sets the length of `buf` to `len`, reserves `additional` bytes and returns
/// the spare capacity.
///
/// Takes the fields instead of the writer, so the writer can stay in registers.
#[cold]
#[inline(never)]
fn grow_spare(buf: &mut BytesMut, len: usize, additional: usize) -> (*mut u8, usize) {
    // SAFETY: The writer initialized the bytes up to `len`. Setting the length
    // again on drop, if `reserve` panics, sets the same value.
    unsafe { buf.set_len(len) };
    buf.reserve(additional);
    let spare = buf.storage.spare_mut();
    (spare.as_mut_ptr(), spare.len())
}

impl Drop for SpareWriter<'_> {
    #[inline]
    fn drop(&mut self) {
        // SAFETY: The writer initialized `len` bytes from `base`
        unsafe { self.buf.set_len(self.base + self.len) };
    }
}

#[allow(clippy::inline_always)]
impl io::Write for SpareWriter<'_> {
    #[inline(always)]
    fn write(&mut self, src: &[u8]) -> Result<usize, io::Error> {
        self.extend_from_slice(src);
        Ok(src.len())
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> Result<usize, io::Error> {
        let len = bufs.iter().map(|buf| buf.len()).sum();
        self.reserve(len);
        for buf in bufs {
            self.extend_from_slice(buf);
        }
        Ok(len)
    }

    #[inline]
    fn flush(&mut self) -> Result<(), io::Error> {
        Ok(())
    }
}

impl fmt::Debug for SpareWriter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpareWriter")
            .field("len", &self.len)
            .finish_non_exhaustive()
    }
}

/// Appends bytes to the spare capacity of a [`BytePages`].
///
/// Created by [`BytePages::writer`]. Bytes are written directly into the
/// current page's spare capacity, and the page length is updated when the
/// writer is dropped or spills into a new page. If the writer is leaked,
/// the buffer may not include bytes written since the last page roll.
pub struct PageWriter<'a> {
    pages: &'a mut BytePages,
    /// Write cursor in `pages.current`'s spare capacity, or null while no page
    /// is checked out (during a cold spill or after an exact page fill).
    ptr: *mut u8,
    /// Remaining spare bytes at `ptr`.
    rem: usize,
}

// SAFETY: The writer exclusively borrows the pages, `ptr` points into the
// active page's spare capacity (or is null).
unsafe impl Send for PageWriter<'_> {}
// SAFETY: A shared reference cannot read or mutate the buffer through the writer.
unsafe impl Sync for PageWriter<'_> {}

impl<'a> PageWriter<'a> {
    #[inline]
    pub(crate) fn new(pages: &'a mut BytePages) -> Self {
        let st = match pages.current_mut() {
            Some(st) if !st.is_full() => st,
            _ => pages.ensure_writable(),
        };
        let spare = st.spare_mut();
        let (ptr, rem) = (spare.as_mut_ptr(), spare.len());
        PageWriter { pages, ptr, rem }
    }
}

#[allow(clippy::inline_always)]
impl PageWriter<'_> {
    /// Appends a single byte.
    #[inline(always)]
    pub fn push(&mut self, byte: u8) {
        let rem = self.rem;
        if rem == 0 {
            self.push_cold(byte);
        } else {
            let dst = self.ptr;
            // SAFETY: `rem > 0`, so `dst` points into the current page's spare capacity.
            unsafe {
                dst.write(byte);
                self.ptr = dst.add(1);
            }
            self.rem = rem - 1;
        }
    }

    /// Appends a byte slice.
    #[inline(always)]
    pub fn extend_from_slice(&mut self, src: &[u8]) {
        let n = src.len();
        let rem = self.rem;
        if n <= rem {
            let dst = self.ptr;
            // SAFETY: `n <= rem`; when `n == 0`, `copy_small` is a no-op and
            // `dst.add(0)` is valid even if `dst` is null; when `n > 0`, `rem > 0`
            // guarantees `dst` points into the current page's spare capacity.
            unsafe {
                copy_small(dst, src);
                self.ptr = dst.add(n);
            }
            self.rem = rem - n;
        } else {
            self.extend_cold(src);
        }
    }

    /// Appends the given slices in order.
    #[inline(always)]
    pub fn put_slices(&mut self, src: &[&[u8]]) {
        let len = slices_len(src);
        let rem = self.rem;
        if len <= rem {
            let mut dst = self.ptr;
            for s in src {
                // SAFETY: All slices fit within `rem` spare bytes; for every
                // non-empty slice `rem > 0` guarantees `dst` is valid.
                unsafe {
                    copy_small(dst, s);
                    dst = dst.add(s.len());
                }
            }
            self.ptr = dst;
            self.rem = rem - len;
        } else {
            self.put_slices_cold(src);
        }
    }

    /// Appends `first`, `sep`, `second`, and `end` in order.
    ///
    /// Optimized for delimited key-value lines such as HTTP headers: checks
    /// spare space once, copies the dynamic slices with small-copy fast paths,
    /// and writes the fixed-size `sep` and `end` literals directly.
    #[inline(always)]
    pub fn put_separated<const S: usize, const E: usize>(
        &mut self,
        first: &[u8],
        sep: &[u8; S],
        second: &[u8],
        end: &[u8; E],
    ) {
        let total = first
            .len()
            .saturating_add(second.len())
            .saturating_add(S.saturating_add(E));
        let rem = self.rem;
        if total <= rem {
            let mut dst = self.ptr;
            // SAFETY: `total <= rem`; every non-zero write implies `rem > 0`,
            // so `dst` points into the current page's spare capacity.
            unsafe {
                copy_small(dst, first);
                dst = dst.add(first.len());
                if S > 0 {
                    dst.cast::<[u8; S]>().write_unaligned(*sep);
                    dst = dst.add(S);
                }
                copy_small(dst, second);
                dst = dst.add(second.len());
                if E > 0 {
                    dst.cast::<[u8; E]>().write_unaligned(*end);
                    dst = dst.add(E);
                }
            }
            self.ptr = dst;
            self.rem = rem - total;
        } else {
            self.put_slices_cold(&[first, sep, second, end]);
        }
    }

    #[inline]
    fn commit(&mut self) {
        if !self.ptr.is_null() {
            if let Some(st) = self.pages.current_mut() {
                let len = st.capacity() - self.rem;
                // SAFETY: `self.ptr` came from `st`'s spare capacity and advanced by
                // `st.remaining() - self.rem` initialized bytes.
                unsafe { st.set_len_unchecked(len) };
            }
            self.ptr = ptr::null_mut();
            self.rem = 0;
        }
    }

    #[inline]
    fn reload(&mut self) {
        if let Some(st) = self.pages.current_mut() {
            let rem = st.remaining();
            if rem != 0 {
                self.ptr = st.spare_mut().as_mut_ptr();
                self.rem = rem;
                return;
            }
        }
        self.ptr = ptr::null_mut();
        self.rem = 0;
    }

    #[cold]
    #[inline(never)]
    fn push_cold(&mut self, byte: u8) {
        self.commit();
        self.pages.put_u8(byte);
        self.reload();
    }

    #[cold]
    #[inline(never)]
    fn extend_cold(&mut self, src: &[u8]) {
        self.commit();
        self.pages.put_slice(src);
        self.reload();
    }

    #[cold]
    #[inline(never)]
    fn put_slices_cold(&mut self, src: &[&[u8]]) {
        self.commit();
        self.pages.put_slices(src);
        self.reload();
    }
}

impl Drop for PageWriter<'_> {
    #[inline]
    fn drop(&mut self) {
        self.commit();
    }
}

#[allow(clippy::inline_always)]
impl io::Write for PageWriter<'_> {
    #[inline(always)]
    fn write(&mut self, src: &[u8]) -> Result<usize, io::Error> {
        self.extend_from_slice(src);
        Ok(src.len())
    }

    fn write_vectored(&mut self, bufs: &[io::IoSlice<'_>]) -> Result<usize, io::Error> {
        let mut len = 0;
        for buf in bufs {
            self.extend_from_slice(buf);
            len += buf.len();
        }
        Ok(len)
    }

    #[inline]
    fn flush(&mut self) -> Result<(), io::Error> {
        Ok(())
    }
}

impl fmt::Debug for PageWriter<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageWriter")
            .field("remaining", &self.rem)
            .finish_non_exhaustive()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::BytePageSize;

    fn collect(pages: &BytePages) -> Vec<u8> {
        pages.iter().flatten().copied().collect()
    }

    /// STATEMENT: A `SpareWriter` keeps every written byte when it grows the buffer,
    /// including a buffer shared with split off `Bytes`.
    ///
    /// HOW:
    /// - Split a 4-byte head off a buffer, so the storage is shared, and start a writer with no reserve.
    /// - Write 10,000 bytes through `push`, `extend_from_slice` and `io::Write`.
    /// - Check the writer length, the buffer contents after the drop, and the untouched head.
    #[test]
    fn spare_writer_grows() {
        let mut buf = BytesMut::with_capacity(8);
        buf.extend_from_slice(b"headtail");
        let head = buf.split_to(4);

        let mut expected = b"tail".to_vec();
        let mut w = buf.spare_writer(0);
        for i in 0..2000_u32 {
            let b = (i % 251) as u8;
            w.push(b);
            w.extend_from_slice(&[b, b]);
            io::Write::write_all(&mut w, &[b, b]).unwrap();
            expected.extend_from_slice(&[b; 5]);
        }
        assert_eq!(w.len(), 10_000);
        drop(w);

        assert_eq!(&buf[..], &expected[..]);
        assert_eq!(&head[..], b"head");
    }

    /// STATEMENT: A `SpareWriter` adds nothing to the buffer when it writes nothing or
    /// is leaked before it grows.
    ///
    /// HOW:
    /// - Drop a writer with no writes and check the length and `is_empty`.
    /// - Leak a writer after pushing bytes into reserved capacity and check the length is unchanged.
    #[test]
    fn spare_writer_uncommitted() {
        let mut buf = BytesMut::copy_from_slice(b"abc");
        let w = buf.spare_writer(16);
        assert!(w.is_empty());
        drop(w);
        assert_eq!(&buf[..], b"abc");

        let mut w = buf.spare_writer(16);
        w.extend_from_slice(b"defg");
        std::mem::forget(w);
        assert_eq!(&buf[..], b"abc");
    }

    /// STATEMENT: Bytes initialized in `SpareWriter::spare_capacity_mut` are added to the
    /// buffer by `advance`, and `reserve` keeps the written bytes when it grows the buffer.
    ///
    /// HOW:
    /// - Start a writer after existing bytes, write one byte, then `reserve` more than the
    ///   spare capacity and check the spare slice is at least that long.
    /// - Fill part of the spare slice, `advance` over it, append with `push`, and check the
    ///   writer length and the buffer contents after the drop.
    #[test]
    fn spare_writer_advance() {
        let mut buf = BytesMut::copy_from_slice(b"abc");
        let mut w = buf.spare_writer(0);
        w.push(b'd');
        let need = w.spare_capacity_mut().len() + 100;
        w.reserve(need);
        let spare = w.spare_capacity_mut();
        assert!(spare.len() >= need);
        for (i, b) in spare[..need].iter_mut().enumerate() {
            b.write((i % 251) as u8);
        }
        // SAFETY: The first `need` bytes of the spare capacity are initialized
        unsafe { w.advance(need) };
        w.push(b'z');
        assert_eq!(w.len(), need + 2);
        drop(w);

        let mut expected = b"abcd".to_vec();
        expected.extend((0..need).map(|i| (i % 251) as u8));
        expected.push(b'z');
        assert_eq!(&buf[..], &expected[..]);
    }

    /// STATEMENT: `write_vectored` on `PageWriter`, `SpareWriter` and `BytesMut` appends every
    /// slice in order after the existing bytes and returns the total length.
    ///
    /// HOW:
    /// - Write the same slices, one empty, through each writer, enough to span three `Size4`
    ///   pages and to grow a `BytesMut` several times.
    /// - Check the returned length and the resulting bytes.
    #[test]
    fn writers_write_vectored() {
        let parts = [
            vec![1; 3000],
            Vec::new(),
            vec![2; 3000],
            vec![3; 5],
            vec![4; 6000],
        ];
        let bufs: Vec<_> = parts.iter().map(|p| io::IoSlice::new(p)).collect();
        let total = 12_005;
        let mut expected = b"head".to_vec();
        expected.extend(parts.concat());

        let mut pages = BytePages::new(BytePageSize::Size4);
        pages.extend_from_slice(b"head");
        let mut w = pages.writer();
        assert_eq!(io::Write::write_vectored(&mut w, &bufs).unwrap(), total);
        drop(w);
        assert!(pages.num_pages() > 2);
        assert_eq!(collect(&pages), expected);

        let mut buf = BytesMut::copy_from_slice(b"head");
        let mut w = buf.spare_writer(0);
        assert_eq!(io::Write::write_vectored(&mut w, &bufs).unwrap(), total);
        assert_eq!(w.len(), total);
        drop(w);
        assert_eq!(&buf[..], &expected[..]);

        let mut buf = BytesMut::copy_from_slice(b"head");
        assert_eq!(io::Write::write_vectored(&mut buf, &bufs).unwrap(), total);
        assert_eq!(&buf[..], &expected[..]);
    }

    /// STATEMENT: A `PageWriter` preserves every written byte across page
    /// boundaries for `push`, `extend_from_slice`, `put_slices`, `put_separated`,
    /// and `io::Write`, and leaves `BytePages` usable for further writes.
    ///
    /// HOW:
    /// - Write across several `Size4` pages using all five write methods.
    /// - Drop the writer, append a trailing slice directly to `BytePages`,
    ///   and compare `len()` and `freeze()` against the expected bytes.
    #[test]
    fn page_writer_grows_across_pages() {
        let mut pages = BytePages::new(BytePageSize::Size4);
        let mut expected = Vec::new();

        {
            let mut w = pages.writer();
            for i in 0..400_u32 {
                let b = (i % 251) as u8;
                let name = [b'a' + (i % 26) as u8; 7];
                let val = [b; 11];
                w.push(b);
                w.extend_from_slice(&[b, b.wrapping_add(1)]);
                w.put_slices(&[&[b], b"/", &val[..3]]);
                w.put_separated(&name, b": ", &val, b"\r\n");
                io::Write::write_all(&mut w, b"tail").unwrap();
                io::Write::flush(&mut w).unwrap();

                expected.push(b);
                expected.extend_from_slice(&[b, b.wrapping_add(1)]);
                expected.push(b);
                expected.push(b'/');
                expected.extend_from_slice(&val[..3]);
                expected.extend_from_slice(&name);
                expected.extend_from_slice(b": ");
                expected.extend_from_slice(&val);
                expected.extend_from_slice(b"\r\n");
                expected.extend_from_slice(b"tail");
            }
            assert!(format!("{w:?}").starts_with("PageWriter"));
        }

        assert!(pages.num_pages() > 2);
        pages.extend_from_slice(b"done");
        expected.extend_from_slice(b"done");
        assert_eq!(pages.len(), expected.len());
        assert_eq!(&pages.freeze()[..], &expected[..]);
    }

    /// STATEMENT: An empty or leaked `PageWriter` leaves buffered data intact
    /// and never exposes uncommitted bytes, and zero-length writes are no-ops.
    ///
    /// HOW:
    /// - Open and drop a writer on empty `BytePages` and verify it stays empty.
    /// - Perform empty writes (including `put_separated` with zero-length
    ///   separators) and verify only the non-empty bytes appear.
    /// - Write bytes into spare capacity without spilling, leak the writer with
    ///   `mem::forget`, and confirm `BytePages` keeps only the earlier bytes.
    #[test]
    fn page_writer_empty_and_leaked() {
        let mut pages = BytePages::new(BytePageSize::Size4);
        drop(pages.writer());
        assert!(pages.is_empty());
        assert_eq!(pages.num_pages(), 0);
        assert!(pages.take().is_none());

        {
            let mut w = pages.writer();
            w.extend_from_slice(b"");
            w.put_slices(&[]);
            w.put_slices(&[b"", b""]);
            w.put_separated(b"", b"", b"", b"");
            w.put_separated(b"k", b"", b"v", b"");
            w.put_separated(b"", b": ", b"", b"\r\n");
        }
        assert_eq!(collect(&pages), b"kv: \r\n");

        let mut w = pages.writer();
        w.extend_from_slice(b"uncommitted");
        std::mem::forget(w);
        assert_eq!(&pages.freeze()[..], b"kv: \r\n");
    }

    /// STATEMENT: Filling a page to zero remaining spare bytes, spilling mid-call,
    /// writing values larger than a page, and reopening a writer on a full current
    /// page all preserve exact byte order and lengths.
    ///
    /// HOW:
    /// - Fill a `Size4` page to exact capacity, drop the writer, and confirm a
    ///   second writer opens cleanly onto a fresh page.
    /// - Leave 1..=6 bytes remaining at the end of a page and spill via `push`,
    ///   `extend_from_slice`, `put_slices`, `put_separated` (splitting across the
    ///   separator and value), and a payload larger than a full page.
    /// - Verify the frozen output matches the reference vector byte-for-byte.
    #[test]
    fn page_writer_exact_fill_and_spill() {
        let mut pages = BytePages::new(BytePageSize::Size4);
        let mut expected = Vec::new();

        // Fill the first page to exact capacity and drop with rem == 0.
        let cap = {
            let w = pages.writer();
            w.rem
        };
        assert!(cap > 32);
        let fill = vec![b'x'; cap];
        {
            let mut w = pages.writer();
            w.extend_from_slice(&fill);
            assert_eq!(w.rem, 0);
            // Zero-length writes when rem == 0 stay on the fast path safely.
            w.extend_from_slice(b"");
            w.put_slices(&[b""]);
            w.put_separated(b"", b"", b"", b"");
        }
        expected.extend_from_slice(&fill);

        // Reopen a writer when `pages.current` is completely full.
        {
            let mut w = pages.writer();
            assert!(w.rem > 0);
            let leave = w.rem - 3;
            let pad = vec![b'a'; leave];
            w.extend_from_slice(&pad);
            expected.extend_from_slice(&pad);
            assert_eq!(w.rem, 3);

            // Spill across `put_separated` boundary (mid-separator / mid-value).
            w.put_separated(b"ab", b": ", b"value-after-split", b"\r\n");
            expected.extend_from_slice(b"ab: value-after-split\r\n");

            // Fill remaining space to 0, then spill with `push`.
            let rem = w.rem;
            let pad2 = vec![b'b'; rem];
            w.extend_from_slice(&pad2);
            expected.extend_from_slice(&pad2);
            assert_eq!(w.rem, 0);
            w.push(b'!');
            expected.push(b'!');

            // Spill with a slice larger than an entire page.
            let huge = vec![b'Z'; cap * 2 + 17];
            w.extend_from_slice(&huge);
            expected.extend_from_slice(&huge);

            // Spill `put_slices` when total exceeds remaining space.
            let rem = w.rem;
            let pad3 = vec![b'c'; rem.saturating_sub(2)];
            w.extend_from_slice(&pad3);
            expected.extend_from_slice(&pad3);
            w.put_slices(&[b"123", b"456", b"789"]);
            expected.extend_from_slice(b"123456789");
        }

        assert_eq!(pages.len(), expected.len());
        assert_eq!(&pages.freeze()[..], &expected[..]);
    }

    /// STATEMENT: `PageWriter` computes the right committed length when the
    /// current page already has a non-zero start offset from `advance_to` or
    /// `split_to`, both before and after spilling to a new page.
    ///
    /// HOW:
    /// - Write into `BytePages`, advance past a prefix and split off another
    ///   prefix so `current` has a non-zero offset and shared head bytes.
    /// - Write with `PageWriter` inside the same page, drop and check the output,
    ///   then write enough to spill into a second page and check both outputs and
    ///   the preserved split-off prefix.
    #[test]
    fn page_writer_after_advance_and_split() {
        let mut pages = BytePages::new(BytePageSize::Size4);
        pages.extend_from_slice(b"drop-me|keep-split|remain:");
        pages.advance_to(8);
        let mut split = pages.split_to(11);
        assert_eq!(&split.freeze()[..], b"keep-split|");

        {
            let mut w = pages.writer();
            w.put_separated(b"hdr", b": ", b"val", b"\r\n");
        }
        assert_eq!(collect(&pages), b"remain:hdr: val\r\n");

        let mut expected = b"remain:hdr: val\r\n".to_vec();
        let big = vec![b'q'; 5000];
        {
            let mut w = pages.writer();
            w.extend_from_slice(&big);
            w.push(b'.');
        }
        expected.extend_from_slice(&big);
        expected.push(b'.');
        assert_eq!(&pages.freeze()[..], &expected[..]);
    }
}
