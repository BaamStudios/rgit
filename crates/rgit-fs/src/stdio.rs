// SPDX-License-Identifier: MIT
//! Standard output that ends the process the way git does when the reader
//! of a pipe has gone.
//!
//! On Unix, a write to a pipe without reader kills the process with
//! SIGPIPE (the `rgit` binary restores the default action), so
//! `rgit log | head -1` ends quietly. Windows has no signal: the write
//! fails with `ERROR_NO_DATA` (or `ERROR_BROKEN_PIPE`), which most
//! commands do not check; they would carry on and end with status 0.
//! Git for Windows ends such a command with status 141 (128 + SIGPIPE) and
//! without a message (observed with `git log | head -1`).
//!
//! [`stdout`] is `std::io::stdout` on every other system. On Windows it is
//! the same writer, except that a write that fails because the reader is
//! gone removes the registered lock files and ends the process with 141.
//! A reader that exits after it read everything it wanted, while the
//! writer had finished, is no error: nothing is written afterwards.

#[cfg(not(windows))]
pub use std::io::{Stdout, StdoutLock, stdout};

#[cfg(windows)]
pub use win::{Stdout, StdoutLock, die_by_sigpipe, stdout};

/// Whether standard output is a terminal.
pub fn is_terminal() -> bool {
    use std::io::IsTerminal as _;
    std::io::stdout().is_terminal()
}

/// Whether `e` says that the reader of the pipe is gone.
#[cfg(any(windows, test))]
fn is_broken_pipe(e: &std::io::Error) -> bool {
    // ERROR_BROKEN_PIPE, ERROR_NO_DATA ("the pipe is being closed").
    e.kind() == std::io::ErrorKind::BrokenPipe || matches!(e.raw_os_error(), Some(109 | 232))
}

#[cfg(windows)]
mod win {
    use std::io::{self, IoSlice, Write};
    use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, RawHandle};

    /// What a failed write is: the reader went away (the process ends), or
    /// another error (the caller decides).
    fn check<T>(r: io::Result<T>) -> io::Result<T> {
        match r {
            Err(e) if super::is_broken_pipe(&e) => die_by_sigpipe(),
            r => r,
        }
    }

    /// Status of a process killed by SIGPIPE, as a shell reports it.
    const EXIT_SIGPIPE: i32 = 141;

    /// The end of a command whose output nobody reads any more.
    pub fn die_by_sigpipe() -> ! {
        crate::remove_registered_files();
        std::process::exit(EXIT_SIGPIPE)
    }

    /// `std::io::Stdout` that ends the process when the reader is gone.
    pub struct Stdout(io::Stdout);

    /// `std::io::StdoutLock` that ends the process when the reader is gone.
    pub struct StdoutLock<'a>(io::StdoutLock<'a>);

    pub fn stdout() -> Stdout {
        Stdout(io::stdout())
    }

    impl Stdout {
        pub fn lock(&self) -> StdoutLock<'static> {
            StdoutLock(self.0.lock())
        }
    }

    macro_rules! writer {
        ($t:ty) => {
            impl Write for $t {
                fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                    check(self.0.write(buf))
                }
                fn write_vectored(&mut self, bufs: &[IoSlice<'_>]) -> io::Result<usize> {
                    check(self.0.write_vectored(bufs))
                }
                fn flush(&mut self) -> io::Result<()> {
                    check(self.0.flush())
                }
                fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
                    check(self.0.write_all(buf))
                }
                fn write_fmt(&mut self, args: std::fmt::Arguments<'_>) -> io::Result<()> {
                    check(self.0.write_fmt(args))
                }
            }
        };
    }
    writer!(Stdout);
    writer!(StdoutLock<'_>);

    impl AsHandle for Stdout {
        fn as_handle(&self) -> BorrowedHandle<'_> {
            self.0.as_handle()
        }
    }
    impl AsRawHandle for Stdout {
        fn as_raw_handle(&self) -> RawHandle {
            self.0.as_raw_handle()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Error, ErrorKind};

    #[test]
    fn broken_pipe_errors() {
        assert!(super::is_broken_pipe(&Error::from(ErrorKind::BrokenPipe)));
        assert!(super::is_broken_pipe(&Error::from_raw_os_error(232)));
        assert!(super::is_broken_pipe(&Error::from_raw_os_error(109)));
        assert!(!super::is_broken_pipe(&Error::from(ErrorKind::NotFound)));
        assert!(!super::is_broken_pipe(&Error::from_raw_os_error(112)));
    }
}
