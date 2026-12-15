// SPDX-License-Identifier: MIT
//! Where `git archive` writes: standard output or `-o <file>`, through
//! the internal gzip or a `tar.<format>.command` filter. (The archive
//! itself is made by [`rgit_archive::engine`].)

use std::io::{self, Write};
use std::process::{Child, ChildStdin, Command, Stdio};

use rgit_archive::engine::INTERNAL_GZIP;
use rgit_archive::gzip::GzipWriter;

use crate::messages::archive as msg;
use crate::prelude::*;

/// How the archive is written.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Backend {
    Tar,
    Zip,
    /// A tar piped through a command (`tar.<format>.command`).
    Filter(String),
}

/// Destination of the archive bytes.
pub enum Out {
    Plain(Box<dyn Write>),
    Gzip(GzipWriter<Box<dyn Write>>),
    Filter {
        child: Child,
        stdin: Option<ChildStdin>,
        command: String,
    },
}

impl Write for Out {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match self {
            Out::Plain(w) => w.write(buf),
            Out::Gzip(g) => g.write(buf),
            Out::Filter { stdin, .. } => match stdin {
                Some(s) => s.write(buf),
                None => Err(io::Error::from(io::ErrorKind::BrokenPipe)),
            },
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match self {
            Out::Plain(w) => w.flush(),
            Out::Gzip(g) => g.flush(),
            Out::Filter { stdin, .. } => stdin.as_mut().map_or(Ok(()), |s| s.flush()),
        }
    }
}

impl Out {
    /// Wrap `dest` for `backend` at compression `level`.
    pub fn new(dest: Dest, backend: &Backend, level: Option<&str>) -> Result<Out, Die> {
        let Backend::Filter(command) = backend else {
            return Ok(Out::Plain(dest.into_writer()));
        };
        if command == INTERNAL_GZIP {
            let level = match level {
                None => 6,
                Some(l) => match l.parse::<u32>() {
                    Ok(n) if n <= rgit_archive::gzip::MAX_LEVEL => n,
                    _ => return Err(Die::Fatal(msg::deflate_level(l))),
                },
            };
            let g = GzipWriter::new(dest.into_writer(), level).map_err(write_error)?;
            return Ok(Out::Gzip(g));
        }
        if command.is_empty() {
            return Err(Die::Fatal(msg::unable_to_start_filter(
                command,
                "No such file or directory",
            )));
        }
        let mut full = command.clone();
        if let Some(l) = level {
            full.push_str(" -");
            full.push_str(l);
        }
        let mut cmd = Command::new(rgit_fs::spawn::shell_path());
        cmd.arg("-c").arg(&full).stdin(Stdio::piped());
        // The filter writes where the archive would go.
        cmd.stdout(match dest {
            Dest::File(f) => Stdio::from(f),
            Dest::Stdout => Stdio::inherit(),
        });
        let mut child = cmd.spawn().map_err(|e| {
            Die::Fatal(msg::unable_to_start_filter(
                command,
                &crate::global::strerror(&e),
            ))
        })?;
        let stdin = child.stdin.take();
        Ok(Out::Filter {
            child,
            stdin,
            command: command.clone(),
        })
    }

    /// Flush and close: the gzip trailer, the end of the filter.
    pub fn finish(self) -> Result<(), Die> {
        match self {
            Out::Plain(mut w) => w.flush().map_err(write_error),
            Out::Gzip(g) => g.finish().map(drop).map_err(write_error),
            Out::Filter {
                mut child,
                stdin,
                command,
            } => {
                drop(stdin);
                let status = child.wait().map_err(|e| Die::from_error(&e))?;
                if status.success() {
                    Ok(())
                } else {
                    Err(Die::Fatal(msg::filter_failed(&command)))
                }
            }
        }
    }
}

/// Where the archive goes: the output file or standard output.
pub enum Dest {
    Stdout,
    File(std::fs::File),
}

impl Dest {
    /// Open `-o <file>`, or standard output.
    pub fn open(output: Option<&str>) -> Result<Dest, Die> {
        match output {
            None => Ok(Dest::Stdout),
            Some(path) => std::fs::File::create(path).map(Dest::File).map_err(|e| {
                Die::Fatal(msg::could_not_create(path, &crate::global::strerror(&e)))
            }),
        }
    }

    /// The destination as a buffered writer.
    pub fn into_writer(self) -> Box<dyn Write> {
        match self {
            // Not through std's line-buffered `Stdout`, which would split a
            // record at its last newline: `upload-archive` relays what
            // it reads from this output packet by packet, and git's
            // archiver writes a record at once.
            Dest::Stdout => Box::new(io::BufWriter::with_capacity(
                1 << 16,
                crate::commands::receive_pack::RawStdout,
            )),
            Dest::File(f) => Box::new(io::BufWriter::with_capacity(1 << 16, f)),
        }
    }
}

/// A failed write of the archive.
pub fn write_error(e: io::Error) -> Die {
    Die::Fatal(crate::global::strerror(&e))
}
