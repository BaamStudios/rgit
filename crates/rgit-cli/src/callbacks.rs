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
        let mut err = crate::argv::stderr();
        let _ = match level {
            Level::Partial => err.write_all(text.as_bytes()),
            // As git prints them: see `without_controls`.
            Level::Fatal | Level::Error | Level::Warning => {
                let text = crate::argv::permission_notes(text.to_owned());
                writeln!(
                    err,
                    "{}{}",
                    level.prefix(),
                    crate::argv::without_controls(&text)
                )
            }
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
    let (colors, allowed) = crate::color::remote_message_settings();
    rgit_protocol::Progress::stderr()
        .remote_colors(colors)
        .allowed_controls(allowed)
}

/// Progress meters on standard error when `show` (else hidden ones that
/// only trace2 sees): broken into lines for the terminal width and with
/// the delay of `GIT_PROGRESS_DELAY`.
pub fn meters(show: bool) -> rgit_progress::Meters {
    if !show {
        return rgit_progress::Meters::hidden();
    }
    rgit_progress::Meters::new(stderr_sink(), term_columns()).delay(progress_delay())
}

/// Whether standard error is a terminal (where meters are shown unless
/// asked otherwise).
pub fn stderr_is_terminal() -> bool {
    use std::io::IsTerminal;
    std::io::stderr().is_terminal()
}

/// The terminal width for the meters: `COLUMNS`, else the width of the
/// terminal on standard error, else 80.
fn term_columns() -> usize {
    if let Some(n) = std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.trim().parse::<usize>().ok())
        .filter(|&n| n > 0)
    {
        return n;
    }
    #[cfg(unix)]
    {
        // SAFETY: TIOCGWINSZ fills the winsize struct we own; an fd that is
        // not a terminal makes the call fail and the struct is ignored.
        unsafe {
            let mut ws: libc::winsize = std::mem::zeroed();
            if libc::ioctl(2, libc::TIOCGWINSZ, &mut ws) == 0 && ws.ws_col > 0 {
                return usize::from(ws.ws_col);
            }
        }
    }
    80
}

/// `GIT_PROGRESS_DELAY` in seconds (default 2).
fn progress_delay() -> u64 {
    std::env::var("GIT_PROGRESS_DELAY")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(2)
}

/// Runs the editor as git does: the dumb-terminal check reads the process
/// environment, and the "Waiting for your editor" hint goes to standard
/// error when that is a terminal.
pub fn launch_editor(
    editor: Option<&str>,
    path: &std::path::Path,
    opts: &rgit_ident::editor::LaunchOptions,
) -> Result<(), rgit_ident::editor::EditorError> {
    let mut stderr = crate::argv::stderr();
    let hint = (opts.hint && stderr.is_terminal()).then_some(&mut stderr as &mut dyn Write);
    rgit_ident::editor::launch_with_term(
        editor,
        path,
        opts,
        &rgit_config::SystemEnv::default(),
        hint,
    )
}
