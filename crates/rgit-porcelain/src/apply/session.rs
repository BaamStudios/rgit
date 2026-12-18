// SPDX-License-Identifier: MIT
//! The per-input loop of `git apply` (#731): every input is parsed,
//! filtered (`--include`, `--exclude`, the current directory), checked
//! for whitespace errors, then all its patches are checked against the
//! files before anything is written (`--check` stops there); writing
//! removes files first and creates or updates them afterwards, records
//! the index (`--index`, `--cached`, `--intent-to-add`, conflicted stages
//! of `--3way`) and writes `.rej` files for rejected hunks (`--reject`).
//! `--stat`, `--numstat` and `--summary` describe the input.
//!
//! Behaviour determined against the reference git (spec gaps, issue
//! #149):
//!
//! - Within one input, all patches are checked before anything is
//!   written. A patch that modifies or deletes a path changed by an
//!   earlier patch of the same input works on that result; renames and
//!   copies always read the original file. A path renamed away or
//!   deleted earlier cannot be modified again; a new file may take the
//!   place of a file that the input deletes or renames away.
//! - `-R` reverses each patch and also their order.
//! - `--include`/`--exclude` match the whole path with `*` matching `/`;
//!   the first matching pattern decides.
//!
//! The caller opens the repository, reads (and locks) the index, reads
//! the inputs and writes the index afterwards ([`Session::index`],
//! [`Session::index_changed`]); what the session reports goes through the
//! [`Host`] (`git apply` prints it).

use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::path::{Path, PathBuf};

use rgit_apply::{ApplyOptions, FilePatch, HunkResult, LineKind, ParseOptions};
use rgit_hash::ObjectId;
use rgit_index::{AddOptions, Entry, Index, Mode as IndexMode, PathOptions, Stage, WriteOptions};
use rgit_object::ObjectKind;
use rgit_progress::callback::Sink;
use rgit_worktree::stat::{Checker, Status};

use super::{
    GITLINK, S_IFLNK, ThreeWay, ThreeWayOptions, WsAction, canonical_mode, gitlink_id,
    gitlink_text, inaccurate_eof,
};
use crate::Repo;
use crate::messages::apply as msg;

fn lossy(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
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

fn strerror(e: &std::io::Error) -> String {
    rgit_messages::strerror(e)
}

/// Errors shown before the rest are only counted.
const WS_SHOWN: usize = 5;

/// How to apply: the options of `git apply` with the configuration
/// applied.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct Settings {
    /// `--stat`.
    pub stat: bool,
    /// `--numstat`.
    pub numstat: bool,
    /// `--summary`.
    pub summary: bool,
    /// `--check`.
    pub check: bool,
    /// `--index` (or `--3way`): the index and the work tree.
    pub index: bool,
    /// `--cached`: the index only.
    pub cached: bool,
    /// `--intent-to-add`: new files get intent-to-add entries.
    pub ita: bool,
    /// `--unsafe-paths`.
    pub unsafe_paths: bool,
    /// Apply (not only `--stat`, `--check`, ...).
    pub apply: bool,
    /// `--no-add`.
    pub no_add: bool,
    /// `-R`.
    pub reverse: bool,
    /// `--reject`.
    pub reject: bool,
    /// Write the rejected hunks to `<path>.rej` (`--reject` of `git
    /// apply`).
    pub write_rej: bool,
    /// `--verbose` (implied by `--reject`).
    pub verbose: bool,
    /// `--quiet`.
    pub quiet: bool,
    /// `--allow-empty`.
    pub allow_empty: bool,
    /// `-z` for `--numstat`.
    pub nul: bool,
    /// How hunks are matched.
    pub match_opts: ApplyOptions,
    /// `--include` (`true`) and `--exclude` patterns, in order.
    pub filters: Vec<(bool, String)>,
    /// `--build-fake-ancestor=<file>` (relative to the original current
    /// directory).
    pub fake_ancestor: Option<String>,
    /// `core.quotePath`.
    pub quote_path: bool,
    /// `core.fileMode`.
    pub file_mode: bool,
    /// `core.symlinks`.
    pub symlinks: bool,
    /// `--3way`, with `--ours`/`--theirs`/`--union` and
    /// `merge.conflictStyle`.
    pub threeway: bool,
    /// `--ours`, `--theirs`, `--union`.
    pub favor: rgit_diff::merge::Favor,
    /// `merge.conflictStyle`.
    pub conflict_style: rgit_diff::merge::ConflictStyle,
    /// `--whitespace`, `apply.whitespace`.
    pub ws_action: WsAction,
    /// `--inaccurate-eof`.
    pub inaccurate_eof: bool,
    /// `core.whitespace`.
    pub ws_rule: rgit_diff::ws_rule::WsRule,
    /// The path checks of the index (`core.protectNTFS` and friends).
    pub paths: PathOptions,
}

/// What a [`Session`] needs from its caller. Every method takes `&self`:
/// a host that collects what it is told uses interior mutability.
pub trait Host {
    /// The repository, `None` outside one.
    fn repo(&self) -> Option<&Repo>;
    /// Output for standard output (`--stat`, `--numstat`, `--summary`).
    fn out(&self, text: &[u8]);
    /// One message for standard error (without its final line feed;
    /// `error: ` and `warning: ` prefixes included).
    fn err(&self, text: &str);
    /// The blob form of the work tree file `path` (`data`); `None` when a
    /// filter fails.
    fn to_git(&self, path: &[u8], data: Vec<u8>) -> Option<Vec<u8>>;
    /// The work tree form of the blob `id` (`data`) for `path`.
    fn to_worktree(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Vec<u8>;
    /// The attribute `name` of `path`.
    fn attr(&self, path: &[u8], name: &[u8]) -> rgit_attr::State;
    /// `path` is about to be looked up in a sparse index.
    fn expand_sparse(&self, path: &[u8]) {
        let _ = path;
    }
    /// Where removing files reports.
    fn sink(&self) -> &Sink;
}

/// Why applying stopped.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Error {
    /// The input cannot be used (it does not parse, has no patches, or
    /// names an invalid path); reported as `error: <message>`, exit code
    /// 128.
    Input(String),
    /// `fatal: <message>`.
    Fatal(String),
    /// `error: <message>`, exit code 128.
    Error(String),
    /// The messages were reported; the exit code (1: a patch does not
    /// apply, see [`Session::failures`]).
    Exit(i32),
}

/// What happened to one file of an applied input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FileResult {
    /// Applied as it is.
    Applied,
    /// Merged by `--3way` without conflicts.
    Merged,
    /// Merged by `--3way` with conflicts.
    Conflicted,
    /// Applied without the hunks listed (`--reject`).
    Rejected {
        /// The hunks left out.
        hunks: Vec<RejectedHunk>,
    },
}

/// One hunk `--reject` left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedHunk {
    /// Its number in the file's patch, from 1.
    pub number: usize,
    /// Where the patch expected it (`@@ -<line>`).
    pub old_start: usize,
    /// The hunk as it appeared in the patch (written to the `.rej` file).
    pub text: Vec<u8>,
}

/// One file of an applied input.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileOutcome {
    /// The path before the patch; `None` for a created file.
    pub old_path: Option<Vec<u8>>,
    /// The path after the patch; `None` for a deleted file.
    pub path: Option<Vec<u8>>,
    /// What happened.
    pub result: FileResult,
}

/// Whitespace errors found so far (over all inputs).
#[derive(Default)]
struct WsCount {
    lines: usize,
    /// Added lines fixed by `--whitespace=fix` in applied patches.
    fixed: usize,
    shown: usize,
    squelched: usize,
}

/// Where the content of a path stands after earlier patches of the same
/// input.
#[derive(Clone)]
enum Slot {
    /// `link`: the patch itself made the path a symbolic link (a mode
    /// taken over from the old file does not count).
    Written {
        data: Vec<u8>,
        mode: u32,
        link: bool,
    },
    Removed,
}

/// The planned result of one patch.
struct Plan {
    patch: usize,
    /// A path to delete (deletion or rename source).
    remove: Option<Vec<u8>>,
    /// The new file: path, content, mode.
    write: Option<(Vec<u8>, Vec<u8>, u32)>,
    /// Whether the file is created (for `-N`).
    created: bool,
    /// 1-based numbers of rejected hunks.
    rejected: Vec<usize>,
    /// A three-way merge with conflicts: the base blob and the contents
    /// of ours and theirs (index stages 1-3).
    conflict: Option<(Option<ObjectId>, Vec<u8>, Vec<u8>)>,
    /// A clean three-way merge.
    merged: bool,
}

/// On Windows the system resolves `dir/../name` without `dir` existing (git
/// does not create it); collapse the `..` components the same way before
/// the leading directories are made.
fn lexical_path(path: &[u8]) -> Vec<u8> {
    if !cfg!(windows) || !path.windows(3).any(|w| w == b"/..") {
        return path.to_vec();
    }
    let mut parts: Vec<&[u8]> = Vec::new();
    for c in path.split(|&b| b == b'/') {
        if c == b".." && parts.last().is_some_and(|l| *l != b".." && !l.is_empty()) {
            parts.pop();
        } else {
            parts.push(c);
        }
    }
    parts.join(&b'/')
}

/// Removes a submodule directory if it is empty (git leaves a populated
/// one in place with a warning).
fn rmdir_submodule(host: &dyn Host, full: &Path, shown: &str) {
    if let Err(e) = std::fs::remove_dir(full) {
        if e.kind() != std::io::ErrorKind::NotFound {
            host.err(&format!(
                "warning: {}",
                msg::unable_to_rmdir(shown, &strerror(&e))
            ));
        }
    }
}

/// One check failure (reported as `error: ...`).
struct Failure;

/// Applying one input after the other ([`Session::input`]).
pub struct Session<'a, H: Host> {
    s: &'a Settings,
    host: &'a H,
    /// Where work tree paths are rooted.
    root: PathBuf,
    /// The current directory relative to `root` (traditional patches).
    prefix: Vec<u8>,
    /// The index (read by the caller, written by it when
    /// [`Session::index_changed`]).
    pub index: Option<Index>,
    /// Compares index entries with the work tree.
    pub checker: Option<Checker>,
    /// Modification time of the index file when it was read.
    pub index_mtime: Option<rgit_index::Time>,
    /// The index changed.
    pub index_changed: bool,
    /// A `--3way` merge left conflicts (exit code 1).
    pub conflicted: bool,
    /// The summary of fatal whitespace errors was reported.
    pub ws_summary_printed: bool,
    /// The files of the inputs applied so far.
    pub files: Vec<FileOutcome>,
    /// The check failures of the last input: path and message.
    pub failures: Vec<(Vec<u8>, String)>,
    ws: WsCount,
    parse_opts: ParseOptions,
}

impl<'a, H: Host> Session<'a, H> {
    /// A session for `settings` with work tree paths under `root`,
    /// traditional patches relative to `prefix` (the current directory
    /// below `root`); `parse_opts` say how names are read.
    pub fn new(
        settings: &'a Settings,
        host: &'a H,
        root: PathBuf,
        prefix: Vec<u8>,
        parse_opts: ParseOptions,
    ) -> Session<'a, H> {
        Session {
            s: settings,
            host,
            root,
            prefix,
            index: None,
            checker: None,
            index_mtime: None,
            index_changed: false,
            conflicted: false,
            ws_summary_printed: false,
            files: Vec::new(),
            failures: Vec::new(),
            ws: WsCount::default(),
            parse_opts,
        }
    }

    /// Added lines with whitespace errors found so far.
    #[must_use]
    pub fn whitespace_errors(&self) -> usize {
        self.ws.lines
    }

    /// Added lines `--whitespace=fix` fixed in applied patches.
    #[must_use]
    pub fn whitespace_fixed(&self) -> usize {
        self.ws.fixed
    }

    fn err(&self, text: &str) {
        self.host.err(text);
    }

    fn repo(&self) -> Option<&Repo> {
        self.host.repo()
    }

    fn quote(&self, name: &[u8]) -> String {
        let mut out = Vec::new();
        rgit_diff::quote_path(&mut out, name, self.s.quote_path);
        lossy(&out)
    }

    fn display(&self, p: &FilePatch) -> String {
        p.display_name(|n| self.quote(n))
    }

    fn index_entry(&self, path: &[u8]) -> Option<&Entry> {
        let index = self.index.as_ref()?;
        if self.s.cached || self.s.index {
            self.host.expand_sparse(path);
        }
        index.get(path, Stage::MERGED)
    }

    fn read_blob(&self, entry: &Entry) -> Result<Vec<u8>, String> {
        let repo = self.repo().ok_or_else(String::new)?;
        rgit_unpack::read_blob(repo.odb(), &entry.id).map_err(|e| e.to_string())
    }

    /// Content and mode of a work tree file; `None` when missing (or a
    /// directory).
    fn read_worktree(&self, path: &[u8]) -> Result<Option<(Vec<u8>, u32)>, std::io::Error> {
        let full = os_path(&self.root, path);
        if self.lstat(path).is_none() {
            return Ok(None);
        }
        let meta = std::fs::symlink_metadata(&full)?;
        if meta.is_dir() {
            return Ok(None);
        }
        if meta.file_type().is_symlink() {
            let t = rgit_fs::read_link_bytes(&full)?;
            return Ok(Some((t, S_IFLNK)));
        }
        let data = std::fs::read(&full)?;
        // Patches apply to the blob form; no core.safecrlf check
        // (gitattributes(5)).
        let data = self
            .host
            .to_git(path, data)
            .ok_or_else(|| std::io::Error::other("conversion"))?;
        let mode = if self.s.file_mode {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                if meta.permissions().mode() & 0o100 != 0 {
                    0o100755
                } else {
                    0o100644
                }
            }
            #[cfg(not(unix))]
            {
                0o100644
            }
        } else {
            match self.index_entry(path) {
                Some(e) if e.mode.is_file() => e.mode.0,
                _ => 0o100644,
            }
        };
        Ok(Some((data, mode)))
    }

    /// `lstat` of `path`; `None` when it is missing or lies beyond a
    /// symbolic link (or a non-directory).
    fn lstat(&self, path: &[u8]) -> Option<std::fs::Metadata> {
        let real_dirs = path.iter().enumerate().all(|(i, &b)| {
            b != b'/'
                || std::fs::symlink_metadata(os_path(&self.root, &path[..i]))
                    .is_ok_and(|m| m.is_dir())
        });
        if !real_dirs {
            return None;
        }
        std::fs::symlink_metadata(os_path(&self.root, path)).ok()
    }

    /// The original content of `path` (before this input) for the selected
    /// mode, `Ok(None)` when it does not exist there.
    fn original(&self, path: &[u8]) -> Result<Option<(Vec<u8>, u32)>, String> {
        let shown = lossy(path);
        // A submodule is its recorded commit, as `Subproject commit <id>`.
        if let Some(e) = self.index_entry(path).filter(|e| e.mode.is_gitlink()) {
            return Ok(Some((gitlink_text(&e.id), GITLINK)));
        }
        if !(self.s.cached || self.s.index || path.is_empty()) {
            let full = os_path(&self.root, path);
            if let Some(id) = crate::submodule::submodule_head(&full, self.hash()) {
                return Ok(Some((gitlink_text(&id), GITLINK)));
            }
        }
        if self.s.cached || self.s.index {
            let Some(entry) = self.index_entry(path) else {
                return Ok(None);
            };
            if self.s.index {
                let meta = self.lstat(path);
                // A missing work tree file is fine; it is written anew.
                let same = match (&meta, &self.checker) {
                    (None, _) => !entry.flags.intent_to_add,
                    (Some(m), Some(c)) if !entry.flags.intent_to_add => {
                        // Stat data must match, as after `update-index --refresh`.
                        matches!(c.check_with(entry, m), Ok(Status::Unchanged))
                    }
                    _ => false,
                };
                if !same {
                    return Err(msg::does_not_match_index(&shown));
                }
            }
            let data = self.read_blob(entry)?;
            return Ok(Some((data, entry.mode.0)));
        }
        self.read_worktree(path)
            .map_err(|e| msg::path_error(&shown, &strerror(&e)))
    }

    /// Whether a leading directory of `path` is (or becomes) a symbolic
    /// link. The old name of a patch is only checked against the files as
    /// they are (`table` is `None`), a new name also against earlier
    /// patches.
    fn beyond_symlink(&self, path: &[u8], table: Option<&HashMap<Vec<u8>, Slot>>) -> bool {
        for (i, _) in path.iter().enumerate().filter(|(_, b)| **b == b'/') {
            let lead = &path[..i];
            match table.and_then(|t| t.get(lead)) {
                Some(Slot::Written { link, .. }) => {
                    if *link {
                        return true;
                    }
                    continue;
                }
                Some(Slot::Removed) => continue,
                None => {}
            }
            if !self.s.cached {
                let full = os_path(&self.root, lead);
                if std::fs::symlink_metadata(full).is_ok_and(|m| m.file_type().is_symlink()) {
                    return true;
                }
            }
            if (self.s.cached || self.s.index)
                && self.index_entry(lead).is_some_and(|e| e.mode.is_symlink())
            {
                return true;
            }
        }
        false
    }

    /// Reports a check failure of `path`.
    fn fail(&mut self, path: &[u8], m: String) -> Failure {
        self.err(&format!("error: {m}"));
        self.failures.push((path.to_vec(), m));
        Failure
    }

    /// Checks all patches of one input and computes their results.
    fn check(&mut self, patches: &mut [FilePatch]) -> Result<Vec<Plan>, Error> {
        if let Some(m) = patches.iter().find_map(|p| p.garbage.clone()) {
            return Err(Error::Input(m));
        }
        // Paths this input deletes or renames away.
        let mut going: HashSet<Vec<u8>> = HashSet::new();
        for p in patches.iter() {
            if p.is_delete == Some(true) || p.is_rename {
                if let Some(o) = &p.old_name {
                    going.insert(o.clone());
                }
            }
        }
        // Paths must stay inside the work area.
        let check_paths = !self.s.unsafe_paths || self.s.index || self.s.cached;
        if check_paths {
            for p in patches.iter() {
                for (name, mode) in [(&p.old_name, p.old_mode), (&p.new_name, p.new_mode)] {
                    let Some(name) = name else { continue };
                    // An empty name fails later, as a missing file. A
                    // symbolic link may not be named `.gitmodules`.
                    if !name.is_empty()
                        && !rgit_index::verify_path_with(
                            name,
                            mode.map(rgit_index::Mode),
                            &self.s.paths,
                        )
                    {
                        return Err(Error::Input(msg::invalid_path(&lossy(name))));
                    }
                }
            }
        }
        let mut table: HashMap<Vec<u8>, Slot> = HashMap::new();
        let mut plans = Vec::new();
        let mut failed = false;
        for (i, p) in patches.iter_mut().enumerate() {
            let shown = self.display(p);
            if self.s.verbose {
                self.err(&msg::checking(&shown));
            }
            match self.check_one(i, p, &mut table, &going) {
                Ok(plan) => plans.push(plan),
                Err(Failure) => failed = true,
            }
        }
        if failed {
            return Err(Error::Exit(1));
        }
        Ok(plans)
    }

    #[allow(clippy::too_many_lines)]
    fn check_one(
        &mut self,
        idx: usize,
        p: &mut FilePatch,
        table: &mut HashMap<Vec<u8>, Slot>,
        going: &HashSet<Vec<u8>>,
    ) -> Result<Plan, Failure> {
        let removed = |path: &[u8], table: &HashMap<Vec<u8>, Slot>| {
            matches!(table.get(path), Some(Slot::Removed)) || going.contains(path)
        };
        // The preimage.
        let mut old: Option<(Vec<u8>, u32)> = None;
        if p.is_new != Some(true) {
            let path = p.old_name.clone().unwrap_or_default();
            let shown = lossy(&path);
            let from_table = if p.is_rename || p.is_copy {
                None
            } else {
                table.get(&path).cloned()
            };
            match from_table {
                Some(Slot::Removed) => {
                    return Err(self.fail(&path, msg::renamed_or_deleted(&shown)));
                }
                Some(Slot::Written { data, mode, .. }) => old = Some((data, mode)),
                None => {
                    // The index is asked first; the work tree only after the
                    // leading directories are known to be real.
                    let use_index = self.s.cached || self.s.index;
                    if !use_index && self.beyond_symlink(&path, None) {
                        return Err(self.fail(&path, msg::beyond_symlink(&shown)));
                    }
                    let found = self.original(&path);
                    if use_index && matches!(found, Ok(Some(_))) && self.beyond_symlink(&path, None)
                    {
                        return Err(self.fail(&path, msg::beyond_symlink(&shown)));
                    }
                    match found {
                        Err(m) => return Err(self.fail(&path, m)),
                        Ok(Some(o)) => old = Some(o),
                        Ok(None) if p.is_new.is_none() => p.is_new = Some(true),
                        Ok(None) => {
                            let m = if self.s.cached || self.s.index {
                                msg::not_in_index(&shown)
                            } else {
                                msg::path_error(&shown, "No such file or directory")
                            };
                            return Err(self.fail(&path, m));
                        }
                    }
                }
            }
            if p.is_new.is_none() {
                p.is_new = Some(false);
            }
        }
        let created = p.is_new == Some(true);
        // `--3way` turns a creation of a path that is in the index into
        // a merge of both additions.
        let mut add_add: Option<Vec<u8>> = None;
        if created && self.s.threeway {
            let path = p.new_name.clone().unwrap_or_default();
            if !removed(&path, table) {
                let entry = self
                    .index_entry(&path)
                    .filter(|e| !e.flags.intent_to_add)
                    .cloned();
                if let Some(e) = entry {
                    let blob = match self.read_blob(&e) {
                        Ok(b) => b,
                        Err(m) => return Err(self.fail(&path, m)),
                    };
                    if self.s.index {
                        let wt = self.read_worktree(&path).ok().flatten();
                        if wt.is_none_or(|(d, _)| d != blob) {
                            return Err(self.fail(&path, msg::does_not_match_index(&lossy(&path))));
                        }
                    }
                    add_add = Some(blob);
                }
            }
        }
        if created && add_add.is_none() {
            let path = p.new_name.clone().unwrap_or_default();
            let shown = lossy(&path);
            let gone = removed(&path, table);
            if (self.s.index || self.s.cached) && !gone {
                let ita = self.index_entry(&path).map(|e| e.flags.intent_to_add);
                if let Some(ita) = ita {
                    if !ita {
                        return Err(self.fail(&path, msg::exists_in_index(&shown)));
                    }
                    if self.s.index {
                        return Err(self.fail(&path, msg::does_not_match_index(&shown)));
                    }
                }
            }
            if !self.s.cached && !gone {
                let exists = matches!(table.get(&path), Some(Slot::Written { .. }))
                    || self.lstat(&path).is_some_and(|m| !m.is_dir());
                if exists {
                    return Err(self.fail(&path, msg::exists_in_worktree(&shown)));
                }
            }
        }
        // Modes.
        let old_mode = old.as_ref().map(|o| o.1);
        if let (Some(actual), Some(expected)) = (old_mode, p.old_mode) {
            let expected = canonical_mode(expected);
            // Without core.filemode the executable bit of the work tree file is
            // unknown (the index's is taken): git does not compare it, unless the
            // index is what the patch applies to.
            let both_files = |m: u32| m & 0o170000 == 0o100000;
            let unknown_bit =
                !self.s.file_mode && !self.s.index && both_files(actual) && both_files(expected);
            if actual != expected && !unknown_bit {
                let name = lossy(p.old_name.as_deref().unwrap_or_default());
                self.err(&format!(
                    "warning: {}",
                    msg::wrong_mode(&name, actual, expected)
                ));
            }
        }
        let new_mode = if created {
            canonical_mode(p.new_mode.unwrap_or(0o100644))
        } else {
            match (p.old_mode, p.new_mode) {
                (Some(o), Some(n)) if canonical_mode(o) != canonical_mode(n) => canonical_mode(n),
                (None, Some(n)) => canonical_mode(n),
                _ => old_mode.unwrap_or(0o100644),
            }
        };
        // The content.
        let image = old.map(|o| o.0).unwrap_or_default();
        let fail_path = p
            .old_name
            .as_deref()
            .or(p.new_name.as_deref())
            .unwrap_or_default()
            .to_vec();
        let name_for_fail = lossy(&fail_path);
        let three = if self.s.threeway {
            self.three_way(p, &image, created, add_add.as_deref())
        } else {
            None
        };
        let mut conflict = None;
        let mut merged = false;
        let (content, rejected) = if let Some((content, stages)) = three {
            merged = stages.is_none();
            conflict = stages;
            (content, Vec::new())
        } else if p.binary {
            let read = |id: &ObjectId| match self.repo().and_then(|r| r.read_object(id)) {
                Some(rgit_object::Object::Blob(b)) => Some(b.data),
                _ => None,
            };
            match super::binary_result(self.hash(), p, &image, &name_for_fail, read) {
                Ok(c) => (c, Vec::new()),
                Err(m) => {
                    self.err(&format!("error: {m}"));
                    return Err(self.fail(&fail_path, msg::does_not_apply(&name_for_fail)));
                }
            }
        } else {
            let eof_fixed;
            let hunks = if self.s.inaccurate_eof {
                eof_fixed = inaccurate_eof(&p.hunks);
                &eof_fixed
            } else {
                &p.hunks
            };
            let path = p
                .new_name
                .as_deref()
                .or(p.old_name.as_deref())
                .unwrap_or_default();
            let rule = self.ws_rule_for(path);
            let fixer = |t: &[u8]| rgit_diff::ws_rule::fix_line(t, &rule);
            let fix: Option<rgit_apply::Fixer> =
                (self.s.ws_action == WsAction::Fix).then_some(&fixer);
            let applied = rgit_apply::apply_hunks_fixing(&image, hunks, &self.s.match_opts, fix);
            let mut rejected = Vec::new();
            for (k, r) in applied.hunks.iter().enumerate() {
                match r {
                    HunkResult::Applied {
                        line,
                        offset,
                        reduced,
                    } => {
                        if self.s.verbose && *offset != 0 {
                            self.err(&msg::hunk_offset(k + 1, *line, *offset));
                        }
                        if let (true, Some((l, t))) = (self.s.verbose, reduced) {
                            self.err(&msg::context_reduced(*l, *t, *line));
                        }
                    }
                    HunkResult::Failed { preimage } => {
                        if self.s.verbose {
                            self.err(&format!(
                                "error: {}\n{}",
                                msg::WHILE_SEARCHING,
                                lossy(preimage)
                            ));
                        }
                        if !self.s.quiet {
                            self.err(&format!(
                                "error: {}",
                                msg::patch_failed(&name_for_fail, p.hunks[k].old_start)
                            ));
                        }
                        if !self.s.reject {
                            let m = msg::does_not_apply(&name_for_fail);
                            if !self.s.quiet {
                                self.err(&format!("error: {m}"));
                            }
                            self.failures.push((fail_path, m));
                            return Err(Failure);
                        }
                        rejected.push(k + 1);
                    }
                }
            }
            (applied.content, rejected)
        };
        if p.is_delete == Some(true) && !content.is_empty() && rejected.is_empty() {
            return Err(self.fail(&fail_path, msg::REMOVAL_LEAVES_CONTENTS.to_string()));
        }
        // Leading symbolic links of the new path.
        if let Some(n) = &p.new_name {
            if p.is_delete != Some(true) && self.beyond_symlink(n, Some(table)) {
                let n = n.clone();
                return Err(self.fail(&n, msg::beyond_symlink(&lossy(&n))));
            }
        }
        // Record the result.
        let mut plan = Plan {
            patch: idx,
            remove: None,
            write: None,
            created,
            rejected,
            conflict,
            merged,
        };
        if p.is_delete == Some(true) {
            let o = p.old_name.clone().unwrap_or_default();
            table.insert(o.clone(), Slot::Removed);
            plan.remove = Some(o);
        } else {
            let n = p.new_name.clone().unwrap_or_default();
            if p.is_rename {
                if let Some(o) = &p.old_name {
                    if *o != n {
                        table.insert(o.clone(), Slot::Removed);
                        plan.remove = Some(o.clone());
                    }
                }
            }
            table.insert(
                n.clone(),
                Slot::Written {
                    data: content.clone(),
                    mode: new_mode,
                    link: p.new_mode.is_some_and(|m| canonical_mode(m) == S_IFLNK),
                },
            );
            plan.write = Some((n, content, new_mode));
        }
        Ok(plan)
    }

    /// Writes the results of one checked input; whether it applied
    /// without rejected hunks.
    #[allow(clippy::too_many_lines)]
    fn write(&mut self, patches: &[FilePatch], plans: &[Plan]) -> Result<bool, Error> {
        let worktree = !self.s.cached;
        let to_index = self.s.index || self.s.cached;
        for plan in plans {
            let Some(path) = &plan.remove else { continue };
            if worktree {
                // A submodule's (empty) directory goes like a file, and
                // with it the leading directories that become empty.
                let full = os_path(&self.root, path);
                let dir = std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir());
                let _ = rgit_unpack::remove_entry(&self.root, path, dir, self.host.sink());
            }
            if to_index {
                if let Some(index) = &mut self.index {
                    if !index.remove_path(path).is_empty() {
                        self.index_changed = true;
                    }
                }
            }
        }
        // Links written so far: without core.symlinks they are plain files
        // in the work tree, and still no path is written through them.
        let mut written_links: HashSet<Vec<u8>> = HashSet::new();
        for plan in plans {
            let Some((path, data, mode)) = &plan.write else {
                continue;
            };
            if *mode == GITLINK {
                // The submodule is not checked out: its directory is
                // emptied and kept; the index records the commit.
                if worktree {
                    let full = os_path(&self.root, path);
                    rmdir_submodule(self.host, &full, &lossy(path));
                    let _ = std::fs::create_dir_all(&full);
                }
                if to_index {
                    let Some(id) = gitlink_id(self.hash(), data) else {
                        return Err(Error::Error(msg::bad_gitlink(&lossy(path))));
                    };
                    self.add_entry(Entry::new(
                        path.clone(),
                        Stage::MERGED,
                        IndexMode(GITLINK),
                        id,
                    ))?;
                }
                continue;
            }
            if *mode & 0o170000 == S_IFLNK {
                written_links.insert(path.clone());
            }
            let mut meta = None;
            if worktree {
                // A leading symbolic link may only show up now (a renamed
                // link): never write through it.
                let lead_link = path.iter().enumerate().any(|(i, &b)| {
                    b == b'/'
                        && ((to_index && written_links.contains(&path[..i]))
                            || std::fs::symlink_metadata(os_path(&self.root, &path[..i]))
                                .is_ok_and(|m| m.file_type().is_symlink()))
                });
                if lead_link {
                    return Err(Error::Error(msg::beyond_symlink(&lossy(path))));
                }
                // Git for Windows silently writes nothing below a regular
                // file; git elsewhere fails with "Not a directory".
                let file_in_way = !to_index
                    && path.iter().enumerate().any(|(i, &b)| {
                        b == b'/'
                            && std::fs::symlink_metadata(os_path(&self.root, &path[..i]))
                                .is_ok_and(|m| m.is_file())
                    });
                if file_in_way && cfg!(windows) {
                    continue;
                }
                if file_in_way {
                    // ENOTDIR (20 on Linux and macOS), the error git reports.
                    let e = std::io::Error::from_raw_os_error(20);
                    return Err(Error::Error(msg::unable_to_write(
                        &lossy(path),
                        *mode,
                        &strerror(&e),
                    )));
                }
                // Never remove a directory with content in the way.
                let full = os_path(&self.root, path);
                if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) {
                    if let Err(e) = std::fs::remove_dir(&full) {
                        let mut text = strerror(&e);
                        if cfg!(windows) && e.kind() == std::io::ErrorKind::DirectoryNotEmpty {
                            // Git for Windows opens the directory for writing.
                            text = "Is a directory".to_owned();
                        }
                        return Err(Error::Error(msg::unable_to_write(
                            &lossy(path),
                            *mode,
                            &text,
                        )));
                    }
                }
                let entry = Entry::new(
                    path.clone(),
                    Stage::MERGED,
                    IndexMode(*mode),
                    self.hash().null(),
                );
                let converted;
                let data = if entry.mode.is_file() && self.repo().is_some() {
                    let id = rgit_hash::hash_object(self.hash(), "blob", data)
                        .unwrap_or_else(|_| self.hash().null());
                    converted = self.host.to_worktree(path, &id, data.clone());
                    &converted
                } else {
                    data
                };
                let wpath = lexical_path(path);
                match rgit_unpack::write_entry(&self.root, &wpath, &entry, data, self.s.symlinks) {
                    Ok(m) => meta = m,
                    Err(e) => {
                        let err = match &e {
                            rgit_unpack::CheckoutError::LeadingDirectory { error, .. }
                            | rgit_unpack::CheckoutError::CreateFile { error, .. }
                            | rgit_unpack::CheckoutError::UnlinkOld { error, .. }
                            | rgit_unpack::CheckoutError::CreateSymlink { error, .. } => {
                                error.clone()
                            }
                            other => other.to_string(),
                        };
                        return Err(Error::Error(msg::unable_to_write(
                            &lossy(path),
                            *mode,
                            &err,
                        )));
                    }
                }
            }
            if let (true, Some((base, ours, theirs))) = (to_index, &plan.conflict) {
                if let Some(index) = &mut self.index {
                    index.remove_path(path);
                }
                let ours = self.write_blob(ours)?;
                let theirs = self.write_blob(theirs)?;
                let stages = [
                    (Stage::BASE, *base),
                    (Stage::OURS, Some(ours)),
                    (Stage::THEIRS, Some(theirs)),
                ];
                for (stage, id) in stages {
                    let Some(id) = id else { continue };
                    let entry = Entry::new(path.clone(), stage, IndexMode(*mode), id);
                    let add = self.add_options();
                    if let Some(index) = &mut self.index {
                        if let Err(e) = index.add(entry, add) {
                            self.host.err(&format!("error: {e}"));
                            return Err(Error::Error(msg::unable_to_add(&lossy(path))));
                        }
                        self.index_changed = true;
                    }
                }
            } else if to_index {
                let id = self.write_blob(data)?;
                let mut entry = Entry::new(path.clone(), Stage::MERGED, IndexMode(*mode), id);
                if let (true, Some(m)) = (self.s.index, &meta) {
                    entry.stat = rgit_worktree::stat::stat_at(&self.root, path, m);
                }
                self.add_entry(entry)?;
            } else if self.s.ita && plan.created {
                let fresh = self
                    .index
                    .as_ref()
                    .is_some_and(|index| index.entries_for_path(path).is_empty());
                if fresh {
                    let id = rgit_hash::hash_object(self.hash(), "blob", b"")
                        .map_err(|e| Error::Fatal(e.to_string()))?;
                    let mut entry = Entry::new(path.clone(), Stage::MERGED, IndexMode(*mode), id);
                    entry.flags.intent_to_add = true;
                    self.add_entry(entry)?;
                }
            }
        }
        // Rejects and the final messages.
        let mut clean = true;
        for plan in plans {
            if let (Some(_), Some((path, _, _))) = (&plan.conflict, &plan.write) {
                self.err(&format!("U {}", lossy(path)));
                self.conflicted = true;
            }
        }
        for plan in plans {
            let p = &patches[plan.patch];
            let result = if plan.conflict.is_some() {
                FileResult::Conflicted
            } else if plan.merged {
                FileResult::Merged
            } else if plan.rejected.is_empty() {
                FileResult::Applied
            } else {
                FileResult::Rejected {
                    hunks: plan
                        .rejected
                        .iter()
                        .map(|&n| RejectedHunk {
                            number: n,
                            old_start: p.hunks[n - 1].old_start,
                            text: p.hunks[n - 1].raw.clone(),
                        })
                        .collect(),
                }
            };
            self.files.push(FileOutcome {
                old_path: p.old_name.clone().filter(|_| p.is_new != Some(true)),
                path: p.new_name.clone().filter(|_| p.is_delete != Some(true)),
                result,
            });
            let shown = self.display(p);
            if plan.rejected.is_empty() {
                if self.s.verbose {
                    self.err(&msg::applied_cleanly(&shown));
                }
                continue;
            }
            clean = false;
            if !self.s.quiet {
                self.err(&msg::applying_with_rejects(&shown, plan.rejected.len()));
            }
            let name = p
                .new_name
                .as_deref()
                .or(p.old_name.as_deref())
                .unwrap_or_default();
            let mut rej = msg::rej_header(&lossy(name)).into_bytes();
            for (k, h) in p.hunks.iter().enumerate() {
                if plan.rejected.contains(&(k + 1)) {
                    rej.extend_from_slice(&h.raw);
                    if !self.s.quiet {
                        self.err(&msg::hunk_rejected(k + 1));
                    }
                } else if !self.s.quiet {
                    self.err(&msg::hunk_applied(k + 1));
                }
            }
            if !self.s.write_rej {
                continue;
            }
            let mut rej_name = name.to_vec();
            rej_name.extend_from_slice(b".rej");
            let full = os_path(&self.root, &rej_name);
            let _ = std::fs::remove_file(&full);
            if let Err(e) = std::fs::write(&full, &rej) {
                self.err(&format!(
                    "error: {}",
                    msg::path_error(&lossy(&rej_name), &strerror(&e))
                ));
            }
        }
        Ok(clean)
    }

    /// The whitespace rule of `path`: `core.whitespace`, changed by the
    /// `whitespace` attribute.
    fn ws_rule_for(&self, path: &[u8]) -> rgit_diff::ws_rule::WsRule {
        use rgit_diff::ws_rule::{self, WsRule};
        let base = self.s.ws_rule;
        if self.repo().is_none() {
            return base;
        }
        match self.host.attr(path, b"whitespace") {
            rgit_attr::State::Set => WsRule {
                bits: ws_rule::ATTRIBUTE_SET_RULES,
                tab_width: base.tab_width,
            },
            rgit_attr::State::Unset => WsRule::none(base.tab_width),
            rgit_attr::State::Value(v) => {
                WsRule::parse(&String::from_utf8_lossy(&v)).unwrap_or(base)
            }
            rgit_attr::State::Unspecified => base,
        }
    }

    /// Reports one whitespace error (the first few in full).
    fn ws_report(&mut self, source: &str, line: usize, what: &str, text: &[u8]) {
        if self.s.ws_action == WsAction::ErrorAll || self.ws.shown < WS_SHOWN {
            self.ws.shown += 1;
            self.err(&format!("{source}:{line}: {what}.\n{}", lossy(text)));
        } else {
            self.ws.squelched += 1;
        }
    }

    /// Looks for whitespace errors in the added lines (fixing them with
    /// `--whitespace=fix`); returns how many lines have errors and how
    /// many added lines were fixed.
    fn whitespace_check(&mut self, patches: &mut [FilePatch], source: &str) -> (usize, usize) {
        use rgit_diff::ws_rule;
        let action = self.s.ws_action;
        if action == WsAction::NoWarn {
            return (0, 0);
        }
        let mut found = 0;
        let mut fixed = 0;
        // `--whitespace=fix` also fixes (and reports) context lines.
        let context = action == WsAction::Fix && !self.s.reverse;
        for p in patches.iter_mut() {
            let path = p
                .new_name
                .clone()
                .or_else(|| p.old_name.clone())
                .unwrap_or_default();
            let rule = self.ws_rule_for(&path);
            let errors = super::check_whitespace(p, &rule, action == WsAction::Fix, context);
            for e in errors {
                found += 1;
                if e.added {
                    fixed += 1;
                }
                let names = super::ws_error_names(e.errors);
                self.ws_report(source, e.line, &names, &e.text);
            }
        }
        // New blank lines at the end of a file, found when the patches
        // are applied: not when other errors already stop them.
        if !(action.is_fatal() && found > 0) && (self.s.apply || self.s.check) {
            for p in patches.iter_mut() {
                let path = p
                    .new_name
                    .clone()
                    .or_else(|| p.old_name.clone())
                    .unwrap_or_default();
                if !self.ws_rule_for(&path).has(ws_rule::BLANK_AT_EOF) {
                    continue;
                }
                let fix = action == WsAction::Fix;
                let unidiff_zero = self.s.match_opts.unidiff_zero;
                if let Some(line) = super::blank_at_eof(p, fix, unidiff_zero) {
                    found += 1;
                    self.ws_report(source, line, msg::WS_BLANK_AT_EOF, b"+");
                }
            }
        }
        self.ws.lines += found;
        (found, fixed)
    }

    /// Reports the summary of the whitespace errors; 128 when they are
    /// fatal.
    pub fn ws_summary(&self) -> i32 {
        let n = self.ws.lines;
        if self.ws.squelched > 0 {
            self.err(&format!(
                "warning: {}",
                msg::ws_squelched(self.ws.squelched)
            ));
        }
        if n == 0 {
            return 0;
        }
        match self.s.ws_action {
            WsAction::NoWarn => 0,
            WsAction::Warn => {
                self.err(&format!("warning: {}", msg::ws_lines_add(n)));
                0
            }
            // Nothing applied (`--check`, or errors only in context
            // lines): the errors are only reported.
            WsAction::Fix if self.ws.fixed == 0 => {
                self.err(&format!("warning: {}", msg::ws_lines_add(n)));
                0
            }
            WsAction::Fix => {
                self.err(&format!("warning: {}", msg::ws_lines_fixed(self.ws.fixed)));
                0
            }
            WsAction::Error | WsAction::ErrorAll => {
                self.err(&format!("error: {}", msg::ws_lines_add(n)));
                128
            }
        }
    }

    /// `--3way`: merge the change from the preimage blob named on the
    /// `index` line to the patched blob into `ours`. `None` (after a
    /// message) when that is not possible and the patch is applied
    /// directly; else the result and, with conflicts, the index stages.
    #[allow(clippy::type_complexity)]
    fn three_way(
        &self,
        p: &FilePatch,
        ours: &[u8],
        created: bool,
        add_add: Option<&[u8]>,
    ) -> Option<(Vec<u8>, Option<(Option<ObjectId>, Vec<u8>, Vec<u8>)>)> {
        let fallback = |lacks: bool| {
            if lacks {
                self.err(&format!("error: {}", msg::LACKS_BLOB));
            }
            self.err(msg::FALLING_BACK);
            None
        };
        let (base_id, base, ours) = if let Some(existing) = add_add {
            self.err(msg::PERFORMING_3WAY);
            // git records the empty base.
            if self.s.index || self.s.cached {
                let _ = self.write_blob(b"");
            }
            (None, Vec::new(), existing)
        } else {
            if created || p.is_delete == Some(true) {
                return fallback(false);
            }
            let repo = self.repo()?;
            let base_id = p
                .old_oid
                .as_deref()
                .and_then(|h| super::resolve_blob(repo.odb(), repo.hash, h));
            let Some(base_id) = base_id else {
                return fallback(true);
            };
            let Some(rgit_object::Object::Blob(base)) = repo.read_object(&base_id) else {
                return fallback(true);
            };
            (Some(base_id), base.data, ours)
        };
        let name = lossy(
            p.new_name
                .as_deref()
                .or(p.old_name.as_deref())
                .unwrap_or_default(),
        );
        if p.binary {
            // Binary files are not merged: the patch applies to the
            // preimage; it is taken when ours is that preimage or
            // already the result, else it conflicts (ours stays).
            let read = |id: &ObjectId| match self.repo().and_then(|r| r.read_object(id)) {
                Some(rgit_object::Object::Blob(b)) => Some(b.data),
                _ => None,
            };
            let Ok(theirs) = super::binary_result(self.hash(), p, &base, &name, read) else {
                return fallback(false);
            };
            if ours == base.as_slice() || ours == theirs.as_slice() {
                self.err(&msg::applied_3way_cleanly(&name));
                return Some((theirs, None));
            }
            self.err(&format!("warning: {}", msg::cannot_merge_binary(&name)));
            self.err(&msg::applied_3way_conflicts(&name));
            return Some((ours.to_vec(), Some((base_id, ours.to_vec(), theirs))));
        }
        let options = ThreeWayOptions {
            style: self.s.conflict_style,
            favor: self.s.favor,
        };
        match super::three_way(&base, ours, p, &self.s.match_opts, options) {
            ThreeWay::NotApplicable => fallback(false),
            ThreeWay::Clean(content) => {
                self.err(&msg::applied_3way_cleanly(&name));
                Some((content, None))
            }
            ThreeWay::Conflicted { content, theirs } => {
                self.err(&msg::applied_3way_conflicts(&name));
                Some((content, Some((base_id, ours.to_vec(), theirs))))
            }
        }
    }

    fn hash(&self) -> rgit_hash::HashKind {
        self.repo().map_or(rgit_hash::HashKind::Sha1, |r| r.hash)
    }

    fn add_options(&self) -> AddOptions {
        AddOptions {
            paths: self.s.paths,
            ..AddOptions::default()
        }
    }

    fn write_blob(&self, data: &[u8]) -> Result<ObjectId, Error> {
        let repo = self.repo().ok_or_else(|| Error::Fatal(String::new()))?;
        repo.odb()
            .write(ObjectKind::Blob, data)
            .map_err(|e| Error::Fatal(e.to_string()))
    }

    fn add_entry(&mut self, entry: Entry) -> Result<(), Error> {
        let add = self.add_options();
        let Some(index) = &mut self.index else {
            return Ok(());
        };
        index.remove_path(entry.path());
        let path = lossy(entry.path());
        if let Err(e) = index.add(entry, add) {
            self.host.err(&format!("error: {e}"));
            return Err(Error::Error(msg::unable_to_add(&path)));
        }
        self.index_changed = true;
        Ok(())
    }

    /// Whether `p` is used: inside the current directory (git patches)
    /// and selected by `--include`/`--exclude`.
    fn use_patch(&self, p: &FilePatch) -> bool {
        let name = p
            .new_name
            .as_deref()
            .or(p.old_name.as_deref())
            .unwrap_or_default();
        if !self.prefix.is_empty() && !name.starts_with(&self.prefix) {
            return false;
        }
        let mut has_include = false;
        for (include, pat) in &self.s.filters {
            has_include |= *include;
            if rgit_pathspec::wildmatch::wildmatch(
                pat.as_bytes(),
                name,
                rgit_pathspec::wildmatch::WildmatchFlags::NONE,
            ) {
                return *include;
            }
        }
        !has_include
    }

    /// Processes one input (`source` names it in messages): parses,
    /// filters, checks and (unless only checking or describing) writes
    /// it. Returns the exit code so far (0, or 1 with rejected hunks).
    ///
    /// # Errors
    /// An input that cannot be parsed or has no patches, a patch that
    /// does not apply ([`Error::Exit`] with [`Session::failures`]), a file
    /// or index entry that cannot be written.
    pub fn input(&mut self, data: &[u8], source: &str) -> Result<i32, Error> {
        self.failures.clear();
        let parsed = rgit_apply::parse(data, source, &mut self.parse_opts);
        for w in &parsed.warnings {
            self.err(&format!("warning: {w}"));
        }
        let all = parsed.patches.map_err(|e| Error::Input(e.0))?;
        if all.is_empty() && !self.s.allow_empty {
            return Err(Error::Input(msg::NO_VALID_PATCHES.into()));
        }
        let mut patches = Vec::new();
        for mut p in all {
            if !self.prefix.is_empty() && !p.is_git && !self.parse_opts.names_from_top {
                for name in [&mut p.old_name, &mut p.new_name].into_iter().flatten() {
                    let mut full = self.prefix.clone();
                    full.extend_from_slice(name);
                    *name = full;
                }
            }
            if !self.use_patch(&p) {
                if self.s.verbose {
                    let name = p
                        .new_name
                        .as_deref()
                        .or(p.old_name.as_deref())
                        .unwrap_or_default();
                    self.err(&msg::skipped(&lossy(name)));
                }
                continue;
            }
            if self.s.reverse {
                p.reverse();
            }
            if self.s.no_add {
                for h in &mut p.hunks {
                    h.lines.retain(|l| l.kind != LineKind::Add);
                    h.finish();
                }
                p.added = 0;
            }
            patches.push(p);
        }
        if self.s.reverse {
            patches.reverse();
        }
        let mut code = 0;
        let (ws_errors, ws_fixed) = self.whitespace_check(&mut patches, source);
        let ws_fatal =
            ws_errors > 0 && matches!(self.s.ws_action, WsAction::Error | WsAction::ErrorAll);
        if (self.s.check || self.s.apply) && !ws_fatal {
            let plans = self.check(&mut patches)?;
            if self.s.apply {
                if !self.write(&patches, &plans)? {
                    code = 1;
                }
                self.ws.fixed += ws_fixed;
            }
        }
        if let Some(file) = &self.s.fake_ancestor {
            self.fake_ancestor(&patches, file)?;
        }
        let stats = self.s.stat || self.s.numstat || self.s.summary;
        if ws_fatal && stats && !self.ws_summary_printed {
            // The fatal errors are summed up before any statistics.
            self.ws_summary_printed = true;
            let _ = self.ws_summary();
        }
        let mut out = Vec::new();
        if self.s.stat {
            self.write_stat(&mut out, &patches);
        }
        if self.s.numstat {
            self.write_numstat(&mut out, &patches);
        }
        if self.s.summary {
            write_summary(&mut out, &patches);
        }
        if !out.is_empty() {
            self.host.out(&out);
        }
        Ok(code)
    }

    fn write_stat(&self, out: &mut Vec<u8>, patches: &[FilePatch]) {
        let names: Vec<String> = patches
            .iter()
            .map(|p| {
                let n = p
                    .new_name
                    .as_deref()
                    .or(p.old_name.as_deref())
                    .unwrap_or_default();
                self.quote(n)
            })
            .collect();
        // The column fits the old names too.
        let max_len = patches
            .iter()
            .flat_map(|p| [&p.old_name, &p.new_name])
            .flatten()
            .map(|n| self.quote(n).chars().count())
            .max()
            .unwrap_or(0)
            .min(50);
        let max_change = patches
            .iter()
            .map(|p| p.added + p.deleted)
            .max()
            .unwrap_or(0);
        let width = if max_change + max_len > 70 {
            70 - max_len
        } else {
            max_change
        };
        let scale = |n: usize| {
            if max_change == 0 || width == max_change {
                n
            } else {
                (n * width + max_change / 2) / max_change
            }
        };
        let (mut ins, mut del) = (0, 0);
        for (p, name) in patches.iter().zip(&names) {
            let name = truncate_name(name, max_len);
            let pad = max_len.saturating_sub(name.chars().count());
            if p.binary {
                let _ = writeln!(out, " {name}{} |  Bin", " ".repeat(pad));
                continue;
            }
            ins += p.added;
            del += p.deleted;
            let _ = writeln!(
                out,
                " {name}{} |{:5} {}{}",
                " ".repeat(pad),
                p.added + p.deleted,
                "+".repeat(scale(p.added)),
                "-".repeat(scale(p.deleted))
            );
        }
        let _ = writeln!(
            out,
            "{}",
            crate::diff::messages::stat_summary(patches.len(), ins, del)
        );
    }

    fn write_numstat(&self, out: &mut Vec<u8>, patches: &[FilePatch]) {
        for p in patches {
            let n = p
                .new_name
                .as_deref()
                .or(p.old_name.as_deref())
                .unwrap_or_default();
            if p.binary {
                out.extend_from_slice(b"-\t-\t");
            } else {
                let _ = write!(out, "{}\t{}\t", p.added, p.deleted);
            }
            if self.s.nul {
                out.extend_from_slice(n);
                out.push(0);
            } else {
                out.extend_from_slice(self.quote(n).as_bytes());
                out.push(b'\n');
            }
        }
    }

    /// `--build-fake-ancestor=<file>`: an index with the preimages named by
    /// the patches' `index` lines.
    fn fake_ancestor(&self, patches: &[FilePatch], file: &str) -> Result<(), Error> {
        let Some(repo) = self.repo() else {
            return Ok(());
        };
        let mut out = Index::new(repo.hash);
        for p in patches {
            let Some(name) = &p.old_name else { continue };
            let shown = lossy(name);
            let lacking = || Error::Error(msg::sha1_lacking(&shown));
            let (id, mode) = match &p.old_oid {
                None => {
                    // A pure mode change: take the current index entry.
                    let e = self.index_entry(name).ok_or_else(lacking)?;
                    (e.id, e.mode)
                }
                Some(hex) => {
                    let ok = !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit());
                    let id = ok
                        .then(|| super::resolve_blob(repo.odb(), repo.hash, hex))
                        .flatten()
                        .ok_or_else(lacking)?;
                    (
                        id,
                        IndexMode(canonical_mode(p.old_mode.unwrap_or(0o100644))),
                    )
                }
            };
            let entry = Entry::new(name.clone(), Stage::MERGED, mode, id);
            out.add(
                entry,
                AddOptions {
                    paths: self.s.paths,
                    ok_to_replace: true,
                    ..Default::default()
                },
            )
            .map_err(|e| Error::Fatal(e.to_string()))?;
        }
        let path = repo.setup.original_cwd.join(file);
        std::fs::write(&path, out.to_bytes(&WriteOptions::default()))
            .map_err(|e| Error::Fatal(format!("{file}: {}", strerror(&e))))?;
        Ok(())
    }
}

fn write_summary(out: &mut Vec<u8>, patches: &[FilePatch]) {
    for p in patches {
        let old = p.old_name.as_deref().unwrap_or_default();
        let new = p.new_name.as_deref().unwrap_or_default();
        let mode_change = match (p.old_mode, p.new_mode) {
            (Some(a), Some(b)) if a != b => Some((a, b)),
            _ => None,
        };
        // Traditional patches know no modes.
        let mode = |m: Option<u32>| m.map(|m| format!("mode {m:06o} ")).unwrap_or_default();
        if p.is_new == Some(true) {
            let _ = writeln!(out, " create {}{}", mode(p.new_mode), lossy(new));
        } else if p.is_delete == Some(true) {
            let _ = writeln!(out, " delete {}{}", mode(p.old_mode), lossy(old));
        } else if p.is_rename || p.is_copy {
            let what = if p.is_copy { "copy" } else { "rename" };
            let _ = writeln!(
                out,
                " {what} {} ({}%)",
                pprint_rename(old, new),
                p.score.unwrap_or(0)
            );
            if let Some((a, b)) = mode_change {
                let _ = writeln!(out, " mode change {a:06o} => {b:06o}");
            }
        } else {
            if p.is_rewrite {
                let _ = writeln!(out, " rewrite {} ({}%)", lossy(new), p.score.unwrap_or(0));
            }
            if let Some((a, b)) = mode_change {
                let _ = writeln!(out, " mode change {a:06o} => {b:06o} {}", lossy(new));
            }
        }
    }
}

/// A stat name cut to `width` columns: `...` and the tail of the name
/// from a `/` on.
fn truncate_name(name: &str, width: usize) -> String {
    let chars: Vec<char> = name.chars().collect();
    if chars.len() <= width {
        return name.to_string();
    }
    let keep = width.saturating_sub(3);
    let mut tail = &chars[chars.len() - keep..];
    if let Some(p) = tail.iter().position(|&c| c == '/') {
        tail = &tail[p..];
    }
    let mut s = String::from("...");
    s.extend(tail.iter());
    s
}

/// `a/{b => c}/d` for a rename of `a/b/d` to `a/c/d`.
fn pprint_rename(old: &[u8], new: &[u8]) -> String {
    // Common directory prefix (up to and including a `/`).
    let mut pfx = 0;
    for (i, (a, b)) in old.iter().zip(new).enumerate() {
        if a != b {
            break;
        }
        if *a == b'/' {
            pfx = i + 1;
        }
    }
    // Common suffix starting at a `/`, not overlapping the prefix.
    let mut sfx = 0;
    let max = old.len().min(new.len()) - pfx;
    let mut k = 0;
    while k < max && old[old.len() - 1 - k] == new[new.len() - 1 - k] {
        if old[old.len() - 1 - k] == b'/' {
            sfx = k + 1;
        }
        k += 1;
    }
    let a = &old[pfx..old.len() - sfx];
    let b = &new[pfx..new.len() - sfx];
    if pfx == 0 && sfx == 0 {
        return format!("{} => {}", lossy(old), lossy(new));
    }
    format!(
        "{}{{{} => {}}}{}",
        lossy(&old[..pfx]),
        lossy(a),
        lossy(b),
        lossy(&old[old.len() - sfx..])
    )
}
