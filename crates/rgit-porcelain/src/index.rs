// SPDX-License-Identifier: MIT
//! The index as the commands that edit it use it (ADR 0005, step 7, #729):
//! how the index file is written ([`write_options`]) and how its entries
//! are made to match a tree ([`reset_entries`], the core of `git reset`
//! and `git restore --staged`).
//!
//! Nothing here prints: warnings come back as [`Diagnostic`]s, failures as
//! [`Error`]s with git's text.

use rgit_config::{BoolOrInt, ConfigSet, Environment};
use rgit_hash::{HashKind, ObjectId};
use rgit_index::{
    AddError, AddOptions, Entry, Index, Mode, OffsetTable, PathOptions, SplitMode, SplitOptions,
    Stage, WriteOptions,
};
use rgit_object::{ObjectKind, Tree};
use rgit_odb::ObjectDatabase;

use crate::error::{Diagnostic, Error, Result};
use crate::messages as msg;

/// The version git uses without configuration: 2, or 3 when an entry
/// needs extended flags.
const DEFAULT_VERSION: u32 = 3;

fn config_err(e: rgit_config::ValueError) -> Error {
    Error::fatal(e.to_string())
}

fn bool_config(config: &ConfigSet, key: &str) -> Result<Option<bool>> {
    config.bool(key).map_err(config_err)
}

/// `index.threads`: `None` when unset, `Some(0)` for "one per CPU"
/// (`true` or 0), `Some(1)` for no threads (`false` or 1).
///
/// # Errors
/// A value that is neither a boolean nor a number.
pub fn threads(config: &ConfigSet) -> Result<Option<usize>> {
    let Some(entry) = config.get("index.threads") else {
        return Ok(None);
    };
    Ok(Some(match entry.bool_or_int().map_err(config_err)? {
        BoolOrInt::Bool(true) => 0,
        BoolOrInt::Bool(false) => 1,
        BoolOrInt::Int(n) => usize::try_from(n).unwrap_or(1),
    }))
}

/// The version of a new index: `GIT_INDEX_VERSION` of `env`, else
/// `index.version`, else 4 with `feature.manyFiles`; an invalid value
/// warns and falls back to git's default.
fn default_version(
    config: &ConfigSet,
    env: &dyn Environment,
    many_files: bool,
    warnings: &mut Vec<Diagnostic>,
) -> Result<u32> {
    if let Some(v) = env.var("GIT_INDEX_VERSION") {
        return Ok(match v.to_str().and_then(|s| s.parse::<u32>().ok()) {
            Some(n @ 2..=4) => n,
            _ => {
                warnings.push(Diagnostic::warning(msg::invalid_index_version_env(
                    DEFAULT_VERSION,
                )));
                DEFAULT_VERSION
            }
        });
    }
    if let Some(v) = config.int("index.version").map_err(config_err)? {
        return Ok(match u32::try_from(v) {
            Ok(n @ 2..=4) => n,
            _ => {
                warnings.push(Diagnostic::warning(msg::invalid_index_version_config(
                    DEFAULT_VERSION,
                )));
                DEFAULT_VERSION
            }
        });
    }
    Ok(if many_files { 4 } else { DEFAULT_VERSION })
}

/// `core.splitIndex` (and `GIT_TEST_SPLIT_INDEX` of `env`): `Some(true)`
/// to split, `Some(false)` to write whole indexes, `None` to keep what
/// was read.
pub fn split_setting(config: &ConfigSet, env: &dyn Environment) -> Option<bool> {
    let test = env
        .var("GIT_TEST_SPLIT_INDEX")
        .and_then(|v| rgit_config::value::parse_bool(Some(v.as_encoded_bytes())));
    if test == Some(true) {
        return Some(true);
    }
    config.bool("core.splitindex").ok().flatten()
}

/// The split index settings (`core.splitIndex`, `splitIndex.*`).
fn split_options(
    config: &ConfigSet,
    env: &dyn Environment,
    warnings: &mut Vec<Diagnostic>,
) -> Result<SplitOptions> {
    let mode = match split_setting(config, env) {
        Some(true) => SplitMode::On,
        Some(false) => SplitMode::Off,
        None => SplitMode::Keep,
    };
    let max_percent_change = match config
        .int("splitindex.maxpercentchange")
        .map_err(config_err)?
    {
        Some(n) if (0..=100).contains(&n) => n as u32,
        Some(n) => {
            warnings.push(Diagnostic::warning(msg::max_percent_change_range(n)));
            20
        }
        None => 20,
    };
    let date = rgit_date::DateContext::from_vars(|name| env.var(name));
    let expire = config
        .string("splitindex.sharedindexexpire")
        .ok()
        .flatten()
        .map(|v| v.to_string())
        .unwrap_or_else(|| "2.weeks.ago".to_string());
    let expire_before = rgit_date::parse_expiry_date(&expire, &date).unwrap_or(0);
    Ok(SplitOptions {
        mode,
        max_percent_change,
        expire_before,
    })
}

/// Options for writing `index` from the configuration (`index.version`,
/// `feature.manyFiles`, `index.skipHash`, `index.threads`,
/// `index.recordEndOfIndexEntries`, `index.recordOffsetTable`,
/// `core.splitIndex`, `splitIndex.*`) and the variables
/// `GIT_INDEX_VERSION` and `GIT_TEST_SPLIT_INDEX` of `env`.
///
/// The version settings only matter for an index without a version yet (a
/// new one), and only then warn. Warnings git prints on the way are
/// appended to `warnings`.
///
/// # Errors
/// A setting with a value of the wrong type; the warnings up to then are
/// in `warnings`.
///
/// # Example
/// ```
/// use rgit_config::{ConfigSet, MapEnv};
/// use rgit_index::Index;
///
/// let config = ConfigSet::new();
/// let index = Index::new(rgit_hash::HashKind::Sha1);
/// let mut warnings = Vec::new();
/// let opts = rgit_porcelain::index::write_options(&config, &MapEnv::default(), &index, &mut warnings)?;
/// assert_eq!(opts.default_version, 3);
/// assert!(warnings.is_empty());
/// # Ok::<(), rgit_porcelain::Error>(())
/// ```
pub fn write_options(
    config: &ConfigSet,
    env: &dyn Environment,
    index: &Index,
    warnings: &mut Vec<Diagnostic>,
) -> Result<WriteOptions> {
    let many_files = bool_config(config, "feature.manyfiles")?.unwrap_or(false);
    let default_version = if index.version() == 0 {
        default_version(config, env, many_files, warnings)?
    } else {
        DEFAULT_VERSION
    };
    let threads = threads(config)?;
    // Explicitly enabled threads turn both tables on by default.
    let threaded = threads.is_some_and(|n| n != 1);
    let end_of_entries = bool_config(config, "index.recordendofindexentries")?.unwrap_or(threaded);
    let offset_table = if bool_config(config, "index.recordoffsettable")?.unwrap_or(threaded) {
        match threads.unwrap_or(0) {
            0 => OffsetTable::Auto,
            n => OffsetTable::Threads(n),
        }
    } else {
        OffsetTable::None
    };
    Ok(WriteOptions {
        skip_hash: bool_config(config, "index.skiphash")?.unwrap_or(many_files),
        default_version,
        end_of_entries,
        offset_table,
        split: split_options(config, env, warnings)?,
    })
}

/// A question about a path (`true`: yes).
pub type PathTest<'a> = &'a dyn Fn(&[u8]) -> bool;

/// How [`reset_entries`] reads trees and treats new entries.
pub struct ResetContext<'a> {
    /// The object format.
    pub hash: HashKind,
    /// Where the empty blob of intent-to-add entries is written.
    pub odb: &'a ObjectDatabase,
    /// Reads a tree (through replace refs, if the caller uses them);
    /// `None` when it cannot be read.
    pub read_tree: &'a mut dyn FnMut(&ObjectId) -> Option<Tree>,
    /// Whether a path is outside the sparse checkout: a new entry there
    /// gets the skip-worktree bit. `None` without a sparse checkout.
    pub outside_sparse: Option<PathTest<'a>>,
    /// The path checks of the index (`core.protectNTFS`, ...).
    pub paths: PathOptions,
}

/// The blobs (and gitlinks) of `tree`, with full paths, in tree order.
/// Directories in `whole` (sparse directory entries, with a trailing
/// slash) stay one entry.
fn flatten(
    cx: &mut ResetContext<'_>,
    tree: &ObjectId,
    base: &[u8],
    whole: &[Vec<u8>],
    out: &mut Vec<(Vec<u8>, u32, ObjectId)>,
) -> Result<()> {
    let Some(t) = (cx.read_tree)(tree) else {
        return Err(Error::fatal(msg::failed_to_resolve_tree(&tree.to_hex())));
    };
    for e in t.entries {
        let mut path = base.to_vec();
        path.extend_from_slice(&e.name);
        let mode = e.mode.canonical();
        if mode.is_tree() {
            path.push(b'/');
            if whole.binary_search(&path).is_ok() {
                // As the sparse directory entry of the index has it.
                out.push((path, 0o040000, e.oid));
                continue;
            }
            flatten(cx, &e.oid, &path, whole, out)?;
        } else {
            out.push((path, mode.bits(), e.oid));
        }
    }
    Ok(())
}

/// Makes the index entries selected by `wanted` match `tree` (`None`: the
/// empty tree), as `git reset [<tree-ish>] [-- <pathspec>]` does to the
/// index. Unchanged entries keep their stat data and flags; with
/// `intent_to_add`, selected paths missing from the tree become
/// intent-to-add entries instead of being removed.
///
/// # Errors
/// A tree that cannot be read (`failed to resolve '<tree>' as a valid
/// tree.`), a path the index refuses (with an `error: invalid path`
/// diagnostic), a failure to write the empty blob.
pub fn reset_entries(
    cx: &mut ResetContext<'_>,
    index: &mut Index,
    tree: Option<&ObjectId>,
    wanted: &dyn Fn(&[u8]) -> bool,
    intent_to_add: bool,
) -> Result<()> {
    // The sparse directory entries of an index read without expanding
    // hold what `tree` has there (the callers made sure): they are
    // compared whole.
    let whole: Vec<Vec<u8>> = index
        .entries()
        .iter()
        .filter(|e| e.mode.is_dir())
        .map(|e| e.path().to_vec())
        .collect();
    let mut target = Vec::new();
    if let Some(tree) = tree {
        flatten(cx, tree, b"", &whole, &mut target)?;
    }
    target.retain(|(p, _, _)| wanted(p));
    target.sort_by(|a, b| a.0.cmp(&b.0));

    // Paths in the index that the tree does not have.
    let mut gone: Vec<(Vec<u8>, Mode, bool)> = Vec::new();
    let mut last: Option<&[u8]> = None;
    for e in index.entries() {
        if last == Some(e.path()) || !wanted(e.path()) {
            continue;
        }
        last = Some(e.path());
        if target
            .binary_search_by(|t| t.0.as_slice().cmp(e.path()))
            .is_err()
        {
            let ita = e.stage() == Stage::MERGED && e.flags.intent_to_add;
            gone.push((e.path().to_vec(), e.mode, ita));
        }
    }
    let empty_blob = cx.hash.empty_blob();
    if intent_to_add && !gone.is_empty() {
        cx.odb
            .write(ObjectKind::Blob, b"")
            .map_err(|e| Error::fatal(e.to_string()))?;
    }
    for (path, mode, ita) in gone {
        if intent_to_add {
            if ita {
                continue;
            }
            index.remove_path(&path);
            let mut entry = Entry::new(path, Stage::MERGED, mode, empty_blob);
            entry.flags.intent_to_add = true;
            index
                .add(
                    entry,
                    AddOptions {
                        paths: cx.paths,
                        ..AddOptions::default()
                    },
                )
                .map_err(|e| Error::fatal(e.to_string()))?;
        } else {
            index.remove_path(&path);
        }
    }

    for (path, mode, id) in target {
        let same = {
            let entries = index.entries_for_path(&path);
            entries.len() == 1
                && entries[0].stage() == Stage::MERGED
                && entries[0].mode.0 == mode
                && entries[0].id == id
                && !entries[0].flags.intent_to_add
        };
        if same {
            continue;
        }
        // The skip-worktree bit stays; a new entry outside the sparse
        // checkout gets it.
        let skip = match index.get(&path, Stage::MERGED) {
            Some(old) => old.flags.skip_worktree,
            None => cx.outside_sparse.is_some_and(|outside| outside(&path)),
        };
        index.remove_path(&path);
        let mut entry = Entry::new(path, Stage::MERGED, Mode(mode), id);
        entry.flags.skip_worktree = skip;
        index
            .add(
                entry,
                AddOptions {
                    paths: cx.paths,
                    ok_to_replace: true,
                    ..Default::default()
                },
            )
            .map_err(|e| match e {
                AddError::InvalidPath(p) => {
                    let p = String::from_utf8_lossy(&p).into_owned();
                    Error::fatal(msg::make_cache_entry_failed(&p))
                        .with_diagnostics(vec![Diagnostic::error(msg::invalid_path(&p))])
                }
                e => Error::fatal(e.to_string()),
            })?;
    }
    Ok(())
}

/// Forget the state of an operation in progress, as `git reset` (and a
/// switch of branches) does: `CHERRY_PICK_HEAD` and `REVERT_HEAD`, the
/// files of a merge (`MERGE_HEAD`, `MERGE_MSG`, `MERGE_MODE`, `MERGE_RR`,
/// `SQUASH_MSG`) and `AUTO_MERGE`. `at_last_pick` says whether a running
/// sequence is at its last pick (then `sequencer/` goes too).
///
/// Returns what was cancelled (`"cherry picking"`, `"revert"`), for the
/// warning git prints.
pub fn remove_branch_state(
    git_dir: &std::path::Path,
    hash: HashKind,
    at_last_pick: impl FnOnce(&std::path::Path) -> bool,
) -> Option<&'static str> {
    let holds_oid = |name: &str| {
        rgit_refs::read_root_ref_text(git_dir, name)
            .ok()
            .is_some_and(|s| ObjectId::from_hex(hash, s.trim_end().as_bytes()).is_ok())
    };
    let mut cancelled = None;
    for (name, what) in [
        ("CHERRY_PICK_HEAD", "cherry picking"),
        ("REVERT_HEAD", "revert"),
    ] {
        if holds_oid(name) {
            cancelled = cancelled.or(Some(what));
            let _ = rgit_refs::remove_root_ref_file(git_dir, name);
        }
    }
    // The sequence ends with its last commit (sequencer.adoc: a reset
    // after the final pick forgets the cherry-pick).
    if cancelled.is_some() && at_last_pick(git_dir) {
        let _ = std::fs::remove_dir_all(git_dir.join("sequencer"));
    }
    for name in [
        "MERGE_HEAD",
        "MERGE_RR",
        "MERGE_MSG",
        "MERGE_MODE",
        "SQUASH_MSG",
    ] {
        let _ = std::fs::remove_file(git_dir.join(name));
    }
    if holds_oid("AUTO_MERGE") {
        let _ = rgit_refs::remove_root_ref_file(git_dir, "AUTO_MERGE");
    }
    cancelled
}

/// What a refresh of the index found ([`refresh`]): the entries whose file
/// was only touched, with their new `lstat` data, and whether an entry is
/// racily clean.
#[derive(Debug, Default)]
pub struct Refresh {
    /// Positions of entries whose stat data is out of date, with the data.
    pub stat_only: Vec<(usize, std::fs::Metadata)>,
    /// An entry is racily clean: writing the index settles it.
    pub racy: bool,
}

impl Refresh {
    /// Whether the index should be written.
    #[must_use]
    pub fn changed(&self) -> bool {
        self.racy || !self.stat_only.is_empty()
    }

    /// Record the new stat data in `index` (the index [`refresh`] looked
    /// at); `checker` gives the stat settings.
    pub fn apply(self, index: &mut Index, checker: &rgit_worktree::stat::Checker) {
        for (pos, meta) in self.stat_only {
            if let Some(entry) = index.entry_mut(pos) {
                checker.refresh(entry, &meta);
            }
        }
    }
}

/// Look for out-of-date cached file data in `index`, as the quiet refresh
/// of `git status`, `git diff` and `git describe --dirty` does: entries
/// whose file was only touched (same content) and racily clean entries.
/// Conflicts, skip-worktree, assume-unchanged, intent-to-add entries and
/// submodules are left alone; files that changed or vanished are not
/// reported. [`Refresh::apply`] records the result; the caller writes the
/// index under `index.lock` when [`Refresh::changed`].
#[must_use]
pub fn refresh(index: &Index, checker: &rgit_worktree::stat::Checker) -> Refresh {
    use rgit_worktree::stat::Status;
    let mut out = Refresh::default();
    for (pos, e) in index.entries().iter().enumerate() {
        if e.stage() != Stage::MERGED
            || e.flags.skip_worktree
            || e.flags.assume_valid
            || e.flags.intent_to_add
            || e.mode.is_gitlink()
            || checker.fsmonitor_valid(e)
        {
            continue;
        }
        let Ok(Some(meta)) = checker.lstat(e.path()) else {
            continue;
        };
        match checker.check_with(e, &meta) {
            Ok(Status::Unchanged) => out.racy |= checker.is_racy(e),
            Ok(Status::StatOnly) => out.stat_only.push((pos, meta)),
            _ => {}
        }
    }
    out
}
