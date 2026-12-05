// SPDX-License-Identifier: MIT
//! A [`Connection`] over the standard input and output of a child process
//! (local service programs and `ssh`).

use std::io::{self, Read, Write};
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use crate::command::Command;
use crate::sigpipe::IgnoreSigpipe;
use crate::{Connection, Error, Result, WriteHalf, messages};
use rgit_progress::callback::Sink;

/// A running child process speaking the protocol on stdin/stdout. Its
/// stderr is inherited, so ssh password prompts and remote messages reach
/// the user directly.
#[derive(Debug)]
pub struct ChildConnection {
    child: Child,
    stdin: Stdin,
    stdout: ChildStdout,
    /// A service that exits early (a fake `--upload-pack`, a failing
    /// server) must not kill rgit with SIGPIPE: writes fail with EPIPE.
    _sigpipe: IgnoreSigpipe,
}

impl ChildConnection {
    /// Trace and start `cmd` with piped stdin/stdout. A program that
    /// cannot be started is reported to `sink` (`fatal: cannot exec ...`)
    /// before the error is returned.
    pub fn spawn(cmd: &Command, sink: &Sink) -> Result<ChildConnection> {
        cmd.trace();
        let mut c = cmd.to_std();
        c.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = c.spawn().map_err(|e| spawn_error(cmd, e, sink))?;
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            return Err(Error::Other(messages::UNABLE_TO_FORK.into()));
        };
        Ok(ChildConnection {
            child,
            stdin: Stdin(Some(stdin)),
            stdout,
            _sigpipe: IgnoreSigpipe::new(),
        })
    }
}

impl ChildConnection {
    /// A copy of the child's standard output for another process's
    /// standard input (a remote helper's `import` stream for
    /// `fast-import`).
    pub(crate) fn stdout_stdio(&self) -> Result<Stdio> {
        dup_stdio(&self.stdout)
    }

    /// A copy of the child's standard input for another process's
    /// standard output (`fast-export` writing to a remote helper).
    pub(crate) fn stdin_stdio(&self) -> Result<Stdio> {
        match &self.stdin.0 {
            Some(s) => dup_stdio(s),
            None => Err(Error::Io(io::ErrorKind::BrokenPipe.into())),
        }
    }
}

#[cfg(unix)]
fn dup_stdio(fd: &impl std::os::fd::AsFd) -> Result<Stdio> {
    Ok(Stdio::from(fd.as_fd().try_clone_to_owned()?))
}

#[cfg(windows)]
fn dup_stdio(handle: &impl std::os::windows::io::AsHandle) -> Result<Stdio> {
    Ok(Stdio::from(handle.as_handle().try_clone_to_owned()?))
}

#[cfg(not(any(unix, windows)))]
fn dup_stdio<T>(_fd: &T) -> Result<Stdio> {
    Err(Error::Other(messages::UNABLE_TO_FORK.into()))
}

/// The child's standard input, closed early by [`WriteHalf::close_write`].
#[derive(Debug)]
struct Stdin(Option<ChildStdin>);

impl Write for Stdin {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.0 {
            Some(s) => s.write(buf),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.0 {
            Some(s) => s.flush(),
            None => Ok(()),
        }
    }
}

impl WriteHalf for Stdin {
    fn close_write(&mut self) {
        self.0 = None;
    }
}

/// Report a failed start like git (`fatal: cannot exec '<prog>': <reason>`)
/// to `sink` and return the error for the caller's final `fatal:` line.
pub(crate) fn spawn_error(cmd: &Command, e: io::Error, sink: &Sink) -> Error {
    let reason = match rgit_fs::spawn::no_shell_hint() {
        Some(hint) if cmd.resolved_argv()[0] == rgit_fs::spawn::shell_path() => hint.to_owned(),
        _ => rgit_trace::messages::strerror(&e),
    };
    // Git for Windows starts the program itself (no fork), so a failed start
    // reads `error: cannot spawn <prog>: <reason>`.
    if cfg!(windows) {
        sink.error(&format!("cannot spawn {}: {reason}", cmd.program_display()));
    } else {
        sink.fatal(&messages::cannot_exec(&cmd.program_display(), &reason));
    }
    Error::Spawn {
        message: messages::UNABLE_TO_FORK.into(),
        source: e,
    }
}

impl ChildConnection {
    /// Close the child's input, read what it still writes and wait for
    /// it. A child that finishes its output after the last answer was
    /// read (a remote helper ending a response) then does not write into
    /// a closed pipe. How the child exits does not matter.
    pub(crate) fn finish_reading(self) {
        let ChildConnection {
            mut child,
            stdin,
            mut stdout,
            _sigpipe,
        } = self;
        drop(stdin);
        let _ = io::copy(&mut stdout, &mut io::sink());
        drop(stdout);
        let _ = child.wait();
    }
}

impl Read for ChildConnection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.stdout.read(buf)
    }
}

impl Write for ChildConnection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.stdin.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.stdin.flush()
    }
}

impl Connection for ChildConnection {
    fn is_stateless(&self) -> bool {
        false
    }

    fn end_request(&mut self) -> Result<()> {
        self.stdin.flush()?;
        Ok(())
    }

    fn split(&mut self) -> (&mut (dyn Read + Send), &mut dyn WriteHalf) {
        (&mut self.stdout, &mut self.stdin)
    }

    fn close(self: Box<Self>) -> Result<()> {
        let ChildConnection {
            mut child,
            stdin,
            stdout,
            _sigpipe,
        } = *self;
        drop(stdin);
        drop(stdout);
        let status = child.wait()?;
        if status.success() {
            Ok(())
        } else {
            Err(Error::ServiceFailed(status.code()))
        }
    }
}
