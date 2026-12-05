// SPDX-License-Identifier: MIT
//! The command line's side of the library callbacks
//! (`rgit_progress::callback`): the messages of the transfer crates and
//! the remote's sideband text, printed on standard error exactly as git
//! prints them.

use std::io::Write;
use std::sync::Arc;

use rgit_progress::callback::{Level, Messages, Sink};

/// Prints every message on standard error: the prefix of its level, the
/// text and a line feed ([`Level::Partial`]: the text as it is).
struct Stderr;

impl Messages for Stderr {
    fn message(&self, level: Level, text: &str) {
        let mut err = std::io::stderr().lock();
        let _ = match level {
            Level::Partial => err.write_all(text.as_bytes()),
            _ => writeln!(err, "{}{text}", level.prefix()),
        };
    }
}

/// A sink that prints on standard error.
pub fn stderr_sink() -> Sink {
    Sink::new(Arc::new(Stderr))
}

/// The remote's messages (`remote: ...`) on standard error, decorated for
/// the terminal as git does.
pub fn remote_progress() -> rgit_protocol::Progress<std::io::Stderr> {
    rgit_protocol::Progress::stderr()
}
