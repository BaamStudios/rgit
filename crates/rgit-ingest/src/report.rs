// SPDX-License-Identifier: MIT
//! Where the diagnostics of the checks go. The library prints nothing:
//! the caller decides (standard error for the command line, the sideband
//! of a push for a server).

/// How serious a diagnostic line is.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Level {
    /// Printed as `error: <text>`.
    Error,
    /// Printed as `warning: <text>`.
    Warning,
}

impl Level {
    /// The prefix of the line (`error: ` or `warning: `).
    pub fn prefix(self) -> &'static str {
        match self {
            Level::Error => "error: ",
            Level::Warning => "warning: ",
        }
    }
}

/// Receives the diagnostics of the checks. Objects are checked from
/// several threads, so the receiver is shared.
pub trait Report: Sync {
    /// One line (without prefix and newline).
    fn line(&self, level: Level, text: &str);

    /// Lines that belong together (one object's findings): a receiver may
    /// keep them from interleaving with other threads' lines.
    fn lines(&self, lines: &[(Level, String)]) {
        for (level, text) in lines {
            self.line(*level, text);
        }
    }
}

/// A [`Report`] that drops everything.
#[derive(Clone, Copy, Debug, Default)]
pub struct Discard;

impl Report for Discard {
    fn line(&self, _level: Level, _text: &str) {}
}
