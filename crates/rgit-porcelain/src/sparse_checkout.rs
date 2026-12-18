// SPDX-License-Identifier: MIT
//! Changing a sparse checkout (git-sparse-checkout(1): `set`, `add`,
//! `reapply`, `disable`, `list`), the parts the command line and the
//! library share: the settings in the worktree's configuration, the new
//! pattern file, the listing, and the cone-mode cleanup of directories
//! that only hold ignored files. Bringing the index and the work tree in
//! line with the patterns ([`rgit_unpack::reapply_sparse`]) is up to the
//! caller, which owns the index and the conversions.
//!
//! The settings go to the worktree's `config.worktree`;
//! `extensions.worktreeConfig` is turned on first ([`write_config`]). The
//! patterns are written to `$GIT_DIR/info/sparse-checkout` of the worktree
//! after the work tree was updated.
//!
//! ```
//! use rgit_porcelain::sparse_checkout::{Change, new_patterns};
//! let index = rgit_index::Index::new(rgit_hash::HashKind::Sha1);
//! let change = Change { cone: true, ..Change::default() };
//! let data = new_patterns(&change, &index, None, &[b"src".to_vec()], &mut |_| {}).unwrap();
//! assert_eq!(data, b"/*\n!/*/\n/src/\n");
//! ```

use std::path::{Path, PathBuf};

use rgit_config::{ConfigSet, SetRequest, ValuePattern};
use rgit_fs::LockOptions;
use rgit_fs::path::JoinGit as _;
use rgit_index::{Index, Stage};
use rgit_worktree::ignore::Excludes;
use rgit_worktree::sparse::{self, DirMatch, Sparse};

use crate::Diagnostic;
use crate::messages::sparse_checkout as msg;

/// The patterns of a new sparse checkout (`init`, `set` without
/// patterns): the files at the top only.
pub const DEFAULT_PATTERNS: &[u8] = b"/*\n!/*/\n";

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// Sets (or with `None` unsets) `key` in the configuration file `path`;
/// nothing to unset is fine.
///
/// # Errors
/// The file cannot be written (the message of the configuration code).
pub fn config_set(
    path: &Path,
    shared: rgit_fs::SharedRepository,
    key: &str,
    value: Option<&str>,
) -> Result<(), String> {
    let req = SetRequest {
        key: key.as_bytes(),
        value: value.map(str::as_bytes),
        pattern: &ValuePattern::Any,
        all: false,
        comment: None,
    };
    match rgit_config::write::set_in_file(path, &LockOptions::new(shared), &req) {
        Ok(()) => Ok(()),
        Err(e) if matches!(e.edit_error(), Some(rgit_config::EditError::NothingToUnset)) => Ok(()),
        Err(e) => Err(e.to_string()),
    }
}

/// Why [`worktree_config`] or [`write_config`] failed.
#[derive(Debug)]
pub struct ConfigError {
    /// What git prints before it gives up (`error:` lines).
    pub diagnostics: Vec<Diagnostic>,
    /// A fatal message to follow them; without one the command ends with
    /// exit code 1.
    pub fatal: Option<String>,
}

impl From<String> for ConfigError {
    fn from(m: String) -> Self {
        ConfigError {
            diagnostics: Vec::new(),
            fatal: Some(m),
        }
    }
}

/// The configuration file of the worktree with git directory `git_dir`
/// (`config.worktree`), after turning on `extensions.worktreeConfig` in
/// `<common>/config` when `config` does not have it.
///
/// # Errors
/// The common configuration cannot be written.
pub fn worktree_config(
    common: &Path,
    git_dir: &Path,
    config: &ConfigSet,
    shared: rgit_fs::SharedRepository,
) -> Result<PathBuf, ConfigError> {
    let on = config
        .bool("extensions.worktreeconfig")
        .ok()
        .flatten()
        .unwrap_or(false);
    if !on {
        let req = SetRequest {
            key: b"extensions.worktreeConfig",
            value: Some(b"true"),
            pattern: &ValuePattern::Any,
            all: false,
            comment: None,
        };
        if let Err(e) = rgit_config::write::set_in_file(
            &common.join_git("config"),
            &LockOptions::new(shared),
            &req,
        ) {
            let mut diagnostics = Diagnostic::permission_notes(&e);
            diagnostics.extend(e.report().into_iter().map(|(_, m)| Diagnostic::error(m)));
            diagnostics.push(Diagnostic::error(
                crate::messages::sparse_checkout::SET_WORKTREE_CONFIG_FAILED,
            ));
            diagnostics.push(Diagnostic::error(
                crate::messages::sparse_checkout::INIT_WORKTREE_CONFIG_FAILED,
            ));
            return Err(ConfigError {
                diagnostics,
                fatal: None,
            });
        }
    }
    Ok(git_dir.join_git("config.worktree"))
}

/// Writes `core.sparseCheckout`, `core.sparseCheckoutCone` and (when
/// given) `index.sparse` to the worktree configuration (see
/// [`worktree_config`]).
///
/// # Errors
/// A configuration file cannot be written.
pub fn write_config(
    common: &Path,
    git_dir: &Path,
    config: &ConfigSet,
    shared: rgit_fs::SharedRepository,
    enabled: bool,
    cone: bool,
    sparse_index: Option<bool>,
) -> Result<(), ConfigError> {
    let path = worktree_config(common, git_dir, config, shared)?;
    let b = |v: bool| if v { "true" } else { "false" };
    config_set(&path, shared, "core.sparseCheckout", Some(b(enabled)))?;
    config_set(&path, shared, "core.sparseCheckoutCone", Some(b(cone)))?;
    if let Some(si) = sparse_index {
        config_set(&path, shared, "index.sparse", Some(b(si)))?;
    }
    Ok(())
}

/// The mode of `set`, `init` and `reapply`: `flag` (`--[no-]cone`), else
/// the current setting while sparse, else cone mode.
#[must_use]
pub fn decide_cone(config: &ConfigSet, flag: Option<bool>) -> bool {
    flag.unwrap_or_else(|| {
        if crate::sparse::enabled(config) {
            crate::sparse::cone_config(config).unwrap_or(true)
        } else {
            true
        }
    })
}

/// What `git sparse-checkout list` shows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Listed {
    /// Cone mode: the directories of the cone (to be quoted like
    /// `ls-tree` paths).
    Dirs(Vec<Vec<u8>>),
    /// Every pattern line as written (no comments or blank lines,
    /// trailing spaces dropped).
    Patterns(Vec<Vec<u8>>),
}

/// The listing of the pattern file `data` (`cone`: cone mode is on);
/// warnings about the cone form are dropped.
///
/// ```
/// use rgit_porcelain::sparse_checkout::{Listed, listed};
/// let data = b"/*\n!/*/\n/src/\n";
/// assert_eq!(listed(data, true), Listed::Dirs(vec![b"src".to_vec()]));
/// assert_eq!(listed(b"# all\n/a  \n", false), Listed::Patterns(vec![b"/a".to_vec()]));
/// ```
#[must_use]
pub fn listed(data: &[u8], cone: bool) -> Listed {
    let (sparse, _) = Sparse::parse(data, cone, false);
    if let Some(dirs) = sparse.cone_dirs() {
        return Listed::Dirs(dirs);
    }
    let mut out = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let mut end = line.len();
        while end > 0 && line[end - 1] == b' ' && !(end > 1 && line[end - 2] == b'\\') {
            end -= 1;
        }
        let line = &line[..end];
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        out.push(line.to_vec());
    }
    Listed::Patterns(out)
}

/// A cone-mode argument (unquoted) as a directory relative to the top of
/// the work tree (`prefix` applied, `.`/`..` resolved, slashes trimmed;
/// on Windows `\` separates directories too).
///
/// ```
/// use rgit_porcelain::sparse_checkout::cone_dir;
/// assert_eq!(cone_dir(b"sub/", b"../docs/"), b"docs");
/// assert_eq!(cone_dir(b"sub/", b"/top"), b"top");
/// ```
#[must_use]
pub fn cone_dir(prefix: &[u8], arg: &[u8]) -> Vec<u8> {
    let arg: std::borrow::Cow<'_, [u8]> = if cfg!(windows) {
        arg.iter()
            .map(|&b| if b == b'\\' { b'/' } else { b })
            .collect::<Vec<u8>>()
            .into()
    } else {
        arg.into()
    };
    let mut full = Vec::new();
    if arg.first() != Some(&b'/') {
        full.extend_from_slice(prefix);
    }
    full.extend_from_slice(&arg);
    let mut parts: Vec<&[u8]> = Vec::new();
    for c in full.split(|&b| b == b'/') {
        match c {
            b"" | b"." => {}
            b".." => {
                parts.pop();
            }
            c => parts.push(c),
        }
    }
    parts.join(&b'/')
}

/// How [`new_patterns`] builds the pattern file.
#[derive(Debug, Clone, Copy, Default)]
pub struct Change<'a> {
    /// `add` (the patterns are added to the existing ones) instead of
    /// `set`.
    pub add: bool,
    /// Cone mode.
    pub cone: bool,
    /// `--skip-checks`: cone directories are not checked against the
    /// index, non-cone patterns get no warnings.
    pub skip_checks: bool,
    /// Where the command runs, relative to the top with a trailing slash
    /// (empty at the top).
    pub prefix: &'a [u8],
}

/// Why [`new_patterns`] made no pattern file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PatternError {
    /// A cone argument names a file of the index (git's message).
    NotADirectory(String),
    /// `add` in cone mode to patterns that are not cone patterns.
    NotConePatterns,
    /// Non-cone patterns given below the top.
    ToplevelInNonCone,
}

impl std::fmt::Display for PatternError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PatternError::NotADirectory(arg) => f.write_str(&msg::not_a_directory(arg)),
            PatternError::NotConePatterns => f.write_str(msg::NOT_CONE_PATTERNS),
            PatternError::ToplevelInNonCone => f.write_str(msg::TOPLEVEL_IN_NON_CONE),
        }
    }
}

impl std::error::Error for PatternError {}

/// The new pattern file of `set` or `add` (see [`Change`]) with the
/// arguments `args` (cone mode: directories, already unquoted; otherwise
/// pattern lines), `existing` the current pattern file. Warnings git
/// prints on the way go to `warn` (without `warning: `).
///
/// # Errors
/// [`PatternError`].
pub fn new_patterns(
    change: &Change<'_>,
    index: &Index,
    existing: Option<&[u8]>,
    args: &[Vec<u8>],
    warn: &mut dyn FnMut(String),
) -> Result<Vec<u8>, PatternError> {
    if change.cone {
        let mut dirs: Vec<Vec<u8>> = Vec::with_capacity(args.len());
        for a in args {
            // The directory stays as typed: with `core.ignoreCase` the
            // patterns are matched without regard to case, git does not
            // rewrite them to the spelling of the index.
            let d = cone_dir(change.prefix, a);
            if !change.skip_checks
                && (index.get(&d, Stage::MERGED).is_some()
                    || !index.entries_for_path(&d).is_empty())
            {
                return Err(PatternError::NotADirectory(lossy(a)));
            }
            dirs.push(d);
        }
        if change.add {
            let (current, warnings) = Sparse::parse(existing.unwrap_or_default(), true, false);
            let clean = warnings.is_empty();
            for w in warnings {
                warn(w);
            }
            match current.cone_dirs() {
                Some(d) if clean => dirs.extend(d),
                _ => return Err(PatternError::NotConePatterns),
            }
        }
        return Ok(sparse::cone_file(&dirs));
    }
    if !change.prefix.is_empty() {
        return Err(PatternError::ToplevelInNonCone);
    }
    let mut data = if change.add {
        let mut d = existing.unwrap_or_default().to_vec();
        if !d.is_empty() && !d.ends_with(b"\n") {
            d.push(b'\n');
        }
        d
    } else if args.is_empty() {
        DEFAULT_PATTERNS.to_vec()
    } else {
        Vec::new()
    };
    for a in args {
        if !change.skip_checks
            && !a.starts_with(b"/")
            && !a.starts_with(b"!")
            && !index.entries_for_path(a).is_empty()
        {
            warn(msg::pass_leading_slash(&lossy(a)));
        }
        data.extend_from_slice(a);
        data.push(b'\n');
    }
    Ok(data)
}

/// The topmost directories outside the cone that hold index entries, all
/// of them skip-worktree (and none conflicted), in index order.
#[must_use]
pub fn sparse_dirs(index: &Index, sparse: &Sparse) -> Vec<Vec<u8>> {
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut blocked: Vec<Vec<u8>> = Vec::new();
    for e in index.entries() {
        let path = e.path();
        let mut dir = None;
        for (i, &b) in path.iter().enumerate() {
            if b == b'/' && sparse.dir_match(&path[..i]) == Some(DirMatch::Excluded) {
                dir = Some(&path[..i]);
                break;
            }
        }
        let Some(dir) = dir else {
            continue;
        };
        let visible = !e.flags.skip_worktree || e.stage() != Stage::MERGED;
        if visible {
            if !blocked.iter().any(|b| b == dir) {
                blocked.push(dir.to_vec());
            }
        } else if out.last().map(Vec::as_slice) != Some(dir) {
            out.push(dir.to_vec());
        }
    }
    out.dedup();
    out.retain(|d| !blocked.contains(d));
    out
}

/// `rel` (slash-separated, relative to `root`) as a path.
#[must_use]
pub fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        root.join(std::ffi::OsStr::from_bytes(rel))
    }
    #[cfg(not(unix))]
    {
        root.join(rgit_fs::path::path_from_bytes(rel))
    }
}

/// Whether `dir` (relative to `root`) holds a file that is not ignored.
/// With `tracked` (`core.ignoreCase`) a file that differs from an index entry
/// only in case is that entry, not an untracked file.
pub fn has_untracked(
    root: &Path,
    dir: &[u8],
    ex: &mut Excludes,
    tracked: Option<&rgit_index::NameHash>,
) -> bool {
    let Ok(rd) = std::fs::read_dir(os_path(root, dir)) else {
        return false;
    };
    let mut names: Vec<(Vec<u8>, bool)> = rd
        .flatten()
        .map(|e| {
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            (
                rgit_fs::path::bytes_of_os(&e.file_name()).into_owned(),
                is_dir,
            )
        })
        .collect();
    names.sort();
    for (name, is_dir) in names {
        let mut rel = dir.to_vec();
        rel.push(b'/');
        rel.extend_from_slice(&name);
        if ex
            .match_with_leading_dirs(&rel, is_dir)
            .is_some_and(|m| m.is_excluded())
        {
            continue;
        }
        if !is_dir && tracked.is_some_and(|n| n.has_file(&rel)) {
            continue;
        }
        if !is_dir || has_untracked(root, &rel, ex, tracked) {
            return true;
        }
    }
    false
}

/// Cone mode, after the update: removes the directories outside the cone
/// that only hold ignored files, and warns (`warn`, without `warning: `)
/// about those with other untracked files.
pub fn remove_ignored_dirs(
    root: &Path,
    index: &Index,
    sparse: &Sparse,
    ex: &mut Excludes,
    ignore_case: bool,
    warn: &mut dyn FnMut(String),
) {
    let names = ignore_case.then(|| rgit_index::NameHash::new(index));
    for dir in sparse_dirs(index, sparse) {
        let full = os_path(root, &dir);
        if !std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        if has_untracked(root, &dir, ex, names.as_ref()) {
            let mut shown = dir.clone();
            shown.push(b'/');
            warn(msg::untracked_outside_cone(&lossy(&shown)));
            continue;
        }
        let _ = std::fs::remove_dir_all(&full);
        rgit_unpack::remove_empty_parents(root, &dir);
    }
}
