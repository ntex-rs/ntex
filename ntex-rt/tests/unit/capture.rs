use std::{ffi::c_int, sync::mpsc, thread, time::Duration};

use super::*;

static CAPTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[allow(clippy::cast_possible_truncation)]
fn gettid() -> i32 {
    // SAFETY: `SYS_gettid` takes no arguments and cannot fail.
    unsafe { libc::syscall(libc::SYS_gettid) as i32 }
}

unsafe extern "C" fn hold_loader(
    _: *mut libc::dl_phdr_info,
    _: libc::size_t,
    data: *mut c_void,
) -> c_int {
    // SAFETY: `capture_while_loader_is_locked` passes a pointer to this pair, which outlives the
    // call.
    let (locked, release) = unsafe { &*data.cast::<(mpsc::Sender<()>, mpsc::Receiver<()>)>() };
    let _ = locked.send(());
    let _ = release.recv();
    1
}

/// STATEMENT: A capture slot accepts only its armed thread and releases pending captures on disarm.
///
/// HOW:
/// - Try competing arms, mismatched captures and reads, and repeated retrieval.
/// - Disarm before and after capture, then verify late signals are ignored and rearming succeeds.
#[test]
fn capture_slot() {
    let _guard = CAPTURE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !prepare_unwinder() {
        return;
    }
    let tid = gettid();

    assert!(CAPTURE.arm(tid));
    assert!(!CAPTURE.arm(tid + 1));

    // signal for another thread is ignored
    CAPTURE.capture(tid + 1, file!());
    assert!(CAPTURE.take(tid).is_none());
    assert!(CAPTURE.take(tid + 1).is_none());

    CAPTURE.capture(tid, file!());
    assert!(CAPTURE.take(tid + 1).is_none());
    assert!(CAPTURE.take(tid).is_some());
    assert!(CAPTURE.take(tid).is_none());
    CAPTURE.disarm(tid);

    // late signal after disarm is ignored
    assert!(CAPTURE.arm(tid));
    CAPTURE.disarm(tid);
    CAPTURE.capture(tid, file!());
    assert!(CAPTURE.take(tid).is_none());

    // ready but not taken capture is released by disarm
    assert!(CAPTURE.arm(tid));
    CAPTURE.capture(tid, file!());
    CAPTURE.disarm(tid);
    assert!(CAPTURE.arm(tid));
    CAPTURE.disarm(tid);
}

/// STATEMENT: The watchdog signal handler captures a resolvable backtrace for the armed thread.
///
/// HOW:
/// - Register the handler, arm the current thread, and deliver SIGUSR2 to that thread.
/// - Take and resolve the captured backtrace after releasing the handler and slot.
#[test]
fn capture_from_signal_handler() {
    let _guard = CAPTURE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !prepare_unwinder() {
        return;
    }
    // SAFETY: `sig_usr2` is the watchdog's production handler, which only touches the armed capture slot.
    let id = unsafe {
        signal_hook::low_level::register(signal_hook::consts::SIGUSR2, crate::watchdog::sig_usr2)
            .unwrap()
    };
    let tid = gettid();

    assert!(CAPTURE.arm(tid));
    // SAFETY: `tgkill` takes plain integers and targets this thread, which handles `SIGUSR2`.
    let res = unsafe { libc::syscall(libc::SYS_tgkill, libc::getpid(), tid, libc::SIGUSR2) };
    assert_eq!(res, 0);
    let bt = CAPTURE
        .take(tid)
        .expect("backtrace captured in signal handler");
    CAPTURE.disarm(tid);
    signal_hook::low_level::unregister(id);

    let bt = ntex_error::Backtrace::from(bt);
    drop(bt.resolver().resolve());
    assert!(bt.is_resolved());
}

/// STATEMENT: A capture does not wait for the loader lock.
///
/// HOW:
/// - Hold the lock in a `dl_iterate_phdr` callback on one thread.
/// - Capture on another thread and expect it to finish while the lock is held.
#[test]
fn capture_while_loader_is_locked() {
    let _guard = CAPTURE_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if !prepare_unwinder() {
        return;
    }
    let (start, started) = mpsc::channel::<()>();
    let (done, captured) = mpsc::channel();
    let arbiter = thread::spawn(move || {
        let tid = gettid();
        assert!(CAPTURE.arm(tid));
        started.recv().unwrap();
        CAPTURE.capture(tid, file!());
        let _ = done.send(CAPTURE.take(tid).is_some());
        CAPTURE.disarm(tid);
    });

    let (locked_tx, locked) = mpsc::channel::<()>();
    let (release, release_rx) = mpsc::channel::<()>();
    let loader = thread::spawn(move || {
        let mut data = (locked_tx, release_rx);
        // SAFETY: `hold_loader` gets a pointer to the pair it expects, `data` outlives the call.
        unsafe { libc::dl_iterate_phdr(Some(hold_loader), (&raw mut data).cast()) };
    });
    locked.recv().unwrap();
    start.send(()).unwrap();
    let result = captured.recv_timeout(Duration::from_secs(10));
    release.send(()).unwrap();
    loader.join().unwrap();
    arbiter.join().unwrap();

    assert_eq!(result, Ok(true));
}

/// STATEMENT: An address resolves only to the file mapped there, a replaced file keeps its mark.
///
/// HOW:
/// - Look up addresses at the bounds of a mapping, in a gap and in mappings without a file.
/// - Look up an address of a deleted file whose path has spaces.
#[test]
fn mapped_file_lookup() {
    let maps = "\
55d0c0000000-55d0c0001000 r-xp 00000000 08:20 1234                       /usr/bin/app
7f0000001000-7f0000003000 r-xp 00003000 00:2f 5678                       /usr/lib/libgcc_s.so.1
7f0000004000-7f0000005000 r-xp 00000000 08:20 91011                      /opt/my lib/a.so (deleted)
7f0000005000-7f0000006000 rw-p 00000000 00:00 0
7ffc00000000-7ffc00002000 r-xp 00000000 00:00 0                          [vdso]
";
    let lib = Some("/usr/lib/libgcc_s.so.1");

    assert_eq!(mapped_file(maps, 0x7f00_0000_1000), lib);
    assert_eq!(mapped_file(maps, 0x7f00_0000_2fff), lib);
    assert_eq!(mapped_file(maps, 0x7f00_0000_3000), None);
    assert_eq!(
        mapped_file(maps, 0x7f00_0000_4000),
        Some("/opt/my lib/a.so (deleted)")
    );
    assert_eq!(mapped_file(maps, 0x7f00_0000_5000), None);
    assert_eq!(mapped_file(maps, 0x7ffc_0000_0000), None);
}
