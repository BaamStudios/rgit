// SPDX-License-Identifier: MIT
//! Command-line arguments that are not UTF-8.
//!
//! Commands receive their arguments as `String`s. Bytes of an argument that
//! are not valid UTF-8 (a commit message or an author name in ISO-8859-1,
//! EUC-JP or Shift_JIS given with `-m` / `--author`) are kept as private
//! use characters U+10FF00 + byte ([`rgit_bstr`]), so that [`bytes`] gives
//! the original argument back where it is stored verbatim.

use std::borrow::Cow;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

/// `arg` as a `String`, invalid bytes escaped ([`rgit_bstr::from_os_string`]).
pub fn to_string(arg: OsString) -> String {
    rgit_bstr::from_os_string(arg)
}

/// The environment variable `name` as a `String`, invalid bytes escaped
/// like an argument ([`to_string`]); `None` when it is not set.
pub fn env_string(name: &str) -> Option<String> {
    std::env::var_os(name).map(to_string)
}

/// An argument converted with [`to_string`] as a path (its raw bytes).
pub fn path(arg: &str) -> Cow<'_, Path> {
    match rgit_bstr::to_os(arg) {
        Cow::Borrowed(os) => Cow::Borrowed(Path::new(os)),
        Cow::Owned(os) => Cow::Owned(PathBuf::from(os)),
    }
}

/// The bytes of an argument converted with [`to_string`].
pub fn bytes(arg: &str) -> Vec<u8> {
    rgit_bstr::to_bytes(arg).into_owned()
}

/// Locked stdout that prints escaped names as their raw bytes, for output
/// made of names and fixed text ([`rgit_bstr::Unescape`]).
pub fn stdout() -> rgit_bstr::Unescape<rgit_fs::stdio::StdoutLock<'static>> {
    rgit_bstr::Unescape::new(rgit_fs::stdio::stdout().lock())
}

/// `println!` for a line that may hold escaped names: they are printed
/// as their raw bytes.
pub fn outln(line: &str) {
    use std::io::Write as _;
    let mut out = rgit_fs::stdio::stdout().lock();
    let _ = out.write_all(&rgit_bstr::to_bytes(line));
    let _ = out.write_all(b"\n");
}

/// Prints `error: cannot fix permission bits on <path>` for each lock whose
/// permission bits could not be fixed (`rgit_fs::permission_failures`) and
/// returns the message. Like git, the path is absolute, also in the message
/// that follows.
pub fn permission_notes(paths: &[std::path::PathBuf], message: String) -> String {
    if paths.is_empty() {
        return message;
    }
    let rest = absolute_lock_paths(paths, message);
    let cwd = std::env::current_dir().unwrap_or_default();
    for p in paths {
        let abs = rgit_fs::messages::shown(&cwd.join(p));
        use std::io::Write as _;
        let line = format!("error: cannot fix permission bits on {abs}\n");
        let _ = std::io::stderr().lock().write_all(line.as_bytes());
    }
    rest
}

/// A line of the report of `e` with the lock file of a failed `chmod`
/// (`chmod on <lock file> failed`) named by its absolute path, as in git.
pub fn absolute_chmod_path(e: &rgit_config::WriteError, line: String) -> String {
    match e {
        rgit_config::WriteError::Chmod { lock_path, .. } => {
            let cwd = std::env::current_dir().unwrap_or_default();
            line.replace(
                &rgit_fs::messages::shown(lock_path),
                &rgit_fs::messages::shown(&cwd.join(lock_path)),
            )
        }
        _ => line,
    }
}

/// `message` with the lock paths `paths` made absolute where it quotes
/// them.
pub fn absolute_lock_paths(paths: &[std::path::PathBuf], message: String) -> String {
    let mut rest = message;
    let cwd = std::env::current_dir().unwrap_or_default();
    for p in paths {
        let abs = rgit_fs::messages::shown(&cwd.join(p));
        let rel = rgit_fs::messages::shown(p);
        rest = rest.replace(&format!("'{rel}'"), &format!("'{abs}'"));
    }
    rest
}

/// `message` for printing after the notes of the locks in the chain of
/// `err` whose permission bits could not be fixed (printed now); the lock
/// paths in it are absolute, as in git.
pub fn noted(err: &(dyn std::error::Error + 'static), message: String) -> String {
    permission_notes(&rgit_fs::permission_failures(err), message)
}

/// `eprintln!` for a message that may hold escaped names. Like the
/// crate's `eprintln!`, the line goes out in a single write: a parent that
/// relays our stderr packet by packet (`upload-archive`) must not see it
/// in pieces.
pub fn errln(line: &str) {
    use std::io::Write as _;
    let line = &*message_line(line);
    let mut bytes = rgit_bstr::to_bytes(line).into_owned();
    bytes.push(b'\n');
    let _ = std::io::stderr().lock().write_all(&bytes);
}

/// A line for standard error: a message (`error: `, `warning: `,
/// `fatal: `) goes out [`without_controls`], anything else as it is.
/// Messages name paths of trees, references of remotes and what a server
/// said.
pub fn message_line(line: &str) -> Cow<'_, str> {
    if ["error: ", "warning: ", "fatal: "]
        .iter()
        .any(|prefix| line.starts_with(prefix))
    {
        without_controls(line)
    } else {
        Cow::Borrowed(line)
    }
}

/// A message with its control characters (but tab and line feed) as `?`,
/// as git prints what it dies of: the text may be a server's (`remote
/// error: ...`), and a terminal must not act on it.
pub fn without_controls(message: &str) -> std::borrow::Cow<'_, str> {
    let is_control = |c: char| c.is_ascii_control() && c != '\t' && c != '\n';
    if !message.contains(is_control) {
        return std::borrow::Cow::Borrowed(message);
    }
    message
        .chars()
        .map(|c| if is_control(c) { '?' } else { c })
        .collect::<String>()
        .into()
}

/// An argument for a child process. Strings may hold escaped bytes and
/// are passed as their raw bytes ([`rgit_bstr::to_os`]), so that a child
/// rgit reads back the same argument; paths and `OsStr`s go as they are.
pub trait ChildArg {
    fn child_arg(&self) -> Cow<'_, OsStr>;
}

impl ChildArg for str {
    fn child_arg(&self) -> Cow<'_, OsStr> {
        rgit_bstr::to_os(self)
    }
}

impl ChildArg for String {
    fn child_arg(&self) -> Cow<'_, OsStr> {
        rgit_bstr::to_os(self)
    }
}

impl ChildArg for Cow<'_, str> {
    fn child_arg(&self) -> Cow<'_, OsStr> {
        rgit_bstr::to_os(self)
    }
}

impl ChildArg for OsStr {
    fn child_arg(&self) -> Cow<'_, OsStr> {
        Cow::Borrowed(self)
    }
}

impl ChildArg for OsString {
    fn child_arg(&self) -> Cow<'_, OsStr> {
        Cow::Borrowed(self)
    }
}

impl ChildArg for Path {
    fn child_arg(&self) -> Cow<'_, OsStr> {
        Cow::Borrowed(self.as_os_str())
    }
}

impl ChildArg for PathBuf {
    fn child_arg(&self) -> Cow<'_, OsStr> {
        Cow::Borrowed(self.as_os_str())
    }
}

impl<T: ChildArg + ?Sized> ChildArg for &T {
    fn child_arg(&self) -> Cow<'_, OsStr> {
        (**self).child_arg()
    }
}

/// `Command::arg` / `Command::args` taking [`ChildArg`]s: what spawns a
/// child rgit (or any program) with arguments that may hold escapes.
pub trait CommandArgs {
    fn raw_arg<A: ChildArg>(&mut self, arg: A) -> &mut Self;
    fn raw_args<I>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator,
        I::Item: ChildArg;
}

impl CommandArgs for Command {
    fn raw_arg<A: ChildArg>(&mut self, arg: A) -> &mut Self {
        self.arg(arg.child_arg())
    }

    fn raw_args<I>(&mut self, args: I) -> &mut Self
    where
        I: IntoIterator,
        I::Item: ChildArg,
    {
        for a in args {
            self.arg(a.child_arg());
        }
        self
    }
}

/// Standard error for messages that may hold escaped names: they are
/// written as their raw bytes ([`rgit_bstr::Unescape`]).
pub struct ErrOut(rgit_bstr::Unescape<std::io::Stderr>);

/// [`ErrOut`] for a message that is written in several parts.
pub fn stderr() -> ErrOut {
    ErrOut(rgit_bstr::Unescape::new(std::io::stderr()))
}

impl ErrOut {
    /// Whether standard error is a terminal.
    pub fn is_terminal(&self) -> bool {
        std::io::IsTerminal::is_terminal(&std::io::stderr())
    }
}

impl std::io::Write for ErrOut {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        self.0.flush()
    }
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use super::*;

    #[cfg(unix)]
    #[test]
    fn round_trip() {
        use std::os::unix::ffi::OsStringExt;
        let raw = b"caf\xe9 \xc3\xa9 \xa4\xa2".to_vec();
        let s = to_string(OsString::from_vec(raw.clone()));
        assert!(s.contains('\u{e9}'));
        assert_eq!(bytes(&s), raw);
        assert_eq!(bytes("plain"), b"plain");
    }

    #[cfg(unix)]
    #[test]
    fn child_args_are_raw() {
        use std::os::unix::ffi::OsStrExt;
        let s = to_string(std::ffi::OsStr::from_bytes(b"m\xe9").to_owned());
        let mut cmd = Command::new("true");
        cmd.raw_arg(&s)
            .raw_args([s.as_str()])
            .raw_arg(Path::new("p"));
        let got: Vec<&[u8]> = cmd.get_args().map(OsStr::as_bytes).collect();
        assert_eq!(got, [&b"m\xe9"[..], b"m\xe9", b"p"]);
    }
}
