// SPDX-License-Identifier: MIT
//! Callbacks and tokens of long operations (ADR 0005, "Callbacks and
//! tokens"), for the plumbing crates and the library built on them.
//!
//! A library does not write to the process's standard streams. What a
//! transfer has to tell the user goes to the caller instead:
//!
//! - [`Progress`]: what a long operation is doing, and the text the other
//!   side of a fetch or push sends for the user (sideband channel 2) and
//!   its error message (channel 3).
//! - [`Messages`], passed around as a [`Sink`]: the `error:`, `warning:`,
//!   `hint:` and plain lines git prints while it goes on (or right before
//!   it gives up with the error that is returned).
//! - [`Cancel`]: stops an operation from another thread at its next check.
//!
//! The command line implements these traits to print exactly what git
//! prints; a library caller collects, shows or ignores them. Every callback
//! is called on the thread that called the operation (or on a thread the
//! operation started and joins before it returns), and only at coarse
//! points (per message, per packet, per pack), never per object.
//!
//! ```
//! use std::sync::{Arc, Mutex};
//! use rgit_progress::callback::{Level, Messages, Sink};
//!
//! /// Collects the messages of an operation.
//! #[derive(Default)]
//! struct Collect(Mutex<Vec<(Level, String)>>);
//!
//! impl Messages for Collect {
//!     fn message(&self, level: Level, text: &str) {
//!         self.0.lock().unwrap().push((level, text.to_owned()));
//!     }
//! }
//!
//! let collected = Arc::new(Collect::default());
//! let sink = Sink::new(collected.clone());
//! sink.warning("redirecting to https://example.com/repo.git/");
//! assert_eq!(
//!     collected.0.lock().unwrap()[0],
//!     (Level::Warning, "redirecting to https://example.com/repo.git/".to_owned())
//! );
//! ```

use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

/// How serious a message is. The command line prints [`Level::prefix`]
/// before the text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Level {
    /// The operation stops; the error that is returned follows (`fatal: `).
    /// Used where git prints a `fatal:` line of its own before the
    /// caller's final one (a failed sub-process, a pack that failed its
    /// checks).
    Fatal,
    /// A problem; the operation fails or goes on without the thing that
    /// failed (`error: `).
    Error,
    /// Something the user should know; the operation went on (`warning: `).
    Warning,
    /// Advice on what to do next (`hint: `).
    Hint,
    /// A line without a prefix (verbose output, a message of a helper
    /// program, text from the server).
    Info,
    /// Text that is not a line of its own: the command line writes it as
    /// it is, without a prefix and without a line end (pieces of a line
    /// that is completed by a later message, like git's `Looking up
    /// host ... done.`).
    Partial,
}

impl Level {
    /// The prefix git prints before a message of this level, with the
    /// colon and the space (`""` for [`Level::Info`] and
    /// [`Level::Partial`]).
    #[must_use]
    pub const fn prefix(self) -> &'static str {
        match self {
            Level::Fatal => "fatal: ",
            Level::Error => "error: ",
            Level::Warning => "warning: ",
            Level::Hint => "hint: ",
            Level::Info | Level::Partial => "",
        }
    }
}

/// Receives the messages of an operation.
///
/// `text` has no prefix and no trailing line feed; it may contain line
/// feeds of its own (a message of several lines). For [`Level::Partial`]
/// it is a piece of a line. Implementations take `&self` so that one
/// receiver can be shared by the parts of an operation (and its threads):
/// use interior mutability to collect.
pub trait Messages: Send + Sync {
    /// One message.
    fn message(&self, level: Level, text: &str);
}

/// A shared handle to a [`Messages`] receiver; cheap to clone. The
/// default handle drops every message.
///
/// Operations take a `Sink` in their settings and call it only when there
/// is something to say, so a handle costs nothing on the hot path.
#[derive(Clone, Default)]
pub struct Sink(Option<Arc<dyn Messages>>);

impl Sink {
    /// A handle that hands the messages to `receiver`.
    #[must_use]
    pub fn new(receiver: Arc<dyn Messages>) -> Sink {
        Sink(Some(receiver))
    }

    /// A handle that drops every message (the default).
    #[must_use]
    pub const fn discard() -> Sink {
        Sink(None)
    }

    /// Whether the messages are dropped (nothing to format).
    #[must_use]
    pub fn is_discarded(&self) -> bool {
        self.0.is_none()
    }

    /// Pass one message on.
    pub fn message(&self, level: Level, text: &str) {
        if let Some(r) = &self.0 {
            r.message(level, text);
        }
    }

    /// A [`Level::Fatal`] message.
    pub fn fatal(&self, text: &str) {
        self.message(Level::Fatal, text);
    }

    /// A [`Level::Error`] message.
    pub fn error(&self, text: &str) {
        self.message(Level::Error, text);
    }

    /// A [`Level::Warning`] message.
    pub fn warning(&self, text: &str) {
        self.message(Level::Warning, text);
    }

    /// A [`Level::Hint`] message.
    pub fn hint(&self, text: &str) {
        self.message(Level::Hint, text);
    }

    /// A [`Level::Info`] line.
    pub fn info(&self, text: &str) {
        self.message(Level::Info, text);
    }

    /// A [`Level::Partial`] piece of a line.
    pub fn partial(&self, text: &str) {
        self.message(Level::Partial, text);
    }
}

impl fmt::Debug for Sink {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(if self.0.is_some() {
            "Sink(..)"
        } else {
            "Sink(discard)"
        })
    }
}

/// Told what a long operation is doing; called on the calling thread.
///
/// Every method has an empty default, so an implementation picks what it
/// wants to see. [`NoProgress`] ignores everything.
///
/// The remote's text (`remote_message`) arrives as the server sent it:
/// pieces of channel 2 of the sideband, which may end in the middle of a
/// line and use `\r` to redraw a line (the server's own progress meters).
/// Concatenated, they are the server's output. `remote_end` says that the
/// stream ended, so that a last piece without a line end can be shown.
pub trait Progress: Send {
    /// A task starts (`Receiving objects`), with its total if known.
    fn start(&mut self, task: &str, total: Option<u64>) {
        let _ = (task, total);
    }

    /// `done` items of the current task are done.
    fn advance(&mut self, done: u64) {
        let _ = done;
    }

    /// The current task is finished.
    fn finish(&mut self) {}

    /// Text the other side sent for the user (sideband channel 2 of a
    /// fetch or push).
    fn remote_message(&mut self, text: &[u8]) {
        let _ = text;
    }

    /// The other side's message stream ended (end of the pack, or before
    /// an error).
    fn remote_end(&mut self) {}

    /// The other side gave up with this message (sideband channel 3); the
    /// operation fails with an error that carries it as well.
    fn remote_error(&mut self, text: &[u8]) {
        let _ = text;
    }
}

/// A [`Progress`] that ignores everything.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoProgress;

impl Progress for NoProgress {}

/// A borrowed [`Progress`] is one too (to hand `&mut dyn Progress` to
/// code that takes a `P: Progress`).
impl<P: Progress + ?Sized> Progress for &mut P {
    fn start(&mut self, task: &str, total: Option<u64>) {
        (**self).start(task, total);
    }

    fn advance(&mut self, done: u64) {
        (**self).advance(done);
    }

    fn finish(&mut self) {
        (**self).finish();
    }

    fn remote_message(&mut self, text: &[u8]) {
        (**self).remote_message(text);
    }

    fn remote_end(&mut self) {
        (**self).remote_end();
    }

    fn remote_error(&mut self, text: &[u8]) {
        (**self).remote_error(text);
    }
}

/// Stops an operation from another thread.
///
/// Clone it, hand one copy to the operation and keep the other;
/// [`Cancel::cancel`] makes the operation stop with [`Cancelled`] at its
/// next check (per packet, per pack, per file of a download). Temporary
/// files and locks are released by their guards on the way out.
///
/// ```
/// let cancel = rgit_progress::callback::Cancel::new();
/// let for_worker = cancel.clone();
/// assert!(for_worker.check().is_ok());
/// cancel.cancel();
/// assert!(for_worker.check().is_err());
/// ```
#[derive(Debug, Clone, Default)]
pub struct Cancel(Arc<AtomicBool>);

impl Cancel {
    /// A token that is not cancelled.
    #[must_use]
    pub fn new() -> Cancel {
        Cancel::default()
    }

    /// Ask every operation that holds a copy of this token to stop.
    pub fn cancel(&self) {
        self.0.store(true, Ordering::Relaxed);
    }

    /// Whether [`Cancel::cancel`] was called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        self.0.load(Ordering::Relaxed)
    }

    /// `Err(Cancelled)` once the token is cancelled.
    ///
    /// # Errors
    ///
    /// [`Cancelled`] when [`Cancel::cancel`] was called.
    pub fn check(&self) -> Result<(), Cancelled> {
        if self.is_cancelled() {
            Err(Cancelled)
        } else {
            Ok(())
        }
    }
}

/// The error of an operation stopped by its [`Cancel`] token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Cancelled;

impl fmt::Display for Cancelled {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(crate::messages::CANCELLED)
    }
}

impl std::error::Error for Cancelled {}

impl From<Cancelled> for std::io::Error {
    /// An [`std::io::ErrorKind::Interrupted`]-free error (kind `Other`)
    /// that carries [`Cancelled`] as its inner error, for operations that
    /// stop inside an `io::Read` or `io::Write`.
    fn from(c: Cancelled) -> std::io::Error {
        std::io::Error::other(c)
    }
}

/// Whether `e` is (or wraps) [`Cancelled`].
#[must_use]
pub fn is_cancelled(e: &std::io::Error) -> bool {
    e.get_ref().is_some_and(|i| i.is::<Cancelled>())
}
