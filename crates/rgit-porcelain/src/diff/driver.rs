// SPDX-License-Identifier: MIT
//! Diff drivers (gitattributes(5), "Generating diff text"): the `diff`
//! attribute of a path and the `diff.<driver>.*` settings it selects —
//! `binary`, `xfuncname`/`funcname` (or the built-in patterns of
//! `rgit_diff::userdiff`), `textconv`, `cachetextconv`, `command`,
//! `trustExitCode`, `algorithm` and `wordRegex`.
//!
//! Behaviour checked against the `git` binary: a pattern line that does
//! not compile is fatal ("Invalid regexp to look for hunk header", naming
//! that line), as is a negated last line; an unknown
//! `diff.<driver>.algorithm` is ignored; a failing textconv program is
//! fatal ("unable to read files to diff", [`super::messages::UNABLE_TO_READ_FILES`]).

use std::cell::RefCell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use regex::bytes::RegexBuilder;
use rgit_attr::State;
use rgit_config::ConfigSet;
use rgit_diff::{Algorithm, FuncName, FuncPattern};

use super::DiffError;
use super::messages as msg;

/// A compiled pattern (hunk headers, words).
pub type Regex = regex::bytes::Regex;

/// The settings of one driver (`diff.<name>.*`).
#[derive(Debug, Default)]
pub struct Driver {
    /// The driver's name.
    pub name: String,
    /// `diff.<driver>.cachetextconv`.
    pub cache_textconv: bool,
    /// `diff.<driver>.binary`.
    pub binary: Option<bool>,
    /// The hunk-header patterns (configured, else built in).
    pub funcname: Option<FuncName>,
    /// `diff.<driver>.textconv`.
    pub textconv: Option<String>,
    /// `diff.<driver>.command`.
    pub command: Option<String>,
    /// `diff.<driver>.trustExitCode`.
    pub trust_exit_code: bool,
    /// `diff.<driver>.algorithm` (and whether it asks for `minimal`).
    pub algorithm: Option<(Algorithm, bool)>,
    /// `diff.<driver>.wordRegex`, else the built-in word pattern (for
    /// `--word-diff`).
    pub word_regex: Option<regex::bytes::Regex>,
}

/// What the `diff` attribute says about a path.
#[derive(Debug, Clone, Default)]
pub enum DiffAttr {
    /// No `diff` attribute: the contents decide.
    #[default]
    Unspecified,
    /// `diff`: always text.
    Set,
    /// `-diff`: always binary.
    Unset,
    /// `diff=<driver>`.
    Driver(Rc<Driver>),
}

impl DiffAttr {
    /// The driver, for `diff=<driver>`.
    pub fn driver(&self) -> Option<&Driver> {
        match self {
            DiffAttr::Driver(d) => Some(d),
            _ => None,
        }
    }

    /// Whether the attribute decides that the path is binary
    /// (`Some(true)`) or text (`Some(false)`).
    pub fn binary(&self) -> Option<bool> {
        match self {
            DiffAttr::Unset => Some(true),
            DiffAttr::Set => Some(false),
            DiffAttr::Driver(d) => d.binary,
            DiffAttr::Unspecified => None,
        }
    }

    /// The textconv program, if any.
    pub fn textconv(&self) -> Option<&str> {
        self.driver().and_then(|d| d.textconv.as_deref())
    }
}

/// Compiles the value of `diff.<driver>.xfuncname` (`extended`) or
/// `.funcname`: one pattern per line, `!` in front negates one.
///
/// # Errors
/// A line that does not compile, a negated last line.
pub fn compile_funcname(value: &str, extended: bool) -> Result<FuncName, DiffError> {
    let lines: Vec<&str> = value.split('\n').collect();
    let mut patterns = Vec::with_capacity(lines.len());
    for (i, line) in lines.iter().enumerate() {
        let (negate, p) = match line.strip_prefix('!') {
            Some(rest) => (true, rest),
            None => (false, *line),
        };
        if negate && i + 1 == lines.len() {
            return Err(DiffError::Fatal(msg::last_negated(line)));
        }
        let bad = || DiffError::Fatal(msg::invalid_funcname_regex(p));
        let text = rgit_revwalk::walk::grep::translate(p, extended).map_err(|_| bad())?;
        let regex = RegexBuilder::new(&text)
            .unicode(false)
            .build()
            .map_err(|_| bad())?;
        patterns.push(FuncPattern { negate, regex });
    }
    Ok(FuncName::new(patterns))
}

/// Compiles a word regex (`diff.wordRegex`, `--word-diff-regex`,
/// `diff.<driver>.wordRegex`): POSIX extended syntax.
///
/// # Errors
/// A pattern that does not compile.
pub fn word_regex(pattern: &str) -> Result<regex::bytes::Regex, DiffError> {
    rgit_revwalk::walk::grep::translate(pattern, true)
        .ok()
        .and_then(|t| RegexBuilder::new(&t).unicode(false).build().ok())
        .ok_or_else(|| DiffError::Fatal(msg::invalid_word_regex(pattern)))
}

/// Reads the settings of driver `name`.
///
/// # Errors
/// A pattern that does not compile, a boolean setting that is no
/// boolean.
pub fn load(config: &ConfigSet, name: &str) -> Result<Driver, DiffError> {
    let get = |k: &str| {
        config
            .string(format!("diff.{name}.{k}"))
            .ok()
            .flatten()
            .map(|v| v.to_string())
    };
    let flag = |k: &str| {
        config
            .bool(format!("diff.{name}.{k}"))
            .map_err(|e| DiffError::Fatal(e.to_string()))
    };
    let builtin = rgit_diff::userdiff::builtin(name);
    let funcname = if let Some(v) = get("xfuncname") {
        Some(compile_funcname(&v, true)?)
    } else if let Some(v) = get("funcname") {
        Some(compile_funcname(&v, false)?)
    } else {
        builtin.map(|b| b.funcname())
    };
    Ok(Driver {
        name: name.to_owned(),
        cache_textconv: flag("cachetextconv")?.unwrap_or(false),
        binary: flag("binary")?,
        funcname,
        textconv: get("textconv"),
        command: get("command"),
        trust_exit_code: flag("trustexitcode")?.unwrap_or(false),
        algorithm: get("algorithm").and_then(|v| Algorithm::parse(&v)),
        word_regex: match get("wordregex") {
            Some(v) => Some(word_regex(&v)?),
            None => builtin.map(|b| b.word_regex()),
        },
    })
}

/// The drivers of one operation, each read once.
#[derive(Debug, Default)]
pub struct Drivers {
    cache: RefCell<HashMap<Vec<u8>, Rc<Driver>>>,
}

impl Drivers {
    /// The meaning of a `diff` attribute state.
    ///
    /// # Errors
    /// As for [`load`].
    pub fn resolve(&self, config: &ConfigSet, state: &State) -> Result<DiffAttr, DiffError> {
        Ok(match state {
            State::Unspecified => DiffAttr::Unspecified,
            State::Set => DiffAttr::Set,
            State::Unset => DiffAttr::Unset,
            State::Value(v) => {
                if let Some(d) = self.cache.borrow().get(v) {
                    return Ok(DiffAttr::Driver(d.clone()));
                }
                let d = Rc::new(load(config, &String::from_utf8_lossy(v))?);
                self.cache.borrow_mut().insert(v.clone(), d.clone());
                DiffAttr::Driver(d)
            }
        })
    }
}

/// A textconv program that could not be run or failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TextconvFailed;

impl std::fmt::Display for TextconvFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(msg::UNABLE_TO_READ_FILES)
    }
}

impl std::error::Error for TextconvFailed {}

/// Runs textconv program `cmd` on `data`, written to a temporary file
/// below `tmp_dir` whose name is the program's argument; the program's
/// standard output is the text.
///
/// # Errors
/// The file cannot be written, the program cannot be started or fails.
pub fn run_textconv(cmd: &str, data: &[u8], tmp_dir: &Path) -> Result<Vec<u8>, TextconvFailed> {
    run_textconv_with(cmd, data, tmp_dir, &rgit_config::ChildEnv::inherit())
}

/// [`run_textconv`] with the program started from the environment `env`
/// (a library passes [`crate::Repo::child_env`]) instead of the one of
/// the process.
///
/// ```
/// # #[cfg(unix)] {
/// use rgit_config::ChildEnv;
/// use rgit_porcelain::diff::driver::run_textconv_with;
///
/// let mut env = ChildEnv::empty();
/// env.set("PATH", "/usr/bin:/bin").set("SUFFIX", "!");
/// let tmp = std::env::temp_dir();
/// let text = run_textconv_with(r#"f() { cat "$1"; printf %s "$SUFFIX"; }; f"#, b"a", &tmp, &env);
/// assert_eq!(text.unwrap(), b"a!");
/// # }
/// ```
///
/// # Errors
/// As [`run_textconv`].
pub fn run_textconv_with(
    cmd: &str,
    data: &[u8],
    tmp_dir: &Path,
    env: &rgit_config::ChildEnv,
) -> Result<Vec<u8>, TextconvFailed> {
    let tmp = BlobFile::new(data, b"", tmp_dir).map_err(|_| TextconvFailed)?;
    let mut command = rgit_ident::editor::shell_command(cmd, &[tmp.path.as_os_str()]);
    env.apply(&mut command);
    let out = command.stdin(std::process::Stdio::null()).output();
    match out {
        Ok(o) if o.status.success() => Ok(o.stdout),
        _ => Err(TextconvFailed),
    }
}

/// A temporary file holding a blob for a program, removed (with its
/// directory) when dropped.
#[derive(Debug)]
pub struct BlobFile {
    /// Where the file is.
    pub path: PathBuf,
}

impl BlobFile {
    /// A new file holding `data`, named like the last component of `path`
    /// (`blob` when empty) inside a new directory below `tmp_dir`.
    ///
    /// # Errors
    /// The directory or the file cannot be created.
    pub fn new(data: &[u8], path: &[u8], tmp_dir: &Path) -> std::io::Result<BlobFile> {
        let base = path.rsplit(|&c| c == b'/').next().unwrap_or_default();
        let base = if base.is_empty() { &b"blob"[..] } else { base };
        let pid = std::process::id();
        let mut n = 0usize;
        let dir = loop {
            let dir = tmp_dir.join(format!("rgit-blob-{pid}-{n}"));
            match rgit_fs::create_private_dir(&dir) {
                Ok(()) => break dir,
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && n < 10_000 => n += 1,
                Err(e) => return Err(e),
            }
        };
        let path = dir.join(String::from_utf8_lossy(base).as_ref());
        if let Err(e) = std::fs::write(&path, data) {
            let _ = std::fs::remove_dir(&dir);
            return Err(e);
        }
        Ok(BlobFile { path })
    }
}

impl Drop for BlobFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
        if let Some(d) = self.path.parent() {
            let _ = std::fs::remove_dir(d);
        }
    }
}

#[cfg(all(test, unix))]
mod blob_file_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::BlobFile;

    /// The blob handed to a textconv or external diff program lies in a
    /// directory of the shared temporary directory that other users
    /// cannot enter.
    #[test]
    fn the_directory_is_private() {
        let tmp = std::env::temp_dir();
        let file = BlobFile::new(b"secret\n", b"dir/name.txt", &tmp).unwrap();
        assert_eq!(file.path.file_name().unwrap(), "name.txt");
        let dir = file.path.parent().unwrap().to_path_buf();
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        assert_eq!(std::fs::read(&file.path).unwrap(), b"secret\n");
        drop(file);
        assert!(!dir.exists());
    }
}
