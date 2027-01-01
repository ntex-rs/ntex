use std::cell::Cell;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::{io, sync::Arc};

use ntex_io_uring::cqueue::more;
use ntex_io_uring::opcode::PollAdd;
use ntex_io_uring::squeue::{Entry as SEntry, SubmissionQueue};
use ntex_io_uring::types::Fd;
use ntex_rt::Notify;

use crate::helpers::syscall;

pub(super) const NOTIFY: u64 = u64::MAX;

#[derive(Copy, Clone, Debug, Eq, PartialEq)]
pub(super) enum NotifierState {
    /// Arming requested, no poll is armed.
    Queued,
    /// The poll is in the submission queue or armed in the kernel.
    Active,
    /// The poll is not armed again.
    Stopped,
}

/// Multishot poll of the notifier eventfd.
///
/// Every eventfd write wakes the poll and posts a completion, also while the
/// counter is not zero, so the counter is not read. The poll refers to no
/// memory, the kernel releases it with the ring.
pub(super) struct NotifierPoll {
    pub(super) state: Cell<NotifierState>,
}

impl NotifierPoll {
    pub(super) fn new() -> Self {
        Self {
            state: Cell::new(NotifierState::Queued),
        }
    }

    pub(super) fn is_queued(&self) -> bool {
        self.state.get() == NotifierState::Queued
    }

    pub(super) fn arm(&self, sq: SubmissionQueue<'_, SEntry>, fd: RawFd) {
        if self.is_queued() {
            // The poll does not go to the overflow queue, a full queue
            // leaves it queued for the next flush.
            // SAFETY: The poll refers to no memory, the reactor owns the
            // descriptor until the ring is closed.
            let _ = unsafe {
                sq.push(|en| {
                    self.state.set(NotifierState::Active);
                    PollAdd::new(en, Fd(fd), libc::POLLIN as u32)
                        .multi(true)
                        .user_data(NOTIFY);
                })
            };
        }
    }

    pub(super) fn completed(&self, res: i32, flags: u32) {
        // the kernel ends a multishot poll when it is canceled or cannot post
        // a completion, the poll is armed again unless stopped
        if !more(flags) && self.state.get() == NotifierState::Active {
            self.state.set(NotifierState::Queued);
        }
        assert!(
            res >= 0 || res == -libc::ECANCELED,
            "cannot poll notifier: {}",
            io::Error::from_raw_os_error(-res)
        );
    }

    /// Stops arming the poll, the ending completion of an armed poll does
    /// not arm it again.
    pub(super) fn stop(&self) {
        self.state.set(NotifierState::Stopped);
    }
}

#[derive(Debug)]
pub(super) struct Notifier {
    fd: Arc<OwnedFd>,
}

impl Notifier {
    /// Create a new notifier.
    pub(super) fn new() -> io::Result<Self> {
        let fd = syscall!(
            // SAFETY: `eventfd` takes no pointers and no existing descriptor.
            unsafe { libc::eventfd(0, libc::EFD_CLOEXEC | libc::EFD_NONBLOCK) }
        )?;
        // SAFETY: `eventfd` returned a new descriptor, transferred to this sole owner.
        let fd = unsafe { OwnedFd::from_raw_fd(fd) };
        Ok(Self { fd: Arc::new(fd) })
    }

    pub(super) fn handle(&self) -> NotifyHandle {
        NotifyHandle::new(self.fd.clone())
    }
}

impl AsRawFd for Notifier {
    fn as_raw_fd(&self) -> RawFd {
        self.fd.as_raw_fd()
    }
}

#[derive(Clone, Debug)]
/// A notify handle to the driver.
pub(super) struct NotifyHandle {
    fd: Arc<OwnedFd>,
}

impl NotifyHandle {
    pub(super) fn new(fd: Arc<OwnedFd>) -> Self {
        Self { fd }
    }
}

impl Notify for NotifyHandle {
    /// Notify the driver.
    ///
    /// A write fails only when the counter would overflow, the counter is
    /// reset then and written again.
    fn notify(&self) -> io::Result<()> {
        let fd = self.fd.as_raw_fd();
        let data = 1u64;
        let write = || {
            syscall!(
                // SAFETY: `self` keeps the eventfd open, `data` is readable for its size.
                unsafe { libc::write(fd, (&raw const data).cast(), size_of::<u64>()) }
            )
        };
        if let Err(e) = write() {
            if e.raw_os_error() != Some(libc::EAGAIN) {
                return Err(e);
            }
            let mut buf = 0u64;
            let _ = syscall!(
                // SAFETY: `self` keeps the eventfd open, `buf` is writable for its size.
                unsafe { libc::read(fd, (&raw mut buf).cast(), size_of::<u64>()) }
            );
            write()?;
        }
        Ok(())
    }
}
