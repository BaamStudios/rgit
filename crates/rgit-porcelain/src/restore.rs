// SPDX-License-Identifier: MIT
//! The path checkout of `git restore` and `git checkout [<tree-ish>] [--]
//! <pathspec>...` (ADR 0005, step 7, #729): [`checkout_paths`] restores
//! the paths a pathspec selects from a tree or the index, into the index,
//! the work tree or both.
//!
//! Messages git prints on the way (`error: ...`, `warning: ...`) go to a
//! [`Sink`] in git's order; refusals that stop the operation before
//! anything changes come back as [`Refusal`].

use std::collections::HashSet;
use std::path::Path;

use rgit_diff::merge::ConflictStyle;
use rgit_hash::ObjectId;
use rgit_index::{AddOptions, Entry, Index, PathOptions, Stage};
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_pathspec::Pathspec;
use rgit_progress::callback::Sink;
use rgit_unpack::Filter;
use rgit_worktree::stat::{Checker, Status};

use crate::error::Error;
use crate::messages::restore as msg;

fn lossy(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

/// What a path checkout reads and what it updates.
#[derive(Debug, Clone, Copy, Default)]
pub struct PathCheckout {
    /// The tree to take the content from; `None`: the index.
    pub source: Option<ObjectId>,
    /// Update the files in the work tree.
    pub worktree: bool,
    /// Update the index entries from `source`.
    pub index: bool,
    /// Overlay mode: never remove files (no-overlay removes tracked paths
    /// the source does not have).
    pub overlay: bool,
    /// `--ours`/`--theirs`: the stage to write for unmerged paths.
    pub stage: Option<Stage>,
    /// Leave unmerged paths alone with a warning (`-f`,
    /// `--ignore-unmerged`) instead of failing.
    pub ignore_unmerged: bool,
    /// Also restore entries outside the sparse checkout.
    pub ignore_skip_worktree: bool,
    /// No warnings about unmerged paths left alone.
    pub quiet: bool,
    /// `-m`/`--conflict`: re-create the conflicts of unmerged paths in
    /// this style.
    pub merge: Option<ConflictStyle>,
}

/// Submodules restored with the files (`--recurse-submodules`).
pub trait Submodules {
    /// Whether the submodule at `path` is active (then it is checked out
    /// at the recorded commit).
    fn active(&self, path: &[u8]) -> bool;
    /// Refuses (by ending the operation) to restore a submodule through
    /// a symbolic link; called before anything is written.
    fn refuse_symlinks(&self, path: &[u8]);
    /// Checks out commit `id` in the submodule at `path`.
    ///
    /// # Errors
    /// git's text (after `error: `).
    fn update(&self, path: &[u8], id: &ObjectId) -> std::result::Result<(), String>;
}

/// The three-way merge of an unmerged path for `--merge`: the merged
/// content of `path` from `base`, `ours` and `theirs` in `style`, with
/// the labels `ours`, `base` and `theirs` (and the path's merge driver,
/// if the caller knows the attributes).
pub type Remerge<'a> =
    &'a dyn Fn(&[u8], &[u8], &[u8], &[u8], ConflictStyle) -> std::result::Result<Vec<u8>, String>;

/// The plain text merge for [`Remerge`] (no merge attributes).
///
/// # Errors
/// None; the signature is that of [`Remerge`].
pub fn text_remerge(
    _path: &[u8],
    base: &[u8],
    ours: &[u8],
    theirs: &[u8],
    style: ConflictStyle,
) -> std::result::Result<Vec<u8>, String> {
    let opts = rgit_diff::merge::MergeOptions {
        style,
        ours_label: b"ours",
        base_label: b"base",
        theirs_label: b"theirs",
        diff: rgit_diff::merge::merge_diff_options(),
        ..Default::default()
    };
    Ok(rgit_diff::merge::merge(base, ours, theirs, &opts)
        .map_or_else(|_| ours.to_vec(), |r| r.content))
}

/// Whether a path meets the attribute requirements of a pathspec item.
pub type AttrCheck<'a> = dyn Fn(&[u8], &rgit_pathspec::AttrSpec) -> bool + 'a;

/// What [`checkout_paths`] works with.
pub struct Context<'a> {
    /// The top of the work tree.
    pub root: &'a Path,
    /// Where blobs are read and merged blobs written.
    pub odb: &'a ObjectDatabase,
    /// Compares index entries with their files (not refreshed: files
    /// whose stat data changed are rewritten, as git does).
    pub checker: &'a Checker,
    /// The path checks of the index.
    pub paths: PathOptions,
    /// Errors and warnings, in git's order.
    pub sink: &'a Sink,
    /// `--recurse-submodules`, if the caller does it.
    pub submodules: Option<&'a dyn Submodules>,
    /// The merge of `--merge`.
    pub remerge: Remerge<'a>,
    /// Progress meters for the files a filter driver delays (`Filtering
    /// content`); `None` shows none.
    pub meters: Option<&'a rgit_progress::Meters>,
    /// Decides the `attr:` magic of the pathspec (see
    /// [`crate::pathspec_attrs::PathspecAttrs::check`]); `None` lets
    /// items with `attr:` match as if their requirements held.
    pub attr_check: Option<&'a AttrCheck<'a>>,
}

/// Why [`checkout_paths`] changed nothing.
#[derive(Debug, Clone, Default)]
pub struct Refusal {
    /// Pathspec items (as given) that matched nothing (git prints
    /// `error: pathspec '<item>' did not match any file(s) known to
    /// git` for each).
    pub unmatched: Vec<Vec<u8>>,
    /// Paths that cannot be restored, with git's texts (after
    /// `error: `).
    pub errors: Vec<(Vec<u8>, String)>,
}

/// What [`checkout_paths`] did.
#[derive(Debug, Clone, Copy, Default)]
pub struct Outcome {
    /// Files written (git's "Updated N paths").
    pub count: usize,
    /// Conflicts re-created (`--merge`).
    pub recreated: usize,
    /// Some path could not be restored (the error is in the sink).
    pub failed: bool,
    /// An old file could not be removed before it was written (Git for
    /// Windows dies with 128 then).
    pub unlink_failed: bool,
    /// The caller writes the index: it changed, or files written from it
    /// have new stat data.
    pub write_index: bool,
}

/// The result of [`checkout_paths`].
#[derive(Debug, Clone)]
pub enum Restored {
    /// The paths were restored (perhaps some failed).
    Done(Outcome),
    /// Nothing changed.
    Refused(Refusal),
}

/// What happens to one path.
enum Action {
    Write(Entry),
    Remove { gitlink: bool },
    Unindex,
    Merge(Box<(Option<Entry>, Entry, Entry)>),
}

fn add_entry(index: &mut Index, e: Entry, paths: PathOptions) -> Result<(), Error> {
    index
        .add(
            e,
            AddOptions {
                paths,
                ok_to_replace: true,
                ..Default::default()
            },
        )
        .map_err(|err| Error::from_source(&err))
}

fn is_unlink_old(e: &rgit_unpack::CheckoutError) -> bool {
    matches!(e, rgit_unpack::CheckoutError::UnlinkOld { .. })
}

/// Restores the paths of `index` matching `pathspec` as `how` says.
/// Unmatched pathspecs and unmerged paths that cannot be restored refuse
/// ([`Restored::Refused`]) before anything changes; files that cannot be
/// written are reported to the sink and counted as failed.
///
/// `source_entries` are the entries of [`PathCheckout::source`] (from
/// `rgit_unpack::tree_entries`; empty without a source).
///
/// `make_filter` makes the conversion to work tree content once the
/// removals are done (the attributes come from the index then).
///
/// The caller holds the index lock, and writes `index` when
/// [`Outcome::write_index`] says so (git does whenever the index is the
/// source or is updated).
///
/// # Errors
/// An index entry the index refuses; a failure of `make_filter`.
#[allow(clippy::too_many_lines)]
pub fn checkout_paths<F: Filter, E: From<Error>>(
    cx: &Context<'_>,
    index: &mut Index,
    pathspec: &Pathspec,
    how: &PathCheckout,
    source_entries: Vec<Entry>,
    make_filter: impl FnOnce(&Index) -> std::result::Result<F, E>,
) -> std::result::Result<Restored, E> {
    let ps = pathspec;
    let check = |p: &[u8], spec: &rgit_pathspec::AttrSpec| cx.attr_check.is_none_or(|f| f(p, spec));
    let checker = cx.checker;
    let mut seen = vec![false; ps.len()];
    let mut actions: Vec<(Vec<u8>, Action)> = Vec::new();
    let mut errors: Vec<(Vec<u8>, String)> = Vec::new();
    let mut index_changed = false;
    let restore_submodule =
        |e: &Entry| e.mode.is_gitlink() && cx.submodules.is_some_and(|u| u.active(e.path()));
    // An unmerged path left alone or failing.
    let unmerged = |path: &[u8], errors: &mut Vec<(Vec<u8>, String)>| {
        let p = lossy(path);
        if how.ignore_unmerged {
            if !how.quiet {
                cx.sink.warning(&msg::path_unmerged(&p));
            }
        } else {
            errors.push((path.to_vec(), msg::path_unmerged(&p)));
        }
    };

    // `--merge` re-creates the conflicts of paths resolved since (the
    // resolve undo record).
    if how.source.is_none() && how.merge.is_some() {
        for r in index.resolve_undo_records() {
            if ps.match_path_with(&r.path, None, &mut &check).is_none() {
                continue;
            }
            index.remove_path(&r.path);
            for (k, s) in r.stages.iter().enumerate() {
                if let Some((mode, id)) = s {
                    let stage = Stage::new(k as u8 + 1).expect("stage");
                    let e = Entry::new(r.path.clone(), stage, rgit_index::Mode(*mode), *id);
                    add_entry(index, e, cx.paths)?;
                }
            }
            index.remove_resolve_undo(&r.path);
            index_changed = true;
        }
    }
    match how.source {
        Some(source) => {
            // A sparse directory the pathspec matches as a whole takes
            // the source's tree (or goes), as the index is updated; its
            // files are not looked at.
            if how.index {
                let dirs: Vec<Entry> = index
                    .entries()
                    .iter()
                    .filter(|e| e.mode.is_dir())
                    .filter(|e| {
                        // Naming the directory itself does not match it
                        // (git finds nothing known to it there).
                        let bare = e.path().strip_suffix(b"/").unwrap_or(e.path());
                        // (Nor does a pattern with a fixed start, such as
                        // `drivers/*`; `*` alone does.)
                        let named = ps.items().iter().any(|i| {
                            let pat = i.pattern();
                            if i.has_wildcard() {
                                i.nowildcard_len() > 0
                                    && e.path().starts_with(&pat[..i.nowildcard_len()])
                            } else {
                                pat.strip_suffix(b"/").unwrap_or(pat) == bare
                            }
                        });
                        !named
                            && ps
                                .match_path_with(e.path(), Some(&mut seen), &mut &check)
                                .is_some()
                    })
                    .cloned()
                    .collect();
                for dir in dirs {
                    let bare = dir.path().strip_suffix(b"/").unwrap_or(dir.path());
                    let found = rgit_unpack::tree_lookup(cx.odb, &source, bare).filter(|id| {
                        matches!(cx.odb.read(id), Ok(Some(raw)) if raw.kind == ObjectKind::Tree)
                    });
                    match found {
                        Some(id) if id == dir.id => {}
                        Some(id) => {
                            if let Ok(pos) = index.position(dir.path(), Stage::MERGED) {
                                if let Some(e) = index.entry_mut(pos) {
                                    e.id = id;
                                }
                            }
                            index.invalidate_path(bare);
                            index_changed = true;
                        }
                        // (Overlaying checkout keeps what the source lacks.)
                        None if !how.overlay => {
                            index.remove_path(dir.path());
                            index_changed = true;
                        }
                        None => {}
                    }
                }
            }
            // Only the paths the source lacks need the index as it was
            // (and the set of paths it has): an overlay keeps them.
            let original = if how.overlay {
                Vec::new()
            } else {
                index.entries().to_vec()
            };
            let entries = source_entries;
            let mut in_tree: HashSet<Vec<u8>> = HashSet::new();
            for e in entries {
                // A path the index would refuse (`..`, `.git` and what a
                // file system takes for it) reaches neither the index nor
                // the work tree. git reports the entry when the pathspec
                // names it, goes on with the others, and does not count it
                // as a match of the pathspec.
                if !rgit_index::verify_path_mode(e.path(), e.mode, &cx.paths) {
                    if ps.match_path_with(e.path(), None, &mut &check).is_some() {
                        cx.sink
                            .error(&crate::messages::invalid_path(&lossy(e.path())));
                    }
                    continue;
                }
                if ps
                    .match_path_with(e.path(), Some(&mut seen), &mut &check)
                    .is_none()
                {
                    continue;
                }
                if !how.overlay {
                    in_tree.insert(e.path().to_vec());
                }
                let cur = index.entries_for_path(e.path());
                let same = cur.len() == 1
                    && cur[0].stage() == Stage::MERGED
                    && cur[0].mode == e.mode
                    && cur[0].id == e.id
                    && !cur[0].flags.intent_to_add;
                let clean = same && matches!(checker.check(&cur[0]), Ok(Status::Unchanged));
                if how.index && !same {
                    index.remove_path(e.path());
                    add_entry(index, e.clone(), cx.paths)?;
                    index_changed = true;
                }
                if !clean || restore_submodule(&e) {
                    actions.push((e.path().to_vec(), Action::Write(e)));
                }
            }
            if !how.overlay {
                // Tracked paths the source does not have.
                let mut last: Option<&[u8]> = None;
                for e in &original {
                    // Sparse directories are outside the checkout.
                    if e.mode.is_dir() {
                        continue;
                    }
                    if ps
                        .match_path_with(e.path(), Some(&mut seen), &mut &check)
                        .is_none()
                        || in_tree.contains(e.path())
                        || last == Some(e.path())
                    {
                        continue;
                    }
                    last = Some(e.path());
                    if e.stage().is_conflict() {
                        // Left alone in the work tree, but gone from the
                        // index like the paths that are not unmerged.
                        unmerged(e.path(), &mut errors);
                        actions.push((e.path().to_vec(), Action::Unindex));
                        continue;
                    }
                    actions.push((
                        e.path().to_vec(),
                        Action::Remove {
                            gitlink: e.mode.is_gitlink(),
                        },
                    ));
                }
            }
        }
        None => {
            let mut last: Option<&[u8]> = None;
            for e in index.entries() {
                // Skip-worktree paths are outside the checkout: they do
                // not even match the pathspec unless the bits are ignored.
                if e.flags.skip_worktree && !how.ignore_skip_worktree {
                    continue;
                }
                if ps
                    .match_path_with(e.path(), Some(&mut seen), &mut &check)
                    .is_none()
                {
                    continue;
                }
                if e.stage().is_conflict() {
                    // The first stage stands for the path.
                    if last == Some(e.path()) {
                        continue;
                    }
                    last = Some(e.path());
                    let all = index.entries_for_path(e.path());
                    if how.merge.is_some() {
                        let find = |s: Stage| all.iter().find(|x| x.stage() == s).cloned();
                        match (find(Stage::OURS), find(Stage::THEIRS)) {
                            (Some(ours), Some(theirs)) => actions.push((
                                e.path().to_vec(),
                                Action::Merge(Box::new((find(Stage::BASE), ours, theirs))),
                            )),
                            _ => errors
                                .push((e.path().to_vec(), msg::not_all_versions(&lossy(e.path())))),
                        }
                        continue;
                    }
                    let Some(stage) = how.stage else {
                        unmerged(e.path(), &mut errors);
                        continue;
                    };
                    match all.iter().find(|x| x.stage() == stage) {
                        Some(chosen) => {
                            actions.push((e.path().to_vec(), Action::Write(chosen.clone())));
                        }
                        None if !how.overlay => actions.push((
                            e.path().to_vec(),
                            Action::Remove {
                                gitlink: e.mode.is_gitlink(),
                            },
                        )),
                        None => {
                            let side = if stage == Stage::OURS { "our" } else { "their" };
                            errors
                                .push((e.path().to_vec(), msg::no_version(&lossy(e.path()), side)));
                        }
                    }
                    continue;
                }
                if e.flags.intent_to_add || (e.flags.skip_worktree && !how.ignore_skip_worktree) {
                    continue;
                }
                // A skip-worktree entry counts as unchanged; with
                // --ignore-skip-worktree-bits its file is checked for real.
                let changed = if e.flags.skip_worktree {
                    let mut plain = e.clone();
                    plain.flags.skip_worktree = false;
                    !matches!(checker.check(&plain), Ok(Status::Unchanged))
                } else {
                    !matches!(checker.check(e), Ok(Status::Unchanged))
                };
                if changed || restore_submodule(e) {
                    actions.push((e.path().to_vec(), Action::Write(e.clone())));
                }
            }
        }
    }
    let unmatched: Vec<Vec<u8>> = ps
        .unmatched(&seen)
        .map(|item| item.original().to_vec())
        .collect();
    if !unmatched.is_empty() {
        return Ok(Restored::Refused(Refusal {
            unmatched,
            errors: Vec::new(),
        }));
    }
    if !errors.is_empty() {
        return Ok(Restored::Refused(Refusal { unmatched, errors }));
    }

    // A submodule is never restored through a symbolic link; the
    // caller ends here, before anything is written.
    if let Some(u) = cx.submodules {
        for (path, action) in &actions {
            if matches!(action, Action::Write(e) if restore_submodule(e)) {
                u.refuse_symlinks(path);
            }
        }
    }

    let root = cx.root;
    let symlinks = checker.options().symlinks;
    let mut out = Outcome::default();
    // Removals first: a removed file may stand where a directory goes.
    for (path, action) in &actions {
        let gitlink = match action {
            Action::Remove { gitlink } => gitlink,
            Action::Unindex => {
                if how.index {
                    index.remove_path(path);
                    index_changed = true;
                }
                continue;
            }
            Action::Write(_) | Action::Merge(_) => continue,
        };
        if how.worktree {
            if let Err(e) = rgit_unpack::remove_entry(root, path, *gitlink, cx.sink) {
                cx.sink.error(&rgit_unpack::messages::unable_to_unlink(
                    &lossy(path),
                    &rgit_messages::strerror(&e),
                ));
                out.failed = true;
            }
        }
        if how.index && how.source.is_some() {
            index.remove_path(path);
            index_changed = true;
        }
    }
    let conv = make_filter(index)?;
    // Records the stat data of the file just written for `entry`: the
    // index entry (for `--ours`/`--theirs` the stage written) now
    // describes the new file, unless the index keeps something else
    // (worktree-only restore from a tree).
    let record = |index: &mut Index, path: &[u8], entry: &Entry, meta: &std::fs::Metadata| {
        let stage = if how.source.is_some() {
            Stage::MERGED
        } else {
            entry.stage()
        };
        if how.source.is_none() || how.index {
            if let Ok(pos) = index.position(path, stage) {
                if let Some(e) = index
                    .entry_mut(pos)
                    .filter(|e| e.id == entry.id && e.mode == entry.mode)
                {
                    e.stat = rgit_worktree::stat::stat_at(root, path, meta);
                }
            }
        }
    };
    let unlink_failed = std::cell::Cell::new(false);
    let write = |index: &mut Index, path: &[u8], entry: &Entry, data: &[u8]| -> bool {
        match rgit_unpack::write_entry(root, path, entry, data, symlinks) {
            Ok(Some(meta)) => {
                record(index, path, entry, &meta);
                true
            }
            Ok(None) => true,
            Err(e) => {
                cx.sink.error(&e.to_string());
                unlink_failed.set(unlink_failed.get() || is_unlink_old(&e));
                false
            }
        }
    };
    let mut parallel =
        rgit_unpack::ParallelCheckout::new(Filter::parallel_config(&conv), root, cx.odb);
    let mut delayed: Vec<(&[u8], &Entry)> = Vec::new();
    for (i, (path, action)) in actions.iter().enumerate() {
        if let Action::Merge(stages) = action {
            let (base, ours, theirs) = &**stages;
            out.recreated += 1;
            if let Err(e) = remerge(cx, &conv, path, base.as_ref(), ours, theirs, how, symlinks) {
                cx.sink.error(&e);
                out.failed = true;
            }
            continue;
        }
        let Action::Write(entry) = action else {
            continue;
        };
        out.count += 1;
        if !how.worktree {
            continue;
        }
        if let Some(res) = rgit_unpack::stream_entry(cx.odb, &conv, root, path, entry) {
            match res {
                Ok(meta) => record(index, path, entry, &meta),
                Err(e) => {
                    cx.sink.error(&e.to_string());
                    out.failed = true;
                    out.count -= 1;
                }
            }
            continue;
        }
        if parallel.enabled() {
            match parallel.enqueue(i, path, entry, &conv) {
                Ok(true) => continue,
                Ok(false) => {}
                Err(e) => {
                    cx.sink.error(&e.to_string());
                    out.failed = true;
                    out.count -= 1;
                    continue;
                }
            }
        }
        let data = if entry.mode.is_gitlink() {
            Vec::new()
        } else {
            match rgit_unpack::read_blob(cx.odb, &entry.id) {
                Ok(d) if entry.mode.is_file() => {
                    match conv.to_worktree_delayable(path, &entry.id, d) {
                        Some(d) => d,
                        None => {
                            delayed.push((path, entry));
                            continue;
                        }
                    }
                }
                Ok(d) => d,
                Err(_) => {
                    cx.sink
                        .error(&rgit_unpack::messages::unable_to_read_sha1_of(
                            &lossy(path),
                            &entry.id.to_hex(),
                        ));
                    out.failed = true;
                    out.count -= 1;
                    continue;
                }
            }
        };
        if !write(index, path, entry, &data) {
            out.failed = true;
            out.count -= 1;
        }
    }
    for o in parallel.run() {
        let (path, action) = &actions[o.key];
        let Action::Write(entry) = action else {
            continue;
        };
        match o.result {
            Ok(meta) => record(index, path, entry, &meta),
            Err(e) => {
                cx.sink.error(&e.to_string());
                unlink_failed.set(unlink_failed.get() || is_unlink_old(&e));
                out.failed = true;
                out.count -= 1;
            }
        }
    }
    // Restored submodules are checked out at the recorded commit (local
    // changes in them are lost).
    if let Some(u) = cx.submodules {
        for (path, action) in &actions {
            if let Action::Write(entry) = action {
                if restore_submodule(entry) {
                    if let Err(e) = u.update(path, &entry.id) {
                        cx.sink.error(&e);
                        out.failed = true;
                    }
                }
            }
        }
    }
    if !delayed.is_empty() {
        let mut filtering = cx.meters.map(|m| {
            rgit_progress::Progress::start_delayed(
                rgit_unpack::messages::PROGRESS_FILTERING,
                delayed.len() as u64,
                m,
            )
        });
        let mut filtered = 0u64;
        let mut filtered_bytes = 0u64;
        if let Some(m) = &mut filtering {
            m.throughput(0);
        }
        let missing = conv.finish_delayed(&mut |path, data| {
            if let Some(m) = &mut filtering {
                filtered += 1;
                filtered_bytes += data.len() as u64;
                m.throughput(filtered_bytes);
                m.set(filtered);
            }
            if let Some((p, entry)) = delayed.iter().find(|(p, _)| *p == path) {
                if !write(index, p, entry, &data) {
                    out.failed = true;
                    out.count -= 1;
                }
            }
        });
        if let Some(m) = filtering {
            m.stop();
        }
        for m in &missing {
            cx.sink.error(m);
        }
        out.failed |= !missing.is_empty();
        out.count = out.count.saturating_sub(missing.len());
    }
    // The cache tree is not repaired: the paths changed are invalidated
    // in it, as git leaves it.
    let _ = index_changed;
    out.unlink_failed = unlink_failed.get();
    out.write_index = how.source.is_none() || how.index;
    Ok(Restored::Done(out))
}

/// Writes the three-way merge of the stages of the unmerged `path` to
/// the work tree (the index keeps the stages).
#[allow(clippy::too_many_arguments)]
fn remerge<F: Filter>(
    cx: &Context<'_>,
    conv: &F,
    path: &[u8],
    base: Option<&Entry>,
    ours: &Entry,
    theirs: &Entry,
    how: &PathCheckout,
    symlinks: bool,
) -> std::result::Result<(), String> {
    let read = |e: &Entry| rgit_unpack::read_blob(cx.odb, &e.id).map_err(|e| e.to_string());
    let base_data = match base {
        Some(b) => read(b)?,
        None => Vec::new(),
    };
    let (ours_data, theirs_data) = (read(ours)?, read(theirs)?);
    let merged = (cx.remerge)(
        path,
        &base_data,
        &ours_data,
        &theirs_data,
        how.merge.unwrap_or_default(),
    )?;
    // Like git, the merged content is stored as a blob.
    let id = cx
        .odb
        .write(ObjectKind::Blob, &merged)
        .map_err(|e| e.to_string())?;
    if !how.worktree {
        return Ok(());
    }
    let data = if ours.mode.is_file() {
        conv.to_worktree(path, &id, merged)
    } else {
        merged
    };
    rgit_unpack::write_entry(cx.root, path, ours, &data, symlinks)
        .map(|_| ())
        .map_err(|e| e.to_string())
}
