// SPDX-License-Identifier: MIT

//! Messages for the user that do not stop an operation.

use std::fmt;

/// A message git prints to standard error while an operation goes on
/// (`error:` and `warning:` lines, report lines without a prefix).
///
/// The crate never prints: operations that have such messages take a
/// [`NoticeSink`] and call it when git would print, so the caller can
/// interleave them with its own output (progress meters) the way git does.
/// `Display` gives the line as git prints it, without the newline.
///
/// ```
/// use rgit_pack::Notice;
/// assert_eq!(Notice::Warning("x").to_string(), "warning: x");
/// assert_eq!(Notice::Plain("x").to_string(), "x");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Notice<'a> {
    /// `error: <text>`.
    Error(&'a str),
    /// `warning: <text>`.
    Warning(&'a str),
    /// A line printed as it is.
    Plain(&'a str),
}

impl Notice<'_> {
    /// The text without its prefix.
    pub fn text(&self) -> &str {
        match self {
            Notice::Error(t) | Notice::Warning(t) | Notice::Plain(t) => t,
        }
    }
}

impl fmt::Display for Notice<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Notice::Error(t) => write!(f, "error: {t}"),
            Notice::Warning(t) => write!(f, "warning: {t}"),
            Notice::Plain(t) => f.write_str(t),
        }
    }
}

/// Receives the [`Notice`]s of an operation, in the order git prints them.
/// Called only when there is something to say, never per object.
///
/// The command line passes `&mut |n| eprintln!("{n}")`; a library caller
/// may collect them or ignore them (`&mut |_| {}`).
pub type NoticeSink<'a> = &'a mut dyn FnMut(Notice<'_>);
