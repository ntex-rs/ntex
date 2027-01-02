//! Backtrace
#![allow(warnings)]
use std::collections::HashMap;
use std::hash::{BuildHasher, Hasher};
use std::panic::Location;
use std::sync::{Arc, LazyLock, OnceLock};
use std::{cell::RefCell, ffi::c_void, fmt, fmt::Write, os, path, ptr};

use backtrace::{BacktraceFmt, BytesOrWideString, Frame, SymbolName};

thread_local! {
    static FRAMES: RefCell<HashMap<usize, Arc<ResolvedFrame>>> = RefCell::new(HashMap::default());
    static REPRS: RefCell<HashMap<u64, Arc<str>>> = RefCell::new(HashMap::default());
    static DEFAULT: Arc<str> = Arc::from("Unresolved backtrace");
}

type StartLoc = (&'static str, u32);

const START_ALT_SLOTS: usize = 8;

static START: OnceLock<StartLoc> = OnceLock::new();
static START_ALT: [OnceLock<StartLoc>; START_ALT_SLOTS] =
    [const { OnceLock::new() }; START_ALT_SLOTS];

/// Sets the source location where rendered backtraces are cut off.
///
/// The frame matching `file` (a path suffix) and `line` (`0` matches any line),
/// and all of its callers, are omitted from the rendered backtrace.
/// Only the first call takes effect; later calls are ignored.
pub fn set_backtrace_start(file: &'static str, line: u32) {
    let _ = START.set((file, line));
}

/// Adds an alternative cut-off location.
///
/// Each distinct location is kept, up to a small fixed number; duplicates
/// and locations beyond that limit are ignored.
#[doc(hidden)]
pub fn set_backtrace_start_alt(file: &'static str, line: u32) {
    let loc = (file, line);
    for slot in &START_ALT {
        // `set` waits for a concurrent initialization of the same slot,
        // so a failed `set` always observes the winning value
        if slot.set(loc).is_ok() || slot.get() == Some(&loc) {
            return;
        }
    }
}

#[derive(Clone)]
/// Representation of a backtrace.
///
/// This structure can be used to capture a backtrace at various
/// points in a program and later used to inspect what the backtrace
/// was at that time.
pub struct Backtrace(Arc<BacktraceRaw>);

#[derive(Debug)]
/// Backtrace resolver.
///
/// Symbol resolution may require filesystem access and can be blocking.
/// In asynchronous contexts, this work should be offloaded to a thread
/// pool.
///
/// **Note:** Once resolution is complete, control must return to the
/// originating thread to ensure caching is performed correctly.
pub struct BacktraceResolver {
    bt: Arc<BacktraceRaw>,
    repr: Option<Arc<str>>,
    resolved: bool,
    frames: HashMap<usize, Arc<ResolvedFrame>>,
}

#[derive(Debug)]
/// Representation of a backtrace.
pub struct BacktraceRaw {
    id: u64,
    frames: [Option<RawFrame>; 80],
    /// Source file that requested the backtrace, frames before it are not rendered.
    location: Option<&'static str>,
}

#[derive(Debug, Clone)]
enum RawFrame {
    Frame(Frame),
    Ip(usize),
}

impl RawFrame {
    fn ip(&self) -> usize {
        match self {
            RawFrame::Frame(frm) => frm.ip() as usize,
            RawFrame::Ip(ip) => *ip,
        }
    }
}

#[derive(Debug)]
struct ResolvedFrame {
    ip: usize,
    symbols: Vec<ResolvedSymbol>,
}

#[derive(Debug)]
struct ResolvedSymbol {
    name: Option<Vec<u8>>,
    filename: Option<path::PathBuf>,
    lineno: Option<u32>,
    colno: Option<u32>,
}

impl ResolvedFrame {
    fn resolve(frm: &RawFrame) -> Self {
        let mut symbols = Vec::new();
        let mut cb = |sym: &backtrace::Symbol| {
            symbols.push(ResolvedSymbol {
                name: sym.name().map(|n| n.as_bytes().to_vec()),
                filename: sym.filename().map(path::Path::to_path_buf),
                lineno: sym.lineno(),
                colno: sym.colno(),
            });
        };
        match frm {
            RawFrame::Frame(f) => backtrace::resolve_frame(f, &mut cb),
            RawFrame::Ip(ip) => backtrace::resolve(*ip as *mut c_void, &mut cb),
        }
        ResolvedFrame {
            ip: frm.ip(),
            symbols,
        }
    }
}

impl BacktraceRaw {
    /// Create new backtrace
    pub fn new(location: &'static Location<'static>) -> Self {
        Self::with_filename(location.file())
    }

    #[track_caller]
    /// Create new backtrace with current location
    pub fn with_current() -> Self {
        Self::new(Location::caller())
    }

    /// Create new backtrace with filename location
    pub fn with_filename(location: &'static str) -> Self {
        Self::capture(location, |cb| backtrace::trace(cb))
    }

    #[doc(hidden)]
    /// Create new backtrace without acquiring the global backtrace lock.
    ///
    /// Does not allocate or lock, so it can be used from a signal handler
    /// (subject to the platform unwinder being signal-safe).
    ///
    /// # Safety
    ///
    /// Same requirements as [`backtrace::trace_unsynchronized`].
    pub unsafe fn with_filename_unsynchronized(location: &'static str) -> Self {
        Self::capture(location, |cb| {
            // SAFETY: The caller upholds the `trace_unsynchronized` requirements.
            unsafe { backtrace::trace_unsynchronized(cb) };
        })
    }

    #[doc(hidden)]
    /// Create new backtrace from instruction pointers, innermost frame first.
    ///
    /// Used for stacks walked outside of the `backtrace` crate, for example
    /// of another suspended thread. Does not allocate or lock.
    pub fn from_ips(ips: &[usize], location: &'static str) -> Self {
        let mut st = foldhash::fast::FixedState::default().build_hasher();
        let mut frames: [Option<RawFrame>; 80] = [const { None }; 80];

        for (frm, ip) in frames.iter_mut().zip(ips) {
            st.write_usize(*ip);
            *frm = Some(RawFrame::Ip(*ip));
        }
        let id = st.finish();

        BacktraceRaw {
            id,
            frames,
            location: Some(location),
        }
    }

    #[doc(hidden)]
    /// Removes the frames of a signal handler from a backtrace captured in it.
    ///
    /// `handler` is the address of the installed handler. Its frame is removed
    /// together with the functions it called and the signal trampoline it returns
    /// to, so the backtrace starts at the interrupted function. This does not need
    /// symbols. All frames are kept if the handler is not among them, or if no
    /// frame of the interrupted code follows.
    pub fn skip_signal_handler(&mut self, handler: usize) {
        // zero is `SIG_DFL`, and also the address of functions without unwind data
        if handler == 0 {
            return;
        }
        let pos = self.frames.iter().position(|frm| {
            matches!(frm, Some(RawFrame::Frame(frm)) if frm.symbol_address() as usize == handler)
        });
        if let Some(pos) = pos {
            // the frame after the handler is the trampoline
            let start = pos + 2;
            if self.frames.get(start).is_some_and(Option::is_some) {
                self.frames[..start].fill(None);
                // the handler requested the backtrace, its file is gone
                self.location = None;
            }
        }
    }

    fn capture<F>(location: &'static str, trace: F) -> Self
    where
        F: FnOnce(&mut dyn FnMut(&Frame) -> bool),
    {
        let mut st = foldhash::fast::FixedState::default().build_hasher();
        let mut idx = 0;
        let mut frames: [Option<RawFrame>; 80] = [const { None }; 80];

        trace(&mut |frm| {
            let ip = frm.ip();
            st.write_usize(ip as usize);
            frames[idx] = Some(RawFrame::Frame(frm.clone()));
            idx += 1;
            idx < 80
        });
        let id = st.finish();

        BacktraceRaw {
            id,
            frames,
            location: Some(location),
        }
    }
}

impl From<BacktraceRaw> for Backtrace {
    fn from(bt: BacktraceRaw) -> Backtrace {
        Backtrace(Arc::new(bt))
    }
}

impl Backtrace {
    /// Create new backtrace
    pub fn new(location: &'static Location<'static>) -> Self {
        Self(Arc::new(BacktraceRaw::new(location)))
    }

    #[track_caller]
    /// Create new backtrace with current location
    pub fn with_current() -> Self {
        Self(Arc::new(BacktraceRaw::new(Location::caller())))
    }

    /// Create new backtrace with filename location
    pub fn with_filename(location: &'static str) -> Self {
        Self(Arc::new(BacktraceRaw::with_filename(location)))
    }

    /// Returns the rendered backtrace, if it has been resolved on the current thread.
    pub fn repr(&self) -> Option<Arc<str>> {
        REPRS.with(|r| r.borrow_mut().get(&self.0.id).cloned())
    }

    /// Returns `true` if this backtrace has been resolved (or resolution
    /// has started) on the current thread.
    pub fn is_resolved(&self) -> bool {
        REPRS.with(|r| r.borrow_mut().contains_key(&self.0.id))
    }

    /// Resolves the backtrace symbols on the current thread and caches the result.
    #[must_use]
    pub fn resolve(self) -> Self {
        self.resolver().resolve();
        self
    }

    /// Returns a resolver that can resolve symbols outside the current thread.
    ///
    /// See [`BacktraceResolver`] for details.
    pub fn resolver(&self) -> BacktraceResolver {
        REPRS.with(|r| {
            let mut reprs = r.borrow_mut();
            if let Some(repr) = reprs.get(&self.0.id) {
                BacktraceResolver {
                    repr: None,
                    resolved: true,
                    bt: self.0.clone(),
                    frames: HashMap::default(),
                }
            } else {
                DEFAULT.with(|s| {
                    reprs.insert(self.0.id, s.clone());
                });

                let mut frames = HashMap::default();

                FRAMES.with(|c| {
                    let mut cache = c.borrow();

                    for frm in &self.0.frames {
                        if let Some(frm) = frm {
                            let ip = frm.ip();
                            if let Some(frame) = cache.get(&ip) {
                                frames.insert(ip, frame.clone());
                            }
                        }
                    }
                });

                BacktraceResolver {
                    frames,
                    resolved: false,
                    repr: None,
                    bt: self.0.clone(),
                }
            }
        })
    }
}

impl BacktraceResolver {
    /// Resolves backtrace symbols and renders the representation.
    ///
    /// The result is cached when the resolver is dropped.
    #[allow(clippy::return_self_not_must_use)]
    pub fn resolve(mut self) -> Self {
        if self.resolved {
            return self;
        }

        for frm in &self.bt.frames {
            if let Some(frm) = frm {
                let ip = frm.ip();
                if self.frames.contains_key(&ip) {
                    continue;
                }
                self.frames
                    .insert(ip, Arc::new(ResolvedFrame::resolve(frm)));
            }
        }

        let mut idx = 0;
        let mut frames: [Option<&ResolvedFrame>; 80] = [None; 80];
        for frm in &self.bt.frames {
            if let Some(frm) = frm {
                let ip = frm.ip();
                frames[idx] = Some(self.frames[&ip].as_ref());
                idx += 1;
            }
        }

        find_loc(self.bt.location, &mut frames);

        if let Some(start) = START.get() {
            find_loc_start(*start, &mut frames);
        }
        for start in START_ALT.iter().map_while(OnceLock::get) {
            find_loc_start(*start, &mut frames);
        }
        PATHS2.with(|paths| {
            for s in paths {
                find_loc_start((s.as_str(), 0), &mut frames);
            }
        });

        let mut idx = 0;
        for frm in &mut frames {
            if frm.is_some() {
                if idx > 10 {
                    *frm = None;
                } else {
                    idx += 1;
                }
            }
        }

        let bt = Bt(&frames[..]);
        let mut buf = String::new();
        let _ = write!(&mut buf, "\n{bt:?}");
        self.repr = Some(Arc::from(buf));

        self
    }
}

impl Drop for BacktraceResolver {
    fn drop(&mut self) {
        if !self.resolved {
            if let Some(repr) = self.repr.take() {
                REPRS.with(|r| {
                    r.borrow_mut().insert(self.bt.id, repr);
                });
            }

            FRAMES.with(|c| {
                let mut cache = c.borrow_mut();

                for (ip, frm) in &self.frames {
                    let ip = frm.ip;
                    if !cache.contains_key(&ip) {
                        cache.insert(ip, frm.clone());
                    }
                }
            });
        }
    }
}

fn find_loc(loc: Option<&str>, frames: &mut [Option<&ResolvedFrame>]) {
    let mut idx = 0;

    'outer: for (i, frm) in frames.iter().enumerate() {
        if let Some(f) = frm {
            for sym in &f.symbols {
                if let Some(loc) = loc
                    && let Some(fname) = &sym.filename
                    && fname.ends_with(loc)
                {
                    idx = i;
                    break 'outer;
                }
            }
        } else {
            break;
        }
    }

    for f in frames.iter_mut().take(idx) {
        *f = None;
    }

    PATHS.with(|paths| {
        'outer: for frm in &mut frames[idx..] {
            if let Some(f) = frm {
                for sym in &f.symbols {
                    if let Some(fname) = &sym.filename {
                        for p in paths {
                            if fname.ends_with(p) {
                                *frm = None;
                                continue 'outer;
                            }
                        }
                    }
                }
            }
        }
    });
}

thread_local! {
    static PATHS: Vec<String> = {
        let mut paths = Vec::new();
        for item in [
            &["src", "ctx.rs"][..],
            &["src", "map_err.rs"][..],
            &["src", "and_then.rs"][..],
            &["src", "fn_service.rs"][..],
            &["src", "pipeline.rs"][..],
            &["src", "net", "factory.rs"][..],
            &["src", "future", "future.rs"][..],
            &["src", "net", "service.rs"][..],
            &["src", "boxed.rs"][..],
            &["src", "error.rs"][..],
            &["src", "wrk.rs"][..],
            &["src", "future.rs"][..],
            &["std", "src", "thread", "local.rs"][..],
        ] {
            paths.push(item.iter().collect::<path::PathBuf>().to_string_lossy().into_owned());
        }
        paths
    };

    static PATHS2: Vec<String> = {
        let mut paths = Vec::new();
        for item in [
            &["src", "driver.rs"][..],
            &["src", "rt_compio.rs"][..],
            &["core", "src", "panic", "unwind_safe.rs"][..],
            &["src", "runtime", "task", "core.rs"][..]
        ] {
            paths.push(item.iter().collect::<path::PathBuf>().to_string_lossy().into_owned());
        }
        paths
    }
}

fn find_loc_start(loc: (&str, u32), frames: &mut [Option<&ResolvedFrame>]) {
    let mut idx = 0;
    while idx < frames.len() {
        if let Some(frm) = &frames[idx] {
            for sym in &frm.symbols {
                if let Some(fname) = &sym.filename
                    && let Some(lineno) = sym.lineno
                    && fname.ends_with(loc.0)
                    && (loc.1 == 0 || lineno == loc.1)
                {
                    for f in frames.iter_mut().skip(idx) {
                        if f.is_some() {
                            *f = None;
                        }
                    }
                    return;
                }
            }
        }
        idx += 1;
    }
}

struct Bt<'a>(&'a [Option<&'a ResolvedFrame>]);

impl fmt::Debug for Bt<'_> {
    fn fmt(&self, fmt: &mut fmt::Formatter<'_>) -> fmt::Result {
        let cwd = std::env::current_dir();
        let mut print_path = move |fmt: &mut fmt::Formatter<'_>, path: BytesOrWideString<'_>| {
            let path = crate::utils::module_path_fs(path.to_str_lossy().as_ref());
            fmt::Display::fmt(&path, fmt)
        };

        let mut f = BacktraceFmt::new(fmt, backtrace::PrintFmt::Short, &mut print_path);
        f.add_context()?;
        for frm in self.0.iter().flatten() {
            let ip = frm.ip as *mut c_void;
            let mut ff = f.frame();
            for sym in &frm.symbols {
                ff.print_raw_with_column(
                    ip,
                    sym.name.as_deref().map(SymbolName::new),
                    sym.filename
                        .as_deref()
                        .and_then(|p| Some(BytesOrWideString::Bytes(p.to_str()?.as_bytes()))),
                    sym.lineno,
                    sym.colno,
                )?;
            }
            if frm.symbols.is_empty() {
                ff.print_raw(ip, None, None, None)?;
            }
        }
        f.finish()?;
        Ok(())
    }
}

impl fmt::Debug for Backtrace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(repr) = self.repr() {
            fmt::Display::fmt(repr.as_ref(), f)
        } else {
            Ok(())
        }
    }
}

impl fmt::Display for Backtrace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(repr) = self.repr() {
            fmt::Display::fmt(repr.as_ref(), f)
        } else {
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// STATEMENT: Concurrent backtrace cut-off setters are race-free, the
    /// first `START` wins and every distinct `START_ALT` is kept once.
    ///
    /// HOW:
    /// - Set `START` and two alternates on the main thread.
    /// - From four threads, repeatedly call `set_backtrace_start` with another
    ///   location and `set_backtrace_start_alt` with both known alternates and
    ///   a third one, while also reading the stored values.
    /// - Check `START` keeps the first location and `START_ALT` holds exactly
    ///   the three distinct alternates in insertion order.
    #[test]
    fn miri_backtrace_start_concurrent_set() {
        set_backtrace_start("first.rs", 1);
        set_backtrace_start_alt("alt-a.rs", 0);
        set_backtrace_start_alt("alt-b.rs", 0);

        let threads: Vec<_> = (0..4)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..4 {
                        set_backtrace_start("second.rs", 2);
                        set_backtrace_start_alt("alt-b.rs", 0);
                        set_backtrace_start_alt("alt-c.rs", 0);
                        set_backtrace_start_alt("alt-a.rs", 0);
                        assert_eq!(START.get(), Some(&("first.rs", 1)));
                        assert!(START_ALT.iter().map_while(OnceLock::get).count() >= 2);
                    }
                })
            })
            .collect();
        for t in threads {
            t.join().unwrap();
        }

        assert_eq!(START.get(), Some(&("first.rs", 1)));
        let alts: Vec<_> = START_ALT.iter().map_while(OnceLock::get).copied().collect();
        assert_eq!(alts, [("alt-a.rs", 0), ("alt-b.rs", 0), ("alt-c.rs", 0)]);
    }

    /// STATEMENT: Skipping a signal handler removes its frame, all frames before it and
    /// the one after it. The backtrace does not change if that leaves no frames or if
    /// the handler is not found.
    ///
    /// HOW:
    /// - Capture a backtrace and use the function of its second frame as the handler,
    ///   compare the remaining frames with the captured ones.
    /// - Skip the null address, an unknown function and the function of the last frame.
    #[test]
    fn skip_signal_handler() {
        let ips = |bt: &BacktraceRaw| {
            let ips = bt.frames.iter().map(|frm| frm.as_ref().map(RawFrame::ip));
            ips.collect::<Vec<_>>()
        };
        let address = |frm: &Option<RawFrame>| match frm {
            Some(RawFrame::Frame(frm)) => frm.symbol_address() as usize,
            _ => 0,
        };
        let mut bt = BacktraceRaw::with_current();
        let captured = ips(&bt);
        let len = captured.iter().flatten().count();

        for handler in [0, 1, address(&bt.frames[len - 1])] {
            bt.skip_signal_handler(handler);
            assert_eq!(ips(&bt), captured);
            assert!(bt.location.is_some());
        }

        let handler = address(&bt.frames[1]);
        let pos = bt.frames.iter().position(|frm| address(frm) == handler);
        let start = pos.unwrap() + 2;
        bt.skip_signal_handler(handler);
        assert_eq!(ips(&bt)[..start], vec![None; start]);
        assert_eq!(ips(&bt)[start..], captured[start..]);
        assert!(bt.location.is_none());
    }
}
