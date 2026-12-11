// SPDX-License-Identifier: MIT
//! Starting programs the way the reference git does on each platform.
//!
//! On Unix this is `std::process::Command` and `/bin/sh`, unchanged. On
//! Windows (CreateProcess runs executables only) it follows Git for
//! Windows:
//!
//! * [`shell_path`] is the `sh.exe` of Git for Windows (MSYS2), looked up in
//!   this order: next to the running program (also `..\usr\bin`,
//!   `..\bin`, `..\..\usr\bin`); `sh.exe` on `PATH`; for each `PATH`
//!   directory that holds `git.exe` (`cmd`, `bin`, `mingw64\bin`) the
//!   `usr\bin\sh.exe` or `bin\sh.exe` of its installation; the standard
//!   locations (`%ProgramFiles%`, `%ProgramW6432%`, `%LOCALAPPDATA%\Programs`
//!   `\Git`). Without one, [`no_shell_hint`] says what to install.
//! * [`command`] resolves a program name through `PATH` (adding `.exe`),
//!   and for a file that is not an executable reads the first line: with
//!   `#!interpreter [arg]` it runs the interpreter (`/bin/sh`,
//!   `/usr/bin/perl` and `/usr/bin/env name` are looked up by their last
//!   component, `sh` being [`shell_path`]); a file without `#!` is run by
//!   `sh`, like the `ENOEXEC` fallback of `execvp`.
//!
//! The rules for shell syntax in command strings (`sh -c '<cmd> "$@"'`) stay
//! with the callers; they only have to start [`shell_path`] to be portable.

use std::ffi::OsStr;
#[cfg(windows)]
use std::ops::Not;
use std::process::Command;

/// The shell to start for `sh -c` command strings, as a program for
/// [`Command::new`].
#[cfg(not(windows))]
pub fn shell_path() -> &'static OsStr {
    OsStr::new("/bin/sh")
}

/// The shell to start for `sh -c` command strings, as a program for
/// [`Command::new`].
#[cfg(windows)]
pub fn shell_path() -> &'static OsStr {
    imp::shell_path()
}

/// The installation directory of Git for Windows (the one with `etc`, `usr`
/// and `cmd`): the ancestor of the running program, else of a `git.exe` on
/// `PATH`, that has `usr` and `etc`. Always `None` elsewhere.
///
/// `<root>/etc/gitconfig` is the system configuration file there.
pub fn git_install_root() -> Option<&'static std::path::Path> {
    #[cfg(windows)]
    {
        imp::install_root()
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// Puts the directories of the tools of Git for Windows first in this
/// process's `PATH`, as Git for Windows does for itself and everything it
/// starts: `<root>\<mingw>\bin` (`ucrt64`, `mingw64`, ...) and `usr\bin`,
/// so that `cat`, `sed` and the rest are found by the shell snippets of
/// editors, hooks and aliases even when `PATH` has none of them. A
/// directory that is in `PATH` already stays where it is. Does nothing
/// elsewhere or without an installation.
///
/// Call it at startup, before other threads exist.
pub fn add_git_tools_to_path() {
    #[cfg(windows)]
    imp::add_tools_to_path();
}

/// The sentence for an error when a program that needs a POSIX shell could
/// not be started: `Some` on Windows when no `sh.exe` was found.
pub fn no_shell_hint() -> Option<&'static str> {
    #[cfg(windows)]
    {
        imp::shell_found()
            .not()
            .then_some("needs a POSIX shell; install Git for Windows (sh.exe was not found)")
    }
    #[cfg(not(windows))]
    {
        None
    }
}

/// `core.unsetenvvars` (Windows): environment variables that programs
/// started through this module do not inherit.
#[cfg(windows)]
static UNSET_ENV_VARS: std::sync::Mutex<Vec<std::ffi::OsString>> =
    std::sync::Mutex::new(Vec::new());

/// Remembers `core.unsetenvvars`: a comma-separated list of names. Effective
/// on Windows only.
pub fn set_unset_env_vars(list: &str) {
    #[cfg(windows)]
    {
        let names = list
            .split(',')
            .map(str::trim)
            .filter(|n| !n.is_empty())
            .map(std::ffi::OsString::from)
            .collect();
        *UNSET_ENV_VARS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = names;
    }
    #[cfg(not(windows))]
    let _ = list;
}

/// The environment a started program gets, described as a change of the
/// process environment: inherit it (the default, what the command line
/// does), or start from an empty one; then set and remove variables.
///
/// A library hands each program it starts (hooks, filters, credential
/// helpers, signing programs, merge drivers, textconv, transport helpers)
/// the environment of the repository handle this way instead of the one
/// of the process. Apply it with [`ChildEnv::apply`] right after the
/// [`Command`] is made: the variables the caller sets afterwards (`GIT_DIR`
/// for a hook, ...) win over it.
///
/// ```
/// use rgit_fs::spawn::ChildEnv;
///
/// let mut env = ChildEnv::empty();
/// env.set("PATH", "/usr/bin:/bin").set("LANG", "C").remove("LANG");
/// let mut cmd = std::process::Command::new("true");
/// env.apply(&mut cmd);
/// assert!(!env.inherits());
/// assert_eq!(env.lookup("PATH"), Some(Some(std::ffi::OsStr::new("/usr/bin:/bin"))));
/// assert_eq!(env.lookup("LANG"), Some(None));
/// assert_eq!(env.lookup("HOME"), Some(None));
/// assert!(ChildEnv::default().is_unchanged());
/// ```
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ChildEnv {
    clear: bool,
    /// Changes in order; `None` removes the variable.
    vars: Vec<(std::ffi::OsString, Option<std::ffi::OsString>)>,
}

impl ChildEnv {
    /// The environment of the process, unchanged (the same as
    /// [`ChildEnv::default`]).
    #[must_use]
    pub fn inherit() -> ChildEnv {
        ChildEnv::default()
    }

    /// An empty environment: the program gets only what is
    /// [`set`](ChildEnv::set) (and what the caller adds).
    #[must_use]
    pub fn empty() -> ChildEnv {
        ChildEnv {
            clear: true,
            vars: Vec::new(),
        }
    }

    /// Set `name` to `value`.
    pub fn set(
        &mut self,
        name: impl Into<std::ffi::OsString>,
        value: impl Into<std::ffi::OsString>,
    ) -> &mut ChildEnv {
        self.vars.push((name.into(), Some(value.into())));
        self
    }

    /// Remove `name`.
    pub fn remove(&mut self, name: impl Into<std::ffi::OsString>) -> &mut ChildEnv {
        self.vars.push((name.into(), None));
        self
    }

    /// Whether the program starts from the process environment.
    #[must_use]
    pub fn inherits(&self) -> bool {
        !self.clear
    }

    /// Whether the program gets the process environment as it is.
    #[must_use]
    pub fn is_unchanged(&self) -> bool {
        !self.clear && self.vars.is_empty()
    }

    /// What this says about `name`: `Some(Some(value))` set,
    /// `Some(None)` absent (removed, or never set in an empty
    /// environment), `None` inherited from the process.
    #[must_use]
    pub fn lookup(&self, name: impl AsRef<OsStr>) -> Option<Option<&OsStr>> {
        let name = name.as_ref();
        match self.vars.iter().rev().find(|(k, _)| k == name) {
            Some((_, v)) => Some(v.as_deref()),
            None if self.clear => Some(None),
            None => None,
        }
    }

    /// The variables set, in order (later ones win).
    pub fn vars(&self) -> impl Iterator<Item = (&OsStr, Option<&OsStr>)> {
        self.vars.iter().map(|(k, v)| (k.as_os_str(), v.as_deref()))
    }

    /// Give `command` this environment. Call it before the caller's own
    /// [`Command::env`] calls: clearing removes those too.
    pub fn apply(&self, command: &mut Command) {
        if self.clear {
            command.env_clear();
        }
        for (k, v) in &self.vars {
            match v {
                Some(v) => command.env(k, v),
                None => command.env_remove(k),
            };
        }
    }
}

/// A command for `program`: [`Command::new`] on Unix; on Windows the
/// program is resolved (see the module documentation) so that scripts work.
pub fn command(program: impl AsRef<OsStr>) -> Command {
    command_in(program, None)
}

/// Like [`command`] for a program that will run with `dir` as its current
/// directory: a relative path with a separator is looked up there (Windows).
pub fn command_in(program: impl AsRef<OsStr>, dir: Option<&std::path::Path>) -> Command {
    #[cfg(windows)]
    {
        let mut c = imp::command(program.as_ref(), dir);
        for name in UNSET_ENV_VARS
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
        {
            c.env_remove(name);
        }
        c
    }
    #[cfg(not(windows))]
    {
        let _ = dir;
        Command::new(program)
    }
}

/// [`command_in`] with the environment `env`: the one spawn helper every
/// program the library starts goes through.
///
/// ```
/// use rgit_fs::spawn::{ChildEnv, command_with};
///
/// let mut env = ChildEnv::inherit();
/// env.set("RGIT_EXAMPLE", "1");
/// let cmd = command_with("true", None, &env);
/// assert_eq!(cmd.get_envs().count(), 1);
/// ```
pub fn command_with(
    program: impl AsRef<OsStr>,
    dir: Option<&std::path::Path>,
    env: &ChildEnv,
) -> Command {
    let mut c = command_in(program, dir);
    env.apply(&mut c);
    c
}

/// The path of the running program for starting `git` again.
///
/// Unix: `std::env::current_exe`. Windows has no `argv[0]` trick, and a
/// program started as `git-upload-pack.exe` or `scalar.exe` (a link to the
/// same binary) acts on its own name: it would start itself as the wrong
/// command. There the `git.exe` or `rgit.exe` beside it is returned.
pub fn self_exe() -> std::io::Result<std::path::PathBuf> {
    let exe = std::env::current_exe()?;
    #[cfg(windows)]
    {
        let stem = exe.file_stem().map(|s| s.to_ascii_lowercase());
        if !matches!(
            stem.as_deref().and_then(|s| s.to_str()),
            Some("git" | "rgit")
        ) && let Some(dir) = exe.parent()
        {
            for name in ["git.exe", "rgit.exe"] {
                let p = dir.join(name);
                if p.is_file() {
                    return Ok(p);
                }
            }
        }
    }
    Ok(exe)
}

/// Append `arg` to `command`. On Windows, when the program is the MSYS shell
/// (or another program of its directory), an argument that contains `"`, `'`,
/// `\`, a newline, `*`, `?` or `{` is wrapped in quotes with its own rules: the MSYS
/// runtime reads the command line differently from MSVC (inside quotes `\\`
/// is one backslash and `\"` a quote; unquoted `\"` is a backslash and a
/// quote toggle), expands `*?{` outside quotes, and ends an unquoted argument
/// at a newline, and strips single quotes (`$0` of `'cmd'` lost them). So
/// every backslash is doubled and every quote escaped.
/// Use it for the `$0` and the arguments of `sh -c` command strings and
/// for the arguments of scripts.
pub fn push_arg(command: &mut Command, arg: impl AsRef<OsStr>) {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        let a = arg.as_ref();
        if let Some(text) = a.to_str()
            && text.contains(['"', '\'', '\\', '\n', '\r', '*', '?', '{'])
            && imp::is_msys_program(command.get_program())
        {
            let mut q = String::from("\"");
            for c in text.chars() {
                match c {
                    '\\' => q.push_str("\\\\"),
                    '"' => q.push_str("\\\""),
                    _ => q.push(c),
                }
            }
            q.push('"');
            command.raw_arg(q);
            return;
        }
    }
    command.arg(arg);
}

/// A command that runs `sh -c script` with `arg0` as `$0`; add the
/// positional parameters with [`Command::arg`].
pub fn shell_command(script: impl AsRef<OsStr>, arg0: impl AsRef<OsStr>) -> Command {
    let mut c = Command::new(shell_path());
    c.arg("-c");
    push_arg(&mut c, script);
    push_arg(&mut c, arg0);
    c
}

#[cfg(windows)]
mod imp {
    use std::ffi::{OsStr, OsString};
    use std::fs::File;
    use std::io::Read;
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::sync::OnceLock;

    pub fn shell_path() -> &'static OsStr {
        static SH: OnceLock<OsString> = OnceLock::new();
        SH.get_or_init(|| find_shell().into_os_string())
    }

    /// Whether `program` is the MSYS shell or lies in its directory.
    pub fn is_msys_program(program: &OsStr) -> bool {
        let sh = Path::new(shell_path());
        let p = Path::new(program);
        p == sh
            || match (p.parent(), sh.parent()) {
                (Some(a), Some(b)) => !a.as_os_str().is_empty() && a == b,
                _ => false,
            }
    }

    /// See [`super::git_install_root`].
    pub fn install_root() -> Option<&'static Path> {
        static ROOT: OnceLock<Option<PathBuf>> = OnceLock::new();
        ROOT.get_or_init(|| {
            let is_root = |d: &Path| d.join("usr").is_dir() && d.join("etc").is_dir();
            let up = |start: &Path| {
                start
                    .ancestors()
                    .take(3)
                    .find(|d| is_root(d))
                    .map(lexical_normalize)
            };
            if let Ok(exe) = std::env::current_exe()
                && let Some(r) = exe.parent().and_then(up)
            {
                return Some(r);
            }
            let path = std::env::var_os("PATH")?;
            std::env::split_paths(&path)
                .filter(|d| d.join("git.exe").is_file())
                .find_map(|d| up(&d))
        })
        .as_deref()
    }

    pub fn add_tools_to_path() {
        let Some(root) = install_root() else {
            return;
        };
        let norm = |d: &Path| d.to_string_lossy().to_lowercase().replace('/', "\\");
        let old = std::env::var_os("PATH").unwrap_or_default();
        let have: Vec<String> = std::env::split_paths(&old).map(|d| norm(&d)).collect();
        // `usr\bin` (the MSYS tools) goes first, as in Git for Windows. The
        // MinGW directory has a `git.exe` of its own, which must not hide
        // the `git` a caller put first (a test's shim, say): it goes last.
        let first = root.join("usr").join("bin");
        let last = ["ucrt64", "mingw64", "mingw32", "clangarm64"]
            .iter()
            .map(|m| root.join(m).join("bin"))
            .find(|d| d.is_dir());
        let mut dirs: Vec<PathBuf> = Vec::new();
        if !have.contains(&norm(&first)) {
            dirs.push(first);
        }
        dirs.extend(std::env::split_paths(&old));
        if let Some(last) = last
            && !have.contains(&norm(&last))
        {
            dirs.push(last);
        }
        if let Ok(joined) = std::env::join_paths(dirs) {
            // SAFETY: called at startup while the process has one thread.
            unsafe { std::env::set_var("PATH", joined) };
        }
    }

    pub fn shell_found() -> bool {
        Path::new(shell_path()).is_absolute()
    }

    /// `usr\bin\sh.exe` or `bin\sh.exe` of the installation whose
    /// program directory is `dir`.
    fn in_installation(dir: &Path) -> Option<PathBuf> {
        for rel in [
            "sh.exe",
            "../usr/bin/sh.exe",
            "../bin/sh.exe",
            "../../usr/bin/sh.exe",
            "../../bin/sh.exe",
        ] {
            let p = dir.join(rel);
            if p.is_file() {
                return Some(lexical_normalize(&p));
            }
        }
        None
    }

    /// Resolves `.` and `..` components without touching the file system, so
    /// `C:/Program Files/Git/ucrt64/bin/../../usr/bin/sh.exe` reads
    /// `C:/Program Files/Git/usr/bin/sh.exe` like in Git for Windows.
    fn lexical_normalize(p: &Path) -> PathBuf {
        use std::path::Component;
        let mut out = PathBuf::new();
        for c in p.components() {
            match c {
                Component::CurDir => {}
                Component::ParentDir
                    if matches!(out.components().next_back(), Some(Component::Normal(_))) =>
                {
                    out.pop();
                }
                c => out.push(c.as_os_str()),
            }
        }
        out
    }

    fn find_shell() -> PathBuf {
        if let Ok(exe) = std::env::current_exe()
            && let Some(p) = exe.parent().and_then(in_installation)
        {
            return p;
        }
        // Like Git for Windows, prefer the shell of an installation over
        // some other `sh` (MSYS2, Cygwin) that happens to come first.
        if let Some(path) = std::env::var_os("PATH") {
            for dir in std::env::split_paths(&path) {
                if dir.join("git.exe").is_file()
                    && let Some(p) = in_installation(&dir)
                {
                    return p;
                }
            }
        }
        if let Some(p) = search_path("sh").filter(|p| is_executable_name(p)) {
            return p;
        }
        for var in ["ProgramFiles", "ProgramW6432"] {
            if let Some(base) = std::env::var_os(var) {
                let p = Path::new(&base).join("Git/usr/bin/sh.exe");
                if p.is_file() {
                    return p;
                }
            }
        }
        if let Some(base) = std::env::var_os("LOCALAPPDATA") {
            let p = Path::new(&base).join("Programs/Git/usr/bin/sh.exe");
            if p.is_file() {
                return p;
            }
        }
        PathBuf::from("sh")
    }

    fn is_executable_name(p: &Path) -> bool {
        p.extension().is_some_and(|e| {
            ["exe", "com", "bat", "cmd"]
                .iter()
                .any(|x| e.eq_ignore_ascii_case(x))
        })
    }

    /// `name` in the `PATH` directories: `name.exe` first, then a file
    /// with exactly that name.
    fn search_path(name: &str) -> Option<PathBuf> {
        let path = std::env::var_os("PATH").unwrap_or_default();
        // Git for Windows puts its tool directories on the `PATH` of
        // everything it starts; a program that is on none of the `PATH`
        // directories is looked up there last (a library user's process
        // has not been through `add_git_tools_to_path`).
        let tools = install_root().into_iter().flat_map(|root| {
            std::iter::once(root.join("usr").join("bin")).chain(
                ["ucrt64", "mingw64", "mingw32", "clangarm64"]
                    .iter()
                    .map(|m| root.join(m).join("bin")),
            )
        });
        for dir in std::env::split_paths(&path).chain(tools) {
            let exe = dir.join(format!("{name}.exe"));
            if exe.is_file() {
                return Some(exe);
            }
            let plain = dir.join(name);
            if plain.is_file() {
                return Some(plain);
            }
        }
        None
    }

    /// Where `program` is, if it is a file: a path as written, or a search.
    fn locate(program: &OsStr, dir: Option<&Path>) -> Option<PathBuf> {
        let text = program.to_string_lossy();
        if text.contains(['/', '\\']) {
            let base = PathBuf::from(program);
            let p = match dir {
                Some(d) if base.is_relative() => d.join(&base),
                _ => base,
            };
            if p.is_file() {
                return Some(p);
            }
            let mut with_exe = p.into_os_string();
            with_exe.push(".exe");
            let p = PathBuf::from(with_exe);
            return p.is_file().then_some(p);
        }
        search_path(&text)
    }

    pub fn command(program: &OsStr, dir: Option<&Path>) -> Command {
        let Some(found) = locate(program, dir) else {
            return Command::new(program);
        };
        let batch = found
            .extension()
            .is_some_and(|e| ["bat", "cmd"].iter().any(|x| e.eq_ignore_ascii_case(x)));
        if batch {
            return Command::new(found);
        }
        // A file named `.exe` can still be a script (the conformance
        // suite's test-tool dispatcher), so look at the first bytes.
        let mut buf = [0u8; 512];
        let n = File::open(&found)
            .and_then(|mut f| f.read(&mut buf))
            .unwrap_or(0);
        let head = &buf[..n];
        if head.starts_with(b"MZ") || (is_executable_name(&found) && !head.starts_with(b"#!")) {
            return Command::new(found);
        }
        // A relative program that runs in `dir` stays relative: the script
        // sees its name as `$0` (`hooks/update`), as on Unix.
        let relative = dir.is_some()
            && Path::new(program).is_relative()
            && program.to_string_lossy().contains(['/', '\\']);
        let script = if relative { Path::new(program) } else { &found }
            .to_string_lossy()
            .replace('\\', "/");
        let Some((interpreter, arg)) = shebang(head) else {
            let mut c = Command::new(shell_path());
            c.arg(script);
            return c;
        };
        let (prog, arg) = if interpreter.rsplit('/').next() == Some("env") {
            match arg {
                Some(a) => (a, None),
                None => (interpreter, None),
            }
        } else {
            (interpreter, arg)
        };
        let mut c = Command::new(resolve_interpreter(&prog));
        if let Some(a) = arg {
            c.arg(a);
        }
        c.arg(script);
        c
    }

    /// `(interpreter, optional single argument)` of a `#!` line.
    fn shebang(head: &[u8]) -> Option<(String, Option<String>)> {
        let rest = head.strip_prefix(b"#!")?;
        let line = rest.split(|&b| b == b'\n').next()?;
        let line = String::from_utf8_lossy(line);
        let line = line.trim();
        let mut it = line.splitn(2, [' ', '\t']);
        let interpreter = it.next()?.to_string();
        if interpreter.is_empty() {
            return None;
        }
        let arg = it
            .next()
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        Some((interpreter, arg))
    }

    /// `/bin/sh`, `/usr/bin/perl`: the last component, looked up like the
    /// MSYS installation would find it.
    fn resolve_interpreter(interpreter: &str) -> PathBuf {
        let base = interpreter
            .rsplit(['/', '\\'])
            .next()
            .unwrap_or(interpreter);
        let base = base.strip_suffix(".exe").unwrap_or(base);
        if base == "sh" {
            return PathBuf::from(shell_path());
        }
        if let Some(p) = search_path(base) {
            return p;
        }
        if let Some(dir) = Path::new(shell_path()).parent() {
            let p = dir.join(format!("{base}.exe"));
            if p.is_file() {
                return p;
            }
        }
        PathBuf::from(interpreter)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn shebang_lines() {
            assert_eq!(shebang(b"#!/bin/sh\necho"), Some(("/bin/sh".into(), None)));
            assert_eq!(
                shebang(b"#! /usr/bin/perl -w\r\n"),
                Some(("/usr/bin/perl".into(), Some("-w".into())))
            );
            assert_eq!(shebang(b"echo"), None);
        }
    }
}
