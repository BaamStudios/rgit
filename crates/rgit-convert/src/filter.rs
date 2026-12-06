// SPDX-License-Identifier: MIT

//! Filter drivers (gitattributes(5) `filter`): external `clean` and
//! `smudge` commands run once per file, and long-running `process`
//! filters that speak the protocol of
//! Documentation/technical/long-running-process-protocol.adoc.
//!
//! Behaviour observed from git 2.56:
//!
//! - `%f` in `clean` / `smudge` becomes the shell-quoted path; the command
//!   is run through `/bin/sh -c` when it contains shell syntax, from the
//!   top of the work tree. A filter that does not read its input is fine.
//! - A single-file filter that exits with status `n` is reported as
//!   `error: external filter '<cmd>' failed <n>` and
//!   `error: external filter '<cmd>' failed`; the content then passes
//!   unchanged, unless the driver is `required` (the caller dies).
//! - A `process` filter takes precedence over `clean` / `smudge`. It is
//!   started for the first file that needs it and kept for the rest of the
//!   command (one process per command line; here: per [`FilterSession`]).
//!   A failed start is retried for the next file. `status=error` fails one file; `status=abort` stops
//!   using the capability; a broken conversation
//!   (`error: external filter '<cmd>' failed`) stops the process, which is
//!   started again for the next file.
//! - At exit the filter's standard input is closed and rgit waits for it
//!   ([`FilterSession::finish`]).
//!
//! No state is kept per process: the running `process` filters and the
//! environment every filter inherits belong to a [`FilterSession`] the
//! caller owns, and messages git prints (`error: external filter ...`) are
//! handed to a caller-supplied `report` callback as [`Notice`]s at the
//! moment git would print them.
//!
//! ```no_run
//! use rgit_convert::Notice;
//! use rgit_convert::filter::{Context, Direction, Driver, FilterSession, Meta, Outcome};
//!
//! let driver = Driver {
//!     name: "upper".into(),
//!     clean: Some("tr a-z A-Z".into()),
//!     ..Driver::default()
//! };
//! let mut session = FilterSession::new();
//! let mut report = |n: Notice| eprintln!("{n:?}");
//! let out = session.apply(
//!     &driver,
//!     Direction::Clean,
//!     b"a.txt",
//!     b"abc\n",
//!     &Meta::default(),
//!     &Context::default(),
//!     false,
//!     &mut report,
//! );
//! assert_eq!(out, Outcome::Filtered(b"ABC\n".to_vec()));
//! session.finish(&mut report);
//! ```

use std::ffi::{OsStr, OsString};
use std::io::{BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Stdio};

use rgit_protocol::pktline::{MAX_DATA_LEN, Packet, Reader, Writer};
use rgit_transport::command::{Command, sq_quote};
use rgit_transport::sigpipe::IgnoreSigpipe;

use crate::{Notice, messages};

/// A filter driver (`filter.<name>.*`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Driver {
    /// The driver name (the `filter` attribute's value).
    pub name: String,
    /// `filter.<name>.clean` (an empty value counts as unset).
    pub clean: Option<String>,
    /// `filter.<name>.smudge`.
    pub smudge: Option<String>,
    /// `filter.<name>.process`.
    pub process: Option<String>,
    /// `filter.<name>.required`.
    pub required: bool,
}

impl Driver {
    /// The command run for `dir` when no `process` filter is configured.
    #[must_use]
    pub fn command(&self, dir: Direction) -> Option<&str> {
        match dir {
            Direction::Clean => self.clean.as_deref(),
            Direction::Smudge => self.smudge.as_deref(),
        }
    }
}

/// Which way content goes through a filter.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    /// Into the repository (`clean`).
    Clean,
    /// Into the work tree (`smudge`).
    Smudge,
}

impl Direction {
    fn word(self) -> &'static str {
        match self {
            Direction::Clean => "clean",
            Direction::Smudge => "smudge",
        }
    }
}

/// What a `process` filter is told about the blob it smudges.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Meta {
    /// The ref being checked out (`ref=`).
    pub refname: Option<String>,
    /// The commit or tree being checked out (`treeish=`).
    pub treeish: Option<String>,
    /// The blob (`blob=`).
    pub blob: Option<String>,
}

/// Where filters run.
#[derive(Debug, Clone, Default)]
pub struct Context {
    /// The directory filters run in (the top of the work tree).
    pub cwd: Option<PathBuf>,
    /// Environment variables to set for the filter.
    pub env: Vec<(OsString, OsString)>,
    /// The environment the filter starts from (the process environment
    /// unless a library hands the one of its repository handle); the
    /// base environment of the session and [`Context::env`] are set on
    /// top of it.
    pub child_env: rgit_transport::command::ChildEnv,
}

/// The result of [`apply`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The filtered content.
    Filtered(Vec<u8>),
    /// The driver has no command for this direction (or the process filter
    /// lacks or aborted the capability).
    NotRun,
    /// The filter failed (already reported through `report`).
    Failed,
    /// A `process` filter delayed the blob (only when asked with
    /// `can_delay`); fetch it after [`list_available`] names it.
    Delayed,
}

/// Variables and their values.
type EnvList = Vec<(OsString, OsString)>;

/// The environment of [`FilterSession::set_base_env`], or how to compute
/// it.
enum BaseEnv {
    None,
    Ready(EnvList),
    Lazy(Box<dyn FnOnce() -> EnvList + Send>),
}

/// The filter drivers of one operation (for the command line: one command):
/// the long-running `process` filters it started and the environment every
/// filter inherits on top of this process's.
///
/// A `process` filter is started by the first [`FilterSession::apply`] that
/// needs it and kept until [`FilterSession::finish`], which closes its
/// input and waits for it. Dropping the session finishes the processes as
/// well, but without reporting (a filter that died of a signal is not
/// mentioned); call [`FilterSession::finish`] to get those messages.
///
/// The session is `Send`, so a caller may keep it in a field of its
/// repository handle or behind a lock; it is not shared implicitly between
/// handles.
pub struct FilterSession {
    base_env: BaseEnv,
    processes: Vec<Process>,
}

impl Default for FilterSession {
    fn default() -> Self {
        Self::new()
    }
}

impl std::fmt::Debug for FilterSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FilterSession")
            .field(
                "processes",
                &self.processes.iter().map(|p| &p.cmd).collect::<Vec<_>>(),
            )
            .finish_non_exhaustive()
    }
}

impl FilterSession {
    /// A session without running filters whose filters inherit only this
    /// process's environment (and [`Context::env`]).
    #[must_use]
    pub const fn new() -> Self {
        FilterSession {
            base_env: BaseEnv::None,
            processes: Vec::new(),
        }
    }

    /// Sets the environment every filter started from now on inherits on
    /// top of this process's (the command line passes the exports of its
    /// global options). [`Context::env`] is applied after it.
    pub fn set_base_env(&mut self, env: Vec<(OsString, OsString)>) {
        self.base_env = BaseEnv::Ready(env);
    }

    /// Like [`FilterSession::set_base_env`], with the environment computed
    /// by `env` when the first filter starts (most operations never start
    /// one, and computing it may be costly).
    pub fn set_base_env_with(
        &mut self,
        env: impl FnOnce() -> Vec<(OsString, OsString)> + Send + 'static,
    ) {
        self.base_env = BaseEnv::Lazy(Box::new(env));
    }

    /// Runs `data`, the content of `path`, through `driver` in direction
    /// `dir`. With `can_delay` a `process` filter that supports `delay` may
    /// answer [`Outcome::Delayed`]; fetch the blob after
    /// [`FilterSession::list_available`] names it.
    ///
    /// Problems are not errors: they are passed to `report` the moment git
    /// prints them (`error: external filter '<cmd>' failed`, ...), and the
    /// result is [`Outcome::Failed`]. Whether that is fatal (a `required`
    /// driver) is the caller's decision.
    #[allow(clippy::too_many_arguments)]
    pub fn apply(
        &mut self,
        driver: &Driver,
        dir: Direction,
        path: &[u8],
        data: &[u8],
        meta: &Meta,
        ctx: &Context,
        can_delay: bool,
        report: &mut dyn FnMut(Notice),
    ) -> Outcome {
        if let Some(cmd) = &driver.process {
            return self.apply_process(cmd, dir, path, data, meta, ctx, can_delay, report);
        }
        match driver.command(dir) {
            Some(cmd) => self.run_single(cmd, path, data, ctx, report),
            None => Outcome::NotRun,
        }
    }

    /// Asks the `process` filter `cmd` which delayed blobs are ready
    /// (`command=list_available_blobs`). An empty list means that no more
    /// will come.
    ///
    /// # Errors
    /// `Err` when no such filter runs in this session, or when it failed
    /// (reported through `report`; the process is stopped).
    #[allow(clippy::result_unit_err)]
    pub fn list_available(
        &mut self,
        cmd: &str,
        report: &mut dyn FnMut(Notice),
    ) -> Result<Vec<Vec<u8>>, ()> {
        let Some(idx) = self.processes.iter().position(|p| p.cmd == cmd) else {
            return Err(());
        };
        let _sigpipe = IgnoreSigpipe::new();
        match self.processes[idx].list_available() {
            Ok(l) => Ok(l),
            Err(Broken) => {
                let p = self.processes.remove(idx);
                report(Notice::Error(messages::filter_failed(cmd)));
                p.kill(report);
                Err(())
            }
        }
    }

    /// Ends all `process` filters: closes their input and waits for them.
    /// A filter that died of a signal is reported. The session stays
    /// usable; a later [`FilterSession::apply`] starts filters again.
    pub fn finish(&mut self, report: &mut dyn FnMut(Notice)) {
        for p in std::mem::take(&mut self.processes) {
            p.finish(report);
        }
    }

    /// The base environment, computed now if it was given lazily.
    fn base_env(&mut self) -> Option<&EnvList> {
        if matches!(self.base_env, BaseEnv::Lazy(_)) {
            if let BaseEnv::Lazy(f) = std::mem::replace(&mut self.base_env, BaseEnv::None) {
                self.base_env = BaseEnv::Ready(f());
            }
        }
        match &self.base_env {
            BaseEnv::Ready(env) => Some(env),
            _ => None,
        }
    }

    fn command_for(&mut self, cmd: &OsStr, ctx: &Context) -> std::process::Command {
        command_for(cmd, self.base_env(), ctx)
    }

    fn run_single(
        &mut self,
        cmd: &str,
        path: &[u8],
        data: &[u8],
        ctx: &Context,
        report: &mut dyn FnMut(Notice),
    ) -> Outcome {
        let c = self.command_for(&expand(cmd, path), ctx);
        run_single(c, cmd, data, report)
    }

    #[allow(clippy::too_many_arguments)]
    fn apply_process(
        &mut self,
        cmd: &str,
        dir: Direction,
        path: &[u8],
        data: &[u8],
        meta: &Meta,
        ctx: &Context,
        can_delay: bool,
        report: &mut dyn FnMut(Notice),
    ) -> Outcome {
        let idx = match self.processes.iter().position(|p| p.cmd == cmd) {
            Some(i) => i,
            None => {
                let c = self.command_for(OsStr::new(cmd), ctx);
                match Process::start(c, cmd, report) {
                    Some(p) => {
                        self.processes.push(p);
                        self.processes.len() - 1
                    }
                    None => return Outcome::Failed,
                }
            }
        };
        let procs = &mut self.processes;
        if !procs[idx].supports(dir) {
            return Outcome::NotRun;
        }
        let _sigpipe = IgnoreSigpipe::new();
        match procs[idx].filter(dir, path, data, meta, can_delay) {
            Ok(Answer::Content(c)) => Outcome::Filtered(c),
            Ok(Answer::Delayed) => Outcome::Delayed,
            Ok(Answer::Error) => Outcome::Failed,
            Ok(Answer::Abort) => {
                procs[idx].drop_capability(dir);
                Outcome::Failed
            }
            Err(Broken) => {
                let p = procs.remove(idx);
                report(Notice::Error(messages::filter_failed(cmd)));
                p.kill(report);
                Outcome::Failed
            }
        }
    }
}

impl Drop for FilterSession {
    fn drop(&mut self) {
        self.finish(&mut |_| {});
    }
}

fn command_for(cmd: &OsStr, base_env: Option<&EnvList>, ctx: &Context) -> std::process::Command {
    let mut c = Command::shell(cmd.to_owned());
    c.child_env(&ctx.child_env);
    if let Some(env) = base_env {
        c.base_env(env);
    }
    c.trace();
    let mut std = c.to_std();
    for (k, v) in &ctx.env {
        std.env(k, v);
    }
    if let Some(d) = &ctx.cwd {
        std.current_dir(d);
    }
    std
}

/// Reports a failed start like git: `cannot run` for a program looked up
/// in `PATH`, `cannot exec` otherwise.
fn report_spawn_error(cmd: &str, e: &std::io::Error, report: &mut dyn FnMut(Notice)) {
    let reason = rgit_trace::messages::strerror(e);
    let program = cmd.split_ascii_whitespace().next().unwrap_or(cmd);
    report(if program.contains('/') && cfg!(windows) {
        // Git for Windows spawns the program itself.
        Notice::Error(messages::cannot_spawn(program, &reason))
    } else if program.contains('/') {
        Notice::Fatal(messages::cannot_exec(program, &reason))
    } else {
        Notice::Error(messages::cannot_run(program, &reason))
    });
}

/// `%f` replaced by the quoted path.
fn expand(cmd: &str, path: &[u8]) -> OsString {
    let bytes = cmd.as_bytes();
    let mut out = Vec::with_capacity(bytes.len() + path.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && bytes.get(i + 1) == Some(&b'f') {
            out.extend_from_slice(&sq_quote(path));
            i += 2;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    os_from_bytes(out)
}

#[cfg(unix)]
fn os_from_bytes(b: Vec<u8>) -> OsString {
    use std::os::unix::ffi::OsStringExt;
    OsString::from_vec(b)
}

#[cfg(not(unix))]
fn os_from_bytes(b: Vec<u8>) -> OsString {
    OsString::from(String::from_utf8_lossy(&b).into_owned())
}

/// Runs the single-file filter `cmd`, prepared as `c`, over `data`.
fn run_single(
    mut c: std::process::Command,
    cmd: &str,
    data: &[u8],
    report: &mut dyn FnMut(Notice),
) -> Outcome {
    c.stdin(Stdio::piped()).stdout(Stdio::piped());
    let _sigpipe = IgnoreSigpipe::new();
    let mut child = match c.spawn() {
        Ok(c) => c,
        Err(e) => {
            report_spawn_error(cmd, &e, report);
            report(Notice::Error(messages::cannot_fork_filter(cmd)));
            report(Notice::Error(messages::filter_failed(cmd)));
            return Outcome::Failed;
        }
    };
    let mut stdin = child.stdin.take().expect("piped");
    let mut stdout = child.stdout.take().expect("piped");
    let mut out = Vec::new();
    let read_ok = std::thread::scope(|s| {
        s.spawn(move || {
            // A filter may exit without reading everything.
            let _ = stdin.write_all(data);
        });
        stdout.read_to_end(&mut out).is_ok()
    });
    let status = child.wait();
    let ok = match status {
        Ok(st) if st.success() => read_ok,
        Ok(st) => {
            if let Some(code) = st.code() {
                report(Notice::Error(messages::filter_failed_code(cmd, code)));
            }
            false
        }
        Err(_) => false,
    };
    if ok {
        Outcome::Filtered(out)
    } else {
        report(Notice::Error(messages::filter_failed(cmd)));
        Outcome::Failed
    }
}

/// A running long-running filter process.
struct Process {
    cmd: String,
    child: Child,
    reader: Reader<ChildStdout>,
    writer: Writer<BufWriter<ChildStdin>>,
    clean: bool,
    smudge: bool,
    delay: bool,
}

/// A broken conversation (`external filter '<cmd>' failed`).
struct Broken;

impl Process {
    /// Starts `cmd`, prepared as `c`, and performs the handshake. Errors
    /// are reported.
    fn start(
        mut c: std::process::Command,
        cmd: &str,
        report: &mut dyn FnMut(Notice),
    ) -> Option<Process> {
        c.stdin(Stdio::piped()).stdout(Stdio::piped());
        let mut child = match c.spawn() {
            Ok(c) => c,
            Err(e) => {
                report_spawn_error(cmd, &e, report);
                report(Notice::Error(messages::cannot_fork_subprocess(cmd)));
                return None;
            }
        };
        let stdin = child.stdin.take().expect("piped");
        let stdout = child.stdout.take().expect("piped");
        let mut reader = Reader::new(stdout, "git");
        reader.chomp_newline(false).err_packets(false);
        let mut p = Process {
            cmd: cmd.to_string(),
            child,
            reader,
            writer: Writer::new(BufWriter::new(stdin), "git"),
            clean: false,
            smudge: false,
            delay: false,
        };
        let _sigpipe = IgnoreSigpipe::new();
        match p.handshake() {
            Ok(()) => Some(p),
            Err(msg) => {
                if let Some(m) = msg {
                    report(Notice::Error(m));
                }
                report(Notice::Error(messages::subprocess_init_failed(cmd)));
                p.kill(report);
                None
            }
        }
    }

    /// Reads one packet as an owned value: `None` for a flush packet.
    fn read_line(&mut self) -> Result<Option<Vec<u8>>, ReadError> {
        match self.reader.read_or_eof() {
            Ok(Some(Packet::Flush)) => Ok(None),
            Ok(Some(Packet::Data(d))) => Ok(Some(d.to_vec())),
            Ok(Some(_)) => Err(ReadError::Protocol),
            Ok(None) => Err(ReadError::Eof),
            Err(_) => Err(ReadError::Protocol),
        }
    }

    /// Reads `key=value` lines up to a flush packet (trailing LF removed).
    fn read_list(&mut self) -> Result<Vec<Vec<u8>>, ReadError> {
        let mut out = Vec::new();
        while let Some(mut l) = self.read_line()? {
            if l.last() == Some(&b'\n') {
                l.pop();
            }
            out.push(l);
        }
        Ok(out)
    }

    fn handshake(&mut self) -> Result<(), Option<String>> {
        let w = (|| {
            self.writer.write_line("git-filter-client")?;
            self.writer.write_line("version=2")?;
            self.writer.flush_pkt()?;
            self.writer.flush_io()
        })();
        if w.is_err() {
            return Err(None);
        }
        let expect = |got: Result<Option<Vec<u8>>, ReadError>, want: &str| match got {
            Ok(Some(mut l)) => {
                if l.last() == Some(&b'\n') {
                    l.pop();
                }
                if l == want.as_bytes() {
                    Ok(())
                } else {
                    Err(Some(messages::unexpected_line(
                        &String::from_utf8_lossy(&l),
                        want,
                    )))
                }
            }
            Ok(None) => Err(Some(messages::unexpected_line("0000", want))),
            Err(_) => Err(None),
        };
        match self.read_line() {
            Err(ReadError::Eof) => {
                return Err(Some(messages::could_not_read_greeting(&self.cmd)));
            }
            r => expect(r, "git-filter-server")?,
        }
        let r = self.read_line();
        expect(r, "version=2")?;
        match self.read_line() {
            Ok(None) => {}
            Ok(Some(l)) => {
                return Err(Some(messages::unexpected_line(
                    &String::from_utf8_lossy(&l),
                    "flush packet",
                )));
            }
            Err(_) => return Err(None),
        }
        let w = (|| {
            self.writer.write_line("capability=clean")?;
            self.writer.write_line("capability=smudge")?;
            self.writer.write_line("capability=delay")?;
            self.writer.flush_pkt()?;
            self.writer.flush_io()
        })();
        if w.is_err() {
            return Err(None);
        }
        let caps = self.read_list().map_err(|_| None)?;
        for c in caps {
            match c.as_slice() {
                b"capability=clean" => self.clean = true,
                b"capability=smudge" => self.smudge = true,
                b"capability=delay" => self.delay = true,
                _ => {}
            }
        }
        Ok(())
    }

    fn supports(&self, dir: Direction) -> bool {
        match dir {
            Direction::Clean => self.clean,
            Direction::Smudge => self.smudge,
        }
    }

    fn drop_capability(&mut self, dir: Direction) {
        match dir {
            Direction::Clean => self.clean = false,
            Direction::Smudge => self.smudge = false,
        }
    }

    /// Sends one file and reads the answer.
    fn filter(
        &mut self,
        dir: Direction,
        path: &[u8],
        data: &[u8],
        meta: &Meta,
        can_delay: bool,
    ) -> Result<Answer, Broken> {
        let w = (|| -> rgit_protocol::Result<()> {
            self.writer.write_line(&format!("command={}", dir.word()))?;
            let mut l = b"pathname=".to_vec();
            l.extend_from_slice(path);
            l.push(b'\n');
            self.writer.write_data(&l)?;
            if dir == Direction::Smudge {
                if let Some(r) = &meta.refname {
                    self.writer.write_line(&format!("ref={r}"))?;
                }
                if let Some(t) = &meta.treeish {
                    self.writer.write_line(&format!("treeish={t}"))?;
                }
                if let Some(b) = &meta.blob {
                    self.writer.write_line(&format!("blob={b}"))?;
                }
                if can_delay && self.delay {
                    self.writer.write_line("can-delay=1")?;
                }
            }
            self.writer.flush_pkt()?;
            for chunk in data.chunks(MAX_DATA_LEN) {
                self.writer.write_data(chunk)?;
            }
            self.writer.flush_pkt()?;
            self.writer.flush_io()
        })();
        if w.is_err() {
            return Err(Broken);
        }
        let status = |list: &[Vec<u8>]| {
            list.iter()
                .rev()
                .find_map(|l| l.strip_prefix(b"status=").map(<[u8]>::to_vec))
        };
        let first = self.read_list().map_err(|_| Broken)?;
        let st = status(&first);
        match st.as_deref() {
            Some(b"success") => {}
            Some(b"abort") => return Ok(Answer::Abort),
            Some(b"delayed") if can_delay && self.delay => return Ok(Answer::Delayed),
            _ => return Ok(Answer::Error),
        }
        let mut content = Vec::new();
        while let Some(d) = self.read_line().map_err(|_| Broken)? {
            content.extend_from_slice(&d);
        }
        let second = self.read_list().map_err(|_| Broken)?;
        match status(&second).as_deref() {
            None | Some(b"success") => Ok(Answer::Content(content)),
            Some(b"abort") => Ok(Answer::Abort),
            Some(_) => Ok(Answer::Error),
        }
    }

    /// `command=list_available_blobs`: the delayed paths that are ready.
    fn list_available(&mut self) -> Result<Vec<Vec<u8>>, Broken> {
        let w = (|| -> rgit_protocol::Result<()> {
            self.writer.write_line("command=list_available_blobs")?;
            self.writer.flush_pkt()?;
            self.writer.flush_io()
        })();
        if w.is_err() {
            return Err(Broken);
        }
        let list = self.read_list().map_err(|_| Broken)?;
        let status = self.read_list().map_err(|_| Broken)?;
        if status
            .iter()
            .any(|l| l.starts_with(b"status=") && l != b"status=success")
        {
            return Err(Broken);
        }
        Ok(list
            .into_iter()
            .filter_map(|l| l.strip_prefix(b"pathname=").map(<[u8]>::to_vec))
            .collect())
    }

    /// Stops the process after a failure.
    fn kill(mut self, report: &mut dyn FnMut(Notice)) {
        // The signal goes first: with its input closed first, a filter
        // like `cat` would end by itself.
        #[cfg(unix)]
        {
            if let Ok(pid) = i32::try_from(self.child.id()) {
                // SAFETY: sends a signal to our own child process.
                unsafe {
                    libc::kill(pid, libc::SIGTERM);
                }
            }
        }
        #[cfg(not(unix))]
        let _ = self.child.kill();
        drop(self.writer);
        if let Ok(st) = self.child.wait() {
            report_signal(&self.cmd, st, report);
        }
    }

    /// Closes the input and waits (normal end).
    fn finish(mut self, report: &mut dyn FnMut(Notice)) {
        let _ = self.writer.flush_io();
        drop(self.writer);
        drop(self.reader);
        if let Ok(st) = self.child.wait() {
            report_signal(&self.cmd, st, report);
        }
    }
}

#[cfg(unix)]
fn report_signal(cmd: &str, st: std::process::ExitStatus, report: &mut dyn FnMut(Notice)) {
    use std::os::unix::process::ExitStatusExt;
    if let Some(sig) = st.signal() {
        report(Notice::Error(messages::died_of_signal(cmd, sig)));
    }
}

#[cfg(not(unix))]
fn report_signal(_cmd: &str, _st: std::process::ExitStatus, _report: &mut dyn FnMut(Notice)) {}

enum ReadError {
    Eof,
    Protocol,
}

enum Answer {
    Content(Vec<u8>),
    Error,
    Abort,
    Delayed,
}

/// The drivers configured for `name`, from a lookup of `filter.<name>.<key>`
/// values (`None`: unset; `Some(None)`: set without a value).
pub fn driver(
    name: &str,
    get: impl Fn(&str) -> Option<Option<Vec<u8>>>,
    required: Option<bool>,
) -> Option<Driver> {
    let cmd = |key: &str| match get(key) {
        Some(Some(v)) if !v.is_empty() => Some(String::from_utf8_lossy(&v).into_owned()),
        _ => None,
    };
    let d = Driver {
        name: name.to_string(),
        clean: cmd("clean"),
        smudge: cmd("smudge"),
        process: cmd("process"),
        required: required.unwrap_or(false),
    };
    if d.clean.is_none() && d.smudge.is_none() && d.process.is_none() && !d.required {
        return None;
    }
    Some(d)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn expands_path() {
        assert_eq!(
            expand("sh ./argc.sh %f --x", b"a 'b'"),
            OsString::from("sh ./argc.sh 'a '\\''b'\\''' --x")
        );
        assert_eq!(expand("cat", b"p"), OsString::from("cat"));
    }

    /// Runs `apply` on a fresh session; notices are collected.
    #[cfg(unix)]
    fn run(d: &Driver, dir: Direction, data: &[u8]) -> (Outcome, Vec<Notice>) {
        let mut notices = Vec::new();
        let out = FilterSession::new().apply(
            d,
            dir,
            b"f",
            data,
            &Meta::default(),
            &Context::default(),
            false,
            &mut |n| notices.push(n),
        );
        (out, notices)
    }

    #[cfg(unix)]
    #[test]
    fn single_filters() {
        let d = Driver {
            name: "t".into(),
            clean: Some("tr a-z A-Z".into()),
            smudge: Some("false".into()),
            ..Driver::default()
        };
        assert_eq!(
            run(&d, Direction::Clean, b"abc\n"),
            (Outcome::Filtered(b"ABC\n".to_vec()), vec![])
        );
        assert_eq!(
            run(&d, Direction::Smudge, b"abc\n"),
            (
                Outcome::Failed,
                vec![
                    Notice::Error(messages::filter_failed_code("false", 1)),
                    Notice::Error(messages::filter_failed("false")),
                ]
            )
        );
        let none = Driver {
            name: "n".into(),
            required: true,
            ..Driver::default()
        };
        assert_eq!(
            run(&none, Direction::Clean, b"x"),
            (Outcome::NotRun, vec![])
        );
    }

    #[cfg(unix)]
    #[test]
    fn filter_that_does_not_read() {
        let d = Driver {
            name: "t".into(),
            clean: Some("echo xyzzy".into()),
            ..Driver::default()
        };
        let big = vec![b'a'; 1 << 20];
        assert_eq!(
            run(&d, Direction::Clean, &big).0,
            Outcome::Filtered(b"xyzzy\n".to_vec())
        );
    }

    #[cfg(unix)]
    #[test]
    fn base_env_is_per_session() {
        let d = Driver {
            name: "t".into(),
            clean: Some("printf %s \"$RGIT_FILTER_TEST\"".into()),
            ..Driver::default()
        };
        let mut one = FilterSession::new();
        one.set_base_env(vec![("RGIT_FILTER_TEST".into(), "one".into())]);
        let mut two = FilterSession::new();
        two.set_base_env_with(|| vec![("RGIT_FILTER_TEST".into(), "two".into())]);
        let ctx = Context::default();
        let m = Meta::default();
        let mut quiet = |_| {};
        assert_eq!(
            one.apply(&d, Direction::Clean, b"f", b"", &m, &ctx, false, &mut quiet),
            Outcome::Filtered(b"one".to_vec())
        );
        assert_eq!(
            two.apply(&d, Direction::Clean, b"f", b"", &m, &ctx, false, &mut quiet),
            Outcome::Filtered(b"two".to_vec())
        );
    }
}
