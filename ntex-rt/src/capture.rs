//! Backtrace capture slot for the SIGUSR2 handler.
//!
//! The handler interrupts a thread at any instruction, so it may run the
//! platform unwinder only if the unwinder is async-signal-safe. What matters is
//! how the unwinder finds the unwind table of a frame:
//!
//! - glibc, libgcc that uses `_dl_find_object`: safe. glibc documents this
//!   function as async-signal-safe. libgcc uses it since GCC 12 if it was built
//!   for glibc 2.35 or newer, some distributions backport it to older versions.
//! - glibc, any other libgcc: not safe. `dl_iterate_phdr` takes the loader lock,
//!   and libgcc keeps its results in a list it updates without atomics.
//! - static musl, the LLVM libunwind shipped with Rust: safe. There is a single
//!   object, `dl_iterate_phdr` takes no lock. Not used on `x86_64`, see below.
//! - dynamic musl: not safe. `dl_iterate_phdr` takes a lock that `dlopen` holds.
//! - static glibc: not known which of the two functions libgcc uses.
//!
//! Only `x86_64` and `aarch64` are supported, their unwind tables are valid at
//! every instruction. Tables of 32-bit ARM are valid only at calls. Capture is
//! off where the unwinder is not known to be safe.
//!
//! Capture is also off for static musl on `x86_64`. The function that returns from
//! a signal handler has no unwind table in musl, and LLVM libunwind recognizes it
//! by its code only on other architectures. The backtrace would end at the handler.
//!
//! One case remains. Unwind tables can be registered at run time with
//! `__register_frame`, as JIT compilers do. Both unwinders may take a lock to
//! look them up, so a capture can block the thread in a program that uses them.
use std::ffi::{c_uint, c_void};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::{cell::UnsafeCell, fs, mem::MaybeUninit};

pub(crate) static CAPTURE: Capture = Capture::new();

/// Single backtrace slot shared between the ping loop and the SIGUSR2 handler.
///
/// The handler only uses atomics and writes into a preallocated slot, it never
/// locks or allocates. State is `tid << 3 | tag`, so a late signal cannot fill
/// a slot armed for another thread.
pub(crate) struct Capture {
    // Safety invariant: the tag becomes `ARMED` only after `prepare_unwinder` returned `true`.
    state: AtomicUsize,
    // Safety invariant: initialized while the tag is `READY`. Only the handler that replaced
    // `ARMED` with `WRITING` accesses it until it stores `READY` or `IDLE`, and only the arming
    // watchdog accesses it while the tag is `READY`.
    slot: UnsafeCell<MaybeUninit<ntex_error::BacktraceRaw>>,
}

// SAFETY: Atomic states grant the handler exclusive writes and publish them to the single arming
// watchdog. The watchdog takes the backtrace to its own thread, `BacktraceRaw` is `Send`, checked
// below.
unsafe impl Sync for Capture {}

// The impl above turns off the compiler checks of all fields, this restores them. The pattern has
// no `..`, a new field must be added here.
const _: fn(&Capture) = |capture| {
    fn shared<T: Sync>(_: &T) {}
    fn moved<T: Send>(_: &UnsafeCell<T>) {}

    let Capture { state, slot } = capture;
    shared(state);
    moved(slot);
};

impl Capture {
    const IDLE: usize = 0;
    const ARMED: usize = 1;
    const WRITING: usize = 2;
    const READY: usize = 3;
    const ABANDONED: usize = 4;

    const fn new() -> Self {
        Self {
            state: AtomicUsize::new(Self::IDLE),
            slot: UnsafeCell::new(MaybeUninit::uninit()),
        }
    }

    #[allow(clippy::cast_sign_loss)]
    fn state(tid: i32, tag: usize) -> usize {
        ((tid as u32 as usize) << 3) | tag
    }

    /// Arm the slot for `tid`, fails if another capture is in progress or the
    /// unwinder cannot run in a signal handler.
    pub(crate) fn arm(&self, tid: i32) -> bool {
        prepare_unwinder()
            && self
                .state
                .compare_exchange(
                    Self::IDLE,
                    Self::state(tid, Self::ARMED),
                    // release makes the prepared unwinder visible to the handler
                    Ordering::AcqRel,
                    Ordering::Relaxed,
                )
                .is_ok()
    }

    /// Called from the signal handler.
    ///
    /// # Safety-usable invariant
    ///
    /// This function is async-signal-safe.
    pub(crate) fn capture(&self, tid: i32, location: &'static str) {
        if self
            .state
            .compare_exchange(
                Self::state(tid, Self::ARMED),
                Self::state(tid, Self::WRITING),
                Ordering::Acquire,
                Ordering::Relaxed,
            )
            .is_err()
        {
            return;
        }

        // SAFETY: The slot was `ARMED`, so `prepare_unwinder` returned `true` (invariant of
        // `state`), and the exchange above synchronizes with `arm`. `prepare_unwinder`
        // guarantees that this call may run in a signal handler and concurrently with other
        // unwinds.
        let bt = unsafe { ntex_error::BacktraceRaw::with_filename_unsynchronized(location) };
        // SAFETY: Winning `ARMED` to `WRITING` grants this handler exclusive access to the slot.
        unsafe { (*self.slot.get()).write(bt) };

        if self
            .state
            .compare_exchange(
                Self::state(tid, Self::WRITING),
                Self::state(tid, Self::READY),
                Ordering::Release,
                Ordering::Relaxed,
            )
            .is_err()
        {
            // abandoned by the ping loop
            // SAFETY: This handler initialized the slot; abandonment leaves cleanup exclusively to it.
            unsafe { (*self.slot.get()).assume_init_drop() };
            self.state.store(Self::IDLE, Ordering::Release);
        }
    }

    /// Takes the backtrace captured for `tid`, without the frames of the signal handler.
    pub(crate) fn take(&self, tid: i32) -> Option<ntex_error::BacktraceRaw> {
        if self.state.load(Ordering::Acquire) == Self::state(tid, Self::READY) {
            // SAFETY: The arming watchdog alone consumes `READY`; acquire observes the handler's initialized slot.
            let mut bt = unsafe { (*self.slot.get()).assume_init_read() };
            self.state.store(Self::IDLE, Ordering::Release);
            bt.skip_signal_handler(installed_handler());
            Some(bt)
        } else {
            None
        }
    }

    pub(crate) fn disarm(&self, tid: i32) {
        loop {
            let cur = self.state.load(Ordering::Acquire);
            let next = if cur == Self::state(tid, Self::ARMED) {
                Self::IDLE
            } else if cur == Self::state(tid, Self::WRITING) {
                // handler is still running, it releases the slot when done
                Self::state(tid, Self::ABANDONED)
            } else if cur == Self::state(tid, Self::READY) {
                let _ = self.take(tid);
                return;
            } else {
                return;
            };
            if self
                .state
                .compare_exchange(cur, next, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
            {
                return;
            }
        }
    }
}

/// Returns the address of the function the kernel calls for `SIGUSR2`.
///
/// This is the handler of `signal-hook`, or of an application that replaced it and
/// calls the previous handler. Returns zero if there is none.
fn installed_handler() -> usize {
    // SAFETY: All fields are integers except `sa_restorer`, an optional function pointer, zero is
    // valid for all.
    let mut action: libc::sigaction = unsafe { std::mem::zeroed() };
    // SAFETY: `action` is writable and has the type the call expects. With a null new action the
    // call only reads the current one.
    unsafe { libc::sigaction(libc::SIGUSR2, std::ptr::null(), &raw mut action) };
    action.sa_sigaction
}

/// Prepares the unwinder for the signal handler, returns `false` if it must not
/// run there.
///
/// Must not be called from a signal handler.
///
/// # Safety-usable invariant
///
/// After this function returned `true`, `BacktraceRaw::with_filename_unsynchronized`
/// is async-signal-safe and can run on several threads at once. The module docs
/// describe the exception for unwind tables registered at run time.
fn prepare_unwinder() -> bool {
    static READY: OnceLock<bool> = OnceLock::new();

    *READY.get_or_init(|| {
        if !is_unwinder_supported() {
            log::warn!(
                "Stall backtraces are disabled, the unwinder cannot be used in a signal handler"
            );
            return false;
        }
        // The first unwind of a process initializes the unwinder and binds the
        // functions it calls, this is not signal-safe. The global lock of the
        // `backtrace` crate is not used, a stalled arbiter may hold it.
        //
        // SAFETY: The function only needs an unwinder that can run on several threads at once.
        // libgcc and LLVM libunwind can, panics on different threads unwind without a common lock.
        let _ = unsafe { ntex_error::BacktraceRaw::with_filename_unsynchronized(file!()) };
        true
    })
}

/// Returns `true` for the unwinders that the module docs list as safe and that get
/// past the signal handler.
fn is_unwinder_supported() -> bool {
    let is_static = cfg!(target_feature = "crt-static");

    if !cfg!(any(target_arch = "x86_64", target_arch = "aarch64")) {
        false
    } else if cfg!(target_env = "gnu") {
        !is_static && is_dl_find_object_used()
    } else {
        cfg!(all(target_env = "musl", target_arch = "aarch64")) && is_static
    }
}

/// Checks that the process unwinds with a libgcc that imports `_dl_find_object`.
///
/// The library itself is checked, its version does not tell for which glibc it
/// was built.
///
/// In a position-dependent executable the address of `_Unwind_Backtrace` can
/// belong to the executable, the library is not found then.
fn is_dl_find_object_used() -> bool {
    // Same signature as in `unwind.h`, `_Unwind_Reason_Code` is a C enum without
    // negative values.
    unsafe extern "C" {
        fn _Unwind_Backtrace(
            trace: extern "C" fn(ctx: *mut c_void, arg: *mut c_void) -> c_uint,
            arg: *mut c_void,
        ) -> c_uint;
    }
    const SYMBOL: &[u8] = b"_dl_find_object\0";

    let Ok(maps) = fs::read("/proc/self/maps") else {
        return false;
    };
    let maps = String::from_utf8_lossy(&maps);

    // other unwinders and executables can contain the name for other reasons
    mapped_file(&maps, _Unwind_Backtrace as *const () as usize)
        .filter(|path| {
            path.rsplit('/')
                .next()
                .is_some_and(|name| name.starts_with("libgcc_s"))
        })
        .and_then(|path| fs::read(path).ok())
        .is_some_and(|lib| lib.windows(SYMBOL.len()).any(|name| name == SYMBOL))
}

/// Returns path of the file mapped at `addr`, `maps` is `/proc/self/maps`.
///
/// If the file was replaced since it was mapped, the path ends with ` (deleted)`
/// and does not name the new file.
fn mapped_file(maps: &str, addr: usize) -> Option<&str> {
    maps.lines().find_map(|line| {
        // `start-end perms offset dev inode path`, only the path has slashes
        let (range, rest) = line.split_once(' ')?;
        let (start, end) = range.split_once('-')?;
        let start = usize::from_str_radix(start, 16).ok()?;
        let end = usize::from_str_radix(end, 16).ok()?;

        if (start..end).contains(&addr) {
            rest.find('/').map(|idx| &rest[idx..])
        } else {
            None
        }
    })
}

#[cfg(test)]
#[path = "../tests/unit/capture.rs"]
mod tests;
