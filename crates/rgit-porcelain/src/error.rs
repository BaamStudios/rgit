// SPDX-License-Identifier: MIT
//! Errors and diagnostics of this crate (ADR 0005, "Errors").
//!
//! Nothing here prints. What git writes to standard error before a
//! `fatal:` line, or while an operation goes on, is a [`Diagnostic`]; the
//! command line prints it with [`Diagnostic::prefix`] in front, a library
//! user may log it or ignore it.

use std::fmt;

pub use rgit_messages::Level;

/// A message git would print to standard error while it goes on (or
/// before it gives up): returned to the caller instead of printed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// How serious it is (`warning`, `error`, `hint`, ...).
    pub level: Level,
    /// The text, without the prefix and without a trailing line feed.
    pub text: String,
}

impl Diagnostic {
    /// A `warning: ` message.
    pub fn warning(text: impl Into<String>) -> Diagnostic {
        Diagnostic {
            level: Level::Warning,
            text: text.into(),
        }
    }

    /// An `error: ` message (the operation went on, or a later
    /// [`Error`] ends it).
    pub fn error(text: impl Into<String>) -> Diagnostic {
        Diagnostic {
            level: Level::Error,
            text: text.into(),
        }
    }

    /// The prefix git prints in front of the text, with the trailing space
    /// (`"warning: "`).
    #[must_use]
    pub fn prefix(&self) -> &'static str {
        self.level.prefix()
    }
}

/// The line as git prints it, without the line feed: `<prefix><text>`.
impl fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}{}", self.prefix(), self.text)
    }
}

/// What went wrong, see [`Error::kind`].
#[derive(Debug)]
#[non_exhaustive]
pub enum ErrorKind {
    /// Finding or checking the repository failed (not a repository,
    /// dubious ownership, unknown format, ...).
    /// [`rgit_repo::Error::report`] has git's lines, the last one fatal.
    Setup(rgit_repo::Error),
    /// The configuration could not be read (a file that does not parse,
    /// a bad include, a bad `-c` entry). [`rgit_config::Error::report`]
    /// has git's lines.
    Config(rgit_config::Error),
    /// Anything else; the text is what git prints after `fatal: `.
    Fatal(String),
    /// A configuration value that is not valid for its key
    /// (`core.looseCompression`, `core.bigFileThreshold`, ...); the text
    /// is what git prints after `fatal: `.
    ConfigValue(String),
}

/// The error of an operation of this crate: what went wrong and the
/// diagnostics that came before it.
#[derive(Debug)]
pub struct Error {
    kind: ErrorKind,
    diagnostics: Vec<Diagnostic>,
}

impl Error {
    /// An error of `kind` without diagnostics.
    pub fn new(kind: ErrorKind) -> Error {
        Error {
            kind,
            diagnostics: Vec::new(),
        }
    }

    /// `fatal: <message>`.
    pub fn fatal(message: impl Into<String>) -> Error {
        Error::new(ErrorKind::Fatal(message.into()))
    }

    /// The error with `diagnostics` reported before it.
    #[must_use]
    pub fn with_diagnostics(mut self, diagnostics: Vec<Diagnostic>) -> Error {
        self.diagnostics = diagnostics;
        self
    }

    /// What went wrong.
    pub fn kind(&self) -> &ErrorKind {
        &self.kind
    }

    /// Messages git would have printed before the final one, in order.
    pub fn diagnostics(&self) -> &[Diagnostic] {
        &self.diagnostics
    }

    /// The parts, for a caller that renders them itself.
    pub fn into_parts(self) -> (ErrorKind, Vec<Diagnostic>) {
        (self.kind, self.diagnostics)
    }
}

impl From<rgit_repo::Error> for Error {
    fn from(e: rgit_repo::Error) -> Error {
        Error::new(ErrorKind::Setup(e))
    }
}

impl From<rgit_config::Error> for Error {
    fn from(e: rgit_config::Error) -> Error {
        Error::new(ErrorKind::Config(e))
    }
}

/// The text git prints after `fatal: ` (for setup and configuration
/// errors: their last line).
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.kind {
            ErrorKind::Setup(e) => fmt::Display::fmt(e, f),
            ErrorKind::Config(e) => fmt::Display::fmt(e, f),
            ErrorKind::Fatal(m) | ErrorKind::ConfigValue(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match &self.kind {
            ErrorKind::Setup(e) => Some(e),
            ErrorKind::Config(e) => Some(e),
            ErrorKind::Fatal(_) | ErrorKind::ConfigValue(_) => None,
        }
    }
}

/// Result of the operations of this crate.
pub type Result<T, E = Error> = std::result::Result<T, E>;
