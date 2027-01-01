use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::{cell::Cell, fmt, io, mem, num::NonZeroU32, ptr, rc::Rc, sync::OnceLock};
use std::{task::Context, task::Poll, task::Waker};

use ntex_bytes::{BufMut, BytePage, BytePages, Bytes, BytesMut, info::PageKind};
use ntex_io::{IoContext, IoTaskStatus};
use ntex_io_uring::{cqueue, opcode, types::Fd, types::Fixed};
use ntex_rt::Arbiter;
use slab::Slab;
use socket2::Socket;

use super::{
    bufring::BufRings,
    reactor::{Handler, Reactor, ReactorApi},
};
use crate::helpers::Queue;

#[derive(Clone)]
pub(crate) struct StreamOps(Rc<StreamOpsInner>);

pub(crate) struct StreamCtl {
    id: StreamId,
    inner: Rc<StreamOpsInner>,
}

pub(crate) struct WeakStreamCtl {
    id: StreamId,
    inner: Rc<StreamOpsInner>,
}

enum IdType {
    Stream(StreamId),
    Weak(StreamId),
}

/// Slot of a stream and the generation of the stream registered in it.
///
/// Completions of a closed stream can arrive after its slot is reused, the
/// generation keeps them from reaching the new stream.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
struct StreamId {
    idx: u32,
    generation: u32,
}

impl fmt::Display for StreamId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.idx, self.generation)
    }
}

/// Registered streams, lookups by a stale `StreamId` find nothing.
struct Streams {
    items: Slab<StreamItem>,
    generation: u32,
}

impl Streams {
    fn new() -> Self {
        Streams {
            items: Slab::new(),
            generation: 0,
        }
    }

    fn insert(&mut self, mut item: StreamItem) -> StreamId {
        let generation = self.generation;
        self.generation = generation.wrapping_add(1);
        item.generation = generation;
        let idx = u32::try_from(self.items.insert(item)).expect("Too many streams");
        StreamId { idx, generation }
    }

    fn get(&self, id: StreamId) -> Option<&StreamItem> {
        self.items
            .get(id.idx as usize)
            .filter(|item| item.generation == id.generation)
    }

    fn get_mut(&mut self, id: StreamId) -> Option<&mut StreamItem> {
        self.items
            .get_mut(id.idx as usize)
            .filter(|item| item.generation == id.generation)
    }

    fn remove(&mut self, id: StreamId) -> StreamItem {
        assert!(self.get(id).is_some(), "Stream {id} is gone");
        self.items.remove(id.idx as usize)
    }

    fn drain(&mut self) -> slab::Drain<'_, StreamItem> {
        self.items.drain()
    }
}

impl std::ops::Index<StreamId> for Streams {
    type Output = StreamItem;

    fn index(&self, id: StreamId) -> &StreamItem {
        self.get(id)
            .unwrap_or_else(|| panic!("Stream {id} is gone"))
    }
}

impl std::ops::IndexMut<StreamId> for Streams {
    fn index_mut(&mut self, id: StreamId) -> &mut StreamItem {
        self.get_mut(id)
            .unwrap_or_else(|| panic!("Stream {id} is gone"))
    }
}

bitflags::bitflags! {
    #[derive(Copy, Clone, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
    struct Flags: u16 {
        const RD_CANCELING = 0b0000_0000_0001;
        const RD_REISSUE   = 0b0000_0000_0010;
        /// The reactor opened the socket or got it prepared: no other
        /// descriptor refers to it and it has no linger timeout
        const PREPARED     = 0b0000_0000_0100;
        const WR_CANCELING = 0b0000_0000_1000;
        const WR_REISSUE   = 0b0000_0001_0000;
        const NO_ZC        = 0b0000_0010_0000;
        const DROPPED_PRI  = 0b0000_0100_0000;
        const DROPPED_SEC  = 0b0000_1000_0000;
        /// The stream is shut down or dropped, only its `Close` is still submitted
        const CLOSING      = 0b0001_0000_0000;
        /// The stream is dropped and its socket has a linger timeout, the
        /// descriptor is closed in the blocking pool once nothing else refers
        /// to the socket, see `StreamOpsStorage::close_lingering`
        const LINGER       = 0b0010_0000_0000;
        /// The socket was aborted, its linger timeout is zero
        const NO_LINGER    = 0b0100_0000_0000;
        /// Input is streaming, receive into the connection's read buffer
        /// instead of a provided buffer
        const RD_DIRECT    = 0b1000_0000_0000;
        /// A receive returned eof or an error, the receive queue is empty for good
        const RD_EOF       = 0b01_0000_0000_0000;
        /// A receive reported a reset or timed out connection, the socket is closed
        const RD_RESET     = 0b10_0000_0000_0000;
        /// The peer's close was reported, see `StreamOpsStorage::watch_close`
        const RD_CLOSED    = 0b100_0000_0000_0000;
        /// The stream is dropped, its descriptor belongs to the kernel
        const CLOSED       = 0b1000_0000_0000_0000;
    }
}

/// Flags of a stream whose receive ended the input with `res`.
fn eof_flags(res: &io::Result<usize>) -> Flags {
    match res {
        // the kernel moved the socket to `TCP_CLOSE` before reporting these
        Err(e) if matches!(e.raw_os_error(), Some(libc::ECONNRESET | libc::ETIMEDOUT)) => {
            Flags::RD_EOF | Flags::RD_RESET
        }
        _ => Flags::RD_EOF,
    }
}

/// Smaller sends are copied, zero-copy setup costs more than it saves
const ZC_SIZE: u32 = 16 * 1024;
const ZC_MAX_SIZE: u32 = 128 * 1024;
/// Limits for the pages gathered into one send
const SEND_MAX_PAGES: usize = 16;
const SEND_MAX_SIZE: usize = 256 * 1024;
/// Unused `SendBuf`s kept for the next sends, about 53 KiB
const SEND_BUFS: usize = 64;
/// Largest length of one send, the kernel rejects a longer one and sends at
/// most `MAX_RW_COUNT` bytes at once anyway
const SEND_MAX_LEN: usize = i32::MAX as usize;
const IORING_RECVSEND_POLL_FIRST: u16 = 1;
/// Ask the kernel to report in the notification whether data was copied
const IORING_SEND_ZC_REPORT_USAGE: u16 = 8;
const IORING_NOTIF_USAGE_ZC_COPIED: usize = 1 << 31;
/// Default size of the registered file table of a ring
const FIXED_FILES: u32 = 16 * 1024;
/// Kernel limit of the registered file table, `IORING_MAX_FIXED_FILES`
const FIXED_FILES_MAX: u64 = 1 << 20;
const FIXED_FILES_VAR: &str = "NTEX_URING_FIXED_FILES";
/// Receive of a stream that registers its socket in the file table
const FIXED_FILES_AFTER: u8 = 16;

/// Expands `$op` with `$fd` set to the stream's slot in the registered file
/// table, or to its descriptor if it has no slot.
macro_rules! with_fd {
    ($item:expr, $fd:ident => $op:expr) => {
        match $item.slot {
            Some(slot) => {
                let $fd = Fixed(slot);
                $op
            }
            None => {
                let $fd = $item.fd();
                $op
            }
        }
    };
}

#[derive(Debug)]
struct StreamItem {
    io: Socket,
    /// Slot in the registered file table, see `FixedFiles`
    slot: Option<u32>,
    /// Generation of the slot, see `StreamId`
    generation: u32,
    flags: Flags,
    /// Receives submitted, counted up to `FIXED_FILES_AFTER`
    recvs: u8,
    rd_op: Option<NonZeroU32>,
    wr_op: Option<NonZeroU32>,
    /// Poll for the peer's close, see `StreamOpsStorage::watch_close`
    poll_op: Option<NonZeroU32>,
    /// Task that waits for unread input, see `StreamCtl::poll_input_returned`
    waker: Option<Waker>,
    ctx: IoContext,
}

#[derive(Debug)]
enum Operation {
    Recv {
        id: StreamId,
        buf: BytesMut,
    },
    /// Receive into buffers selected from the provided buffer ring. A
    /// multishot receive stays while the kernel reports more completions
    RecvRing {
        id: StreamId,
        multi: bool,
        bgid: u16,
    },
    /// Send of gathered pages, or of an inline page
    Send {
        id: StreamId,
        buf: Box<SendBuf>,
        state: SendState,
    },
    /// Send of a single heap backed page, no allocation required
    SendOne {
        id: StreamId,
        page: BytePage,
        state: SendState,
    },
    /// Close of the stream's slot in the file table, its completion releases
    /// the slot; a descriptor is closed by a detached `Close`
    Close {
        id: StreamId,
    },
    /// Poll for the peer's close
    PollClosed {
        id: StreamId,
    },
    Nop,
}

/// Pages of one send operation.
///
/// Boxed, the kernel references the pages, the `iovec` array and the `msghdr`
/// by address until the operation, or its zero-copy notification, completes.
/// Pages are stored from the start of the array without gaps.
struct SendBuf {
    pages: [Option<BytePage>; SEND_MAX_PAGES],
    iov: [libc::iovec; SEND_MAX_PAGES],
    msg: libc::msghdr,
}

/// Unused `SendBuf`s without pages.
///
/// The buffers stay boxed, they move in and out of operations.
#[allow(clippy::vec_box)]
struct SendBufPool(Vec<Box<SendBuf>>);

#[derive(Debug)]
struct SendState {
    /// Result of the first completion of a zero-copy send
    result: Option<io::Result<usize>>,
    /// Zero-copy send
    zc: bool,
    /// Zero-copy send with `IORING_SEND_ZC_REPORT_USAGE`
    zc_report: bool,
    /// The first completion of a zero-copy send accounted for the output: it
    /// was reported as written or returned to the write buffer. The
    /// notification only releases the pages
    accounted: bool,
}

impl Operation {
    /// Splits `Send` and `SendOne` operations for shared completion handling
    fn into_send(self) -> (StreamId, SendData, SendState) {
        match self {
            Operation::Send { id, buf, state } => (id, SendData::Pages(buf), state),
            Operation::SendOne { id, page, state } => (id, SendData::Page(page), state),
            _ => unreachable!("not a send operation"),
        }
    }
}

/// Output of one send operation.
///
/// A single page is stored in the operation itself, the kernel references
/// its heap data, which does not move with the operations slab. Inline pages
/// and gathered pages are boxed.
#[derive(Debug)]
enum SendData {
    Page(BytePage),
    Pages(Box<SendBuf>),
}

/// Zero-copy send failure that is resolved by resending the output
#[derive(Copy, Clone, Debug)]
enum ZcRetry {
    /// The kernel rejected `IORING_SEND_ZC_REPORT_USAGE`
    NoReport,
    /// Pinned pages are charged against `RLIMIT_MEMLOCK` until the
    /// notification arrives, the limit is shared by all connections
    NoMem,
}

impl ZcRetry {
    fn check(state: &SendState, res: &io::Result<usize>) -> Option<Self> {
        match res.as_ref().err()?.raw_os_error()? {
            libc::EINVAL if state.zc_report => Some(ZcRetry::NoReport),
            libc::ENOMEM | libc::ENOBUFS if state.zc => Some(ZcRetry::NoMem),
            _ => None,
        }
    }

    fn apply(self, item: &mut StreamItem, zc_report: &mut bool) {
        match self {
            ZcRetry::NoReport => {
                log::debug!(
                    "{}: IORING_SEND_ZC_REPORT_USAGE is not supported",
                    item.tag()
                );
                *zc_report = false;
            }
            ZcRetry::NoMem => {
                log::debug!(
                    "{}: Zero-copy send failed with no memory, disable ({:?})",
                    item.tag(),
                    item.fd()
                );
                item.flags.insert(Flags::NO_ZC);
            }
        }
    }
}

/// Output of `page` past `offset` that shares the page's data, or a copy for
/// `Vec` pages whose split would copy and free the original.
fn shared_tail(page: &BytePage, offset: usize) -> BytePage {
    if page.info() == PageKind::Vec {
        BytePage::from(Bytes::copy_from_slice(&page[offset..]))
    } else {
        // `freeze` gives a view of its own, advancing a shared `BytesMut`
        // storage in place would move the start of the original page too
        let mut p = BytePage::from(page.clone().freeze());
        p.advance_to(offset);
        p
    }
}

impl SendData {
    /// Takes output for one send, gathering up to `max_pages` pages and
    /// `max_size` bytes.
    fn take(
        dst: &mut BytePages,
        max_pages: usize,
        max_size: usize,
        pool: &mut SendBufPool,
    ) -> Option<Self> {
        let first = dst.take()?;
        let second = if max_pages > 1 { dst.take() } else { None };
        let second = match second {
            Some(page) if first.len() + page.len() <= max_size => page,
            second => {
                if let Some(page) = second {
                    dst.prepend(page);
                }
                // the kernel references the page data by address
                // while the operation moves with the slab
                if !first.is_inline() {
                    return Some(SendData::Page(first));
                }
                let mut buf = pool.get();
                buf.pages[0] = Some(first);
                return Some(SendData::Pages(buf));
            }
        };
        let mut size = first.len() + second.len();
        let mut buf = pool.get();
        buf.pages[0] = Some(first);
        buf.pages[1] = Some(second);
        for slot in &mut buf.pages[2..max_pages] {
            let Some(page) = dst.take() else { break };
            if size + page.len() > max_size {
                dst.prepend(page);
                break;
            }
            size += page.len();
            *slot = Some(page);
        }
        Some(SendData::Pages(buf))
    }

    fn into_op(self, id: StreamId, state: SendState) -> Operation {
        match self {
            SendData::Page(page) => Operation::SendOne { id, page, state },
            SendData::Pages(buf) => Operation::Send { id, buf, state },
        }
    }

    fn len(&self) -> usize {
        match self {
            SendData::Page(page) => page.len(),
            SendData::Pages(buf) => buf.len(),
        }
    }

    /// Returns output past `sent` to the write buffer, the kernel is done
    /// with the pages.
    fn release(self, ctx: &IoContext, sent: usize, pool: &mut SendBufPool) {
        match self {
            SendData::Page(mut page) => {
                if sent < page.len() {
                    page.advance_to(sent);
                    ctx.with_write_dst(|dst| dst.prepend(page));
                }
            }
            SendData::Pages(mut buf) => {
                buf.release(ctx, sent);
                pool.put(buf);
            }
        }
    }

    /// Drops the output, the kernel is done with the pages.
    fn discard(self, pool: &mut SendBufPool) {
        if let SendData::Pages(buf) = self {
            pool.put(buf);
        }
    }

    /// Returns output past `sent` to the write buffer while the kernel still
    /// references the pages until the zero-copy notification arrives.
    fn release_shared(&self, ctx: &IoContext, sent: usize) {
        match self {
            SendData::Page(page) => {
                if sent < page.len() {
                    ctx.with_write_dst(|dst| dst.prepend(shared_tail(page, sent)));
                }
            }
            SendData::Pages(buf) => buf.release_shared(ctx, sent),
        }
    }
}

impl std::fmt::Debug for SendBuf {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SendBuf")
            .field("pages", &self.pages().count())
            .field("len", &self.len())
            .finish()
    }
}

impl SendBuf {
    fn new() -> Box<Self> {
        Box::new(SendBuf {
            pages: [const { None }; SEND_MAX_PAGES],
            iov: [libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 0,
            }; SEND_MAX_PAGES],
            // SAFETY: all-zero is a valid `msghdr`
            msg: unsafe { mem::zeroed() },
        })
    }

    fn pages(&self) -> impl Iterator<Item = &BytePage> {
        self.pages.iter().map_while(Option::as_ref)
    }

    fn len(&self) -> usize {
        self.pages().map(BytePage::len).sum()
    }

    /// Position of the first byte past `sent`, as page index and offset.
    fn unsent(&self, mut sent: usize) -> Option<(usize, usize)> {
        for (idx, page) in self.pages().enumerate() {
            if sent < page.len() {
                return Some((idx, sent));
            }
            sent -= page.len();
        }
        None
    }

    /// Returns output past `sent` to the write buffer, the kernel is done
    /// with the pages.
    fn release(&mut self, ctx: &IoContext, sent: usize) {
        if let Some((idx, offset)) = self.unsent(sent) {
            ctx.with_write_dst(|dst| {
                for i in (idx..SEND_MAX_PAGES).rev() {
                    if let Some(mut page) = self.pages[i].take() {
                        if i == idx {
                            page.advance_to(offset);
                        }
                        dst.prepend(page);
                    }
                }
            });
        }
    }

    /// Returns output past `sent` to the write buffer while the kernel still
    /// references the pages until the zero-copy notification arrives.
    fn release_shared(&self, ctx: &IoContext, sent: usize) {
        if let Some((idx, offset)) = self.unsent(sent) {
            ctx.with_write_dst(|dst| {
                for i in (idx..SEND_MAX_PAGES).rev() {
                    if let Some(page) = &self.pages[i] {
                        let offset = if i == idx { offset } else { 0 };
                        dst.prepend(shared_tail(page, offset));
                    }
                }
            });
        }
    }
}

impl SendBufPool {
    fn get(&mut self) -> Box<SendBuf> {
        self.0.pop().unwrap_or_else(SendBuf::new)
    }

    /// Drops the pages of `buf` and keeps it, the kernel is done with it.
    fn put(&mut self, mut buf: Box<SendBuf>) {
        for page in &mut buf.pages {
            if page.take().is_none() {
                break;
            }
        }
        if self.0.len() < SEND_BUFS {
            self.0.push(buf);
        }
    }
}

struct StreamOpsHandler {
    inner: Rc<StreamOpsInner>,
}

#[allow(clippy::box_collection)]
struct StreamOpsInner {
    api: ReactorApi,
    delayed_feed: Queue<IdType>,
    storage: Cell<Option<Box<StreamOpsStorage>>>,
}

struct StreamOpsStorage {
    ops: Slab<Option<Operation>>,
    streams: Streams,
    send_bufs: SendBufPool,
    /// Provided buffers for receives that wait for input
    bufs: Option<BufRings>,
    /// Registered file table of the ring
    files: FixedFiles,
    /// `IORING_SEND_ZC_REPORT_USAGE` is supported, cleared on first `EINVAL`
    zc_report: bool,
    /// Multishot receives limited to the read budget are supported (Linux
    /// 6.17), cleared on first `EINVAL`. Ring receives take one input each
    /// otherwise
    recv_multi: bool,
    /// Dropped streams with a linger timeout whose descriptor is not closed yet
    lingering: Vec<StreamId>,
}

/// Slots of the ring's registered file table, one per stream.
///
/// Operations on a registered socket skip the descriptor lookup and the file
/// reference count update the kernel does for every operation on a plain
/// descriptor. Streams beyond the table size use their descriptor.
///
/// A stream registers its socket on its `FIXED_FILES_AFTER`th receive, with
/// an `io_uring_register` call. A direct receive counts when it is submitted,
/// a ring receive counts every input it delivers. The call and the extra
/// `Close` of the slot cost more than the lookups a short connection saves,
/// so such connections keep their descriptor. Operations submitted before the
/// registration keep using the descriptor, an armed multishot receive among
/// them. A `FilesUpdate` request would save the call, but
/// under connection churn it costs more kernel time and its completion
/// overflows the completion queue.
/// The slot holds its own reference to the socket, the stream closes both the
/// slot and the descriptor. The slot is reused only after its `Close`
/// completed, a pending close would otherwise remove the next stream's socket.
#[derive(Debug)]
struct FixedFiles {
    /// Number of slots, zero if the table is not available
    cap: u32,
    /// Slots below `next` were handed out
    next: u32,
    free: Vec<u32>,
}

impl FixedFiles {
    fn new(api: &ReactorApi) -> Self {
        let mut cap = fixed_files_cap();
        if cap != 0
            && let Err(e) = api.register_files_sparse(cap)
        {
            // the table does not fit
            log::debug!("Cannot register io-uring file table with {cap} slots: {e:?}");
            cap = 0;
        }
        FixedFiles {
            cap,
            next: 0,
            free: Vec::new(),
        }
    }

    /// Registers `fd` in a free slot, `None` if the table is full or not available.
    fn register(&mut self, api: &ReactorApi, fd: RawFd) -> Option<u32> {
        if self.cap == 0 {
            return None;
        }
        let slot = if let Some(slot) = self.free.pop() {
            slot
        } else if self.next < self.cap {
            self.next += 1;
            self.next - 1
        } else {
            return None;
        };

        match api.register_files_update(slot, &[fd]) {
            Ok(1) => Some(slot),
            res => {
                log::warn!("Cannot register socket in io-uring file table, disable: {res:?}");
                self.free.push(slot);
                self.cap = 0;
                None
            }
        }
    }

    /// Counts a receive of `item`, the `FIXED_FILES_AFTER`th registers its socket.
    ///
    /// A closing stream is not counted: its `Close` may be submitted already, a slot
    /// assigned by a late ring completion would never be closed.
    fn count_recv(&mut self, api: &ReactorApi, item: &mut StreamItem) {
        if item.flags.contains(Flags::CLOSING) {
            return;
        }
        if item.recvs < FIXED_FILES_AFTER {
            item.recvs += 1;
            if item.recvs == FIXED_FILES_AFTER {
                item.slot = self.register(api, item.io.as_raw_fd());
            }
        }
    }

    /// Frees `slot`, its `Close` completed.
    fn release(&mut self, slot: u32) {
        self.free.push(slot);
    }

    /// Clears every slot, a socket still registered closes with its descriptor.
    fn clear(&mut self, api: &ReactorApi) {
        if self.next != 0 {
            if let Err(e) = api.register_files_update(0, &vec![-1; self.next as usize]) {
                log::error!("Cannot clear io-uring file table: {e:?}");
            }
            self.next = 0;
            self.free.clear();
        }
    }
}

/// Size of the registered file table of a ring, from `NTEX_URING_FIXED_FILES`.
fn fixed_files_cap() -> u32 {
    static CAP: OnceLock<u32> = OnceLock::new();

    *CAP.get_or_init(|| {
        let mut lim = libc::rlimit {
            rlim_cur: 0,
            rlim_max: 0,
        };
        // SAFETY: `lim` is a valid `rlimit` for `getrlimit` to fill
        let nofile = if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut lim) } == 0 {
            lim.rlim_cur
        } else {
            1024
        };
        parse_cap(std::env::var(FIXED_FILES_VAR).ok().as_deref(), nofile)
    })
}

/// Table size for the `NTEX_URING_FIXED_FILES` value `var`.
///
/// The kernel rejects a table larger than the open file limit `nofile`.
/// `0` disables the table.
fn parse_cap(var: Option<&str>, nofile: u64) -> u32 {
    let limit = nofile.min(FIXED_FILES_MAX) as u32;
    match var.map(str::trim).filter(|v| !v.is_empty()) {
        None => FIXED_FILES.min(limit),
        Some(v) => match v.parse::<u32>() {
            Ok(n) if n > limit => {
                log::info!("{FIXED_FILES_VAR}={n} exceeds the open file limit, using {limit}");
                limit
            }
            Ok(n) => n,
            Err(_) => {
                log::warn!("Invalid {FIXED_FILES_VAR} value {v:?}, using the default");
                FIXED_FILES.min(limit)
            }
        },
    }
}

impl StreamOps {
    /// Get `StreamOps` instance from the current runtime, or create new one
    pub(crate) fn get(reactor: &Reactor) -> Self {
        Arbiter::get_value(|| {
            let mut inner = None;
            reactor.register(|api| {
                let mut ops = Slab::new();
                ops.insert(Some(Operation::Nop));
                let bufs = BufRings::new(&api);
                let files = FixedFiles::new(&api);

                let ops = Rc::new(StreamOpsInner {
                    api,
                    delayed_feed: Queue::new(),
                    storage: Cell::new(Some(Box::new(StreamOpsStorage {
                        ops,
                        streams: Streams::new(),
                        send_bufs: SendBufPool(Vec::new()),
                        bufs,
                        files,
                        zc_report: true,
                        recv_multi: true,
                        lingering: Vec::new(),
                    }))),
                });
                inner = Some(ops.clone());
                Box::new(StreamOpsHandler { inner: ops })
            });

            StreamOps(inner.unwrap())
        })
    }

    /// Registers a stream over `io`.
    ///
    /// `zc` enables zero-copy sends. `prepared` tells that no other descriptor
    /// refers to the socket and that it has no linger timeout, as for sockets
    /// the reactor opened and `from_prepared_*` streams. Such a stream is not
    /// shut down after the peer's FIN, its `Close` sends the FIN.
    pub(crate) fn register(
        self,
        io: Socket,
        ctx: IoContext,
        zc: bool,
        prepared: bool,
    ) -> (StreamCtl, WeakStreamCtl) {
        let mut flags = if zc { Flags::empty() } else { Flags::NO_ZC };
        flags.set(Flags::PREPARED, prepared);

        let id = self.0.with(|st| {
            st.streams.insert(StreamItem {
                io,
                ctx,
                slot: None,
                flags,
                recvs: 0,
                generation: 0,
                rd_op: None,
                wr_op: None,
                poll_op: None,
                waker: None,
            })
        });
        (
            StreamCtl {
                id,
                inner: self.0.clone(),
            },
            WeakStreamCtl {
                id,
                inner: self.0.clone(),
            },
        )
    }
}

impl Handler for StreamOpsHandler {
    fn canceled(&mut self, user_data: usize) {
        self.inner
            .with(|st| match st.ops.remove(user_data).unwrap() {
                Operation::Recv { id, buf } => st.recv_canceled(id, Some(buf), &self.inner.api),
                // the kernel returns a selected buffer to the ring by itself
                Operation::RecvRing { id, bgid, .. } => {
                    if let Some(bufs) = &mut st.bufs {
                        bufs.disarm(bgid);
                    }
                    st.recv_canceled(id, None, &self.inner.api);
                }
                op @ (Operation::Send { .. } | Operation::SendOne { .. }) => {
                    let (id, buf, _) = op.into_send();
                    if let Some(item) = st.streams.get_mut(id) {
                        #[cfg(feature = "trace")]
                        log::trace!("{}: Send canceled: {:?}", item.tag(), item.fd());
                        buf.release(&item.ctx, 0, &mut st.send_bufs);
                        item.wr_op.take();
                        item.flags.remove(Flags::WR_CANCELING);

                        let res = item.ctx.update_write_status(Ok(0));
                        if item.flags.contains(Flags::WR_REISSUE) || res == IoTaskStatus::Io {
                            item.flags.remove(Flags::WR_REISSUE);
                            st.send(id, &self.inner.api);
                        }
                    } else {
                        buf.discard(&mut st.send_bufs);
                    }
                }
                Operation::PollClosed { id } => {
                    if let Some(item) = st.streams.get_mut(id) {
                        item.poll_op.take();
                    }
                }
                Operation::Nop | Operation::Close { .. } => {}
            });
    }

    #[allow(clippy::too_many_lines)]
    fn completed(&mut self, user_data: usize, flags: u32, res: io::Result<usize>) {
        self.inner.with(|st| {
            match st.ops[user_data].take().unwrap() {
                Operation::Recv { id, buf } => {
                    st.recv_done(id, buf, flags, res, &self.inner.api);
                }
                Operation::RecvRing { id, multi, bgid } => {
                    if st.recv_ring_done(id, multi, bgid, flags, res, &self.inner.api) {
                        // the multishot receive is still armed, it keeps its id
                        st.ops[user_data] = Some(Operation::RecvRing { id, multi, bgid });
                        return;
                    }
                }
                op @ (Operation::Send { .. } | Operation::SendOne { .. }) => {
                    let (id, buf, mut state) = op.into_send();
                    if let Some(item) = st.streams.get_mut(id) {
                        #[cfg(feature = "trace")]
                        log::trace!(
                            "{}: Sent({id}) res:{res:?} notif:{:?} more:{:?}",
                            item.ctx.tag(),
                            cqueue::notif(flags),
                            cqueue::more(flags),
                        );

                        if cqueue::notif(flags) {
                            // the kernel copied data anyway (loopback, veth, no
                            // scatter-gather), zero-copy only adds overhead
                            if state.zc_report
                                && matches!(res, Ok(v) if v & IORING_NOTIF_USAGE_ZC_COPIED != 0)
                                && !item.flags.contains(Flags::NO_ZC)
                            {
                                #[cfg(feature = "trace")]
                                log::trace!("{}: Zero-copy send was copied, disable ({:?})", item.tag(), item.fd());
                                item.flags.insert(Flags::NO_ZC);
                            }
                            if state.accounted {
                                buf.discard(&mut st.send_bufs);
                                let _ = st.ops.remove(user_data);
                                return;
                            }
                            // the send failed, the kernel is done with the pages
                            let res = state.result.unwrap_or(res);
                            if matches!(res, Err(ref e) if e.raw_os_error() == Some(libc::ECANCELED)) {
                                #[cfg(feature = "trace")]
                                log::trace!("{}: Send canceled: {:?}", item.tag(), item.fd());
                                buf.release(&item.ctx, 0, &mut st.send_bufs);
                                item.flags.remove(Flags::WR_CANCELING);

                                let res = item.ctx.update_write_status(Ok(0));
                                if item.flags.contains(Flags::WR_REISSUE) || res == IoTaskStatus::Io {
                                    item.flags.remove(Flags::WR_REISSUE);
                                    st.send(id, &self.inner.api);
                                }
                                let _ = st.ops.remove(user_data);
                                return;
                            }
                            let res = complete_send(&item.ctx, buf, res, &mut st.send_bufs);
                            if item.ctx.update_write_status(res) == IoTaskStatus::Io {
                                st.send(id, &self.inner.api);
                            }
                        } else if cqueue::more(flags) {
                            // reset op reference
                            item.wr_op.take();

                            if let Ok(n) = res && n > 0 {
                                // Unsent output has to go back before the next
                                // chunk is sent to keep output in order
                                if n < buf.len() {
                                    buf.release_shared(&item.ctx, n);
                                }
                                // The socket accepted the output, so it is
                                // written, as for a copied send. The kernel
                                // notifies once the peer acknowledged it, which
                                // takes a round trip
                                state.accounted = true;
                                if item.ctx.update_write_status(Ok(n)) == IoTaskStatus::Io {
                                    st.send(id, &self.inner.api);
                                }
                            } else if let Some(retry) = ZcRetry::check(&state, &res) {
                                retry.apply(item, &mut st.zc_report);
                                // the kernel may hold pages until the notification
                                buf.release_shared(&item.ctx, 0);
                                state.accounted = true;
                                st.send(id, &self.inner.api);
                            }
                            // insert op back for "notify" handling
                            state.result = Some(res);
                            st.ops[user_data] = Some(buf.into_op(id, state));
                            // we reuse same op id
                            return
                        } else {
                            // reset op reference
                            item.wr_op.take();

                            // resend without the failed zero-copy feature
                            if let Some(retry) = ZcRetry::check(&state, &res) {
                                retry.apply(item, &mut st.zc_report);
                                buf.release(&item.ctx, 0, &mut st.send_bufs);
                                st.send(id, &self.inner.api);
                                let _ = st.ops.remove(user_data);
                                return;
                            }

                            // release buffer and try to send next chunk
                            let res = complete_send(&item.ctx, buf, res, &mut st.send_bufs);
                            if item.ctx.update_write_status(res) == IoTaskStatus::Io {
                                st.send(id, &self.inner.api);
                            }
                        }
                    } else if cqueue::more(flags) && !cqueue::notif(flags) {
                        // stream is gone, but the kernel still holds the buffer
                        // until the zero-copy notification arrives
                        st.ops[user_data] = Some(buf.into_op(id, state));
                        return;
                    } else {
                        buf.discard(&mut st.send_bufs);
                    }
                }
                Operation::Close { id } => {
                    // the kernel removed the socket from the slot
                    if let Some(slot) = st.streams[id].slot.take() {
                        st.files.release(slot);
                    }
                    if st.streams[id].flags.contains(Flags::LINGER) {
                        // the descriptor is still open, `tick` closes it
                    } else if st.streams[id].flags.contains(Flags::DROPPED_SEC) {
                        let item = st.streams.remove(id);
                        #[cfg(feature = "trace")]
                        log::trace!("{}: Close({id})", item.ctx.tag());
                        mem::forget(item.io);
                    } else {
                        st.streams[id].flags.insert(Flags::DROPPED_PRI);
                    }
                }
                Operation::PollClosed { id } => st.poll_closed_done(id, &res),
                Operation::Nop => {}
            }
            let _ = st.ops.remove(user_data);
        });
    }

    fn tick(&mut self) {
        self.inner.tick();
    }

    fn in_flight(&self) -> usize {
        // slot 0 holds a placeholder that is never submitted
        self.inner.with(|st| st.ops.len() - 1)
    }

    fn abandon(&mut self) {
        // Operations and provided buffers live in `StreamOpsInner`, the
        // leaked handler keeps it alive, and the ring with it. Sockets are
        // still closed, `cleanup` clears the file table and closes the
        // descriptors: an issued operation holds its own file reference, so
        // the socket stays valid until it completes, while skipping the close
        // would leak the socket for the life of the process. This relies
        // on stream operations not using `IOSQE_ASYNC`, drain or links, which
        // resolve the file after `io_uring_enter` returns.
        self.cleanup();
    }

    fn cleanup(&mut self) {
        // Reactor has flushed pending submissions and canceled all in-flight
        // operations. Release every socket here, otherwise stored `IoContext`s
        // keep `StreamOpsInner` alive through the io handle and nothing closes.
        self.inner.try_with(|v| {
            // a registered socket stays open while its slot holds it
            v.files.clear(&self.inner.api);
            v.lingering.clear();
            for item in v.streams.drain() {
                if item.flags.contains(Flags::LINGER) {
                    // dropped, but nothing closed the descriptor yet
                    crate::helpers::close_in_pool(item.io.into());
                } else if item.flags.intersects(Flags::DROPPED_PRI | Flags::CLOSED) {
                    // descriptor is closed or being closed by the kernel
                    mem::forget(item.io);
                } else {
                    log::trace!(
                        "{}: Unclosed socket {:?}",
                        item.ctx.tag(),
                        item.io.peer_addr()
                    );
                    drop(item.io);
                }
            }
        });
        self.inner.delayed_feed.clear();
    }
}

#[cfg(test)]
thread_local! {
    /// Linger timeouts queried by dropped streams on this thread.
    static LINGER_QUERIES: Cell<usize> = const { Cell::new(0) };
}

/// Whether the close of the socket waits for unsent output.
///
/// Only the application sets a linger timeout, before it hands the socket
/// over. A stream that the reactor opened or got prepared has none, an aborted
/// stream has a zero timeout and a reset connection is closed already, so
/// these are not queried.
fn lingers(fd: RawFd) -> bool {
    #[cfg(test)]
    LINGER_QUERIES.with(|queries| queries.set(queries.get() + 1));
    // SAFETY: the stream entry owns the fd, it is not closed yet
    unsafe {
        crate::helpers::with_sock_ref(
            fd,
            |sock| matches!(sock.linger(), Ok(Some(t)) if !t.is_zero()),
        )
    }
}

fn is_would_block(res: &io::Result<usize>) -> bool {
    matches!(res, Err(e) if e.kind() == io::ErrorKind::WouldBlock
        || e.raw_os_error() == Some(libc::EINPROGRESS))
}

fn write_status(n: usize) -> io::Result<usize> {
    if n == 0 {
        Err(io::Error::new(
            io::ErrorKind::WriteZero,
            "failed to write frame to transport",
        ))
    } else {
        Ok(n)
    }
}

/// Completes a send, returning output that did not reach the peer.
///
/// The pages were taken out of the write buffer when the send was submitted,
/// so they are counted as in-flight output. Whatever the kernel did not accept
/// has to go back, otherwise it is both lost and left counted as outstanding.
/// An error stops the stream, its output is dropped.
fn complete_send(
    ctx: &IoContext,
    buf: SendData,
    res: io::Result<usize>,
    pool: &mut SendBufPool,
) -> io::Result<usize> {
    match res {
        Ok(n) => buf.release(ctx, n, pool),
        Err(_) => buf.discard(pool),
    }
    res.and_then(write_status)
}

impl StreamOpsStorage {
    fn recv(&mut self, id: StreamId, poll_first: bool, api: &ReactorApi) {
        if let Some(item) = self.streams.get_mut(id)
            && !item.flags.contains(Flags::CLOSING)
        {
            if item.rd_op.is_none() {
                // an idle connection does not hold a read buffer, the ring
                // provides one for every input. A multishot receive stays
                // armed while the input is consumed, the kernel ends it once
                // it delivered the read budget. Input that completes a partial
                // frame is received into its buffer without a copy
                if let Some(bufs) = &mut self.bufs
                    && !item.flags.contains(Flags::RD_DIRECT)
                    && item.ctx.read_buf_size() == 0
                {
                    #[cfg(feature = "trace")]
                    log::trace!("{}: RcvRing({id})", item.ctx.tag());

                    let multi = self.recv_multi;
                    let (bgid, buf_len) = bufs.arm();
                    let op_id = self
                        .ops
                        .insert(Some(Operation::RecvRing { id, multi, bgid }))
                        as u32;
                    item.rd_op = NonZeroU32::new(op_id);
                    // zero would not limit the receive
                    let limit = u32::try_from(item.ctx.read_budget())
                        .unwrap_or(u32::MAX)
                        .max(1);
                    // SAFETY: the kernel selects buffers from the registered
                    // ring, the descriptor is closed by a later `Close` entry
                    unsafe {
                        api.submit(op_id, move |entry| {
                            if multi {
                                let op = with_fd!(item, fd => opcode::RecvMulti::new(entry, fd, bgid))
                                    .total_len(limit);
                                #[cfg(test)]
                                let op = op.flags(tests::RECV_MULTI_FLAGS.get());
                                if poll_first {
                                    op.ioprio(IORING_RECVSEND_POLL_FIRST);
                                }
                            } else {
                                let op = with_fd!(item, fd => opcode::Recv::new(entry, fd, ptr::null_mut(), buf_len))
                                    .buffer_select(bgid);
                                if poll_first {
                                    op.ioprio(IORING_RECVSEND_POLL_FIRST);
                                }
                            }
                        });
                    }
                } else {
                    #[cfg(feature = "trace")]
                    log::trace!("{}: Rcv({id})", item.ctx.tag());
                    self.files.count_recv(api, item);

                    let mut buf = item.ctx.take_read_buf();
                    let s = buf.chunk_mut();
                    let buf_ptr = s.as_mut_ptr();
                    let buf_len = s.len() as u32;
                    let op_id = self.ops.insert(Some(Operation::Recv { id, buf })) as u32;
                    item.rd_op = NonZeroU32::new(op_id);

                    // SAFETY: the stored operation owns the heap buffer until
                    // the receive completes
                    unsafe {
                        api.submit(op_id, move |entry| {
                            let op = with_fd!(item, fd => opcode::Recv::new(entry, fd, buf_ptr, buf_len));
                            if poll_first {
                                op.ioprio(IORING_RECVSEND_POLL_FIRST);
                            }
                        });
                    }
                }
            } else if item.flags.contains(Flags::RD_CANCELING) {
                item.flags.insert(Flags::RD_REISSUE);
            }
        }
    }

    /// A receive was canceled, `buf` is the read buffer it took.
    ///
    /// A ring receive takes no read buffer. It is reissued if a resume raced
    /// the cancel, or if a multishot receive was canceled for streaming input
    /// that the read buffer still accepts. No receive is submitted while the
    /// canceled one is pending. Later resumes submit it themselves.
    fn recv_canceled(&mut self, id: StreamId, buf: Option<BytesMut>, api: &ReactorApi) {
        if let Some(item) = self.streams.get_mut(id) {
            #[cfg(feature = "trace")]
            log::trace!("{}: Recv canceled {:?}", item.tag(), item.fd());
            item.rd_op.take();
            item.flags.remove(Flags::RD_CANCELING);

            if let Some(buf) = buf {
                let _ = item.ctx.release_read_buf(buf, Poll::Pending);
                if let Some(waker) = item.waker.take() {
                    waker.wake();
                }
            }
            if item.flags.contains(Flags::RD_REISSUE) {
                item.flags.remove(Flags::RD_REISSUE);
                self.recv(id, false, api);
            }
        }
    }

    fn recv_done(
        &mut self,
        id: StreamId,
        mut buf: BytesMut,
        flags: u32,
        res: io::Result<usize>,
        api: &ReactorApi,
    ) {
        if let Some(item) = self.streams.get_mut(id) {
            #[cfg(feature = "trace")]
            log::trace!(
                "{}: RcvDone({id}) {res:?} non-empty:{}",
                item.ctx.tag(),
                cqueue::sock_nonempty(flags)
            );

            if item.flags.contains(Flags::CLOSING) {
                // The completion won the race with the cancel. The connection
                // is closing, so only the input `buf` held before is returned.
                self.recv_canceled(id, Some(buf), api);
                return;
            }

            // a cancel that does not reissue the receive paused reading
            let paused =
                item.flags.contains(Flags::RD_CANCELING) && !item.flags.contains(Flags::RD_REISSUE);
            // reset op reference, a pending cancel lost the race
            // with this completion and has nothing to cancel anymore
            let _ = item.rd_op.take();
            item.flags.remove(Flags::RD_CANCELING | Flags::RD_REISSUE);

            if is_would_block(&res) {
                log::error!(
                    "{}: Received WouldBlock {:?}, id: {:?}",
                    item.tag(),
                    res,
                    item.ctx.id()
                );
                if paused {
                    // returned as the cancel would have returned it, the next
                    // resume submits the receive
                    let _ = item.ctx.release_read_buf(buf, Poll::Pending);
                } else {
                    self.recv_more(id, buf, true, api);
                }
            } else {
                if let Ok(size) = res
                    && size > 0
                {
                    // SAFETY: kernel tells us how many bytes it read
                    unsafe { buf.advance_mut(size) };
                }
                self.recv_complete(id, buf, flags, res, api);
            }
        }
    }

    /// Handles a completion of a ring receive. Returns `true` if the
    /// multishot receive is still armed and keeps its operation.
    fn recv_ring_done(
        &mut self,
        id: StreamId,
        multi: bool,
        group: u16,
        flags: u32,
        res: io::Result<usize>,
        api: &ReactorApi,
    ) -> bool {
        let bid = cqueue::buffer_select(flags);
        if cqueue::more(flags) {
            self.recv_ring_input(id, group, bid, flags, res, api);
            return true;
        }
        if let Some(bufs) = &mut self.bufs {
            bufs.disarm(group);
        }
        if matches!(res, Err(ref e) if e.raw_os_error() == Some(libc::ECANCELED)) {
            // canceled after a buffer was selected
            if let (Some(bid), Some(bufs)) = (bid, &mut self.bufs) {
                bufs.recycle(group, bid);
            }
            self.recv_canceled(id, None, api);
            return false;
        }
        let Some(item) = self.streams.get_mut(id) else {
            if let (Some(bid), Some(bufs)) = (bid, &mut self.bufs) {
                bufs.recycle(group, bid);
            }
            return false;
        };

        #[cfg(feature = "trace")]
        log::trace!(
            "{}: RcvRingDone({id}) {res:?} bid:{bid:?} non-empty:{}",
            item.ctx.tag(),
            cqueue::sock_nonempty(flags)
        );

        // a cancel that does not reissue the receive paused reading, a receive
        // ended without input is submitted by the next resume then
        let paused =
            item.flags.contains(Flags::RD_CANCELING) && !item.flags.contains(Flags::RD_REISSUE);
        let _ = item.rd_op.take();
        item.flags.remove(Flags::RD_CANCELING | Flags::RD_REISSUE);

        if let (Some(bid), Some(bufs)) = (bid, &mut self.bufs) {
            if let Ok(size) = res
                && size > 0
            {
                // the received page becomes the read buffer, it is charged
                // to the connection's tracker once it leaves the ring
                #[cfg_attr(not(feature = "tracker"), allow(unused_mut))]
                let mut buf = bufs.take(group, bid, size);
                #[cfg(feature = "tracker")]
                if let Some(t) = item.ctx.buf_tracker() {
                    buf.set_tracker(t);
                }
                self.files.count_recv(api, item);
                self.recv_complete(id, buf, flags, res, api);
                return false;
            }
            bufs.recycle(group, bid);
        }

        match res {
            Err(ref e) if e.raw_os_error() == Some(libc::ENOBUFS) => {
                // all ring buffers are in use, receive into a buffer of its own.
                // A retiring ring intentionally stops replenishing, so migrate
                // its stream to the active ring without setting `RD_DIRECT`.
                if self
                    .bufs
                    .as_mut()
                    .is_none_or(|bufs| bufs.note_enobufs(group))
                {
                    item.flags.insert(Flags::RD_DIRECT);
                }
                if !paused {
                    self.recv(id, false, api);
                }
            }
            Err(ref e) if multi && e.raw_os_error() == Some(libc::EINVAL) => {
                // the kernel cannot limit a multishot receive (Linux 6.17),
                // an unlimited one would grow the read buffer past the read
                // backpressure. Ring receives take one input each from now on
                self.recv_multi = false;
                if !paused {
                    self.recv(id, true, api);
                }
            }
            ref res if is_would_block(res) => {
                if !paused {
                    self.recv(id, true, api);
                }
            }
            res => {
                item.flags.insert(eof_flags(&res));
                let res = match res {
                    Ok(size) if size > 0 => Err(io::Error::other("Received data without a buffer")),
                    res => res,
                };
                if item.ctx.release_read_buf(BytesMut::new(), Poll::Ready(res)) == IoTaskStatus::Io
                {
                    self.recv(id, true, api);
                }
            }
        }
        false
    }

    /// Handles input of an armed multishot receive.
    ///
    /// The receive stays armed while the input is consumed as it arrives, the
    /// kernel ends it once it delivered the read budget it was armed with. It
    /// is canceled once reading is paused or stopped, or once input streams
    /// in, the next receive then goes to a buffer of its own. Input received
    /// before the cancel is appended to the read buffer.
    fn recv_ring_input(
        &mut self,
        id: StreamId,
        group: u16,
        bid: Option<u16>,
        flags: u32,
        res: io::Result<usize>,
        api: &ReactorApi,
    ) {
        let Some(bufs) = &mut self.bufs else {
            return;
        };
        let (Some(bid), Ok(size)) = (bid, res) else {
            // the kernel keeps a receive armed only after it delivered input
            if let Some(bid) = bid {
                bufs.recycle(group, bid);
            }
            return;
        };
        let Some(item) = self.streams.get_mut(id) else {
            // the stream is gone, the final completion releases the operation
            bufs.recycle(group, bid);
            return;
        };

        #[cfg(feature = "trace")]
        log::trace!(
            "{}: RcvRingInput({id}) {size} bid:{bid} non-empty:{}",
            item.ctx.tag(),
            cqueue::sock_nonempty(flags)
        );

        #[cfg_attr(not(feature = "tracker"), allow(unused_mut))]
        let mut buf = bufs.take(group, bid, size);
        #[cfg(feature = "tracker")]
        if let Some(t) = item.ctx.buf_tracker() {
            buf.set_tracker(t);
        }
        self.files.count_recv(api, item);

        // input that fills the page or leaves more queued is streaming,
        // ring pages would be copied into one read buffer
        let streaming = cqueue::sock_nonempty(flags) || buf.remaining_mut() == 0;
        let status = item.ctx.release_read_buf(buf, Poll::Ready(Ok(size)));
        if status == IoTaskStatus::Io && !streaming && !item.flags.contains(Flags::RD_CANCELING) {
            return;
        }

        if streaming {
            item.flags.insert(Flags::RD_DIRECT);
        }
        // the cancel completes the receive, the next one is submitted then
        item.flags
            .set(Flags::RD_REISSUE, status == IoTaskStatus::Io);
        if !item.flags.contains(Flags::RD_CANCELING)
            && let Some(op) = item.rd_op
        {
            item.flags.insert(Flags::RD_CANCELING);
            api.cancel(op.get());
        }
        if status != IoTaskStatus::Io {
            self.watch_close(id, api);
        }
    }

    /// Completes a receive into `buf`.
    fn recv_complete(
        &mut self,
        id: StreamId,
        buf: BytesMut,
        flags: u32,
        res: io::Result<usize>,
        api: &ReactorApi,
    ) {
        let item = &mut self.streams[id];
        let nonempty = cqueue::sock_nonempty(flags);
        // a socket error is reported only once queued data was read, and no
        // more data arrives after it. `ECANCELED` is routed to `canceled()`
        if matches!(res, Ok(0) | Err(_)) {
            item.flags.insert(eof_flags(&res));
        }

        // handle IORING_CQE_F_SOCK_NONEMPTY flag, more input is queued, keep
        // reading into the same buffer until it is full. The buffer is not
        // grown, so read backpressure applies once it is released
        if nonempty && buf.remaining_mut() > 0 && matches!(res, Ok(size) if size > 0) {
            self.recv_more(id, buf, false, api);
        } else {
            // input that fills the buffer is streaming, the next receive goes
            // to a buffer sized by the read history instead of a ring page
            item.flags
                .set(Flags::RD_DIRECT, nonempty || buf.remaining_mut() == 0);
            if item.ctx.release_read_buf(buf, Poll::Ready(res)) == IoTaskStatus::Io {
                self.recv(id, true, api);
            } else {
                self.watch_close(id, api);
            }
        }
    }

    fn recv_more(&mut self, id: StreamId, mut buf: BytesMut, resize: bool, api: &ReactorApi) {
        if let Some(item) = self.streams.get_mut(id)
            && !item.flags.contains(Flags::CLOSING)
        {
            if resize {
                buf.reserve_more();
            }

            let slice = buf.chunk_mut();
            let buf_ptr = slice.as_mut_ptr();
            let buf_len = slice.len() as u32;
            let op_id = self.ops.insert(Some(Operation::Recv { id, buf })) as u32;
            item.rd_op = NonZeroU32::new(op_id);

            // SAFETY: the stored operation owns the heap buffer until the
            // receive completes
            unsafe {
                api.submit(op_id, move |entry| {
                    with_fd!(item, fd => opcode::Recv::new(entry, fd, buf_ptr, buf_len));
                });
            }
        }
    }

    fn send(&mut self, id: StreamId, api: &ReactorApi) {
        if let Some(item) = self.streams.get_mut(id)
            && !item.flags.contains(Flags::CLOSING)
        {
            if item.wr_op.is_none() {
                let zc = !item.flags.contains(Flags::NO_ZC);
                // a zero-copy send is limited to `ZC_MAX_SIZE`
                let max_size = if zc { ZC_MAX_SIZE as usize } else { SEND_MAX_SIZE };
                let pool = &mut self.send_bufs;
                let buf = item
                    .ctx
                    .with_write_dst(|dst| SendData::take(dst, SEND_MAX_PAGES, max_size, pool));
                let Some(buf) = buf else {
                    return;
                };
                let len = buf.len();
                let num = match &buf {
                    SendData::Page(_) => 1,
                    SendData::Pages(buf) => buf.pages().count(),
                };
                let use_zc = zc && (ZC_SIZE as usize..=ZC_MAX_SIZE as usize).contains(&len);
                let zc_report = use_zc && self.zc_report;
                let zc_flags = if zc_report { IORING_SEND_ZC_REPORT_USAGE } else { 0 };
                if !use_zc {
                    api.submitted_inline();
                }

                #[cfg(feature = "trace")]
                log::trace!(
                    "{}: Snd({id}) size:{len} pages:{num} zc:{use_zc}",
                    item.ctx.tag(),
                );

                let op_id = self.ops.insert(Some(buf.into_op(
                    id,
                    SendState {
                        result: None,
                        zc: use_zc,
                        zc_report,
                        accounted: false,
                    },
                ))) as u32;
                item.wr_op = NonZeroU32::new(op_id);

                // Pointers are derived from the stored operation: the heap-backed
                // pages and boxed `SendBuf` stay in place until completion.
                let (ptr, msg) = match &mut self.ops[op_id as usize] {
                    Some(Operation::SendOne { page, .. }) => {
                        // SAFETY: This page is heap-backed; its storage is retained and unchanged through the final completion.
                        (unsafe { page.as_ptr() }, ptr::null())
                    }
                    Some(Operation::Send { buf, .. }) if num == 1 => {
                        let ptr = buf
                            .pages()
                            .next()
                            .map(|page| {
                                // SAFETY: The boxed send buffer keeps this page in place and unchanged through the final completion.
                                unsafe { page.as_ptr() }
                            })
                            .unwrap_or_default();
                        (ptr, ptr::null())
                    }
                    Some(Operation::Send { buf, .. }) => {
                        let SendBuf { pages, iov, msg } = &mut **buf;
                        for (iov, page) in iov.iter_mut().zip(pages.iter().flatten()) {
                            // SAFETY: The boxed send buffer keeps each page in place and unchanged through the final completion.
                            iov.iov_base = unsafe { page.as_ptr() }.cast_mut().cast();
                            iov.iov_len = page.len();
                        }
                        msg.msg_iov = iov.as_mut_ptr();
                        msg.msg_iovlen = num as _;
                        (ptr::null(), &raw const buf.msg)
                    }
                    _ => unreachable!(),
                };
                // a larger page is sent in parts, the rest goes back to the
                // write buffer
                let send_len = len.min(SEND_MAX_LEN) as u32;

                // SAFETY: see above, the pointers stay valid until the send
                // and its zero-copy notification complete
                unsafe {
                    api.submit(op_id, move |entry| match (msg.is_null(), use_zc) {
                        (true, true) => {
                            with_fd!(item, fd => opcode::SendZc::new(entry, fd, ptr, send_len))
                                .zc_flags(zc_flags);
                        }
                        (true, false) => {
                            with_fd!(item, fd => opcode::Send::new(entry, fd, ptr, send_len));
                        }
                        (false, true) => {
                            with_fd!(item, fd => opcode::SendMsgZc::new(entry, fd, msg))
                                .ioprio(zc_flags);
                        }
                        (false, false) => {
                            with_fd!(item, fd => opcode::SendMsg::new(entry, fd, msg));
                        }
                    });
                }
            } else if item.flags.contains(Flags::WR_CANCELING) {
                item.flags.insert(Flags::WR_REISSUE);
            }
        }
    }

    fn add_operation(&mut self, op: Operation) -> u32 {
        self.ops.insert(Some(op)) as u32
    }

    fn pause_read(&mut self, id: StreamId, api: &ReactorApi) {
        let Some(item) = self.streams.get_mut(id) else {
            return;
        };
        if let Some(rd_op) = item.rd_op {
            if item.flags.contains(Flags::RD_CANCELING) {
                // paused again before the cancel completed
                item.flags.remove(Flags::RD_REISSUE);
            } else {
                item.flags.insert(Flags::RD_CANCELING);
                api.cancel(rd_op.get());
                log::trace!("{}: Recv to pause ({:?})", item.tag(), item.fd());
            }
        }
    }

    /// Polls for the peer's close, no receive finds it while reads are paused.
    ///
    /// The poll stays armed once reads resume, so a connection submits it once
    /// and not for every pause. A connection that is closing anyway needs none.
    /// After the close was reported a reset is only found by the next receive or
    /// send, another poll would complete right away.
    fn watch_close(&mut self, id: StreamId, api: &ReactorApi) {
        if let Some(item) = self.streams.get_mut(id)
            && item.poll_op.is_none()
            && !item
                .flags
                .intersects(Flags::CLOSING | Flags::RD_EOF | Flags::RD_CLOSED)
            && item.ctx.is_active()
        {
            let op_id = self.ops.insert(Some(Operation::PollClosed { id })) as u32;
            item.poll_op = NonZeroU32::new(op_id);

            // SAFETY: the entry holds no pointers, the descriptor is closed by
            // a later `Close` entry
            unsafe {
                api.submit(op_id, move |entry| {
                    with_fd!(item, fd => opcode::PollAdd::new(entry, fd, libc::POLLRDHUP as u32));
                });
            }
        }
    }

    /// Handles the completion of the poll for the peer's close, `res` is a
    /// `poll(2)` event mask.
    fn poll_closed_done(&mut self, id: StreamId, res: &io::Result<usize>) {
        let Some(item) = self.streams.get_mut(id) else {
            return;
        };
        item.poll_op.take();

        let Ok(events) = *res else {
            return;
        };
        if item.flags.intersects(Flags::CLOSING | Flags::RD_EOF) {
            return;
        }
        #[cfg(feature = "trace")]
        log::trace!("{}: PollClosed({id}) {events:#x}", item.ctx.tag());

        if events & libc::POLLERR as usize == 0 {
            item.flags.insert(Flags::RD_CLOSED);
            item.ctx.read_closed();
            return;
        }

        // A receive reports the error itself, after the input that is still
        // queued. If it stops at read backpressure before that, the poll is
        // submitted again
        let paused =
            item.flags.contains(Flags::RD_CANCELING) && !item.flags.contains(Flags::RD_REISSUE);
        if item.rd_op.is_none() || paused {
            let res = Err(match item.io.take_error() {
                Ok(Some(err)) => err,
                // the canceled receive took the error
                _ => io::ErrorKind::ConnectionReset.into(),
            });
            item.flags.insert(eof_flags(&res));
            item.ctx.stop(res.err());
        }
    }

    fn drop_stream(&mut self, id: StreamId, api: &ReactorApi) {
        // Dropping while `StreamOps` handling event
        let Some(item) = self.streams.get_mut(id) else {
            return;
        };
        log::trace!("{}: Close ({:?})", item.tag(), item.fd());

        item.flags.insert(Flags::CLOSING | Flags::CLOSED);

        // `Close` only removes the descriptor or the slot from its table,
        // in-flight operations keep the socket open, so no FIN or RST is sent
        // until they complete. Operations are canceled by id, which does not
        // depend on the descriptor still being present in the table.
        if let Some(op) = item.rd_op
            && !item.flags.contains(Flags::RD_CANCELING)
        {
            item.flags.insert(Flags::RD_CANCELING);
            api.cancel(op.get());
        }
        if let Some(op) = item.wr_op
            && !item.flags.contains(Flags::WR_CANCELING)
        {
            item.flags.insert(Flags::WR_CANCELING);
            api.cancel(op.get());
        }
        if let Some(op) = item.poll_op {
            api.cancel(op.get());
        }

        let fd = item.fd();
        if !item
            .flags
            .intersects(Flags::PREPARED | Flags::RD_RESET | Flags::NO_LINGER)
            && lingers(fd.0)
        {
            // With a linger timeout the close that drops the last reference to
            // the socket waits for unsent output, on the thread that drops it:
            // the reactor, for a `Close` or for the completion of an operation.
            // The descriptor is closed in the blocking pool instead, once the
            // canceled operations completed and the slot is closed.
            item.flags.insert(Flags::LINGER);
            if let Some(slot) = item.slot {
                let op_id = self.add_operation(Operation::Close { id });
                // SAFETY: the entry holds no pointers, the close owns the slot
                unsafe {
                    api.submit(op_id, move |entry| {
                        opcode::Close::new(entry, Fixed(slot));
                    });
                }
            }
            self.lingering.push(id);
            self.close_lingering();
            return;
        }
        let Some(slot) = item.slot else {
            // Nothing waits for the close of a plain descriptor, the socket
            // is never used again, so the stream is released right away.
            // SAFETY: the entry holds no pointers, the close owns the
            // descriptor, the socket is forgotten below and nothing else
            // closes it
            unsafe {
                api.submit_detached(move |entry| {
                    opcode::Close::new(entry, fd);
                });
            }
            if item.flags.contains(Flags::DROPPED_SEC) {
                let item = self.streams.remove(id);
                mem::forget(item.io);
            } else {
                item.flags.insert(Flags::DROPPED_PRI);
            }
            return;
        };
        let op_id = self.add_operation(Operation::Close { id });
        // SAFETY: the entries hold no pointers, the closes own the slot
        // and the descriptor
        unsafe {
            api.submit(op_id, move |entry| {
                opcode::Close::new(entry, Fixed(slot));
            });
            // the slot and the descriptor each hold a reference to the
            // socket, only the close of the slot frees a resource, its
            // completion releases the slot
            api.submit_detached(move |entry| {
                opcode::Close::new(entry, fd);
            });
        }
    }

    fn drop_weak_stream(&mut self, id: StreamId) {
        // Dropping while `StreamOps` handling event
        let Some(item) = self.streams.get_mut(id) else {
            return;
        };
        if item.flags.contains(Flags::DROPPED_PRI) {
            // io is closed already, remove from storage
            let item = self.streams.remove(id);
            mem::forget(item.io);
        } else {
            item.flags.insert(Flags::DROPPED_SEC);
        }
    }

    /// Closes the descriptors of dropped streams with a linger timeout once
    /// nothing else refers to their socket, see `drop_stream`.
    ///
    /// An operation holds its own reference to the socket until it completes,
    /// the slot until its `Close` completed. A zero-copy notification holds
    /// none. The close in the blocking pool then drops the last reference.
    fn close_lingering(&mut self) {
        let streams = &mut self.streams;
        self.lingering.retain(|&id| {
            let Some(item) = streams.get_mut(id) else {
                return false;
            };
            if item.rd_op.is_some()
                || item.wr_op.is_some()
                || item.poll_op.is_some()
                || item.slot.is_some()
            {
                return true;
            }
            item.flags.remove(Flags::LINGER);
            if item.flags.contains(Flags::DROPPED_SEC) {
                let item = streams.remove(id);
                crate::helpers::close_in_pool(item.io.into());
            } else {
                // SAFETY: the dropped stream owns the fd, and the entry's
                // socket is forgotten once it is removed as `DROPPED_PRI`, so
                // nothing else closes it
                let fd = unsafe { OwnedFd::from_raw_fd(item.fd().0) };
                crate::helpers::close_in_pool(fd);
                item.flags.insert(Flags::DROPPED_PRI);
            }
            false
        });
    }
}

impl Drop for StreamOpsInner {
    fn drop(&mut self) {
        if let Some(st) = self.storage.get_mut()
            && let Some(ring) = &mut st.bufs
            && let Err(e) = ring.unregister(&self.api)
        {
            log::error!("Cannot unregister provided buffer ring: {e:?}");
        }
    }
}

impl StreamOpsInner {
    /// Runs `f` with the storage.
    ///
    /// # Panics
    ///
    /// Panics if the storage is already in use, a re-entrant call.
    fn with<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut StreamOpsStorage) -> R,
    {
        self.try_with(f)
            .expect("io-uring stream storage is in use, re-entrant call")
    }

    /// Runs `f` with the storage, returns `None` if it is already in use.
    ///
    /// Aborts the process if `f` panics. The storage owns buffers and sockets
    /// of in-flight operations, dropping it while unwinding would release
    /// memory the kernel still writes to.
    fn try_with<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(&mut StreamOpsStorage) -> R,
    {
        let mut storage = self.storage.take()?;
        // declared after `storage`, so it is dropped first while unwinding
        let guard = ntex_rt::AbortOnUnwind("io-uring stream operation panicked");
        let result = f(&mut storage);
        guard.disarm();
        self.storage.set(Some(storage));
        Some(result)
    }

    /// Publishes replenished provided buffers, retires drained rings, releases
    /// streams dropped while the storage was in use, and closes lingering
    /// descriptors nothing refers to anymore.
    fn tick(&self) {
        self.try_with(|storage| {
            if let Some(bufs) = &mut storage.bufs {
                bufs.tick(&self.api);
            }
            while let Some(id) = self.delayed_feed.pop() {
                match id {
                    IdType::Stream(id) => storage.drop_stream(id, &self.api),
                    IdType::Weak(id) => storage.drop_weak_stream(id),
                }
            }
            if !storage.lingering.is_empty() {
                storage.close_lingering();
            }
        });
    }
}

impl StreamItem {
    fn fd(&self) -> Fd {
        Fd(self.io.as_raw_fd())
    }

    fn tag(&self) -> &'static str {
        self.ctx.tag()
    }
}

impl StreamCtl {
    /// Shuts the connection down and cancels its receive.
    ///
    /// Nothing is submitted for the stream anymore. The `Close` that releases
    /// the descriptor is submitted when this handle drops.
    pub(crate) fn shutdown(&self, terminate: bool) -> io::Result<()> {
        if terminate {
            // The connection was force-closed, so it is released without the
            // graceful close: the receive queue is not drained and no
            // `shutdown(2)` is called. The socket is aborted instead, so that
            // the peer sees an RST and cannot mistake a truncated stream for a
            // complete one. Dropping this handle submits the `Close` that
            // releases the descriptor.
            self.inner.with(|storage| {
                storage.pause_read(self.id, &self.inner.api);
                let item = &mut storage.streams[self.id];
                item.flags.insert(Flags::CLOSING);
                // SAFETY: the stream entry owns the fd until this handle is dropped
                let aborted = unsafe {
                    crate::helpers::with_sock_ref(item.fd().0, crate::helpers::abort_socket)
                };
                if aborted {
                    item.flags.insert(Flags::NO_LINGER);
                }
            });
            return Ok(());
        }

        self.inner.with(|storage| {
            storage.pause_read(self.id, &self.inner.api);
            #[cfg(feature = "trace")]
            log::trace!(
                "{}: Shutdown ({:?})",
                storage.streams[self.id].ctx.tag(),
                self.id
            );
            let item = &mut storage.streams[self.id];
            item.flags.insert(Flags::CLOSING);
            if item.flags.contains(Flags::RD_RESET) {
                // the socket is closed, `shutdown(2)` would only return `ENOTCONN`
                return Ok(());
            }
            if item.flags.contains(Flags::RD_EOF | Flags::PREPARED) {
                // the peer ended its output and nothing else refers to the
                // socket, so the `Close` submitted when this handle drops sends
                // the FIN after the queued output
                return Ok(());
            }
            let fd = item.fd().0;
            let drain = item.rd_op.is_none() && !item.flags.contains(Flags::RD_EOF);
            // `shutdown(2)` is called directly: io-uring always runs its
            // `Shutdown` opcode on an io-wq worker thread, which costs a thread
            // wakeup and preempts the reactor for every closed connection.
            // Write readiness reports `Close` only after every send completed,
            // so no queued send can be overtaken.
            // SAFETY: the stream entry owns the fd until this handle is dropped
            unsafe {
                crate::helpers::with_sock_ref(fd, |sock| {
                    if drain {
                        // `pause_read()` above only submits a cancel, so a recv
                        // can still be in flight; draining now would race it.
                        // Nothing is lost by skipping, that recv empties the
                        // queue itself. After eof or a reset the queue is empty
                        // and the peer cannot send more, nothing is left to drain.
                        crate::helpers::drain_socket(sock);
                    }
                    crate::helpers::shutdown_result(sock.shutdown(std::net::Shutdown::Both))
                })
            }
        })
    }

    /// Waits until the receive canceled by `shutdown()` returned unread input.
    ///
    /// A receive takes the connection's read buffer to extend it in place, so
    /// input buffered before, such as a partial frame, is only readable again
    /// once the kernel is done with the buffer. A receive that holds no such
    /// input is not waited for.
    pub(crate) fn poll_input_returned(&self, cx: &mut Context<'_>) -> Poll<()> {
        self.inner.with(|storage| {
            if let Some(item) = storage.streams.get_mut(self.id)
                && let Some(op) = item.rd_op
                && let Some(Some(Operation::Recv { buf, .. })) = storage.ops.get(op.get() as usize)
                && !buf.is_empty()
            {
                match item.waker {
                    Some(ref w) if w.will_wake(cx.waker()) => {}
                    _ => item.waker = Some(cx.waker().clone()),
                }
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
    }

    pub(crate) fn resume_read(&self) {
        self.inner
            .with(|st| st.recv(self.id, false, &self.inner.api));
    }

    pub(crate) fn resume_write(&self) {
        self.inner.with(|st| st.send(self.id, &self.inner.api));
    }

    pub(crate) fn pause_read(&self) {
        self.inner.with(|storage| {
            storage.pause_read(self.id, &self.inner.api);
            storage.watch_close(self.id, &self.inner.api);
        });
    }
}

impl Drop for StreamCtl {
    fn drop(&mut self) {
        let dropped = self
            .inner
            .try_with(|storage| storage.drop_stream(self.id, &self.inner.api));
        if dropped.is_none() {
            self.inner.delayed_feed.push(IdType::Stream(self.id));
        }
    }
}

impl WeakStreamCtl {
    /// Runs `f` with the socket.
    ///
    /// Returns `None` if the stream is closing or gone, or if called while
    /// the storage is in use, from a filter that processes received data
    /// for example. The descriptor of a closing stream is closed by the
    /// kernel, its number can belong to another file already.
    pub(crate) fn with_io<F, R>(&self, f: F) -> Option<R>
    where
        F: FnOnce(&Socket) -> R,
    {
        self.inner
            .try_with(|storage| {
                storage
                    .streams
                    .get(self.id)
                    .filter(|item| !item.flags.contains(Flags::CLOSING))
                    .map(|item| f(&item.io))
            })
            .flatten()
    }

    /// Submits a send for buffered output, without the write task.
    ///
    /// The write status is reported once the transport took the output or
    /// has nothing to take, so the write task stays paused; the send
    /// completion continues writing. Does nothing if the stream is closing
    /// or gone, or if called while the storage is in use, the write task
    /// sends the output then.
    pub(crate) fn write(&self, ctx: &IoContext) {
        let submitted = self.inner.try_with(|storage| {
            storage.send(self.id, &self.inner.api);
            storage
                .streams
                .get(self.id)
                .is_some_and(|item| !item.flags.contains(Flags::CLOSING))
        });
        if submitted == Some(true) {
            ctx.update_write_status(Ok(0));
        }
    }
}

impl Drop for WeakStreamCtl {
    fn drop(&mut self) {
        let dropped = self
            .inner
            .try_with(|storage| storage.drop_weak_stream(self.id));
        if dropped.is_none() {
            self.inner.delayed_feed.push(IdType::Weak(self.id));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::net::UnixStream;

    use ntex_io::{Handle, Io, IoConfig, IoStream};
    use ntex_service::cfg::SharedCfg;

    use super::*;

    thread_local! {
        /// `MSG_*` flags of multishot receives, an invalid one makes the
        /// kernel reject them
        pub(super) static RECV_MULTI_FLAGS: Cell<i32> = const { Cell::new(0) };
    }

    struct TestStream {
        socket: Socket,
        ops: StreamOps,
        prepared: bool,
        ctl: Rc<Cell<Option<StreamCtl>>>,
    }

    struct TestHandle {
        ctl: WeakStreamCtl,
    }

    /// Descriptor of the stream's socket, queried through `WeakStreamCtl::with_io`.
    #[derive(Clone, Copy, Debug, PartialEq)]
    struct TestFd(RawFd);

    impl Handle for TestHandle {
        fn query(&self, id: std::any::TypeId) -> Option<Box<dyn std::any::Any>> {
            if id == std::any::TypeId::of::<TestFd>() {
                self.ctl
                    .with_io(|io| Box::new(TestFd(io.as_raw_fd())) as Box<dyn std::any::Any>)
            } else {
                None
            }
        }
    }

    impl IoStream for TestStream {
        fn start(self, ctx: IoContext) -> Box<dyn Handle> {
            let (ctl, weak) = self.ops.register(self.socket, ctx, false, self.prepared);
            self.ctl.set(Some(ctl));
            Box::new(TestHandle { ctl: weak })
        }
    }

    /// Registers one end of a socket pair, returns the peer as well.
    fn register(ops: &StreamOps) -> (Io, StreamCtl, UnixStream) {
        register_with(ops, SharedCfg::default())
    }

    /// Registers one end of a socket pair with `cfg`, returns the peer as well.
    fn register_with(ops: &StreamOps, cfg: impl Into<SharedCfg>) -> (Io, StreamCtl, UnixStream) {
        new_stream(ops, cfg.into(), false)
    }

    /// Registers one end of a socket pair as a prepared stream, returns the peer
    /// as well.
    fn register_prepared(ops: &StreamOps) -> (Io, StreamCtl, UnixStream) {
        new_stream(ops, SharedCfg::default(), true)
    }

    fn new_stream(ops: &StreamOps, cfg: SharedCfg, prepared: bool) -> (Io, StreamCtl, UnixStream) {
        let (socket, peer) = UnixStream::pair().unwrap();
        let (io, ctl) = register_socket(ops, socket.into(), cfg, prepared);
        (io, ctl, peer)
    }

    fn register_socket(
        ops: &StreamOps,
        socket: Socket,
        cfg: SharedCfg,
        prepared: bool,
    ) -> (Io, StreamCtl) {
        let ctl = Rc::new(Cell::new(None));
        let io = Io::new(
            TestStream {
                socket,
                prepared,
                ops: ops.clone(),
                ctl: ctl.clone(),
            },
            cfg,
        );
        (io, ctl.take().unwrap())
    }

    /// Connected TCP sockets, the first one is non-blocking.
    fn tcp_pair() -> (Socket, std::net::TcpStream) {
        let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let sock = std::net::TcpStream::connect(lst.local_addr().unwrap()).unwrap();
        let (peer, _) = lst.accept().unwrap();
        sock.set_nonblocking(true).unwrap();
        (sock.into(), peer)
    }

    /// Submits and dispatches until `f` returns `true`, panics after 5 s.
    fn dispatch_until(reactor: &Reactor, mut f: impl FnMut() -> bool) {
        for _ in 0..500 {
            reactor.submit_and_dispatch();
            if f() {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(10));
        }
        panic!("condition was not reached");
    }

    /// Returns `true` if the receive of stream `id` is an operation matching `f`.
    fn rd_op_is(ops: &StreamOps, id: StreamId, f: impl Fn(&Operation) -> bool) -> bool {
        ops.0.with(|st| {
            st.streams[id]
                .rd_op
                .and_then(|op| st.ops[op.get() as usize].as_ref())
                .is_some_and(f)
        })
    }

    /// Registers a stream as `register` does and counts receives up to
    /// `FIXED_FILES_AFTER`, so its socket gets a slot if one is free.
    fn register_fixed(ops: &StreamOps) -> (Io, StreamCtl, UnixStream) {
        let (io, ctl, peer) = register(ops);
        count_recvs(ops, ctl.id);
        (io, ctl, peer)
    }

    /// Counts receives of stream `id` up to `FIXED_FILES_AFTER`, so its socket
    /// gets a slot if one is free.
    fn count_recvs(ops: &StreamOps, id: StreamId) {
        ops.0.with(|st| {
            for _ in 0..FIXED_FILES_AFTER {
                st.files.count_recv(&ops.0.api, &mut st.streams[id]);
            }
        });
    }

    /// Registers a TCP stream whose socket has a 5 s linger timeout and a full
    /// send buffer, returns the peer and the number of bytes sent.
    fn register_lingering(ops: &StreamOps) -> (Io, StreamCtl, std::net::TcpStream, usize) {
        let (sock, peer) = tcp_pair();
        sock.set_linger(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        let chunk = vec![0u8; 65536];
        let mut sent = 0;
        loop {
            match sock.send(&chunk) {
                Ok(n) => sent += n,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                Err(e) => panic!("{e:?}"),
            }
        }
        let (io, ctl) = register_socket(ops, sock, SharedCfg::default(), false);
        (io, ctl, peer, sent)
    }

    /// Reads `peer` to eof with a 10 s timeout, returns the number of bytes read.
    fn read_to_eof(peer: &mut std::net::TcpStream) -> usize {
        peer.set_read_timeout(Some(std::time::Duration::from_secs(10)))
            .unwrap();
        let mut received = Vec::new();
        std::io::Read::read_to_end(peer, &mut received).unwrap();
        received.len()
    }

    /// Returns the id of the first stored operation that matches `f`.
    fn find_op(ops: &StreamOps, f: impl Fn(&Operation) -> bool) -> Option<usize> {
        ops.0.with(|st| {
            st.ops
                .iter()
                .find_map(|(op_id, op)| op.as_ref().filter(|op| f(op)).map(|_| op_id))
        })
    }

    /// Reads `peer` with a 5 s timeout, `true` on eof.
    fn peer_closed(peer: &mut UnixStream) -> bool {
        peer.set_read_timeout(Some(std::time::Duration::from_secs(5)))
            .unwrap();
        std::io::Read::read(peer, &mut [0; 8]).unwrap() == 0
    }

    /// STATEMENT: The file table size defaults to 16384 slots, follows
    /// `NTEX_URING_FIXED_FILES`, and never exceeds the open file limit or the kernel
    /// limit.
    ///
    /// HOW:
    /// - Parse no value, a blank and an invalid value, check the default.
    /// - Parse no value with an open file limit of 1024, check the default is clamped.
    /// - Parse `0`, a value within the limit and values above the open file limit or
    ///   the kernel limit, check each result.
    #[test]
    fn fixed_files_cap_from_env() {
        assert_eq!(parse_cap(None, 1 << 20), 16384);
        assert_eq!(parse_cap(Some(" "), 1 << 20), 16384);
        assert_eq!(parse_cap(Some("many"), 1 << 20), 16384);
        assert_eq!(parse_cap(None, 1024), 1024);
        assert_eq!(parse_cap(Some("0"), 1024), 0);
        assert_eq!(parse_cap(Some(" 100 "), 1024), 100);
        assert_eq!(parse_cap(Some("4096"), 1024), 1024);
        assert_eq!(parse_cap(Some("4000000"), u64::MAX), 1 << 20);
    }

    /// STATEMENT: A stream's slot in the registered file table is reused only after
    /// the `Close` of the slot completed, and closing the stream closes its descriptor
    /// as well.
    ///
    /// HOW:
    /// - Register a stream, count its receives up to the threshold and check it got a
    ///   slot.
    /// - Drop its control, register another stream the same way before submitting and
    ///   check it got another slot.
    /// - Submit and dispatch, check the slot is free and the peer reads eof, so the
    ///   detached close of the descriptor ran as well.
    /// - Register a third stream the same way and check it got the slot.
    #[ntex::test]
    async fn slot_reused_after_its_close() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        if ops.0.with(|st| st.files.cap) == 0 {
            // kernel without sparse file tables
            return;
        }

        let (io, ctl, mut peer) = register_fixed(&ops);
        let id = ctl.id;
        let slot = ops.0.with(|st| st.streams[id].slot).unwrap();

        drop(ctl);
        let (_io2, ctl2, _peer2) = register_fixed(&ops);
        let other = ops.0.with(|st| st.streams[ctl2.id].slot);
        assert!(other.is_some_and(|other| other != slot));

        reactor.submit_and_dispatch();
        assert!(
            ops.0
                .with(|st| st.streams[id].slot.is_none() && st.files.free == [slot])
        );
        assert!(peer_closed(&mut peer));
        drop(io);

        let (_io3, ctl3, _peer3) = register_fixed(&ops);
        assert_eq!(ops.0.with(|st| st.streams[ctl3.id].slot), Some(slot));
    }

    /// STATEMENT: A stream reaching the receive threshold while the file table is full
    /// keeps its descriptor, which a detached `Close` closes.
    ///
    /// HOW:
    /// - Register a stream with a slot, then shrink the table to the slots handed out.
    /// - Register another stream, count its receives up to the threshold and check it
    ///   has no slot.
    /// - Drop its control and check no `Close` operation was stored for it.
    /// - Submit and dispatch, check nothing is in flight and the peer reads eof.
    #[ntex::test]
    async fn full_table_falls_back_to_descriptor() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        if ops.0.with(|st| st.files.cap) == 0 {
            // kernel without sparse file tables
            return;
        }

        let (_io, _ctl, _peer) = register_fixed(&ops);
        ops.0.with(|st| st.files.cap = st.files.next);
        let (_io2, ctl2, mut peer2) = register_fixed(&ops);
        let id = ctl2.id;
        assert!(ops.0.with(|st| st.streams[id].slot.is_none()));

        drop(ctl2);
        assert!(find_op(&ops, |op| matches!(op, Operation::Close { .. })).is_none());
        reactor.submit_and_dispatch();
        assert_eq!(ops.0.with(|st| st.ops.len()), 1);
        assert!(peer_closed(&mut peer2));
    }

    /// STATEMENT: A stream without a slot in the file table is closed by a detached
    /// `Close`: dropping its control stores no operation, keeps the descriptor open
    /// until the kernel closes it, hides the socket from `with_io` and removes the
    /// stream once its control and its `Io` are both gone, in either order.
    ///
    /// HOW:
    /// - For both drop orders: register a stream, resume reading so a receive is
    ///   in flight, and check `with_io` reports its descriptor.
    /// - Control first: drop the control, check no `Close` operation was stored,
    ///   the stream is kept and `with_io` reports nothing, then drop the `Io`.
    ///   `Io` first: drop the `Io`, then the control.
    /// - Check the stream is removed and its descriptor is still open.
    /// - Dispatch until the canceled receive completed, then check nothing is in
    ///   flight and the peer reads eof.
    #[ntex::test]
    async fn dropped_stream_without_slot_closes_detached() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };

        for ctl_first in [true, false] {
            let (io, ctl, mut peer) = register(&ops);
            let id = ctl.id;
            ctl.resume_read();
            let fd = ops.0.with(|st| {
                assert!(st.streams[id].slot.is_none() && st.streams[id].rd_op.is_some());
                st.streams[id].fd().0
            });
            assert_eq!(io.query::<TestFd>().get(), Some(TestFd(fd)));

            if ctl_first {
                drop(ctl);
                assert!(find_op(&ops, |op| matches!(op, Operation::Close { .. })).is_none());
                assert!(ops.0.with(|st| st.streams.get(id).is_some()));
                assert_eq!(io.query::<TestFd>().get(), None);
                drop(io);
            } else {
                drop(io);
                drop(ctl);
            }
            handler.tick();
            assert!(ops.0.with(|st| st.streams.get(id).is_none()));
            // SAFETY: `F_GETFD` only reads the descriptor flags
            assert_ne!(unsafe { libc::fcntl(fd, libc::F_GETFD) }, -1);

            dispatch_until(&reactor, || ops.0.with(|st| st.ops.len()) == 1);
            assert!(peer_closed(&mut peer));
        }
    }

    /// STATEMENT: Cleanup at runtime stop closes a socket of a live stream even though
    /// its slot in the file table holds a reference to it.
    ///
    /// HOW:
    /// - Register a stream, count its receives up to the threshold and check it got a
    ///   slot.
    /// - Run the handler cleanup while the stream is alive.
    /// - Read the peer with a 5 s timeout and expect eof.
    #[ntex::test]
    async fn cleanup_closes_registered_socket() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        if ops.0.with(|st| st.files.cap) == 0 {
            // kernel without sparse file tables
            return;
        }
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };

        let (_io, ctl, mut peer) = register_fixed(&ops);
        assert!(ops.0.with(|st| st.streams[ctl.id].slot.is_some()));
        handler.cleanup();

        assert!(peer_closed(&mut peer));
    }

    /// STATEMENT: Cleanup at runtime stop closes the socket of a stream that was shut
    /// down but not dropped yet, its `Close` was not submitted.
    ///
    /// HOW:
    /// - Register a stream and force-close it, which does not shut the socket down.
    /// - Run the handler cleanup while the control is alive.
    /// - Read the peer with a 5 s timeout and expect eof.
    #[ntex::test]
    async fn cleanup_closes_shut_down_socket() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };

        let (_io, ctl, mut peer) = register(&ops);
        ctl.shutdown(true).unwrap();
        handler.cleanup();

        assert!(peer_closed(&mut peer));
    }

    /// STATEMENT: A receive that completes after the shutdown returns the input its
    /// buffer held before and drops the input it received. Only a receive that holds
    /// such input is waited for.
    ///
    /// HOW:
    /// - Register a stream, submit a receive without buffered input, shut the stream
    ///   down and check there is nothing to wait for.
    /// - Register another stream with "ab" in the read buffer and submit a receive,
    ///   which takes the buffer.
    /// - Shut the stream down and check the wait is pending.
    /// - Complete the receive with 3 bytes and more input queued: the wait is over, no
    ///   other receive is submitted and the `Io` holds "ab".
    #[ntex::test]
    async fn receive_completed_after_shutdown_returns_unread_input() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };
        let mut cx = Context::from_waker(Waker::noop());

        let (_io, ctl, _peer) = register(&ops);
        ctl.resume_read();
        ctl.shutdown(false).unwrap();
        assert!(ctl.poll_input_returned(&mut cx).is_ready());

        let (io, ctl, _peer) = register(&ops);
        io.with_read_dst(|buf| buf.extend_from_slice(b"ab"));
        ctl.resume_read();
        assert_eq!(io.read_dst_size(), 0);
        let rd_op = ops.0.with(|st| st.streams[ctl.id].rd_op.unwrap());

        ctl.shutdown(false).unwrap();
        assert!(ctl.poll_input_returned(&mut cx).is_pending());

        // `IORING_CQE_F_SOCK_NONEMPTY`
        handler.completed(rd_op.get() as usize, 1 << 2, Ok(3));
        assert!(ctl.poll_input_returned(&mut cx).is_ready());
        assert!(ops.0.with(|st| st.streams[ctl.id].rd_op.is_none()));
        assert!(io.with_read_dst(|buf| buf[..] == b"ab"[..]));
    }

    /// STATEMENT: The descriptor of a dropped stream whose socket has a linger timeout
    /// is closed in the blocking pool once no receive, no poll and no slot refers to
    /// the socket: the reactor does not wait for the unsent output, which still
    /// reaches the peer.
    ///
    /// HOW:
    /// - Register a TCP stream with a 5 s linger timeout and a full send buffer, once
    ///   with a receive in flight, once with reads paused, so it polls for the peer's
    ///   close, and once with a slot in the file table.
    /// - Receive and poll: drop the control first. Slot: drop the `Io` first, then the
    ///   control. Check the stream waits in the lingering list.
    /// - Dispatch until nothing is in flight and the list is empty, expect it to take
    ///   less than 1 s.
    /// - Drop the `Io`, check the stream is removed, read the peer to eof and expect
    ///   every byte that was sent.
    #[ntex::test]
    async fn lingering_close_runs_in_blocking_pool() {
        use std::time::{Duration, Instant};

        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        // a kernel without sparse file tables gives no slots
        let fixed_files = ops.0.with(|st| st.files.cap) != 0;

        for (fixed, paused) in [(false, false), (false, true), (true, false)] {
            if fixed && !fixed_files {
                continue;
            }
            let (io, ctl, mut peer, sent) = register_lingering(&ops);
            let id = ctl.id;
            if paused {
                ctl.pause_read();
                assert!(ops.0.with(|st| st.streams[id].poll_op.is_some()));
            } else if fixed {
                count_recvs(&ops, id);
                assert!(ops.0.with(|st| st.streams[id].slot.is_some()));
            } else {
                ctl.resume_read();
                assert!(ops.0.with(|st| st.streams[id].rd_op.is_some()));
            }

            let start = Instant::now();
            let io = if fixed {
                drop(io);
                None
            } else {
                Some(io)
            };
            drop(ctl);
            assert!(ops.0.with(|st| st.lingering == [id]));
            dispatch_until(&reactor, || {
                ops.0
                    .with(|st| st.ops.len() == 1 && st.lingering.is_empty())
            });
            assert!(
                start.elapsed() < Duration::from_secs(1),
                "close waited on the reactor"
            );

            drop(io);
            assert!(ops.0.with(|st| st.streams.get(id).is_none()));
            assert_eq!(read_to_eof(&mut peer), sent);
        }
    }

    /// STATEMENT: Dropping a stream queries the linger timeout of its socket only if
    /// the application could have set one: not for a prepared stream, an aborted
    /// stream or a reset connection.
    ///
    /// HOW:
    /// - Drop the control of a registered stream and expect one query.
    /// - Drop the control of a prepared stream and expect none.
    /// - Abort a stream with a terminating shutdown, drop its control and expect none.
    /// - Complete the receive of a stream with `ECONNRESET`, drop its control and
    ///   expect none.
    #[ntex::test]
    async fn linger_queried_only_when_application_could_set_it() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };
        let queries = || LINGER_QUERIES.with(Cell::get);

        let (_io1, ctl, _peer1) = register(&ops);
        let before = queries();
        drop(ctl);
        assert_eq!(queries(), before + 1);

        let (_io2, ctl, _peer2) = register_prepared(&ops);
        let before = queries();
        drop(ctl);
        assert_eq!(queries(), before);

        let (_io3, ctl, _peer3) = register(&ops);
        ctl.shutdown(true).unwrap();
        let before = queries();
        drop(ctl);
        assert_eq!(queries(), before);

        // the faked completion leaves the kernel's receive in flight, nothing is
        // dispatched after it
        let (_io4, ctl, _peer4) = register(&ops);
        ctl.resume_read();
        let rd_op = ops.0.with(|st| st.streams[ctl.id].rd_op.unwrap());
        let res = Err(io::Error::from_raw_os_error(libc::ECONNRESET));
        handler.completed(rd_op.get() as usize, 0, res);
        let before = queries();
        drop(ctl);
        assert_eq!(queries(), before);
    }

    /// STATEMENT: Cleanup at runtime stop closes the descriptor of a dropped stream
    /// with a linger timeout that still waits for the `Close` of its slot.
    ///
    /// HOW:
    /// - Register a TCP stream with a linger timeout, a full send buffer and a slot in
    ///   the file table.
    /// - Drop its control and check the stream waits in the lingering list.
    /// - Run the handler cleanup without dispatching the `Close`.
    /// - Read the peer to eof and expect every byte that was sent.
    #[ntex::test]
    async fn cleanup_closes_lingering_socket() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        if ops.0.with(|st| st.files.cap) == 0 {
            // kernel without sparse file tables
            return;
        }
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };

        let (_io, ctl, mut peer, sent) = register_lingering(&ops);
        let id = ctl.id;
        count_recvs(&ops, id);
        assert!(ops.0.with(|st| st.streams[id].slot.is_some()));
        drop(ctl);
        assert!(ops.0.with(|st| st.lingering == [id]));
        handler.cleanup();

        assert_eq!(read_to_eof(&mut peer), sent);
    }

    /// STATEMENT: A receive counted after its stream was dropped, as a late ring
    /// completion counts it, does not register the socket in the file table: a
    /// lingering stream is still closed in the blocking pool, and a plain stream whose
    /// descriptor was closed already does not disable the table.
    ///
    /// HOW:
    /// - Register a TCP stream with a linger timeout and a full send buffer, resume
    ///   reading and set its receive count one below the threshold.
    /// - Drop its control, check it waits in the lingering list, count one more
    ///   receive and check it has no slot.
    /// - Dispatch until nothing is in flight and the list is empty, drop the `Io`,
    ///   check the stream is removed and the peer reads every byte that was sent.
    /// - Register a stream over a socket pair, set its receive count the same way and
    ///   drop its control while its `Io` is alive.
    /// - Submit and dispatch its detached `Close`, check the peer reads eof, then
    ///   count one more receive and check it has no slot and the table size is
    ///   unchanged.
    #[ntex::test]
    async fn closing_stream_gets_no_slot() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let cap = ops.0.with(|st| st.files.cap);
        if cap == 0 {
            // kernel without sparse file tables
            return;
        }
        let almost_fixed = |id: StreamId| {
            ops.0
                .with(|st| st.streams[id].recvs = FIXED_FILES_AFTER - 1);
        };
        let late_recv = |id: StreamId| {
            ops.0.with(|st| {
                st.files.count_recv(&ops.0.api, &mut st.streams[id]);
                st.streams[id].slot
            })
        };

        let (io, ctl, mut peer, sent) = register_lingering(&ops);
        let id = ctl.id;
        ctl.resume_read();
        almost_fixed(id);
        drop(ctl);
        assert!(ops.0.with(|st| st.lingering == [id]));
        assert_eq!(late_recv(id), None);
        dispatch_until(&reactor, || {
            ops.0
                .with(|st| st.ops.len() == 1 && st.lingering.is_empty())
        });
        drop(io);
        assert!(ops.0.with(|st| st.streams.get(id).is_none()));
        assert_eq!(read_to_eof(&mut peer), sent);

        let (_io, ctl, mut peer) = register(&ops);
        let id = ctl.id;
        almost_fixed(id);
        drop(ctl);
        reactor.submit_and_dispatch();
        assert!(peer_closed(&mut peer));
        assert_eq!(late_recv(id), None);
        assert_eq!(ops.0.with(|st| st.files.cap), cap);
    }

    /// STATEMENT: A stream reads through its descriptor until its `FIXED_FILES_AFTER`th
    /// received input registers the socket in the file table, the ring receive armed
    /// before the registration keeps delivering input.
    ///
    /// HOW:
    /// - Register a stream over a socket pair and resume reading.
    /// - Before each input below the threshold, check the stream has no slot, then
    ///   write one byte from the peer and dispatch until the `Io` holds it.
    /// - Write the threshold byte the same way and check the stream has a slot now.
    /// - Write one more byte and check the `Io` receives it.
    #[ntex::test]
    async fn socket_registered_on_threshold_receive() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        if ops.0.with(|st| st.files.cap) == 0 {
            // kernel without sparse file tables
            return;
        }
        let receive = |peer: &mut UnixStream, io: &Io, len: usize| {
            std::io::Write::write_all(peer, b"x").unwrap();
            dispatch_until(&reactor, || io.read_dst_size() == len);
        };

        let (io, ctl, mut peer) = register(&ops);
        ctl.resume_read();
        for len in 1..usize::from(FIXED_FILES_AFTER) {
            assert!(ops.0.with(|st| st.streams[ctl.id].slot.is_none()));
            receive(&mut peer, &io, len);
        }
        receive(&mut peer, &io, usize::from(FIXED_FILES_AFTER));
        assert!(ops.0.with(|st| st.streams[ctl.id].slot.is_some()));
        receive(&mut peer, &io, usize::from(FIXED_FILES_AFTER) + 1);
    }

    /// STATEMENT: A ring receive stays armed across inputs that do not pause reading,
    /// one operation delivers all of them.
    ///
    /// HOW:
    /// - Register a stream, resume reading, write one byte from the peer and dispatch
    ///   until the `Io` holds it. Skip if the kernel rejected multishot receives.
    /// - Note the stream's `RecvRing` operation.
    /// - Three times: write one byte and dispatch until the `Io` holds it, then check
    ///   the stream's receive is still that operation, no cancel of it is pending and
    ///   it is the only stored operation.
    #[ntex::test]
    async fn ring_receive_stays_armed() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        if ops.0.with(|st| st.bufs.is_none()) {
            // kernel without provided buffer rings
            return;
        }

        let (io, ctl, mut peer) = register(&ops);
        ctl.resume_read();
        std::io::Write::write_all(&mut peer, b"x").unwrap();
        dispatch_until(&reactor, || io.read_dst_size() == 1);
        if !ops.0.with(|st| st.recv_multi) {
            // kernel without limited multishot receives
            return;
        }
        let op = ops.0.with(|st| st.streams[ctl.id].rd_op);
        assert!(rd_op_is(&ops, ctl.id, |op| matches!(
            op,
            Operation::RecvRing { multi: true, .. }
        )));

        for len in 2..=4 {
            std::io::Write::write_all(&mut peer, b"x").unwrap();
            dispatch_until(&reactor, || io.read_dst_size() == len);
            assert_eq!(ops.0.with(|st| st.streams[ctl.id].rd_op), op);
            assert!(
                !ops.0
                    .with(|st| st.streams[ctl.id].flags.contains(Flags::RD_CANCELING))
            );
            // the placeholder and the receive
            assert_eq!(ops.0.with(|st| st.ops.len()), 2);
        }
    }

    /// STATEMENT: Input that turns on read backpressure ends the armed ring receive,
    /// and resuming reading arms a new one.
    ///
    /// HOW:
    /// - Register a stream with 2 bytes of read backpressure and resume reading.
    /// - Write one byte from the peer, dispatch until the `Io` holds it and check a
    ///   `RecvRing` is still armed.
    /// - Write another byte, dispatch until the stream has no receive and check the
    ///   `Io` holds both bytes and only the placeholder and the poll for the peer's
    ///   close are stored.
    /// - Resume reading and check a `RecvRing` is armed again.
    #[ntex::test]
    async fn ring_receive_ends_on_backpressure() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        if ops.0.with(|st| st.bufs.is_none()) {
            // kernel without provided buffer rings
            return;
        }
        let is_ring = |op: &Operation| matches!(op, Operation::RecvRing { .. });

        let cfg = SharedCfg::new("RECV").add(IoConfig::default().set_read_backpressure(2));
        let (io, ctl, mut peer) = register_with(&ops, cfg);
        ctl.resume_read();

        std::io::Write::write_all(&mut peer, b"a").unwrap();
        dispatch_until(&reactor, || io.read_dst_size() == 1);
        assert!(rd_op_is(&ops, ctl.id, is_ring));

        std::io::Write::write_all(&mut peer, b"b").unwrap();
        dispatch_until(&reactor, || {
            ops.0.with(|st| st.streams[ctl.id].rd_op.is_none())
        });
        assert_eq!(io.read_dst_size(), 2);
        assert!(find_op(&ops, |op| matches!(op, Operation::PollClosed { .. })).is_some());
        assert_eq!(ops.0.with(|st| st.ops.len()), 2);

        ctl.resume_read();
        assert!(rd_op_is(&ops, ctl.id, is_ring));
    }

    /// STATEMENT: Input that fills ring pages cancels the armed ring receive, the
    /// next receive goes to a buffer of its own, and input that fits a page returns
    /// to the ring. Input arrives complete and in order.
    ///
    /// HOW:
    /// - Register a stream with 1 MiB of read backpressure and resume reading.
    /// - Write 64 KiB of a byte pattern from the peer, dispatch until the `Io` holds
    ///   it and the stream's receive is a direct `Recv`.
    /// - Write one more byte, dispatch until the `Io` holds it and the receive is a
    ///   `RecvRing` again.
    /// - Check the `Io` holds the pattern followed by the byte.
    #[ntex::test]
    async fn streaming_input_switches_to_direct_receive() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        if ops.0.with(|st| st.bufs.is_none()) {
            // kernel without provided buffer rings
            return;
        }

        let cfg = SharedCfg::new("RECV").add(IoConfig::default().set_read_backpressure(1 << 20));
        let (io, ctl, mut peer) = register_with(&ops, cfg);
        ctl.resume_read();

        let mut data: Vec<u8> = (0..=250).cycle().take(64 * 1024).collect();
        std::io::Write::write_all(&mut peer, &data).unwrap();
        dispatch_until(&reactor, || {
            io.read_dst_size() == data.len()
                && rd_op_is(&ops, ctl.id, |op| matches!(op, Operation::Recv { .. }))
        });

        std::io::Write::write_all(&mut peer, b"!").unwrap();
        data.push(b'!');
        dispatch_until(&reactor, || {
            io.read_dst_size() == data.len()
                && rd_op_is(&ops, ctl.id, |op| matches!(op, Operation::RecvRing { .. }))
        });
        assert!(io.with_read_dst(|buf| buf[..] == data[..]));
    }

    /// STATEMENT: A ring receive delivers no more input than the read budget it was
    /// armed with, input beyond it stays queued in the socket.
    ///
    /// HOW:
    /// - Register a stream with 100 bytes of read backpressure and resume reading.
    /// - Write 64 KiB from the peer and dispatch until the stream has no receive and
    ///   the `Io` holds input.
    /// - Check the `Io` holds at most one ring page.
    #[ntex::test]
    async fn ring_receive_stops_at_read_budget() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let Some(page) = ops.0.with(|st| st.bufs.as_ref().map(BufRings::buf_len)) else {
            // kernel without provided buffer rings
            return;
        };

        let cfg = SharedCfg::new("RECV").add(IoConfig::default().set_read_backpressure(100));
        let (io, ctl, mut peer) = register_with(&ops, cfg);
        ctl.resume_read();

        std::io::Write::write_all(&mut peer, &vec![1u8; 64 * 1024]).unwrap();
        dispatch_until(&reactor, || {
            io.read_dst_size() > 0 && ops.0.with(|st| st.streams[ctl.id].rd_op.is_none())
        });
        assert!(io.read_dst_size() <= page as usize);
    }

    /// STATEMENT: Provided buffers consumed by ring receives are published back to the
    /// kernel on `tick`, so receiving more inputs than the ring capacity stays on ring
    /// receives without falling back to `RD_DIRECT`.
    ///
    /// HOW:
    /// - Register a stream over a socket pair and resume reading. Skip if the kernel has
    ///   no provided buffer rings.
    /// - Record the initial kernel-visible ring tail, then write and drain one byte at a
    ///   time for `entries + 32` iterations (past the ring's initial capacity).
    /// - Check every byte is received, the kernel-visible tail advanced by `entries + 32`
    ///   (proving every input used a replenished ring buffer rather than falling back to
    ///   `RD_DIRECT`), and the stream still holds an armed `RecvRing` operation.
    #[ntex::test]
    async fn ring_replenishes_buffers_on_tick() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let Some((entries, initial_tail)) = ops
            .0
            .with(|st| st.bufs.as_ref().map(|r| (r.entries(), r.kernel_tail())))
        else {
            // kernel without provided buffer rings
            return;
        };

        let (io, ctl, mut peer) = register(&ops);
        ctl.resume_read();
        let count = entries + 32;
        for _ in 0..count {
            std::io::Write::write_all(&mut peer, b"x").unwrap();
            dispatch_until(&reactor, || io.read_dst_size() == 1);
            io.with_read_dst(|buf| {
                assert_eq!(&buf[..], b"x");
                buf.clear();
            });
        }
        let tail = ops
            .0
            .with(|st| st.bufs.as_ref().map(BufRings::kernel_tail))
            .unwrap();
        assert_eq!(usize::from(tail.wrapping_sub(initial_tail)), count);
        assert!(rd_op_is(&ops, ctl.id, |op| matches!(
            op,
            Operation::RecvRing { .. }
        )));
    }

    /// STATEMENT: Sustained `ENOBUFS` on the active buffer ring doubles the ring in the
    /// kernel, migrates streams still armed on the retiring ring onto the new active
    /// ring without setting `RD_DIRECT`, unregisters the retiring ring once drained,
    /// and shrinks back down under sustained low peak utilization.
    ///
    /// HOW:
    /// - Replace the stream handler's buffer rings with a `4..=16` adaptive ring
    ///   (`shrink_enters = 4`, `shrink_window = 0`), skip if provided buffer rings are
    ///   not supported.
    /// - Register six streams over socket pairs, resume reading on all six, and submit
    ///   so all six arm `RecvRing` on the initial 4-entry `bgid0`.
    /// - Write one byte to all six peers in two separate bursts so two enters hit
    ///   `ENOBUFS`, checking the ring stays at `4` after the first burst and doubles to
    ///   `8` with a new `bgid1` after the second burst.
    /// - Keep sending single bytes to any stream still armed on `bgid0` until `bgid0`
    ///   drains and unregisters (`retiring_count == 0`), checking every stream receives
    ///   all bytes in order and re-arms on `bgid1` without `RD_DIRECT`.
    /// - Drop five streams so one remains armed on `bgid1`, send one byte per enter
    ///   until the ring halves back to `4`, then drain the retiring 8-entry ring and
    ///   verify `retiring_count == 0`.
    #[ntex::test]
    async fn ring_grows_migrates_and_shrinks_with_kernel() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let replaced = ops.0.with(|st| {
            let Some(mut old) = st.bufs.take() else {
                return false;
            };
            old.unregister(&ops.0.api).unwrap();
            st.bufs = BufRings::with_config(
                &ops.0.api,
                4,
                16,
                ntex_bytes::BytePageSize::Size4,
                4,
                std::time::Duration::ZERO,
            );
            st.bufs.is_some()
        });
        if !replaced {
            return;
        }

        let bgid0 = ops.0.with(|st| st.bufs.as_ref().unwrap().bgid());
        let mut streams: Vec<_> = (0..6).map(|_| register(&ops)).collect();
        for (_, ctl, _) in &streams {
            ctl.resume_read();
        }
        reactor.submit_and_dispatch();
        assert_eq!(ops.0.with(|st| st.bufs.as_ref().unwrap().entries()), 4);
        assert!(streams.iter().all(|(_, ctl, _)| {
            rd_op_is(
                &ops,
                ctl.id,
                |op| matches!(op, Operation::RecvRing { bgid, .. } if *bgid == bgid0),
            )
        }));

        // Burst 1: 6 simultaneous reads on a 4-entry ring produce ENOBUFS on enter 1.
        for (_, _, peer) in &mut streams {
            std::io::Write::write_all(peer, b"1").unwrap();
        }
        dispatch_until(&reactor, || {
            streams.iter().all(|(io, _, _)| io.read_dst_size() == 1)
        });
        for (io, _, _) in &streams {
            io.with_read_dst(|buf| {
                assert_eq!(&buf[..], b"1");
                buf.clear();
            });
        }
        dispatch_until(&reactor, || {
            streams.iter().all(|(_, ctl, _)| {
                rd_op_is(&ops, ctl.id, |op| matches!(op, Operation::RecvRing { .. }))
            })
        });
        assert_eq!(ops.0.with(|st| st.bufs.as_ref().unwrap().entries()), 4);

        // Burst 2: a second ENOBUFS enter doubles the ring from 4 to 8.
        for (_, _, peer) in &mut streams {
            std::io::Write::write_all(peer, b"2").unwrap();
        }
        dispatch_until(&reactor, || {
            streams.iter().all(|(io, _, _)| io.read_dst_size() == 1)
        });
        for (io, _, _) in &streams {
            io.with_read_dst(|buf| {
                assert_eq!(&buf[..], b"2");
                buf.clear();
            });
        }
        let (entries, bgid1) = ops.0.with(|st| {
            let bufs = st.bufs.as_ref().unwrap();
            (bufs.entries(), bufs.bgid())
        });
        assert_eq!(entries, 8);
        assert_ne!(bgid1, bgid0);

        // Drain every stream still armed on retiring `bgid0` until `bgid0` unregisters.
        for round in 0..16u8 {
            if ops
                .0
                .with(|st| st.bufs.as_ref().unwrap().retiring_count() == 0)
            {
                break;
            }
            let byte = [b'a' + round];
            let mut active = Vec::new();
            for (idx, (_, ctl, peer)) in streams.iter_mut().enumerate() {
                if rd_op_is(
                    &ops,
                    ctl.id,
                    |op| matches!(op, Operation::RecvRing { bgid, .. } if *bgid == bgid0),
                ) {
                    std::io::Write::write_all(peer, &byte).unwrap();
                    active.push(idx);
                }
            }
            assert_ne!(active.len(), 0);
            dispatch_until(&reactor, || {
                active
                    .iter()
                    .all(|&idx| streams[idx].0.read_dst_size() == 1)
            });
            for idx in active {
                streams[idx].0.with_read_dst(|buf| {
                    assert_eq!(&buf[..], &byte);
                    buf.clear();
                });
            }
        }
        assert_eq!(
            ops.0.with(|st| st.bufs.as_ref().unwrap().retiring_count()),
            0
        );
        for (_, ctl, _) in &streams {
            assert!(
                !ops.0
                    .with(|st| st.streams[ctl.id].flags.contains(Flags::RD_DIRECT))
            );
            assert!(rd_op_is(&ops, ctl.id, |op| {
                matches!(op, Operation::RecvRing { bgid, .. } if *bgid == bgid1)
            }));
        }

        // Keep one stream open and run single-byte enters until the 8-entry ring
        // shrinks back to 4 (peak 1 <= 8/4, >= 8 takes, >= 4 enters).
        streams.truncate(1);
        dispatch_until(&reactor, || {
            ops.0
                .with(|st| st.bufs.as_ref().unwrap().active_armed() == 1)
        });
        let (io, ctl, peer) = &mut streams[0];
        for _ in 0..16 {
            std::io::Write::write_all(peer, b"s").unwrap();
            dispatch_until(&reactor, || io.read_dst_size() == 1);
            io.with_read_dst(|buf| {
                assert_eq!(&buf[..], b"s");
                buf.clear();
            });
            if ops.0.with(|st| st.bufs.as_ref().unwrap().entries() == 4) {
                break;
            }
        }
        assert_eq!(ops.0.with(|st| st.bufs.as_ref().unwrap().entries()), 4);
        let bgid2 = ops.0.with(|st| st.bufs.as_ref().unwrap().bgid());
        assert_ne!(bgid2, bgid1);

        // Drain the retiring 8-entry ring so it unregisters cleanly.
        for _ in 0..16 {
            if ops
                .0
                .with(|st| st.bufs.as_ref().unwrap().retiring_count() == 0)
            {
                break;
            }
            std::io::Write::write_all(peer, b"d").unwrap();
            dispatch_until(&reactor, || io.read_dst_size() == 1);
            io.with_read_dst(|buf| {
                assert_eq!(&buf[..], b"d");
                buf.clear();
            });
        }
        assert_eq!(
            ops.0.with(|st| st.bufs.as_ref().unwrap().retiring_count()),
            0
        );
        assert!(rd_op_is(&ops, ctl.id, |op| {
            matches!(op, Operation::RecvRing { bgid, .. } if *bgid == bgid2)
        }));
    }

    /// STATEMENT: A multishot receive the kernel rejects is reissued as a ring receive of
    /// one input, and later ring receives on the thread take one input each.
    ///
    /// HOW:
    /// - Make multishot receives invalid with `MSG_WAITALL`, register a stream and
    ///   resume reading.
    /// - Dispatch until the stream's receive is a single-input `RecvRing` and check
    ///   multishot receives are disabled.
    /// - Write two bytes from the peer one at a time, dispatching until the `Io` holds
    ///   each, and check the `Io` holds both in order.
    #[ntex::test]
    async fn rejected_multishot_receive_falls_back_to_single_receive() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        if ops.0.with(|st| st.bufs.is_none()) {
            // kernel without provided buffer rings
            return;
        }
        RECV_MULTI_FLAGS.set(libc::MSG_WAITALL);

        let (io, ctl, mut peer) = register(&ops);
        ctl.resume_read();
        dispatch_until(&reactor, || {
            rd_op_is(&ops, ctl.id, |op| {
                matches!(op, Operation::RecvRing { multi: false, .. })
            })
        });
        assert!(!ops.0.with(|st| st.recv_multi));

        for (len, byte) in [(1, b"a"), (2, b"b")] {
            std::io::Write::write_all(&mut peer, byte).unwrap();
            dispatch_until(&reactor, || io.read_dst_size() == len);
        }
        assert!(io.with_read_dst(|buf| buf[..] == b"ab"[..]));
    }

    /// STATEMENT: A receive that ends without input after reading was paused issues no
    /// other receive, whether the buffer ring was empty, the kernel could not limit the
    /// multishot receive or it would block. The next resume issues it.
    ///
    /// HOW:
    /// - For a ring receive with `ENOBUFS`, `EINVAL` and `EAGAIN`, and a direct receive
    ///   with `EAGAIN`: enable multishot receives, register a stream, make it read into
    ///   buffers of its own for the direct receive, resume reading and check a
    ///   multishot `RecvRing` or a direct `Recv` is armed.
    /// - Pause reading, then complete the receive with that error and no buffer, as
    ///   its final completion arriving before the cancel ran.
    /// - Check the stream has no receive and the receive's operation was released
    ///   without another one being stored.
    /// - Resume reading and check the receive the error asks for is armed: a direct
    ///   `Recv` after active-ring `ENOBUFS` or a direct `EAGAIN`, a single-input
    ///   `RecvRing` after `EINVAL`, a multishot `RecvRing` after a ring `EAGAIN`.
    /// - Repeat for `ENOBUFS` on a retiring ring after growth: check `RD_DIRECT` is
    ///   not set and the next resume arms `RecvRing` on the new active `bgid`.
    #[ntex::test]
    async fn receive_ended_while_paused_is_not_reissued() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        if ops.0.with(|st| st.bufs.is_none()) {
            // kernel without provided buffer rings
            return;
        }
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };
        let is_direct = |op: &Operation| matches!(op, Operation::Recv { .. });
        let is_single = |op: &Operation| matches!(op, Operation::RecvRing { multi: false, .. });
        let is_multi = |op: &Operation| matches!(op, Operation::RecvRing { multi: true, .. });

        for (direct, err, next) in [
            (
                false,
                libc::ENOBUFS,
                &is_direct as &dyn Fn(&Operation) -> bool,
            ),
            (false, libc::EINVAL, &is_single),
            (false, libc::EAGAIN, &is_multi),
            (true, libc::EAGAIN, &is_direct),
        ] {
            // the faked completions below leave the kernel untouched, nothing is
            // dispatched
            ops.0.with(|st| st.recv_multi = true);
            let (_io, ctl, _peer) = register(&ops);
            if direct {
                ops.0
                    .with(|st| st.streams[ctl.id].flags.insert(Flags::RD_DIRECT));
            }
            ctl.resume_read();
            let armed: &dyn Fn(&Operation) -> bool = if direct { &is_direct } else { &is_multi };
            assert!(rd_op_is(&ops, ctl.id, armed));
            let rd_op = ops.0.with(|st| st.streams[ctl.id].rd_op.unwrap());

            ctl.pause_read();
            let stored = ops.0.with(|st| st.ops.len());
            let res = Err(io::Error::from_raw_os_error(err));
            handler.completed(rd_op.get() as usize, 0, res);
            assert!(
                ops.0.with(|st| st.streams[ctl.id].rd_op.is_none()),
                "{err} direct:{direct}"
            );
            assert_eq!(ops.0.with(|st| st.ops.len()), stored - 1);

            ctl.resume_read();
            assert!(rd_op_is(&ops, ctl.id, next), "{err} direct:{direct}");
        }

        // Retiring ring `ENOBUFS` while paused does not set `RD_DIRECT`; the
        // next resume re-arms `RecvRing` on the new active `bgid`.
        ops.0.with(|st| st.recv_multi = true);
        let (_io, ctl, _peer) = register(&ops);
        ctl.resume_read();
        let rd_op = ops.0.with(|st| st.streams[ctl.id].rd_op.unwrap());
        let old_bgid = ops.0.with(|st| st.bufs.as_ref().unwrap().bgid());
        // Force a ring growth so `old_bgid` moves to `retiring`.
        ops.0.with(|st| {
            let bufs = st.bufs.as_mut().unwrap();
            for _ in 0..2 {
                ops.0.api.bump_enter_gen();
                assert!(bufs.note_enobufs(old_bgid));
                bufs.tick(&ops.0.api);
            }
        });
        let new_bgid = ops.0.with(|st| st.bufs.as_ref().unwrap().bgid());
        assert_ne!(new_bgid, old_bgid);

        ctl.pause_read();
        let res = Err(io::Error::from_raw_os_error(libc::ENOBUFS));
        handler.completed(rd_op.get() as usize, 0, res);
        assert!(ops.0.with(|st| st.streams[ctl.id].rd_op.is_none()));
        assert!(
            !ops.0
                .with(|st| st.streams[ctl.id].flags.contains(Flags::RD_DIRECT))
        );

        ctl.resume_read();
        assert!(rd_op_is(&ops, ctl.id, |op| {
            matches!(op, Operation::RecvRing { bgid, .. } if *bgid == new_bgid)
        }));
    }

    /// STATEMENT: A completion that arrives after its stream was removed does not reach
    /// a new stream registered in the same slot.
    ///
    /// HOW:
    /// - Register a stream and store a `Recv` operation for it, as if the receive was
    ///   still in flight.
    /// - Close the stream, submit its detached `Close` and drop the `Io`, so the slot
    ///   is freed.
    /// - Register a new stream and check it reuses the slot with another generation.
    /// - Complete the stale receive with data and check the operation is released, the
    ///   new stream received nothing and no receive was issued for it.
    #[ntex::test]
    async fn stale_completion_skips_reused_slot() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };

        let (io, ctl, _peer) = register(&ops);
        let old = ctl.id;
        let mut buf = BytesMut::with_capacity(64);
        buf.extend_from_slice(b"stale");
        buf.clear();
        let recv_op = ops
            .0
            .with(|st| st.add_operation(Operation::Recv { id: old, buf }));

        drop(ctl);
        reactor.submit_and_dispatch();
        drop(io);
        handler.tick();
        assert!(ops.0.with(|st| st.streams.get(old).is_none()));

        let (io, ctl, _peer) = register(&ops);
        assert_eq!(ctl.id.idx, old.idx);
        assert_ne!(ctl.id.generation, old.generation);

        handler.completed(recv_op as usize, 0, Ok(5));
        assert!(ops.0.with(|st| !st.ops.contains(recv_op as usize)));
        assert_eq!(io.read_dst_size(), 0);
        assert!(ops.0.with(|st| st.streams[ctl.id].rd_op.is_none()));
    }

    /// STATEMENT: A graceful shutdown after a receive returned eof or a connection
    /// reset does not read the socket, the receive queue is empty for good then.
    ///
    /// HOW:
    /// - For eof and for `ECONNRESET`: register a stream and complete its receive
    ///   with that result.
    /// - Queue 4 bytes from the peer, which a real socket cannot see after eof or a
    ///   reset, so a drain would be observable.
    /// - Shut the stream down and check with `FIONREAD` the 4 bytes are still queued.
    #[ntex::test]
    async fn shutdown_after_eof_skips_drain() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };

        for res in [Ok(0), Err(libc::ECONNRESET)] {
            let (_io, ctl, mut peer) = register(&ops);
            ctl.resume_read();
            let (fd, rd_op) = ops
                .0
                .with(|st| (st.streams[ctl.id].fd().0, st.streams[ctl.id].rd_op.unwrap()));
            let res = res.map_err(io::Error::from_raw_os_error);
            handler.completed(rd_op.get() as usize, 0, res);
            assert!(ops.0.with(|st| st.streams[ctl.id].rd_op.is_none()));

            std::io::Write::write_all(&mut peer, b"data").unwrap();
            ctl.shutdown(false).unwrap();

            let mut queued: libc::c_int = 0;
            // SAFETY: `fd` is open, `queued` is a valid `c_int` for `FIONREAD`
            let res = unsafe { libc::ioctl(fd, libc::FIONREAD, &raw mut queued) };
            assert_eq!(res, 0);
            assert_eq!(queued, 4);
        }
    }

    /// STATEMENT: A graceful shutdown after a receive reported a reset or timed out
    /// connection skips `shutdown(2)`, a shutdown after eof still calls it.
    ///
    /// HOW:
    /// - For eof, `ECONNRESET` and `ETIMEDOUT`: register a stream over a connected
    ///   socket pair and complete its receive with that result.
    /// - Shut the stream down while it is still registered, so no `Close` runs.
    /// - Read from the peer without blocking: after eof `shutdown(2)` makes it see
    ///   eof, after a reset or a timeout nothing arrives.
    #[ntex::test]
    async fn shutdown_after_reset_skips_shutdown() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };

        for (res, shut) in [
            (Ok(0), true),
            (Err(libc::ECONNRESET), false),
            (Err(libc::ETIMEDOUT), false),
        ] {
            let (_io, ctl, mut peer) = register(&ops);
            ctl.resume_read();
            let rd_op = ops.0.with(|st| st.streams[ctl.id].rd_op.unwrap());
            let res = res.map_err(io::Error::from_raw_os_error);
            handler.completed(rd_op.get() as usize, 0, res);
            ctl.shutdown(false).unwrap();

            peer.set_nonblocking(true).unwrap();
            let res = std::io::Read::read(&mut peer, &mut [0; 8]);
            if shut {
                assert_eq!(res.unwrap(), 0);
            } else {
                assert_eq!(res.unwrap_err().kind(), io::ErrorKind::WouldBlock);
            }
        }
    }

    /// STATEMENT: A prepared stream is not shut down after eof, the `Close` of its
    /// socket ends the connection; while the peer's input is open it is shut down.
    ///
    /// HOW:
    /// - Shut down the peer's output, register a prepared stream and dispatch its
    ///   receive until it reported eof, then shut the stream down.
    /// - Read from the peer without blocking and expect `WouldBlock`, no
    ///   `shutdown(2)` ran.
    /// - Drop the `Io` and the control, dispatch the `Close` and check the peer
    ///   reads eof.
    /// - Register another prepared stream with a receive in flight, shut it down
    ///   and check the peer reads eof right away.
    #[ntex::test]
    async fn prepared_stream_skips_shutdown_after_eof() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };

        let (io, ctl, mut peer) = register_prepared(&ops);
        let id = ctl.id;
        peer.shutdown(std::net::Shutdown::Write).unwrap();
        ctl.resume_read();
        dispatch_until(&reactor, || {
            ops.0.with(|st| {
                st.streams[id].flags.contains(Flags::RD_EOF) && st.streams[id].rd_op.is_none()
            })
        });
        ctl.shutdown(false).unwrap();

        peer.set_nonblocking(true).unwrap();
        let res = std::io::Read::read(&mut peer, &mut [0; 8]);
        assert_eq!(res.unwrap_err().kind(), io::ErrorKind::WouldBlock);

        drop(io);
        drop(ctl);
        handler.tick();
        reactor.submit_and_dispatch();
        peer.set_nonblocking(false).unwrap();
        assert!(peer_closed(&mut peer));

        let (_io, ctl, mut peer) = register_prepared(&ops);
        ctl.resume_read();
        ctl.shutdown(false).unwrap();
        peer.set_nonblocking(true).unwrap();
        assert_eq!(std::io::Read::read(&mut peer, &mut [0; 8]).unwrap(), 0);
    }

    /// STATEMENT: Streams converted with `from_prepared_tcp_stream` and
    /// `from_prepared_unix_stream` and streams the reactor connected are registered
    /// as prepared, streams converted with `from_tcp_stream` and `from_unix_stream`
    /// are not.
    ///
    /// HOW:
    /// - Convert a TCP and a Unix stream with `from_tcp_stream` and
    ///   `from_unix_stream`, then two more with the prepared variants, keeping all
    ///   of them alive so the streams occupy consecutive entries.
    /// - Connect to a TCP and a Unix listener with `tcp_connect` and
    ///   `unix_connect`, dispatching until each connect completed.
    /// - Check the `PREPARED` flag of the registered streams in order.
    #[ntex::test]
    async fn prepared_conversion_marks_streams() {
        use crate::Reactor as _;
        use std::task::{Context, Waker};

        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let lst = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = lst.local_addr().unwrap();
        let path = std::env::temp_dir().join(format!("ntex-uring-prepared-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        let ulst = std::os::unix::net::UnixListener::bind(&path).unwrap();
        let cfg = SharedCfg::default();

        let mut ios = Vec::new();
        let mut peers = Vec::new();
        for prepared in [false, true] {
            let tcp = std::net::TcpStream::connect(addr).unwrap();
            let (uds, peer) = UnixStream::pair().unwrap();
            peers.push(peer);
            if prepared {
                ios.push(
                    reactor
                        .from_prepared_tcp_stream(tcp, None, cfg.clone())
                        .unwrap(),
                );
                ios.push(reactor.from_prepared_unix_stream(uds, cfg.clone()).unwrap());
            } else {
                ios.push(reactor.from_tcp_stream(tcp, cfg.clone()).unwrap());
                ios.push(reactor.from_unix_stream(uds, cfg.clone()).unwrap());
            }
        }
        for mut rx in [
            reactor.tcp_connect(addr, cfg.clone()),
            reactor.unix_connect(path.clone(), cfg.clone()),
        ] {
            let mut res = None;
            dispatch_until(&reactor, || {
                let mut cx = Context::from_waker(Waker::noop());
                if let Poll::Ready(r) = std::pin::Pin::new(&mut rx).poll(&mut cx) {
                    res = Some(r);
                }
                res.is_some()
            });
            ios.push(res.unwrap().unwrap());
        }

        let flags: Vec<_> = ops.0.with(|st| {
            st.streams
                .items
                .iter()
                .map(|(_, item)| item.flags.contains(Flags::PREPARED))
                .collect()
        });
        drop(ulst);
        let _ = std::fs::remove_file(&path);
        assert_eq!(flags, [false, false, true, true, true, true]);
    }

    /// STATEMENT: A send that does not wait for a zero-copy notification marks the turn,
    /// so the driver handles its completion in the turn that submitted it.
    ///
    /// HOW:
    /// - Register a stream (zero-copy disabled) and clear the mark.
    /// - Resume writing with no output and check nothing is marked.
    /// - Buffer 5 bytes, resume writing, then check a send operation was stored and the
    ///   turn is marked.
    #[ntex::test]
    async fn send_marks_inline_completion() {
        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let (io, ctl, _peer) = register(&ops);
        ops.0.api.take_inline();

        ctl.resume_write();
        assert!(!ops.0.api.take_inline());

        io.encode_slice(b"hello").unwrap();
        ctl.resume_write();
        let is_send =
            |op: &Operation| matches!(op, Operation::Send { .. } | Operation::SendOne { .. });
        assert!(find_op(&ops, is_send).is_some());
        assert!(ops.0.api.take_inline());
    }

    /// STATEMENT: The first completion of a zero-copy send reports the accepted output as
    /// written and returns the rest for the next send, the notification that follows
    /// does not count it again. The `SendBuf` is reused only after the notification.
    ///
    /// HOW:
    /// - Register a stream, buffer two 16 KiB pages and store them as a zero-copy send
    ///   that is not submitted.
    /// - Complete it with 20,000 bytes and check only the rest is outstanding.
    /// - Dispatch until the rest is written and check the peer received exactly it.
    /// - Check the pool is empty, the operation still holds its `SendBuf`.
    /// - Deliver the notification and check the operation is released, its `SendBuf` is
    ///   in the pool and the number of written bytes did not change.
    #[ntex::test]
    async fn zero_copy_send_is_accounted_once() {
        const PAGE: usize = 16 * 1024;
        const SENT: usize = 20_000;
        // `IORING_CQE_F_MORE` and `IORING_CQE_F_NOTIF`
        const MORE: u32 = 2;
        const NOTIF: u32 = 8;

        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let mut handler = StreamOpsHandler {
            inner: ops.0.clone(),
        };
        let cfg: SharedCfg = SharedCfg::new("ZC")
            .add(IoConfig::new().set_metrics(true))
            .into();
        let metrics = cfg.get::<IoConfig>().metrics();
        let (io, ctl, mut peer) = register_with(&ops, cfg);

        let data: Vec<u8> = (0..2 * PAGE).map(|i| (i % 251) as u8).collect();
        for page in data.chunks(PAGE) {
            io.encode_bytes(Bytes::copy_from_slice(page)).unwrap();
        }
        let op = ops.0.with(|st| {
            let buf = st.streams[ctl.id]
                .ctx
                .with_write_dst(|dst| {
                    SendData::take(dst, SEND_MAX_PAGES, SEND_MAX_SIZE, &mut st.send_bufs)
                })
                .unwrap();
            let state = SendState {
                result: None,
                zc: true,
                zc_report: false,
                accounted: false,
            };
            let op = st.add_operation(buf.into_op(ctl.id, state));
            st.streams[ctl.id].wr_op = NonZeroU32::new(op);
            op as usize
        });
        assert_eq!(metrics.snapshot().write_buffered, data.len());

        handler.completed(op, MORE, Ok(SENT));
        assert_eq!(metrics.snapshot().bytes_written, SENT as u64);
        assert_eq!(metrics.snapshot().write_buffered, data.len() - SENT);

        dispatch_until(&reactor, || metrics.snapshot().write_buffered == 0);
        let mut rest = vec![0; data.len() - SENT];
        std::io::Read::read_exact(&mut peer, &mut rest).unwrap();
        assert_eq!(rest, data[SENT..]);

        assert!(ops.0.with(|st| st.ops.contains(op)));
        assert_eq!(pooled(&ops), 0);
        handler.completed(op, NOTIF, Ok(0));
        assert!(!ops.0.with(|st| st.ops.contains(op)));
        assert_eq!(pooled(&ops), 1);
        assert_eq!(metrics.snapshot().bytes_written, data.len() as u64);
        assert!(io.is_active());
    }

    /// Number of pooled `SendBuf`s, checks that they hold no pages.
    fn pooled(ops: &StreamOps) -> usize {
        let (len, empty) = ops.0.with(|st| {
            let bufs = &st.send_bufs.0;
            let mut pages = bufs.iter().flat_map(|buf| &buf.pages);
            (bufs.len(), pages.all(Option::is_none))
        });
        assert!(empty, "pooled buffer holds pages");
        len
    }

    /// STATEMENT: A send reuses the `SendBuf` of a finished send, and does not send pages
    /// of that send again.
    ///
    /// HOW:
    /// - Register a stream, send three pages and dispatch until they are written.
    /// - Check the pool holds one `SendBuf` without pages.
    /// - Send two pages the same way and check the pool still holds one `SendBuf`.
    /// - Check the peer received exactly the five pages in order.
    #[ntex::test]
    async fn send_buf_is_reused() {
        const PAGE: usize = 8 * 1024;

        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let ops = StreamOps::get(&reactor);
        let (io, ctl, mut peer) = register(&ops);

        let data: Vec<u8> = (0..5 * PAGE).map(|i| (i / PAGE) as u8).collect();
        for part in [&data[..3 * PAGE], &data[3 * PAGE..]] {
            for page in part.chunks(PAGE) {
                io.encode_bytes(Bytes::copy_from_slice(page)).unwrap();
            }
            ctl.resume_write();
            assert_eq!(pooled(&ops), 0);
            dispatch_until(&reactor, || pooled(&ops) == 1);
        }

        peer.set_nonblocking(true).unwrap();
        let mut received = Vec::new();
        let _ = std::io::Read::read_to_end(&mut peer, &mut received);
        assert!(received == data, "received {} bytes", received.len());
    }

    /// STATEMENT: The pool keeps a limited number of `SendBuf`s and drops their pages.
    ///
    /// HOW:
    /// - Return one `SendBuf` more than the limit, each with a page.
    /// - Check the pool holds as many as the limit, all without pages.
    #[test]
    fn send_buf_pool_is_limited() {
        let mut pool = SendBufPool(Vec::new());
        for _ in 0..=SEND_BUFS {
            let mut buf = SendBuf::new();
            buf.pages[0] = Some(BytePage::from(Bytes::from_static(b"hello")));
            pool.put(buf);
        }
        assert_eq!(pool.0.len(), SEND_BUFS);
        assert!(pool.0.iter().all(|buf| buf.pages().next().is_none()));
    }

    /// STATEMENT: A write buffer page of 4 GiB is sent in parts instead of failing the
    /// stream: the length of a single-page send is limited to what the kernel accepts.
    ///
    /// HOW:
    /// - Allocate 4 GiB of zeroed memory, which is mapped lazily, and skip the test if
    ///   the allocation fails.
    /// - Register a stream, buffer the memory as one static `Bytes` page, which
    ///   advances without a copy, and resume writing.
    /// - Dispatch while reading the peer until it received data or the stream failed,
    ///   then check the stream is still active and the peer received data.
    #[cfg(target_pointer_width = "64")]
    #[ntex::test]
    async fn send_page_of_4gib() {
        const SIZE: usize = 1 << 32;

        let Ok(reactor) = Reactor::new(64) else {
            return;
        };
        let layout = std::alloc::Layout::array::<u8>(SIZE).unwrap();
        // SAFETY: The layout has a non-zero size.
        let data = unsafe { std::alloc::alloc_zeroed(layout) };
        if data.is_null() {
            return;
        }
        // The memory is leaked, the kernel only maps the shared zero page for the
        // data it reads, so the test costs address space but no memory.
        // SAFETY: `data` points to `SIZE` bytes that are initialized to zero, are
        // never written and are never freed.
        let data: &'static [u8] = unsafe { std::slice::from_raw_parts(data, SIZE) };

        let ops = StreamOps::get(&reactor);
        let (io, ctl, mut peer) = register(&ops);
        io.encode_bytes(Bytes::from_static(data)).unwrap();
        ctl.resume_write();

        peer.set_nonblocking(true).unwrap();
        let mut received = 0;
        let mut buf = vec![0; 65536];
        dispatch_until(&reactor, || {
            if let Ok(n) = std::io::Read::read(&mut peer, &mut buf) {
                received += n;
            }
            received > 0 || !io.is_active()
        });
        assert!(io.is_active());
        assert!(received > 0);
    }

    /// STATEMENT: `SendBuf` debug output shows the number of gathered pages and their
    /// total length.
    ///
    /// HOW:
    /// - Format an empty buffer, then one holding two pages of 5 and 3 bytes.
    #[test]
    fn send_buf_debug() {
        let mut buf = SendBuf::new();
        assert_eq!(format!("{buf:?}"), "SendBuf { pages: 0, len: 0 }");

        buf.pages[0] = Some(BytePage::from(Bytes::from_static(b"hello")));
        buf.pages[1] = Some(BytePage::from(Bytes::from_static(b"abc")));
        assert_eq!(format!("{buf:?}"), "SendBuf { pages: 2, len: 8 }");
    }

    /// The peer closes the connection while reads are paused.
    mod peer_close {
        use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering};
        use std::task::{Context, Wake};
        use std::{io::Read, io::Write, net::Shutdown, time::Duration};

        use ntex_bytes::BytePageSize;
        use ntex_io::IoStatusUpdate;

        use super::*;

        #[derive(Default)]
        struct Woken(AtomicBool);

        impl Wake for Woken {
            fn wake(self: Arc<Self>) {
                self.0.store(true, Ordering::Relaxed);
            }
        }

        fn register_tcp(ops: &StreamOps, cfg: SharedCfg) -> (Io, StreamCtl, Socket) {
            let (sock, peer) = tcp_pair();
            let (io, ctl) = register_socket(ops, sock, cfg, false);
            (io, ctl, peer.into())
        }

        fn register_unix(ops: &StreamOps, cfg: SharedCfg) -> (Io, StreamCtl, Socket) {
            let (io, ctl, peer) = register_with(ops, cfg);
            (io, ctl, peer.into())
        }

        /// A single read of 4 KiB stops the reads.
        fn small_reads() -> SharedCfg {
            SharedCfg::new("RDHUP")
                .add(
                    IoConfig::default()
                        .set_read_size(BytePageSize::Size4, BytePageSize::Size4)
                        .set_read_backpressure(1024),
                )
                .into()
        }

        /// Pauses reads as a dispatcher and the io task do and waits for the canceled
        /// receive, returns the waker of the dispatcher.
        fn pause(reactor: &Reactor, ops: &StreamOps, io: &Io, ctl: &StreamCtl) -> Arc<Woken> {
            let woken = Arc::new(Woken::default());
            let waker = woken.clone().into();
            assert!(
                io.poll_read_pause(&mut Context::from_waker(&waker))
                    .is_pending()
            );
            ctl.pause_read();
            wait_no_recv(reactor, ops, ctl);
            assert!(!io.is_read_closed());
            woken
        }

        fn wait_no_recv(reactor: &Reactor, ops: &StreamOps, ctl: &StreamCtl) {
            dispatch_until(reactor, || {
                ops.0.with(|st| st.streams[ctl.id].rd_op.is_none())
            });
        }

        /// Resumes reads until eof, returns the number of bytes received.
        fn resume_until_eof(reactor: &Reactor, io: &Io, ctl: &StreamCtl) -> usize {
            let mut received = 0;
            dispatch_until(reactor, || {
                received += io.with_read_dst(|buf| buf.take().len());
                if !io.is_read_eof() {
                    ctl.resume_read();
                }
                io.is_read_eof()
            });
            received + io.with_read_dst(|buf| buf.take().len())
        }

        /// Closes the peer with a reset.
        fn reset(peer: Socket) {
            peer.set_linger(Some(Duration::ZERO)).unwrap();
            drop(peer);
        }

        async fn peer_gone_error(io: &Io) -> io::Error {
            match std::future::poll_fn(|cx| io.poll_status_update(cx)).await {
                IoStatusUpdate::PeerGone(Some(err)) => err,
                st => panic!("unexpected status {st:?}"),
            }
        }

        fn poll_op(ops: &StreamOps, ctl: &StreamCtl) -> Option<NonZeroU32> {
            ops.0.with(|st| st.streams[ctl.id].poll_op)
        }

        fn stored_polls(ops: &StreamOps) -> usize {
            ops.0.with(|st| {
                st.ops
                    .iter()
                    .filter(|(_, op)| matches!(op, Some(Operation::PollClosed { .. })))
                    .count()
            })
        }

        /// STATEMENT: A peer that closes while reads are paused is reported and wakes the
        /// dispatcher. The connection stays open, input that is still queued is not read
        /// until reads resume.
        ///
        /// HOW:
        /// - For a TCP and a Unix stream, with a half-close and a close, without input and
        ///   with 5000 bytes sent during the pause: pause a receive in flight, then close
        ///   the peer and dispatch until `is_read_closed()`.
        /// - Expect a woken dispatcher, an active `Io` without input or eof, and no stored
        ///   poll.
        /// - Resume reads and expect the input followed by eof.
        #[ntex::test]
        async fn close_while_paused_is_reported() {
            let Ok(reactor) = Reactor::new(64) else {
                return;
            };
            let ops = StreamOps::get(&reactor);

            for register in [register_tcp, register_unix] {
                for (half, size) in [(true, 0), (true, 5000), (false, 0), (false, 5000)] {
                    let (io, ctl, mut peer) = register(&ops, SharedCfg::default());
                    ctl.resume_read();
                    let woken = pause(&reactor, &ops, &io, &ctl);

                    peer.write_all(&vec![b'x'; size]).unwrap();
                    let peer = if half {
                        peer.shutdown(Shutdown::Write).unwrap();
                        Some(peer)
                    } else {
                        drop(peer);
                        None
                    };
                    dispatch_until(&reactor, || io.is_read_closed());

                    assert!(woken.0.load(Ordering::Relaxed), "dispatcher was not woken");
                    assert!(io.is_active(), "close stopped the stream");
                    assert!(!io.is_read_eof(), "read during a pause");
                    assert_eq!(io.read_dst_size(), 0, "read during a pause");
                    assert_eq!(stored_polls(&ops), 0);

                    assert_eq!(resume_until_eof(&reactor, &io, &ctl), size);
                    drop(peer);
                }
            }
        }

        /// STATEMENT: A half-close behind more input than read backpressure admits is
        /// reported once the reads stop, for a ring receive and for a direct one.
        ///
        /// HOW:
        /// - With 1 KiB of read backpressure, send 64 KiB from the peer and shut its write
        ///   half, then resume reading.
        /// - Dispatch until `is_read_closed()`, expect only a part of the input and no
        ///   eof.
        /// - Resume reads and expect all input followed by eof.
        #[ntex::test]
        async fn half_close_behind_backpressure_is_reported() {
            const SIZE: usize = 64 * 1024;

            let Ok(reactor) = Reactor::new(64) else {
                return;
            };
            let ops = StreamOps::get(&reactor);

            for direct in [false, true] {
                let (io, ctl, mut peer) = register_unix(&ops, small_reads());
                peer.write_all(&vec![b'x'; SIZE]).unwrap();
                peer.shutdown(Shutdown::Write).unwrap();
                ops.0
                    .with(|st| st.streams[ctl.id].flags.set(Flags::RD_DIRECT, direct));
                ctl.resume_read();

                dispatch_until(&reactor, || io.is_read_closed());
                let received = io.with_read_dst(|buf| buf.take().len());
                assert!(received > 0 && received < SIZE, "{received}");
                assert!(!io.is_read_eof());
                assert_eq!(received + resume_until_eof(&reactor, &io, &ctl), SIZE);
            }
        }

        /// STATEMENT: A half-close is reported if input stops the reads while its ring
        /// receive is still armed, as with a filter that expands the input.
        ///
        /// HOW:
        /// - With 1 KiB of read backpressure, resume reading, then add 1 KiB to the read
        ///   buffer, which the receive's read budget does not include.
        /// - Send one byte from the peer, dispatch until the `Io` holds it and the canceled
        ///   receive completed.
        /// - Shut the peer's write half and dispatch until `is_read_closed()`.
        #[ntex::test]
        async fn half_close_behind_expanded_input_is_reported() {
            let Ok(reactor) = Reactor::new(64) else {
                return;
            };
            let ops = StreamOps::get(&reactor);

            let (io, ctl, mut peer) = register_unix(&ops, small_reads());
            ctl.resume_read();
            io.with_read_dst(|buf| buf.extend_from_slice(&[b'x'; 1024]));
            peer.write_all(b"x").unwrap();
            wait_no_recv(&reactor, &ops, &ctl);
            assert_eq!(io.read_dst_size(), 1025);

            peer.shutdown(Shutdown::Write).unwrap();
            dispatch_until(&reactor, || io.is_read_closed());
            assert!(!io.is_read_eof());
        }

        /// STATEMENT: A reset while reads are paused, or stopped by read backpressure,
        /// stops the stream with the socket error and is not reported as a close of the
        /// sending side.
        ///
        /// HOW:
        /// - Pause a receive in flight on a TCP stream, send 5000 bytes from the peer and
        ///   reset the connection. Expect the peer-gone status with `ECONNRESET`, and
        ///   `is_read_closed()` unset.
        /// - Expect the same for a stream with 1 KiB of read backpressure that is reset
        ///   after 64 KiB of input stopped its reads.
        #[ntex::test]
        async fn reset_while_paused_stops() {
            let Ok(reactor) = Reactor::new(64) else {
                return;
            };
            let ops = StreamOps::get(&reactor);

            for backpressure in [false, true] {
                let cfg = if backpressure {
                    small_reads()
                } else {
                    SharedCfg::default()
                };
                let (io, ctl, mut peer) = register_tcp(&ops, cfg);
                ctl.resume_read();
                if backpressure {
                    peer.write_all(&vec![b'x'; 64 * 1024]).unwrap();
                    wait_no_recv(&reactor, &ops, &ctl);
                } else {
                    pause(&reactor, &ops, &io, &ctl);
                    peer.write_all(&[b'x'; 5000]).unwrap();
                }
                assert!(io.is_active());

                reset(peer);
                dispatch_until(&reactor, || !io.is_active());
                let err = peer_gone_error(&io).await;
                assert_eq!(err.raw_os_error(), Some(libc::ECONNRESET));
                assert!(!io.is_read_closed(), "reset was reported as a close");
            }
        }

        /// STATEMENT: A reset found by the poll while a receive is armed is left to that
        /// receive, which delivers the input before the error. Once that receive is being
        /// paused, the reset stops the stream.
        ///
        /// HOW:
        /// - Pause and resume reads, so the poll and a receive are armed. Complete the poll
        ///   with `POLLERR`, expect an active `Io` and no poll.
        /// - Pause reads, which cancels the receive and arms the poll again. Complete it
        ///   the same way and expect the peer-gone status with `ConnectionReset`.
        #[ntex::test]
        async fn reset_is_left_to_armed_receive() {
            let Ok(reactor) = Reactor::new(64) else {
                return;
            };
            let ops = StreamOps::get(&reactor);
            let mut handler = StreamOpsHandler {
                inner: ops.0.clone(),
            };
            // the faked completions leave the kernel's polls in flight, nothing is
            // dispatched after them
            let mut complete_poll = |ctl: &StreamCtl| {
                let op = poll_op(&ops, ctl).unwrap().get() as usize;
                let events = libc::POLLERR | libc::POLLHUP | libc::POLLRDHUP;
                handler.completed(op, 0, Ok(usize::try_from(events).unwrap()));
            };

            let (io, ctl, _peer) = register(&ops);
            ctl.pause_read();
            ctl.resume_read();
            complete_poll(&ctl);
            assert!(io.is_active());
            assert!(!io.is_read_closed());
            assert_eq!(poll_op(&ops, &ctl), None);

            ctl.pause_read();
            assert!(ops.0.with(|st| st.streams[ctl.id].rd_op.is_some()));
            complete_poll(&ctl);
            assert!(!io.is_active());
            let err = peer_gone_error(&io).await;
            assert_eq!(err.kind(), io::ErrorKind::ConnectionReset);
        }

        /// STATEMENT: A connection has at most one poll for the peer's close. It stays
        /// armed across pauses, and is not submitted again after the close was reported,
        /// nor for a connection that is closing or whose input ended.
        ///
        /// HOW:
        /// - Resume reading and expect no poll. Pause and resume reads three times and
        ///   expect the same single poll.
        /// - Close the peer during a pause, dispatch until it is reported, pause again and
        ///   expect no poll.
        /// - Pause reads of a stream after `Io::close()`, and of one that read eof, and
        ///   expect no poll.
        #[ntex::test]
        async fn connection_is_polled_once() {
            let Ok(reactor) = Reactor::new(64) else {
                return;
            };
            let ops = StreamOps::get(&reactor);

            let (io, ctl, peer) = register(&ops);
            ctl.resume_read();
            assert_eq!(stored_polls(&ops), 0);
            ctl.pause_read();
            let op = poll_op(&ops, &ctl);
            assert!(op.is_some());
            for _ in 0..3 {
                reactor.submit_and_dispatch();
                ctl.resume_read();
                reactor.submit_and_dispatch();
                ctl.pause_read();
                assert_eq!(poll_op(&ops, &ctl), op);
                assert_eq!(stored_polls(&ops), 1);
            }
            drop(peer);
            dispatch_until(&reactor, || io.is_read_closed());
            ctl.pause_read();
            assert_eq!(stored_polls(&ops), 0);

            let (io, ctl, _peer) = register(&ops);
            io.close();
            ctl.pause_read();
            assert_eq!(stored_polls(&ops), 0);

            let (io, ctl, peer) = register(&ops);
            drop(peer);
            ctl.resume_read();
            dispatch_until(&reactor, || io.is_read_eof());
            ctl.pause_read();
            assert_eq!(stored_polls(&ops), 0);
        }

        /// STATEMENT: Dropping a stream that polls for the peer's close ends the
        /// connection: with a FIN, or with a reset if it was aborted.
        ///
        /// HOW:
        /// - Pause reads of a TCP stream, with and without a slot in the file table, and
        ///   drop its control, once after a terminating shutdown.
        /// - Dispatch until no operation is stored.
        /// - Read the peer with a 5 s timeout, expect eof, or `ECONNRESET` after the
        ///   terminating shutdown.
        #[ntex::test]
        async fn dropped_paused_stream_ends_connection() {
            let Ok(reactor) = Reactor::new(64) else {
                return;
            };
            let ops = StreamOps::get(&reactor);
            // a kernel without sparse file tables gives no slots
            let fixed_files = ops.0.with(|st| st.files.cap) != 0;

            for (fixed, terminate) in [(false, false), (false, true), (true, false), (true, true)] {
                if fixed && !fixed_files {
                    continue;
                }
                let (_io, ctl, mut peer) = register_tcp(&ops, SharedCfg::default());
                if fixed {
                    count_recvs(&ops, ctl.id);
                    assert!(ops.0.with(|st| st.streams[ctl.id].slot.is_some()));
                }
                ctl.pause_read();
                reactor.submit_and_dispatch();
                assert!(poll_op(&ops, &ctl).is_some());

                if terminate {
                    ctl.shutdown(true).unwrap();
                }
                drop(ctl);
                dispatch_until(&reactor, || ops.0.with(|st| st.ops.len()) == 1);

                peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
                let res = peer.read(&mut [0; 8]).map_err(|e| e.raw_os_error());
                let expected = if terminate {
                    Err(Some(libc::ECONNRESET))
                } else {
                    Ok(0)
                };
                assert_eq!(res, expected, "fixed:{fixed} terminate:{terminate}");
            }
        }
    }
}
