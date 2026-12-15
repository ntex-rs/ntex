use std::ops::{
    Index, IndexMut, Range, RangeFrom, RangeFull, RangeInclusive, RangeTo, RangeToInclusive,
};
use std::{fmt, mem::MaybeUninit, ptr};

/// Uninitialized byte slice.
///
/// Returned by `BufMut::chunk_mut()`, the referenced byte slice may be
/// uninitialized. The wrapper provides safe access without introducing
/// undefined behavior.
///
/// The safety invariants of this wrapper are:
///
///  1. Reading from an `UninitSlice` is undefined behavior.
///  2. Writing uninitialized bytes to an `UninitSlice` is undefined behavior.
///
/// The difference between `&mut UninitSlice` and `&mut [MaybeUninit<u8>]` is
/// that it is possible in safe code to write uninitialized bytes to an
/// `&mut [MaybeUninit<u8>]`, which this type prohibits.
#[repr(transparent)]
pub struct UninitSlice([MaybeUninit<u8>]);

impl UninitSlice {
    /// Create a `&mut UninitSlice` from a pointer and a length.
    ///
    /// # Safety
    ///
    /// For the lifetime `'a`:
    ///
    /// - `ptr` must be non-null, even when `len` is 0, and valid for reads and
    ///   writes of `len` bytes within a single allocation.
    /// - The memory must not be accessed through any pointer that is not
    ///   derived from the returned slice.
    ///
    /// The bytes do not need to be initialized.
    ///
    /// # Examples
    ///
    /// ```
    /// use ntex_bytes::buf::UninitSlice;
    ///
    /// let mut bytes = b"hello world".to_vec();
    /// let ptr = bytes.as_mut_ptr();
    /// let len = bytes.len();
    ///
    /// let slice = unsafe { UninitSlice::from_raw_parts_mut(ptr, len) };
    /// ```
    #[inline]
    pub unsafe fn from_raw_parts_mut<'a>(ptr: *mut u8, len: usize) -> &'a mut UninitSlice {
        UninitSlice::from_uninit_mut(core::slice::from_raw_parts_mut(ptr.cast(), len))
    }

    #[inline]
    fn from_uninit(slice: &[MaybeUninit<u8>]) -> &UninitSlice {
        // SAFETY: `UninitSlice` is a transparent wrapper of `[MaybeUninit<u8>]`, with the same
        // lifetime.
        unsafe { &*(ptr::from_ref(slice) as *const UninitSlice) }
    }

    #[inline]
    fn from_uninit_mut(slice: &mut [MaybeUninit<u8>]) -> &mut UninitSlice {
        // SAFETY: `UninitSlice` is a transparent wrapper of `[MaybeUninit<u8>]`, preserving
        // exclusive access.
        unsafe { &mut *(ptr::from_mut(slice) as *mut UninitSlice) }
    }

    /// Write a single byte at the specified offset.
    ///
    /// # Panics
    ///
    /// The function panics if `index` is out of bounds.
    ///
    /// # Examples
    ///
    /// ```
    /// use ntex_bytes::buf::UninitSlice;
    ///
    /// let mut data = [b'f', b'o', b'o'];
    /// let slice = unsafe { UninitSlice::from_raw_parts_mut(data.as_mut_ptr(), 3) };
    ///
    /// slice.write_byte(0, b'b');
    ///
    /// assert_eq!(b"boo", &data[..]);
    /// ```
    #[inline]
    pub fn write_byte(&mut self, index: usize, byte: u8) {
        assert!(index < self.len());

        // SAFETY: `index < len` was checked above, so the pointer addresses a writable byte.
        unsafe { self[index..].as_mut_ptr().write(byte) }
    }

    /// Copies bytes  from `src` into `self`.
    ///
    /// The length of `src` must be the same as `self`.
    ///
    /// # Panics
    ///
    /// The function panics if `src` has a different length than `self`.
    ///
    /// # Examples
    ///
    /// ```
    /// use ntex_bytes::buf::UninitSlice;
    ///
    /// let mut data = [b'f', b'o', b'o'];
    /// let slice = unsafe { UninitSlice::from_raw_parts_mut(data.as_mut_ptr(), 3) };
    ///
    /// slice.copy_from_slice(b"bar");
    ///
    /// assert_eq!(b"bar", &data[..]);
    /// ```
    #[inline]
    pub fn copy_from_slice(&mut self, src: &[u8]) {
        use core::ptr;

        assert_eq!(self.len(), src.len());

        // SAFETY: The lengths match, and the exclusive destination slice cannot overlap `src`.
        unsafe {
            ptr::copy_nonoverlapping(src.as_ptr(), self.as_mut_ptr(), self.len());
        }
    }

    /// Return a raw pointer to the slice's buffer.
    ///
    /// # Pointer usage
    ///
    /// The caller **must not** read from the referenced memory and **must not**
    /// write **uninitialized** bytes to the slice either.
    ///
    /// # Examples
    ///
    /// ```
    /// use ntex_bytes::BufMut;
    ///
    /// let mut data = [0, 1, 2];
    /// let mut slice = &mut data[..];
    /// let ptr = BufMut::chunk_mut(&mut slice).as_mut_ptr();
    /// ```
    #[inline]
    pub fn as_mut_ptr(&mut self) -> *mut u8 {
        self.0.as_mut_ptr().cast()
    }

    /// Returns the number of bytes in the slice.
    ///
    /// # Examples
    ///
    /// ```
    /// use ntex_bytes::BufMut;
    ///
    /// let mut data = [0, 1, 2];
    /// let mut slice = &mut data[..];
    /// let len = BufMut::chunk_mut(&mut slice).len();
    ///
    /// assert_eq!(len, 3);
    /// ```
    #[inline]
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> usize {
        self.0.len()
    }

    /// Returns the slice as a mutable slice of [`MaybeUninit<u8>`].
    ///
    /// # Safety
    ///
    /// The memory may already be initialized, for example when the slice was
    /// returned by the [`BufMut`](crate::BufMut) implementation for
    /// `&mut [u8]`. The caller **must not** write uninitialized bytes to the
    /// returned slice.
    ///
    /// # Examples
    ///
    /// ```
    /// use ntex_bytes::BufMut;
    ///
    /// let mut data = [0, 1, 2];
    /// let mut slice = &mut data[..];
    /// let uninit = unsafe { BufMut::chunk_mut(&mut slice).as_uninit_slice_mut() };
    /// uninit[0].write(b'a');
    ///
    /// assert_eq!(data[0], b'a');
    /// ```
    #[inline]
    pub unsafe fn as_uninit_slice_mut(&mut self) -> &mut [MaybeUninit<u8>] {
        &mut self.0
    }
}

impl fmt::Debug for UninitSlice {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt.debug_struct("UninitSlice[...]").finish()
    }
}

macro_rules! impl_index {
    ($($t:ty),*) => {
        $(
            impl Index<$t> for UninitSlice {
                type Output = UninitSlice;

                #[inline]
                fn index(&self, index: $t) -> &UninitSlice {
                    UninitSlice::from_uninit(&self.0[index])
                }
            }

            impl IndexMut<$t> for UninitSlice {
                #[inline]
                fn index_mut(&mut self, index: $t) -> &mut UninitSlice {
                    UninitSlice::from_uninit_mut(&mut self.0[index])
                }
            }
        )*
    };
}

impl_index!(
    Range<usize>,
    RangeFrom<usize>,
    RangeFull,
    RangeInclusive<usize>,
    RangeTo<usize>,
    RangeToInclusive<usize>
);

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: `UninitSlice` supports standard range indexing and writes through uninitialized-slice views.
    ///
    /// HOW:
    /// - Wrap an eight-byte array, check six range lengths, and write `a` and `b` through `as_uninit_slice_mut`.
    /// - Verify the underlying array begins with `ab`.
    #[test]
    fn index_and_uninit_access() {
        let mut data = [0u8; 8];
        // SAFETY: The pointer and length cover the live array, exclusively borrowed until the last
        // slice use.
        let slice = unsafe { UninitSlice::from_raw_parts_mut(data.as_mut_ptr(), data.len()) };

        assert_eq!(slice[..].len(), 8);
        assert_eq!(slice[2..].len(), 6);
        assert_eq!(slice[..3].len(), 3);
        assert_eq!(slice[..=3].len(), 4);
        assert_eq!(slice[1..3].len(), 2);
        assert_eq!(slice[1..=3].len(), 3);

        // SAFETY: Only initialized bytes are written, preserving initialization of the underlying
        // array.
        unsafe {
            slice.as_uninit_slice_mut()[0].write(b'a');
            slice.as_uninit_slice_mut()[1].write(b'b');
        }
        assert_eq!(&data[..2], b"ab");
    }
}
