//! Optional process-wide bridge from OpenSSL's allocation hooks to Rust's allocator.

/// Routes OpenSSL memory allocations to the Rust global allocator.
///
/// OpenSSL allocates with the C runtime `malloc` by default. After this call
/// it allocates through [`std::alloc`]. An application that registers a
/// `#[global_allocator]` (for example mimalloc) then uses it for TLS buffers
/// and handshake state as well.
///
/// The setting is process wide, and OpenSSL accepts it only before its first
/// allocation. Call this at the start of `main`, before any other OpenSSL use.
/// The setting affects all OpenSSL users in the process, not just connections
/// created by this crate.
///
/// Returns `true` when the hooks were installed, or were already installed by
/// an earlier call.
///
/// Returns `false` if OpenSSL has already allocated memory, another component
/// has installed OpenSSL memory hooks, or the linked library does not support
/// custom allocators (OpenSSL older than 1.1.0, `LibreSSL`, `BoringSSL`,
/// `aws-lc`). A failed call leaves the existing allocator unchanged.
///
/// # Safety
///
/// OpenSSL keeps its allocator hooks in unsynchronized globals. No other
/// thread may use OpenSSL or replace its memory hooks while this function
/// runs. No other component may replace the hooks afterwards either. If either
/// rule is broken, a block may be released by an allocator that did not
/// allocate it.
///
/// On Unix, OpenSSL 3.5 and later allocate aligned blocks without closing the
/// window for replacing the hooks. Such a block must not be live unless
/// OpenSSL has also made a regular allocation. Otherwise the block would be
/// released through these hooks. Library initialization makes regular
/// allocations, so calling this before any other OpenSSL use rules this case
/// out.
pub unsafe fn use_global_allocator() -> bool {
    #[cfg(ntex_openssl_mem)]
    {
        // SAFETY: the caller upholds the same contract.
        unsafe { shim::install() }
    }
    #[cfg(not(ntex_openssl_mem))]
    {
        false
    }
}

#[cfg(ntex_openssl_mem)]
mod shim {
    //! C allocation callbacks with an aligned size header for Rust deallocation.
    use std::alloc::{self, Layout};
    use std::ffi::{c_char, c_int, c_void};
    use std::ptr;

    // Every block starts with a header that keeps the requested size, because
    // `free` has no size argument but `dealloc` needs the layout. 16 bytes keep
    // the returned pointer aligned like `malloc` does (`max_align_t`).
    /// Alignment of both the allocation base and the returned user pointer.
    const ALIGN: usize = 16;
    /// Prefix storing the requested size while preserving user-pointer alignment.
    const HEADER: usize = 16;

    /// OpenSSL allocation callback, including ignored source-location arguments.
    type MallocFn = unsafe extern "C" fn(usize, *const c_char, c_int) -> *mut c_void;
    /// OpenSSL reallocation callback.
    type ReallocFn = unsafe extern "C" fn(*mut c_void, usize, *const c_char, c_int) -> *mut c_void;
    /// OpenSSL deallocation callback.
    type FreeFn = unsafe extern "C" fn(*mut c_void, *const c_char, c_int);

    unsafe extern "C" {
        /// Installs callbacks only while OpenSSL still permits allocator replacement.
        fn CRYPTO_set_mem_functions(m: MallocFn, r: ReallocFn, f: FreeFn) -> c_int;
        /// Reads the currently installed callbacks.
        fn CRYPTO_get_mem_functions(
            m: *mut Option<MallocFn>,
            r: *mut Option<ReallocFn>,
            f: *mut Option<FreeFn>,
        );
        /// OpenSSL's default allocation hook.
        fn CRYPTO_malloc(size: usize, file: *const c_char, line: c_int) -> *mut c_void;
        /// OpenSSL's default reallocation hook.
        fn CRYPTO_realloc(
            p: *mut c_void,
            size: usize,
            file: *const c_char,
            line: c_int,
        ) -> *mut c_void;
        /// OpenSSL's default deallocation hook.
        fn CRYPTO_free(p: *mut c_void, file: *const c_char, line: c_int);
    }

    /// Attempts to install this shim, leaving the existing hooks intact on failure.
    ///
    /// Only OpenSSL's default hooks are replaced. OpenSSL stops accepting hooks
    /// after its default allocator first runs, but a foreign custom allocator
    /// never closes that window. Installing over a foreign allocator would make
    /// this shim free blocks that lack its size header.
    ///
    /// # Safety
    ///
    /// See [`super::use_global_allocator`].
    pub(super) unsafe fn install() -> bool {
        let (mut m, mut r, mut f) = (None, None, None);
        // SAFETY: the out pointers are locals, and the caller excludes concurrent changes.
        unsafe { CRYPTO_get_mem_functions(&raw mut m, &raw mut r, &raw mut f) };
        let current = (
            m.map(|m| m as usize),
            r.map(|r| r as usize),
            f.map(|f| f as usize),
        );
        let hooks = |m: MallocFn, r: ReallocFn, f: FreeFn| {
            (Some(m as usize), Some(r as usize), Some(f as usize))
        };
        if current == hooks(malloc, realloc, free) {
            true
        } else if current == hooks(CRYPTO_malloc, CRYPTO_realloc, CRYPTO_free)
            || current.0.and_then(dll_defaults) == Some(current)
        {
            // SAFETY: OpenSSL's default hooks are installed, so no live block comes
            // from a foreign allocator that these hooks would then free. The caller
            // excludes live aligned blocks from OpenSSL's allocator.
            unsafe { CRYPTO_set_mem_functions(malloc, realloc, free) == 1 }
        } else {
            false
        }
    }

    /// Default hooks exported by the DLL containing the `malloc` hook address.
    ///
    /// When OpenSSL is linked as a DLL, our `CRYPTO_*` items are import thunks,
    /// while OpenSSL reports its own addresses. Returns `None` if the address is
    /// not in a module.
    #[cfg(windows)]
    fn dll_defaults(malloc: usize) -> Option<(Option<usize>, Option<usize>, Option<usize>)> {
        use windows_sys::Win32::System::LibraryLoader::{
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
            GetModuleHandleExW, GetProcAddress,
        };
        let flags =
            GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
        let mut module = ptr::null_mut();
        // SAFETY: with FROM_ADDRESS the name is an address, and the reference count is unchanged.
        if unsafe { GetModuleHandleExW(flags, malloc as *const u16, &raw mut module) } == 0 {
            return None;
        }
        let export = |name: &std::ffi::CStr| {
            // SAFETY: the module stays loaded because it provides the installed hooks.
            unsafe { GetProcAddress(module, name.as_ptr().cast()) }.map(|f| f as usize)
        };
        Some((
            export(c"CRYPTO_malloc"),
            export(c"CRYPTO_realloc"),
            export(c"CRYPTO_free"),
        ))
    }

    /// Import thunks only exist on Windows.
    #[cfg(not(windows))]
    #[allow(clippy::unnecessary_wraps)]
    fn dll_defaults(_: usize) -> Option<(Option<usize>, Option<usize>, Option<usize>)> {
        None
    }

    /// Builds the block layout for `size` bytes plus the aligned header.
    ///
    /// Returns `None` on arithmetic overflow or an invalid layout.
    fn layout(size: usize) -> Option<Layout> {
        Layout::from_size_align(size.checked_add(HEADER)?, ALIGN).ok()
    }

    /// Recovers the allocation base and layout from a returned user pointer.
    ///
    /// # Safety
    ///
    /// `p` must be a non-null, live pointer returned by this shim's `malloc` or
    /// `realloc`. Its preceding size header must remain intact.
    #[allow(clippy::cast_ptr_alignment)] // blocks are ALIGN aligned
    unsafe fn block(p: *mut c_void) -> (*mut u8, Layout) {
        // SAFETY: `p` follows an aligned header written by `finish`, and
        // `size + HEADER` was a valid layout when the block was allocated.
        unsafe {
            let base = p.cast::<u8>().sub(HEADER);
            let size = base.cast::<usize>().read();
            (
                base,
                Layout::from_size_align_unchecked(size + HEADER, ALIGN),
            )
        }
    }

    /// Stores the requested size and returns the user pointer, or null for a null `base`.
    ///
    /// # Safety
    ///
    /// A non-null `base` must own an allocation with the layout returned by
    /// `layout(size)`, and its header must be exclusively writable.
    #[allow(clippy::cast_ptr_alignment)] // blocks are ALIGN aligned
    unsafe fn finish(base: *mut u8, size: usize) -> *mut c_void {
        if base.is_null() {
            return ptr::null_mut();
        }
        // SAFETY: the allocation is `ALIGN` aligned and at least `HEADER` bytes long.
        unsafe {
            base.cast::<usize>().write(size);
            base.add(HEADER).cast()
        }
    }

    /// Allocates a block, returning null for zero size, overflow, or allocation failure.
    ///
    /// # Safety
    ///
    /// Returned storage must be released or resized only through this shim.
    /// Source-location arguments are ignored and are not dereferenced.
    pub(super) unsafe extern "C" fn malloc(size: usize, _: *const c_char, _: c_int) -> *mut c_void {
        // OpenSSL's own malloc returns null for empty allocations
        if size == 0 {
            return ptr::null_mut();
        }
        match layout(size) {
            // SAFETY: `layout` has a non-zero size, and `finish` gets the block it describes.
            Some(layout) => unsafe { finish(alloc::alloc(layout), size) },
            None => ptr::null_mut(),
        }
    }

    /// Resizes a block with C semantics, preserving the original allocation on failure.
    ///
    /// A null pointer acts as an allocation. A zero size frees a non-null pointer.
    ///
    /// # Safety
    ///
    /// A non-null `p` must be an exclusively owned live pointer from this shim
    /// with an intact header. After success, only the returned pointer is valid.
    pub(super) unsafe extern "C" fn realloc(
        p: *mut c_void,
        size: usize,
        file: *const c_char,
        line: c_int,
    ) -> *mut c_void {
        // OpenSSL forwards these cases to a custom realloc unchanged
        if p.is_null() {
            // SAFETY: forwarded from the caller.
            return unsafe { malloc(size, file, line) };
        }
        if size == 0 {
            // SAFETY: the caller passes an owned block from this shim.
            unsafe { free(p, file, line) };
            return ptr::null_mut();
        }
        let Some(new) = layout(size) else {
            return ptr::null_mut();
        };
        // SAFETY: the caller passes an owned block from this shim, and `new.size()`
        // is non-zero and valid for `ALIGN`.
        unsafe {
            let (base, old) = block(p);
            // on failure the original block stays valid, as with C realloc
            finish(alloc::realloc(base, old, new.size()), size)
        }
    }

    /// Releases an allocation, ignoring a null pointer.
    ///
    /// # Safety
    ///
    /// A non-null `p` must be an exclusively owned live pointer from this shim
    /// with an intact header, and must not be used after this call.
    pub(super) unsafe extern "C" fn free(p: *mut c_void, _: *const c_char, _: c_int) {
        if !p.is_null() {
            // SAFETY: the caller passes an owned block from this shim.
            unsafe {
                let (base, layout) = block(p);
                alloc::dealloc(base, layout);
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// STATEMENT: The allocator shim preserves alignment, data, and C allocation semantics.
        ///
        /// HOW:
        /// - Allocate, grow, and shrink a block, checking alignment and retained bytes.
        /// - Check zero-size and overflowing requests, null-pointer operations, and that
        ///   a failed reallocation leaves the original bytes intact.
        #[test]
        fn malloc_realloc_free() {
            let (file, line) = (ptr::null(), 0);
            // SAFETY: each pointer comes from the shim and is used within its size.
            unsafe {
                assert!(malloc(0, file, line).is_null());
                assert!(malloc(usize::MAX - 8, file, line).is_null());
                free(ptr::null_mut(), file, line);

                let p = malloc(3, file, line).cast::<u8>();
                assert!(!p.is_null());
                assert_eq!(p as usize % ALIGN, 0);
                p.copy_from(b"abc".as_ptr(), 3);

                // grow keeps the data
                let p = realloc(p.cast(), 64 * 1024, file, line).cast::<u8>();
                assert_eq!(p as usize % ALIGN, 0);
                assert_eq!(std::slice::from_raw_parts(p, 3), b"abc");
                p.add(64 * 1024 - 1).write(1);

                // shrink keeps the prefix
                let p = realloc(p.cast(), 2, file, line).cast::<u8>();
                assert_eq!(std::slice::from_raw_parts(p, 2), b"ab");

                // too large fails and keeps the block
                assert!(realloc(p.cast(), usize::MAX - 8, file, line).is_null());
                assert_eq!(std::slice::from_raw_parts(p, 2), b"ab");

                // zero size frees
                assert!(realloc(p.cast(), 0, file, line).is_null());

                // null acts as malloc
                let p = realloc(ptr::null_mut(), 5, file, line);
                assert!(!p.is_null());
                free(p, file, line);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use tls_openssl::ssl::{SslConnector, SslMethod};

    /// STATEMENT: Allocator replacement is rejected after OpenSSL has allocated memory.
    ///
    /// HOW:
    /// - Construct and drop an `SslConnector` builder.
    /// - Confirm `use_global_allocator` returns `false`.
    #[test]
    fn rejected_after_openssl_allocated() {
        drop(SslConnector::builder(SslMethod::tls()).unwrap());
        // SAFETY: no other thread replaces the OpenSSL hooks during the test.
        assert!(!unsafe { super::use_global_allocator() });
    }
}
