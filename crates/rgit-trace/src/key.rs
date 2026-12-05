// SPDX-License-Identifier: MIT
//! A trace key: one `GIT_TRACE*` variable, resolved lazily on first use.

use std::ffi::OsStr;
use std::fmt;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU8, Ordering};

use crate::messages;
use crate::target::Target;

/// Source location shown in the second column of a trace line.
///
/// rgit prints the base name of the Rust source file and the line, so the
/// column never matches git's C file names; scripts must not rely on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Location {
    /// Source file, usually from `file!()`.
    pub file: &'static str,
    /// Line, usually from `line!()`.
    pub line: u32,
}

impl Location {
    /// The location of the caller of a `#[track_caller]` function.
    #[track_caller]
    pub fn caller() -> Location {
        let l = std::panic::Location::caller();
        Location {
            file: l.file(),
            line: l.line(),
        }
    }
}

impl fmt::Display for Location {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let base = self.file.rsplit(['/', '\\']).next().unwrap_or(self.file);
        write!(f, "{base}:{}", self.line)
    }
}

enum Sink {
    Stderr,
    Fd(i32),
    File(File),
}

impl Sink {
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        match self {
            Sink::Stderr => io::stderr().write_all(buf),
            Sink::Fd(fd) => write_fd(*fd, buf),
            Sink::File(f) => f.write_all(buf),
        }
    }
}

/// Write to a raw, inherited descriptor without taking ownership of it.
#[cfg(unix)]
pub(crate) fn write_fd(fd: i32, mut buf: &[u8]) -> io::Result<()> {
    while !buf.is_empty() {
        // SAFETY: `write(2)` only reads `buf.len()` bytes from a valid slice.
        // The descriptor is an arbitrary integer chosen by the user; if it is
        // not open the call fails with EBADF, which is reported as an error.
        // No Rust object takes ownership of the descriptor, so it is never
        // closed by us.
        let n = unsafe { libc::write(fd, buf.as_ptr().cast(), buf.len()) };
        if n < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            return Err(err);
        }
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        buf = &buf[n as usize..];
    }
    Ok(())
}

/// Outside Unix a program inherits the three standard handles only, so a
/// descriptor above 2 is never open: the write fails as on a closed
/// descriptor ("Bad file descriptor").
#[cfg(not(unix))]
pub(crate) fn write_fd(_fd: i32, _buf: &[u8]) -> io::Result<()> {
    /// `ERROR_INVALID_HANDLE`, the system's code for `EBADF`.
    const INVALID_HANDLE: i32 = 6;
    Err(io::Error::from_raw_os_error(INVALID_HANDLE))
}

/// [`TraceKey::state`] before the key's setting was read.
const UNRESOLVED: u8 = 0;
/// The key writes nothing.
const OFF: u8 = 1;
/// The key writes to its sink.
const ON: u8 = 2;

/// One `GIT_TRACE*` variable.
///
/// Declare keys as `static`. The key's setting is looked up through
/// [`setting`](crate::setting) the first time the key is used, so it is off
/// unless the program configured tracing ([`configure`](crate::configure));
/// a library never reads `GIT_TRACE*` on its own. Checking
/// [`TraceKey::enabled`] after that is one relaxed atomic load and one
/// branch, so call sites stay cheap when tracing is off.
pub struct TraceKey {
    name: &'static str,
    /// [`UNRESOLVED`], [`OFF`] or [`ON`].
    state: AtomicU8,
    /// The destination while [`ON`]. Also serialises the resolution.
    sink: Mutex<Option<Sink>>,
}

impl TraceKey {
    /// A key for the setting (environment variable) `name`.
    pub const fn new(name: &'static str) -> TraceKey {
        TraceKey {
            name,
            state: AtomicU8::new(UNRESOLVED),
            sink: Mutex::new(None),
        }
    }

    /// The environment variable name.
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// Resolve the key from an explicit value (parsed like the variable,
    /// see [`Target::parse`]) instead of the configured settings. Has no
    /// effect if the key was already resolved. Meant for tests and for
    /// callers that compute the value themselves.
    pub fn init_from(&self, value: Option<&OsStr>) {
        self.resolve_with(|| value.map(OsStr::to_os_string));
    }

    /// Reads the setting (once, under the sink lock) unless another thread
    /// already did, and returns whether the key is on.
    #[cold]
    #[inline(never)]
    fn resolve_with(&self, value: impl FnOnce() -> Option<std::ffi::OsString>) -> bool {
        let mut guard = self.sink.lock().unwrap_or_else(|p| p.into_inner());
        let state = self.state.load(Ordering::Relaxed);
        if state != UNRESOLVED {
            return state == ON;
        }
        let sink = self.resolve(value().as_deref());
        let on = sink.is_some();
        *guard = sink;
        self.state
            .store(if on { ON } else { OFF }, Ordering::Relaxed);
        on
    }

    fn resolve(&self, value: Option<&OsStr>) -> Option<Sink> {
        match Target::parse(value) {
            Target::Disabled => None,
            Target::Unknown(v) => {
                warn(&messages::unknown_value(self.name, &v));
                None
            }
            Target::Stderr => Some(Sink::Stderr),
            Target::Fd(fd) => Some(Sink::Fd(fd)),
            Target::File(path) => match open_trace_file(&path) {
                Ok(f) => Some(Sink::File(f)),
                Err(e) => {
                    warn(&messages::cannot_open(&path.to_string_lossy(), &e));
                    None
                }
            },
        }
    }

    /// Whether this key currently produces output.
    ///
    /// The first call reads the key's setting; later calls are one atomic
    /// load and one branch.
    #[inline]
    pub fn enabled(&self) -> bool {
        match self.state.load(Ordering::Relaxed) {
            OFF => false,
            ON => true,
            _ => self.resolve_with(|| crate::setting(self.name)),
        }
    }

    /// Turn the key off for the rest of the process (for example
    /// `GIT_TRACE_PACKET` once pack data starts).
    pub fn disable(&self) {
        // Resolve first: an unusable value still warns once.
        self.enabled();
        let mut guard = self.sink.lock().unwrap_or_else(|p| p.into_inner());
        self.state.store(OFF, Ordering::Relaxed);
        *guard = None;
    }

    /// Write bytes exactly as given: no header, no newline. Used for
    /// verbatim keys such as `GIT_TRACE_PACKFILE`.
    pub fn write_raw(&self, buf: &[u8]) {
        if !self.enabled() {
            return;
        }
        let mut guard = match self.sink.lock() {
            Ok(g) => g,
            Err(p) => p.into_inner(),
        };
        let Some(sink) = guard.as_mut() else {
            return;
        };
        if let Err(e) = sink.write_all(buf) {
            *guard = None;
            self.state.store(OFF, Ordering::Relaxed);
            drop(guard);
            warn(&messages::cannot_write(self.name, &e));
        }
    }

    /// Write one trace line: header (unless `GIT_TRACE_BARE`), message and
    /// a newline if the message does not end in one.
    pub fn write_line(&self, loc: Location, msg: &[u8]) {
        if !self.enabled() {
            return;
        }
        let line = crate::format::line(crate::bare(), loc, msg);
        self.write_raw(&line);
    }

    /// Like [`TraceKey::write_line`] for formatted text; used by the
    /// [`trace!`](crate::trace) macro.
    pub fn write_fmt_line(&self, loc: Location, args: fmt::Arguments<'_>) {
        if !self.enabled() {
            return;
        }
        match args.as_str() {
            Some(s) => self.write_line(loc, s.as_bytes()),
            None => self.write_line(loc, args.to_string().as_bytes()),
        }
    }
}

impl fmt::Debug for TraceKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TraceKey")
            .field("name", &self.name)
            .field(
                "enabled",
                &match self.state.load(Ordering::Relaxed) {
                    UNRESOLVED => None,
                    s => Some(s == ON),
                },
            )
            .finish()
    }
}

fn warn(text: &str) {
    let _ = io::stderr().write_all(text.as_bytes());
}

/// Opens a trace file for appending. On Windows a named pipe
/// (`//./pipe/name`) is opened for plain writing: the append-only access
/// opens it, but a write then fails with "Permission denied".
fn open_trace_file(path: &std::path::Path) -> std::io::Result<File> {
    #[cfg(windows)]
    {
        let text = path
            .to_string_lossy()
            .replace('\\', "/")
            .to_ascii_lowercase();
        if text.starts_with("//./pipe/") || text.starts_with("//?/pipe/") {
            return OpenOptions::new().write(true).open(path);
        }
    }
    OpenOptions::new().append(true).create(true).open(path)
}
