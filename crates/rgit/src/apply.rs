// SPDX-License-Identifier: MIT
//! Applying patches (`git apply`, #731): a unified diff or a git diff
//! (also binary patches, renames, copies and mode changes) applied to the
//! work tree, the index, or both.
//!
//! Parsing and hunk matching are `rgit-apply`; the three-way fallback,
//! binary results and whitespace checks are shared with the `rgit apply`
//! command through `rgit_porcelain::apply`. As git does, every patch of
//! the input is checked before anything is written: a patch that does not
//! apply leaves the repository unchanged (unless rejected hunks are
//! allowed with [`ApplyOptions::reject`]).

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;

use bstr::BString;
use rgit_apply::{FilePatch, HunkResult, ParseOptions};
use rgit_attr::Order;
use rgit_diff::ws_rule::{self, WsRule};
use rgit_hash::ObjectId;
use rgit_index::{Entry, Index, Mode, Stage};
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_porcelain::apply::{
    self as core, GITLINK, S_IFLNK, ThreeWay, ThreeWayOptions, canonical_mode,
};
use rgit_porcelain::messages::apply as msg;
use rgit_porcelain::worktree_content::Converter;
use rgit_worktree::stat::{Checker, Status};

use crate::{Diagnostic, Error, Level, Repository, Result};

/// Where a patch is applied ([`ApplyOptions::target`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum ApplyTarget {
    /// The work tree files (`git apply`).
    #[default]
    WorkTree,
    /// Only the index (`git apply --cached`); works in a bare repository.
    Index,
    /// The index and the work tree, which must match the index for the
    /// paths the patch touches (`git apply --index`).
    Both,
}

/// What to do about whitespace errors in added lines (`--whitespace`;
/// the errors are those of `core.whitespace` and the `whitespace`
/// attribute).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum WhitespaceAction {
    /// Do not look (`nowarn`).
    #[default]
    Ignore,
    /// Report them as warnings ([`Repository::take_diagnostics`]) and
    /// apply (`warn`).
    Warn,
    /// Fix the added lines and apply (`fix`).
    Fix,
    /// Refuse the patch ([`Error::Refused`]; `error-all`).
    Error,
}

/// How [`Repository::apply`] applies a patch.
///
/// ```
/// let options = rgit::ApplyOptions::new()
///     .target(rgit::ApplyTarget::Both)
///     .three_way(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct ApplyOptions {
    target: ApplyTarget,
    three_way: bool,
    reverse: bool,
    reject: bool,
    whitespace: WhitespaceAction,
    ignore_space_change: bool,
    context: Option<usize>,
    unidiff_zero: bool,
    recount: bool,
    strip: Option<usize>,
    directory: Option<BString>,
    allow_empty: bool,
}

impl ApplyOptions {
    /// Apply to the work tree; no fallback, no rejects.
    pub fn new() -> ApplyOptions {
        ApplyOptions::default()
    }

    /// Where to apply (default [`ApplyTarget::WorkTree`]).
    pub fn target(mut self, target: ApplyTarget) -> ApplyOptions {
        self.target = target;
        self
    }

    /// `--3way`: merge each file's change from the preimage blob named
    /// on its `index` line, as git does (a created or deleted file, or a
    /// missing blob, is applied directly); conflicts are left in the file
    /// and in index stages 1-3. Implies [`ApplyTarget::Both`] unless the
    /// target is [`ApplyTarget::Index`]. Cannot go with
    /// [`ApplyOptions::reject`].
    pub fn three_way(mut self, yes: bool) -> ApplyOptions {
        self.three_way = yes;
        self
    }

    /// `-R`: apply the patch in reverse.
    pub fn reverse(mut self, yes: bool) -> ApplyOptions {
        self.reverse = yes;
        self
    }

    /// `--reject`: apply the hunks that apply and report the others in
    /// the outcome ([`FileResult::Rejected`]) instead of refusing the
    /// whole patch. No `.rej` files are written.
    pub fn reject(mut self, yes: bool) -> ApplyOptions {
        self.reject = yes;
        self
    }

    /// What to do about whitespace errors (default: nothing).
    pub fn whitespace(mut self, action: WhitespaceAction) -> ApplyOptions {
        self.whitespace = action;
        self
    }

    /// `--ignore-space-change`: context lines match regardless of the
    /// amount of whitespace.
    pub fn ignore_space_change(mut self, yes: bool) -> ApplyOptions {
        self.ignore_space_change = yes;
        self
    }

    /// `-C<n>`: at least `n` lines of context must match.
    pub fn context(mut self, n: usize) -> ApplyOptions {
        self.context = Some(n);
        self
    }

    /// `--unidiff-zero`: hunks without context are fine.
    pub fn unidiff_zero(mut self, yes: bool) -> ApplyOptions {
        self.unidiff_zero = yes;
        self
    }

    /// `--recount`: ignore the line counts of the hunk headers.
    pub fn recount(mut self, yes: bool) -> ApplyOptions {
        self.recount = yes;
        self
    }

    /// `-p<n>`: leading components removed from traditional patch names
    /// (default 1).
    pub fn strip(mut self, n: usize) -> ApplyOptions {
        self.strip = Some(n);
        self
    }

    /// `--directory=<root>`: prepended to every path of the patch.
    pub fn directory(mut self, root: impl AsRef<[u8]>) -> ApplyOptions {
        self.directory = Some(root.as_ref().into());
        self
    }

    /// `--allow-empty`: an input without patches is not an error.
    pub fn allow_empty(mut self, yes: bool) -> ApplyOptions {
        self.allow_empty = yes;
        self
    }
}

/// One hunk [`ApplyOptions::reject`] left out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedHunk {
    /// Its number in the file's patch, from 1.
    pub number: usize,
    /// Where the patch expected it (`@@ -<line>`).
    pub old_start: usize,
    /// The hunk as it appeared in the patch (what git writes to the
    /// `.rej` file).
    pub text: BString,
}

/// What happened to one file of a patch.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum FileResult {
    /// Applied as it is.
    Applied,
    /// Merged by [`ApplyOptions::three_way`] without conflicts.
    Merged,
    /// Merged by [`ApplyOptions::three_way`] with conflicts: the file has
    /// conflict markers, the index stages 1-3.
    Conflicted,
    /// Applied without the hunks listed ([`ApplyOptions::reject`]).
    Rejected {
        /// The hunks left out.
        hunks: Vec<RejectedHunk>,
    },
}

/// One file of an applied patch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedFile {
    /// The path before the patch; `None` for a created file.
    pub old_path: Option<BString>,
    /// The path after the patch; `None` for a deleted file.
    pub path: Option<BString>,
    /// What happened.
    pub result: FileResult,
}

/// The outcome of [`Repository::apply`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ApplyOutcome {
    /// The files of the patch, in patch order.
    pub files: Vec<AppliedFile>,
    /// Added lines with whitespace errors ([`ApplyOptions::whitespace`]).
    pub whitespace_errors: usize,
    /// Added lines fixed by [`WhitespaceAction::Fix`].
    pub whitespace_fixed: usize,
}

impl ApplyOutcome {
    /// Whether every file applied without conflicts and rejected hunks.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.files
            .iter()
            .all(|f| matches!(f.result, FileResult::Applied | FileResult::Merged))
    }
}

/// Where a path stands after earlier patches of the same input.
#[derive(Clone)]
enum Slot {
    /// `link`: the patch itself made the path a symbolic link.
    Written {
        data: Vec<u8>,
        mode: u32,
        link: bool,
    },
    Removed,
}

/// The planned result of one patch.
struct Plan {
    remove: Option<Vec<u8>>,
    write: Option<(Vec<u8>, Vec<u8>, u32)>,
    /// Base id and the contents of ours and theirs (index stages 1-3).
    conflict: Option<(Option<ObjectId>, Vec<u8>, Vec<u8>)>,
    result: FileResult,
}

type Conv = Converter<Arc<ObjectDatabase>, Rc<Index>>;

/// The state of one [`Repository::apply`] call.
struct Applier<'r> {
    repo: &'r Repository,
    top: Option<PathBuf>,
    index: Index,
    checker: Option<Checker>,
    conv: Conv,
    worktree: bool,
    to_index: bool,
    /// `--index`: the work tree must match the index.
    both: bool,
    file_mode: bool,
    ws_rule: WsRule,
    matching: rgit_apply::ApplyOptions,
    options: &'r ApplyOptions,
    three: ThreeWayOptions,
    /// The check failures: path and git's message.
    failures: Vec<(BString, String)>,
    notes: Vec<Diagnostic>,
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[cfg(unix)]
fn os_path(top: &Path, rel: &[u8]) -> PathBuf {
    use std::os::unix::ffi::OsStrExt;
    top.join(std::ffi::OsStr::from_bytes(rel))
}

#[cfg(not(unix))]
fn os_path(top: &Path, rel: &[u8]) -> PathBuf {
    top.join(String::from_utf8_lossy(rel).as_ref())
}

impl Applier<'_> {
    fn note(&mut self, level: Level, text: impl Into<String>) {
        self.notes.push(Diagnostic {
            level,
            text: text.into(),
        });
    }

    fn index_entry(&self, path: &[u8]) -> Option<&Entry> {
        self.index.get(path, Stage::MERGED)
    }

    fn read_blob(&self, id: &ObjectId) -> Result<Vec<u8>> {
        self.repo.read_kind(id, ObjectKind::Blob)
    }

    /// `lstat` of a work tree path; `None` when missing or beyond a
    /// symbolic link.
    fn lstat(&self, path: &[u8]) -> Option<std::fs::Metadata> {
        self.checker.as_ref()?.lstat(path).ok().flatten()
    }

    /// The whitespace rule of `path`: `core.whitespace`, changed by the
    /// `whitespace` attribute.
    fn ws_rule_for(&self, path: &[u8]) -> WsRule {
        let base = self.ws_rule;
        match self.conv.attr(path, b"whitespace") {
            rgit_attr::State::Set => WsRule {
                bits: ws_rule::ATTRIBUTE_SET_RULES,
                tab_width: base.tab_width,
            },
            rgit_attr::State::Unset => WsRule::none(base.tab_width),
            rgit_attr::State::Value(v) => WsRule::parse(&lossy(&v)).unwrap_or(base),
            rgit_attr::State::Unspecified => base,
        }
    }

    /// The content and mode of a work tree file in its blob form; `None`
    /// when missing (or a directory).
    fn read_worktree(&self, path: &[u8]) -> Result<Option<(Vec<u8>, u32)>> {
        let (Some(top), Some(meta)) = (&self.top, self.lstat(path)) else {
            return Ok(None);
        };
        if meta.is_dir() {
            return Ok(None);
        }
        let full = os_path(top, path);
        if meta.file_type().is_symlink() {
            let t = std::fs::read_link(&full).map_err(|e| Error::io(&full, e))?;
            return Ok(Some((t.as_os_str().as_encoded_bytes().to_vec(), S_IFLNK)));
        }
        let data = std::fs::read(&full).map_err(|e| Error::io(&full, e))?;
        let data = self
            .conv
            .to_git(path, data, rgit_convert::Options::QUIET)
            .map_err(|e| crate::worktree_content::conversion_error(path, e, Vec::new()))?;
        let mode = if self.file_mode {
            executable(&meta)
        } else {
            match self.index_entry(path) {
                Some(e) if e.mode.is_file() => e.mode.0,
                _ => 0o100644,
            }
        };
        Ok(Some((data, mode)))
    }

    /// The content of `path` before the patch; `Ok(Err(message))` for a
    /// check failure.
    #[allow(clippy::type_complexity)]
    fn original(&self, path: &[u8]) -> Result<std::result::Result<Option<(Vec<u8>, u32)>, String>> {
        let shown = lossy(path);
        if let Some(e) = self.index_entry(path).filter(|e| e.mode.is_gitlink()) {
            return Ok(Ok(Some((core::gitlink_text(&e.id), GITLINK))));
        }
        if !self.to_index {
            return self.read_worktree(path).map(Ok);
        }
        let Some(entry) = self.index_entry(path) else {
            return Ok(Ok(None));
        };
        if self.both {
            let same = match (self.lstat(path), &self.checker) {
                (None, _) => !entry.flags.intent_to_add,
                (Some(m), Some(c)) if !entry.flags.intent_to_add => {
                    matches!(c.check_with(entry, &m), Ok(Status::Unchanged))
                }
                _ => false,
            };
            if !same {
                return Ok(Err(msg::does_not_match_index(&shown)));
            }
        }
        let (id, mode) = (entry.id, entry.mode.0);
        Ok(Ok(Some((self.read_blob(&id)?, mode))))
    }

    /// Whether a leading directory of `path` is (or becomes) a symbolic
    /// link.
    fn beyond_symlink(&self, path: &[u8], table: Option<&HashMap<Vec<u8>, Slot>>) -> bool {
        for (i, _) in path.iter().enumerate().filter(|(_, b)| **b == b'/') {
            let lead = &path[..i];
            match table.and_then(|t| t.get(lead)) {
                Some(Slot::Written { link: true, .. }) => return true,
                Some(_) => continue,
                None => {}
            }
            if let (true, Some(top)) = (self.worktree, &self.top) {
                let full = os_path(top, lead);
                if std::fs::symlink_metadata(full).is_ok_and(|m| m.file_type().is_symlink()) {
                    return true;
                }
            }
            if self.to_index && self.index_entry(lead).is_some_and(|e| e.mode.is_symlink()) {
                return true;
            }
        }
        false
    }

    /// Checks all patches and computes their results; check failures are
    /// collected in `failures`.
    fn check(&mut self, patches: &mut [FilePatch]) -> Result<Vec<Plan>> {
        let mut going: HashSet<Vec<u8>> = HashSet::new();
        for p in patches.iter() {
            if p.is_delete == Some(true) || p.is_rename {
                if let Some(o) = &p.old_name {
                    going.insert(o.clone());
                }
            }
        }
        for p in patches.iter() {
            if let Some(m) = &p.garbage {
                return Err(Error::InvalidArgument {
                    argument: "patch".into(),
                    message: m.clone(),
                });
            }
            for name in [&p.old_name, &p.new_name].into_iter().flatten() {
                if !name.is_empty()
                    && !rgit_index::verify_path(name, &rgit_index::PathOptions::DEFAULT)
                {
                    return Err(Error::InvalidArgument {
                        argument: lossy(name),
                        message: msg::invalid_path(&lossy(name)),
                    });
                }
            }
        }
        let mut table: HashMap<Vec<u8>, Slot> = HashMap::new();
        let mut plans = Vec::with_capacity(patches.len());
        for p in patches.iter_mut() {
            if let Some(plan) = self.check_one(p, &mut table, &going)? {
                plans.push(plan);
            }
        }
        Ok(plans)
    }

    fn fail(&mut self, path: &[u8], message: String) -> Result<Option<Plan>> {
        self.failures.push((path.into(), message));
        Ok(None)
    }

    #[allow(clippy::too_many_lines)]
    fn check_one(
        &mut self,
        p: &mut FilePatch,
        table: &mut HashMap<Vec<u8>, Slot>,
        going: &HashSet<Vec<u8>>,
    ) -> Result<Option<Plan>> {
        let removed = |path: &[u8], table: &HashMap<Vec<u8>, Slot>| {
            matches!(table.get(path), Some(Slot::Removed)) || going.contains(path)
        };
        let shown_path = p
            .new_name
            .clone()
            .or_else(|| p.old_name.clone())
            .unwrap_or_default();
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
                Some(Slot::Removed) => return self.fail(&path, msg::renamed_or_deleted(&shown)),
                Some(Slot::Written { data, mode, .. }) => old = Some((data, mode)),
                None => {
                    if self.beyond_symlink(&path, None) {
                        return self.fail(&path, msg::beyond_symlink(&shown));
                    }
                    match self.original(&path)? {
                        Err(m) => return self.fail(&path, m),
                        Ok(Some(o)) => old = Some(o),
                        Ok(None) if p.is_new.is_none() => p.is_new = Some(true),
                        Ok(None) => {
                            let m = if self.to_index {
                                msg::not_in_index(&shown)
                            } else {
                                msg::path_error(&shown, "No such file or directory")
                            };
                            return self.fail(&path, m);
                        }
                    }
                }
            }
            if p.is_new.is_none() {
                p.is_new = Some(false);
            }
        }
        let created = p.is_new == Some(true);
        if created {
            let path = p.new_name.clone().unwrap_or_default();
            let shown = lossy(&path);
            let gone = removed(&path, table);
            if self.to_index && !gone {
                if let Some(e) = self.index_entry(&path) {
                    let m = if e.flags.intent_to_add && !self.both {
                        None
                    } else if e.flags.intent_to_add {
                        Some(msg::does_not_match_index(&shown))
                    } else {
                        Some(msg::exists_in_index(&shown))
                    };
                    if let Some(m) = m {
                        return self.fail(&path, m);
                    }
                }
            }
            if self.worktree && !gone {
                let exists = matches!(table.get(&path), Some(Slot::Written { .. }))
                    || self.lstat(&path).is_some_and(|m| !m.is_dir());
                if exists {
                    return self.fail(&path, msg::exists_in_worktree(&shown));
                }
            }
        }
        // Modes.
        let old_mode = old.as_ref().map(|o| o.1);
        if let (Some(actual), Some(expected)) = (old_mode, p.old_mode) {
            let expected = canonical_mode(expected);
            let both_files = |m: u32| m & 0o170000 == 0o100000;
            let unknown_bit =
                !self.file_mode && !self.both && both_files(actual) && both_files(expected);
            if actual != expected && !unknown_bit {
                let name = lossy(p.old_name.as_deref().unwrap_or_default());
                self.note(Level::Warning, msg::wrong_mode(&name, actual, expected));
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
        let name = lossy(
            p.old_name
                .as_deref()
                .or(p.new_name.as_deref())
                .unwrap_or_default(),
        );
        let mut conflict = None;
        let mut result = FileResult::Applied;
        let content = if p.binary {
            let read = |id: &ObjectId| self.read_blob(id).ok();
            match core::binary_result(self.repo.object_format(), p, &image, &name, read) {
                Ok(c) => c,
                Err(m) => {
                    self.note(Level::Error, m);
                    return self.fail(&shown_path, msg::does_not_apply(&name));
                }
            }
        } else if let Some(merged) = self.three_way(p, &image, created)? {
            // As git: with `--3way` the merge comes first, the direct
            // application only when it cannot be used.
            match merged {
                ThreeWay::Clean(c) => {
                    result = FileResult::Merged;
                    c
                }
                ThreeWay::Conflicted { content, theirs } => {
                    result = FileResult::Conflicted;
                    conflict = Some((self.base_id(p), image.clone(), theirs));
                    content
                }
                ThreeWay::NotApplicable => unreachable!("filtered by three_way"),
            }
        } else {
            let rule = self.ws_rule_for(&shown_path);
            let fixer = |t: &[u8]| ws_rule::fix_line(t, &rule);
            let fix: Option<rgit_apply::Fixer> =
                (self.options.whitespace == WhitespaceAction::Fix).then_some(&fixer);
            let applied = rgit_apply::apply_hunks_fixing(&image, &p.hunks, &self.matching, fix);
            let failed: Vec<usize> = applied
                .hunks
                .iter()
                .enumerate()
                .filter(|(_, r)| matches!(r, HunkResult::Failed { .. }))
                .map(|(k, _)| k)
                .collect();
            if failed.is_empty() {
                applied.content
            } else if self.options.reject {
                let hunks = failed
                    .iter()
                    .map(|&k| RejectedHunk {
                        number: k + 1,
                        old_start: p.hunks[k].old_start,
                        text: p.hunks[k].raw.clone().into(),
                    })
                    .collect();
                result = FileResult::Rejected { hunks };
                applied.content
            } else {
                let first = failed[0];
                self.note(
                    Level::Error,
                    msg::patch_failed(&name, p.hunks[first].old_start),
                );
                return self.fail(&shown_path, msg::does_not_apply(&name));
            }
        };
        let rejected = matches!(result, FileResult::Rejected { .. });
        if p.is_delete == Some(true) && !content.is_empty() && !rejected {
            return self.fail(&shown_path, msg::REMOVAL_LEAVES_CONTENTS.to_owned());
        }
        if let Some(n) = &p.new_name {
            if p.is_delete != Some(true) && self.beyond_symlink(n, Some(table)) {
                let n = n.clone();
                return self.fail(&n, msg::beyond_symlink(&lossy(&n)));
            }
        }
        let mut plan = Plan {
            remove: None,
            write: None,
            conflict,
            result,
        };
        if p.is_delete == Some(true) {
            let o = p.old_name.clone().unwrap_or_default();
            table.insert(o.clone(), Slot::Removed);
            plan.remove = Some(o);
        } else {
            let n = p.new_name.clone().unwrap_or_default();
            if p.is_rename {
                if let Some(o) = p.old_name.as_ref().filter(|o| **o != n) {
                    table.insert(o.clone(), Slot::Removed);
                    plan.remove = Some(o.clone());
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
        Ok(Some(plan))
    }

    fn base_id(&self, p: &FilePatch) -> Option<ObjectId> {
        let hex = p.old_oid.as_deref()?;
        core::resolve_blob(&self.repo.odb, self.repo.object_format(), hex)
    }

    /// The three-way merge of `--3way`; `None` when it is off or cannot
    /// be used (then the patch is applied directly).
    fn three_way(&mut self, p: &FilePatch, ours: &[u8], created: bool) -> Result<Option<ThreeWay>> {
        if !self.options.three_way || created || p.is_delete == Some(true) {
            return Ok(None);
        }
        let Some(base_id) = self.base_id(p) else {
            self.note(Level::Error, msg::LACKS_BLOB);
            return Ok(None);
        };
        let base = self.read_blob(&base_id)?;
        Ok(
            match core::three_way(&base, ours, p, &self.matching, self.three) {
                ThreeWay::NotApplicable => None,
                merged => Some(merged),
            },
        )
    }

    fn write_blob(&self, data: &[u8]) -> Result<ObjectId> {
        self.repo
            .odb
            .write(ObjectKind::Blob, data)
            .map_err(|e| Error::Io {
                path: self.repo.git_dir().join("objects"),
                source: std::io::Error::other(e.to_string()),
            })
    }

    fn add_entry(&mut self, entry: Entry) -> Result<()> {
        let path = lossy(entry.path());
        self.index.remove_path(entry.path());
        self.index
            .add(entry, rgit_index::AddOptions::default())
            .map_err(|e| Error::Refused {
                message: msg::unable_to_add(&path),
                diagnostics: vec![Diagnostic {
                    level: Level::Error,
                    text: e.to_string(),
                }],
            })
    }

    /// Writes the checked results.
    fn write(&mut self, plans: &[Plan]) -> Result<()> {
        let symlinks = self
            .repo
            .config
            .bool("core.symlinks")
            .ok()
            .flatten()
            .unwrap_or(true);
        for plan in plans {
            let Some(path) = &plan.remove else { continue };
            if let (true, Some(top)) = (self.worktree, &self.top) {
                let full = os_path(top, path);
                let dir = std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir());
                let sink = self.repo.credential_sink();
                match rgit_unpack::remove_entry(top, path, dir, &sink) {
                    Ok(()) => rgit_unpack::remove_empty_parents(top, path),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
                    Err(e) => return Err(Error::io(full, e)),
                }
            }
            if self.to_index {
                self.index.remove_path(path);
            }
        }
        let hash = self.repo.object_format();
        for plan in plans {
            let Some((path, data, mode)) = &plan.write else {
                continue;
            };
            if *mode == GITLINK {
                if let (true, Some(top)) = (self.worktree, &self.top) {
                    let full = os_path(top, path);
                    std::fs::create_dir_all(&full).map_err(|e| Error::io(full, e))?;
                }
                if self.to_index {
                    let Some(id) = core::gitlink_id(hash, data) else {
                        return Err(Error::InvalidArgument {
                            argument: lossy(path),
                            message: msg::bad_gitlink(&lossy(path)),
                        });
                    };
                    self.add_entry(Entry::new(path.clone(), Stage::MERGED, Mode(GITLINK), id))?;
                }
                continue;
            }
            let id = rgit_hash::hash_object(hash, "blob", data).unwrap_or_else(|_| hash.null());
            let mut meta = None;
            if let (true, Some(top)) = (self.worktree, self.top.clone()) {
                let lead_link = path.iter().enumerate().any(|(i, &b)| {
                    b == b'/'
                        && std::fs::symlink_metadata(os_path(&top, &path[..i]))
                            .is_ok_and(|m| m.file_type().is_symlink())
                });
                if lead_link {
                    return Err(refused(msg::beyond_symlink(&lossy(path))));
                }
                let full = os_path(&top, path);
                if std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) {
                    std::fs::remove_dir(&full).map_err(|e| Error::io(&full, e))?;
                }
                let entry = Entry::new(path.clone(), Stage::MERGED, Mode(*mode), id);
                let converted;
                let data = if entry.mode.is_file() {
                    converted = self
                        .conv
                        .to_worktree(path, data.clone(), Some(&id))
                        .map_err(|e| {
                            crate::worktree_content::conversion_error(path, e, Vec::new())
                        })?;
                    &converted
                } else {
                    data
                };
                meta = rgit_unpack::write_entry(&top, path, &entry, data, symlinks)
                    .map_err(|e| refused(e.to_string()))?;
            }
            if let (true, Some((base, ours, theirs))) = (self.to_index, &plan.conflict) {
                self.index.remove_path(path);
                let ours = self.write_blob(ours)?;
                let theirs = self.write_blob(theirs)?;
                for (stage, id) in [
                    (Stage::BASE, *base),
                    (Stage::OURS, Some(ours)),
                    (Stage::THEIRS, Some(theirs)),
                ] {
                    let Some(id) = id else { continue };
                    let entry = Entry::new(path.clone(), stage, Mode(*mode), id);
                    self.index
                        .add(entry, rgit_index::AddOptions::default())
                        .map_err(|e| refused(e.to_string()))?;
                }
            } else if self.to_index {
                let id = self.write_blob(data)?;
                let mut entry = Entry::new(path.clone(), Stage::MERGED, Mode(*mode), id);
                if let (true, Some(m), Some(top)) = (self.both, &meta, &self.top) {
                    entry.stat = rgit_worktree::stat::stat_at(top, path, m);
                }
                self.add_entry(entry)?;
            }
        }
        Ok(())
    }
}

#[cfg(unix)]
fn executable(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    if meta.permissions().mode() & 0o100 != 0 {
        0o100755
    } else {
        0o100644
    }
}

#[cfg(not(unix))]
fn executable(_: &std::fs::Metadata) -> u32 {
    0o100644
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused {
        message: message.into(),
        diagnostics: Vec::new(),
    }
}

impl Repository {
    /// Applies `patch` (the output of `git diff`, `git format-patch` or
    /// `diff -u`) as `git apply` does: to the work tree, the index or
    /// both ([`ApplyOptions::target`]). Every file of the patch is
    /// checked first; when one does not apply nothing is written, unless
    /// [`ApplyOptions::three_way`] merges it or [`ApplyOptions::reject`]
    /// leaves its failing hunks out. Warnings (a mode that differs from
    /// the patch, whitespace errors with [`WhitespaceAction::Warn`]) go to
    /// [`Repository::take_diagnostics`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let patch = std::fs::read("fix.patch").unwrap();
    /// let outcome = repo.apply(&patch, &rgit::ApplyOptions::new().three_way(true))?;
    /// for file in &outcome.files {
    ///     println!("{:?}: {:?}", file.path, file.result);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] for a patch that cannot be parsed (or
    /// has no files, without [`ApplyOptions::allow_empty`]) or names an
    /// invalid path; [`Error::Conflict`] when a file does not apply (the
    /// failing paths, git's messages as diagnostics); [`Error::Refused`]
    /// for whitespace errors with [`WhitespaceAction::Error`] or a file that
    /// cannot be written; [`Error::Locked`] when another writer holds
    /// the index; [`Error::Conversion`] for a failing filter driver.
    pub fn apply(&self, patch: &[u8], options: &ApplyOptions) -> Result<ApplyOutcome> {
        if options.three_way && options.reject {
            return Err(Error::InvalidArgument {
                argument: "reject".into(),
                message: msg::REJECT_AND_3WAY.into(),
            });
        }
        let target = match options.target {
            ApplyTarget::WorkTree if options.three_way => ApplyTarget::Both,
            t => t,
        };
        let worktree = target != ApplyTarget::Index;
        let to_index = target != ApplyTarget::WorkTree;
        let top = if worktree {
            Some(self.require_work_dir()?.to_path_buf())
        } else {
            self.work_dir().map(Path::to_path_buf)
        };

        let mut parse = ParseOptions {
            recount: options.recount,
            ..ParseOptions::default()
        };
        if let Some(n) = options.strip {
            parse.p_value = n;
            parse.p_explicit = true;
        }
        if let Some(d) = &options.directory {
            let mut root: Vec<u8> = d
                .split(|&b| b == b'/')
                .filter(|c| !c.is_empty() && *c != b".")
                .collect::<Vec<_>>()
                .join(&b'/');
            if !root.is_empty() {
                root.push(b'/');
            }
            parse.root = root;
        }
        let parsed = rgit_apply::parse(patch, "<stdin>", &mut parse);
        self.push_diagnostics(parsed.warnings.into_iter().map(Diagnostic::warning));
        let mut patches = parsed.patches.map_err(|e| Error::InvalidArgument {
            argument: "patch".into(),
            message: e.0,
        })?;
        if patches.is_empty() {
            if options.allow_empty {
                return Ok(ApplyOutcome::default());
            }
            return Err(Error::InvalidArgument {
                argument: "patch".into(),
                message: msg::NO_VALID_PATCHES.into(),
            });
        }
        if options.reverse {
            for p in &mut patches {
                p.reverse();
            }
            patches.reverse();
        }

        let (index, lock, mtime) = if to_index {
            let (i, l, m) = self.read_index_locked()?;
            (i, Some(l), m)
        } else {
            let path = self.index_file();
            let mtime = rgit_worktree::stat::index_mtime(&path).ok().flatten();
            (self.read_index()?, None, mtime)
        };
        let conv = Conv::new(
            &self.config,
            &self.attribute_options(),
            self.work_dir().map(Path::to_path_buf),
            self.git_dir(),
            Arc::clone(&self.odb),
            None,
            Order::WorkTreeFirst,
        )
        .map_err(Error::config)?
        .attributes_from_index(&index);
        let checker = top.as_ref().map(|t| {
            Checker::new(
                t,
                self.object_format(),
                crate::status::stat_options(self),
                mtime,
            )
        });
        let ws_rule = match self.config.string("core.whitespace") {
            Ok(Some(v)) => WsRule::parse(&lossy(v.as_ref())).unwrap_or_default(),
            _ => WsRule::default(),
        };
        let style = rgit_porcelain::merge::conflict_style(&self.config).unwrap_or_default();
        let mut a = Applier {
            repo: self,
            top,
            index,
            checker,
            conv,
            worktree,
            to_index,
            both: target == ApplyTarget::Both,
            file_mode: self
                .config
                .bool("core.filemode")
                .ok()
                .flatten()
                .unwrap_or(true),
            ws_rule,
            matching: rgit_apply::ApplyOptions {
                min_context: options.context.unwrap_or(usize::MAX),
                unidiff_zero: options.unidiff_zero,
                allow_overlap: false,
                ignore_whitespace: options.ignore_space_change,
            },
            options,
            three: ThreeWayOptions {
                style,
                favor: rgit_diff::merge::Favor::None,
            },
            failures: Vec::new(),
            notes: Vec::new(),
        };

        let mut outcome = ApplyOutcome::default();
        if options.whitespace != WhitespaceAction::Ignore {
            let fix = options.whitespace == WhitespaceAction::Fix;
            let context = fix && !options.reverse;
            let mut reports = Vec::new();
            for p in &mut patches {
                let path = p
                    .new_name
                    .clone()
                    .or_else(|| p.old_name.clone())
                    .unwrap_or_default();
                let rule = a.ws_rule_for(&path);
                for e in core::check_whitespace(p, &rule, fix, context) {
                    outcome.whitespace_errors += 1;
                    outcome.whitespace_fixed += usize::from(fix && e.added);
                    let names = core::ws_error_names(e.errors);
                    reports.push(format!("<stdin>:{}: {names}.\n{}", e.line, lossy(&e.text)));
                }
            }
            let fatal = options.whitespace == WhitespaceAction::Error;
            if !(fatal && outcome.whitespace_errors > 0) {
                for p in &mut patches {
                    let path = p
                        .new_name
                        .clone()
                        .or_else(|| p.old_name.clone())
                        .unwrap_or_default();
                    if !a.ws_rule_for(&path).has(ws_rule::BLANK_AT_EOF) {
                        continue;
                    }
                    if let Some(line) = core::blank_at_eof(p, fix, options.unidiff_zero) {
                        outcome.whitespace_errors += 1;
                        reports.push(format!("<stdin>:{line}: {}.\n+", msg::WS_BLANK_AT_EOF));
                    }
                }
            }
            let n = outcome.whitespace_errors;
            if fatal && n > 0 {
                return Err(Error::Refused {
                    message: msg::ws_lines_add(n),
                    diagnostics: reports
                        .into_iter()
                        .map(|text| Diagnostic {
                            level: Level::Error,
                            text,
                        })
                        .collect(),
                });
            }
            if !fix && n > 0 {
                reports.push(msg::ws_lines_add(n));
            } else if fix && outcome.whitespace_fixed > 0 {
                reports.push(msg::ws_lines_fixed(outcome.whitespace_fixed));
            }
            a.notes.extend(reports.into_iter().map(Diagnostic::warning));
        }

        let plans = a.check(&mut patches)?;
        if !a.failures.is_empty() {
            let mut diagnostics = std::mem::take(&mut a.notes);
            let mut paths = Vec::new();
            let mut message = String::new();
            for (path, m) in std::mem::take(&mut a.failures) {
                if !message.is_empty() {
                    diagnostics.push(Diagnostic {
                        level: Level::Error,
                        text: std::mem::take(&mut message),
                    });
                }
                message = m;
                paths.push(path);
            }
            a.conv.finish();
            return Err(Error::Conflict {
                message,
                paths,
                diagnostics,
            });
        }
        a.write(&plans)?;
        a.conv.finish();
        let mut notes = std::mem::take(&mut a.notes);
        notes.extend(
            a.conv
                .take_diagnostics()
                .into_iter()
                .map(crate::worktree_content::diagnostic),
        );
        self.push_diagnostics(notes);
        if let Some(lock) = lock {
            let mut index = a.index;
            self.write_locked_index(&mut index, mtime, lock)?;
        }
        outcome.files = plans
            .into_iter()
            .zip(patches)
            .map(|(plan, p)| AppliedFile {
                old_path: p
                    .old_name
                    .filter(|_| p.is_new != Some(true))
                    .map(Into::into),
                path: p
                    .new_name
                    .filter(|_| p.is_delete != Some(true))
                    .map(Into::into),
                result: plan.result,
            })
            .collect();
        Ok(outcome)
    }
}
