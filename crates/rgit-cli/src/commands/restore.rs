// SPDX-License-Identifier: MIT
//! `git restore` (Documentation/git-restore.adoc), and the path checkout
//! it shares with `git checkout [<tree-ish>] [--] <pathspec>...`
//! (git-checkout.adoc).
//!
//! Implemented: `-s`/`--source` (also `<a>...<b>`), `-S`/`--staged`,
//! `-W`/`--worktree`, `--overlay`/`--no-overlay`, `--ours`/`--theirs`,
//! `-m`/`--merge` and `--conflict=<style>` (the conflicted file is merged
//! again from the stages, labelled `ours`, `base` and `theirs`, observed
//! with the `git` binary), `--ignore-unmerged`,
//! `--ignore-skip-worktree-bits`, `-q`, `-p`,
//! `--pathspec-from-file`/`--pathspec-file-nul`.
//!
//! With `-m` the conflicts of paths resolved since are re-created from
//! the resolve-undo record. Not yet: `--recurse-submodules`.

use std::path::{Path, PathBuf};

use rgit_fs::{LockFile, LockOptions};
use rgit_hash::ObjectId;
use rgit_index::Stage;
use rgit_object::ObjectKind;
use rgit_pathspec::{GlobalFlags, ParseOptions, Pathspec};
use rgit_worktree::stat::smudge_racy_entries;

use crate::commands::read_tree::{lock_failed, unpack_failed};
use crate::messages::reset as rmsg;
use crate::messages::restore as msg;
use crate::messages::switch as smsg;
use crate::prelude::*;
use crate::refs_support::{Objects, Revs};
use crate::repo::Mode;
use crate::repository::{self, Repo};
use crate::switch_branch as sb;

/// What a path checkout reads and what it updates
/// ([`rgit_porcelain::restore::PathCheckout`]) and whether to print
/// "Updated N paths from ..." (on standard error).
pub(crate) struct PathCheckout {
    pub how: rgit_porcelain::restore::PathCheckout,
    pub report: bool,
}

/// The conflict style of `-m` (`merge.conflictStyle`) or `--conflict`.
pub(crate) fn conflict_style(
    config: &rgit_config::ConfigSet,
    given: Option<&str>,
) -> rgit_diff::merge::ConflictStyle {
    let name = given.map(str::to_owned).or_else(|| {
        config
            .string("merge.conflictstyle")
            .ok()
            .flatten()
            .map(|v| v.to_string())
    });
    name.as_deref()
        .and_then(rgit_diff::merge::ConflictStyle::from_name)
        .unwrap_or_default()
}


/// `--conflict=<style>`: "error: unknown conflict style" for anything
/// but the three styles git knows.
pub(crate) fn check_conflict_style(style: Option<&str>) -> Result<(), Die> {
    match style {
        None | Some("merge" | "diff3" | "zdiff3") => Ok(()),
        Some(other) => Err(Die::Error(msg::unknown_conflict_style(other), 129)),
    }
}

/// Reads the `--pathspec-from-file` input (`name`, relative to the
/// directory the command was started in; `-` is standard input).
pub(crate) fn read_pathspec_file(repo: &Repo, name: &str, nul: bool) -> Result<Vec<Vec<u8>>, Die> {
    use std::io::Read;
    let mut data = Vec::new();
    let read = if name == "-" {
        std::io::stdin().read_to_end(&mut data).map(|_| ())
    } else {
        let full = match &repo.setup.prefix {
            Some(p) if !rgit_fs::path::is_absolute(Path::new(name)) => Path::new(p).join(name),
            _ => PathBuf::from(name),
        };
        std::fs::File::open(full).and_then(|mut f| f.read_to_end(&mut data).map(|_| ()))
    };
    read.map_err(|e| Die::Fatal(rmsg::could_not_open(name, &crate::global::strerror(&e))))?;
    rgit_pathspec::parse_pathspec_file(&data, nul).map_err(|e| Die::Fatal(e.to_string()))
}

/// The tree of the tree-ish `id`.
pub(crate) fn tree_of(repo: &Repo, objects: &Objects, id: &ObjectId) -> Option<ObjectId> {
    let p = objects.peel(id)?;
    match objects.kind(&p)? {
        ObjectKind::Tree => Some(p),
        ObjectKind::Commit => sb::commit_tree(repo, &p),
        _ => None,
    }
}

/// Restores the paths matching `specs` as `how` says. Unmatched
/// pathspecs and unmerged paths that cannot be restored are errors
/// (exit 1) before anything changes.
pub(crate) fn checkout_paths<S: AsRef<[u8]>>(
    globals: GlobalFlags,
    repo: &Repo,
    objects: &Objects,
    specs: &[S],
    what: &PathCheckout,
) -> CmdResult {
    let how = &what.how;
    let work_tree = repo.work_tree()?;
    let opts = ParseOptions {
        prefix: repo.prefix(),
        root: Some(work_tree.as_os_str().as_encoded_bytes().to_vec()),
        globals,
        ..Default::default()
    };
    let ps = Pathspec::parse(specs, &opts).map_err(|e| Die::Fatal(e.to_string()))?;
    let index_path = repo.setup.cwd.join(repo.index_path());
    let lock = LockFile::acquire(&index_path, &LockOptions::default()).map_err(lock_failed)?;
    // Sparse directory entries stay: they are outside the checkout, and
    // what a pathspec names inside them is not found (as in git).
    let (mut index, mtime) = repo.read_index_sparse()?;
    if how.ignore_skip_worktree {
        crate::sparse_index::expand(repo, &mut index)?;
    } else if how.overlay && how.source.is_some() {
        // Overlaying keeps what the source lacks, which only the files
        // of a differing directory tell.
        // Only a pathspec that names or reaches into a sparse directory
        // needs the comparison (`deep/deeper1` in the cone does not).
        let reaches = ps.is_empty()
            || crate::sparse_index::pathspec_reaches_inside(&index, &ps)
            || index.entries().iter().any(|e| {
                e.mode.is_dir()
                    && ps.matches(e.path().strip_suffix(b"/").unwrap_or(e.path()))
            });
        if index.is_sparse()
            && reaches
            && !rgit_porcelain::sparse::same_as_tree(&index, how.source, |id| repo.read_tree_data(id))
        {
            // git expands the index (and says so) to compare it with the
            // source.
            crate::sparse_index::ensure_full();
            crate::sparse_index::expand(repo, &mut index)?;
        }
    }
    let ps = ps.strip_gitlink_slashes(|p| {
        index
            .entries()
            .iter()
            .any(|e| e.mode.is_gitlink() && e.path() == p)
    });
    // No refresh: like git, files whose stat data changed are rewritten
    // (and counted) even when their content is the same.
    let checker = repo.checker(mtime)?;
    // `--recurse-submodules`: active submodules are restored too.
    let updater = (how.worktree && crate::recurse_submodules::enabled(repo))
        .then(|| crate::recurse_submodules::Updater::new(repo, None))
        .flatten();
    let sink = crate::callbacks::stderr_sink();
    // The `merge` and `conflict-marker-size` attributes of the path.
    let remerge = |path: &[u8], base: &[u8], ours: &[u8], theirs: &[u8], style| {
        remerge(repo, path, base, ours, theirs, style)
    };
    let meters = crate::switch_branch::progress().then(|| crate::callbacks::meters(true));
    // `attr:` magic, against the index as it was read.
    let attr_index = ps
        .items()
        .iter()
        .any(|i| i.attr().is_some())
        .then(|| index.clone());
    let attrs = attr_index
        .as_ref()
        .map(|ix| std::cell::RefCell::new(crate::attributes::PathspecAttrs::new(repo, ix, None)));
    let attr_check = |p: &[u8], spec: &rgit_pathspec::AttrSpec| {
        attrs.as_ref().is_none_or(|a| a.borrow_mut().check(p, spec))
    };
    let cx = rgit_porcelain::restore::Context {
        root: &work_tree,
        odb: repo.odb(),
        checker: &checker,
        paths: crate::index_config::path_options(),
        sink: &sink,
        submodules: updater
            .as_ref()
            .map(|u| u as &dyn rgit_porcelain::restore::Submodules),
        remerge: &remerge,
        meters: meters.as_ref(),
        attr_check: attrs.is_some().then_some(&attr_check as _),
    };
    // The files of the source the pathspec can reach; not those inside
    // the sparse directories the index keeps.
    let sdirs: std::collections::HashSet<Vec<u8>> = index
        .entries()
        .iter()
        .filter(|e| e.mode.is_dir())
        .map(|e| e.path().to_vec())
        .collect();
    let plain = ps
        .items()
        .iter()
        .all(|i| !i.is_exclude() && i.attr().is_none());
    let skip = |dir: &[u8]| {
        sdirs.contains(dir)
            || (plain
                && !ps.is_empty()
                && ps.dir_interest(dir.strip_suffix(b"/").unwrap_or(dir))
                    == rgit_pathspec::DirInterest::None)
    };
    let source_entries = match &how.source {
        Some(t) => rgit_unpack::tree_entries_skipping(repo.odb(), t, &skip).map_err(unpack_failed)?,
        None => Vec::new(),
    };
    let restored =
        rgit_porcelain::restore::checkout_paths(&cx, &mut index, &ps, how, source_entries, |index| {
            crate::convert::Converter::paths(repo, index)
        })?;
    let out = match restored {
        rgit_porcelain::restore::Restored::Done(out) => out,
        rgit_porcelain::restore::Restored::Refused(refusal) => {
            for item in &refusal.unmatched {
                eprintln!(
                    "error: {}",
                    smsg::pathspec_no_match(&String::from_utf8_lossy(item))
                );
            }
            for (_, e) in &refusal.errors {
                eprintln!("error: {e}");
            }
            return Err(Die::Exit(1));
        }
    };
    if out.write_index {
        if let Some(reference) = mtime {
            let _ = smudge_racy_entries(&mut index, reference, &checker);
        }
        sb::write_index(repo, &index, lock)?;
    } else {
        drop(lock);
    }
    if what.report {
        if out.recreated > 0 {
            eprintln!("{}", msg::recreated_conflicts(out.recreated));
        }
        match how.source {
            Some(t) => eprintln!("{}", smsg::updated_paths_from(out.count, &objects.abbrev(&t, repo.default_abbrev()))),
            None if out.recreated == 0 || out.count > 0 => {
                eprintln!("{}", smsg::updated_paths_from_index(out.count));
            }
            None => {}
        }
    }

    // Git for Windows dies when it cannot remove the old file (one a
    // process still holds open).
    if cfg!(windows) && out.unlink_failed {
        return Ok(255);
    }
    Ok(if out.failed { 1 } else { 0 })
}

/// The merge of `restore --merge` for the unmerged `path`, with its
/// `merge` and `conflict-marker-size` attributes.
fn remerge(
    repo: &Repo,
    path: &[u8],
    base_data: &[u8],
    ours_data: &[u8],
    theirs_data: &[u8],
    style: rgit_diff::merge::ConflictStyle,
) -> Result<Vec<u8>, String> {
    let path_merge = crate::commands::merge::attrs::RepoPathMerge::open(
        &crate::Context::default(),
        repo,
        false,
        None,
        None,
    )
    .ok();
    let (driver, marker_size) = path_merge
        .as_ref()
        .map_or((rgit_merge::Driver::Text, None), |pm| pm.driver(path, false));
    let mut opts = rgit_diff::merge::MergeOptions {
        style,
        marker_size: marker_size.unwrap_or(0),
        ours_label: b"ours",
        base_label: b"base",
        theirs_label: b"theirs",
        diff: rgit_diff::merge::merge_diff_options(),
        ..Default::default()
    };
    Ok(match (&driver, &path_merge) {
        (rgit_merge::Driver::Custom(name), Some(pm)) => {
            let input = rgit_merge::DriverInput {
                path,
                base: base_data,
                ours: ours_data,
                theirs: theirs_data,
                marker_size: marker_size.unwrap_or(rgit_diff::merge::DEFAULT_MARKER_SIZE),
                base_label: b"base",
                ours_label: b"ours",
                theirs_label: b"theirs",
            };
            pm.run(name, &input)?.0
        }
        // Binary content cannot be merged: ours stays (as in a merge).
        (rgit_merge::Driver::Binary, _) => ours_data.to_vec(),
        _ => {
            if driver == rgit_merge::Driver::Union {
                opts.favor = rgit_diff::merge::Favor::Union;
            }
            rgit_diff::merge::merge(base_data, ours_data, theirs_data, &opts)
                .map_or_else(|_| ours_data.to_vec(), |r| r.content)
        }
    })
}

/// The patch mode of `restore -p` and `checkout -p`: `tree` is the
/// source (`None`: the index), `index`/`worktree` what is restored.
pub(crate) fn patch_options(
    repo: &Repo,
    revs: &Revs,
    tree: Option<ObjectId>,
    index: bool,
    worktree: bool,
    paths: Vec<String>,
) -> Result<crate::interactive::Options, Die> {
    use crate::interactive::{Mode as PatchMode, Options};
    let objects = Objects::open(&repo.setup);
    let head_tree = revs
        .resolve("HEAD")
        .and_then(|h| tree_of(repo, &objects, &h));
    let mode = match tree {
        None => PatchMode::CheckoutIndex,
        Some(t) => {
            let head = head_tree == Some(t);
            match (index, worktree, head) {
                (true, true, true) => PatchMode::CheckoutHead,
                (true, true, false) => PatchMode::CheckoutRev,
                (true, false, true) => PatchMode::ResetHead,
                (true, false, false) => PatchMode::ResetRev,
                (false, _, true) => PatchMode::WorktreeHead,
                (false, _, false) => PatchMode::WorktreeRev,
            }
        }
    };
    let mut opts = Options::new(mode);
    if let Some(t) = tree {
        if !matches!(mode, PatchMode::CheckoutHead | PatchMode::ResetHead | PatchMode::WorktreeHead) {
            opts.rev = t.to_hex();
        }
    }
    opts.pathspec = paths;
    Ok(opts)
}

/// Resolves the `--source` tree-ish: "could not resolve" when it names
/// nothing, "unable to read tree" when it is no tree-ish.
pub(crate) fn resolve_source(repo: &Repo, revs: &Revs, objects: &Objects, name: &str) -> Result<ObjectId, Die> {
    let id = match revs.resolve(name) {
        Some(id) => id,
        None => super::switch::resolve_commit(revs, objects, name)
            .ok_or_else(|| Die::Fatal(msg::could_not_resolve(name)))?,
    };
    if id == ObjectId::empty_tree(repo.hash) {
        // The empty tree exists without being stored.
        return Ok(id);
    }
    tree_of(repo, objects, &id).ok_or_else(|| {
        let id = objects.peel(&id).unwrap_or(id);
        Die::Fatal(smsg::unable_to_read_tree(&id.to_hex()))
    })
}

#[allow(clippy::too_many_lines)]
pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let source = RefCell::new(None);
    let staged = Cell::new(false);
    let worktree = Cell::new(false);
    let ignore_unmerged = Cell::new(false);
    let overlay = Cell::new(false);
    let quiet = Cell::new(0);
    let recurse = Cell::new(None::<bool>);
    let progress = Cell::new(-1);
    let merge = Cell::new(false);
    let conflict = RefCell::new(None);
    let stage = Cell::new(0);
    let patch = Cell::new(false);
    let unified = Cell::new(crate::interactive::patch::UNSET);
    let inter_hunk = Cell::new(crate::interactive::patch::UNSET);
    let skip_worktree_bits = Cell::new(false);
    let from_file = RefCell::new(None);
    let file_nul = Cell::new(false);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::string('s', "source", &source, "tree-ish", msg::HELP_SOURCE),
            Opt::flag('S', "staged", &staged, msg::HELP_STAGED),
            Opt::flag('W', "worktree", &worktree, msg::HELP_WORKTREE),
            Opt::flag(None, "ignore-unmerged", &ignore_unmerged, msg::HELP_IGNORE_UNMERGED),
            Opt::flag(None, "overlay", &overlay, msg::HELP_OVERLAY),
            Opt::quiet(&quiet, smsg::HELP_QUIET),
            crate::recurse_submodules::option(&recurse, smsg::HELP_RECURSE),
            Opt::bool(None, "progress", &progress, smsg::HELP_PROGRESS),
            // `--conflict` implies `--merge`; `--no-merge` undoes both,
            // `--no-conflict` only the implied merge (t7201 41-44).
            Opt::callback('m', "merge", None, smsg::HELP_MERGE, |_, unset| {
                merge.set(!unset);
                if unset {
                    *conflict.borrow_mut() = None;
                }
                Ok(())
            })
            .noarg(),
            Opt::callback(None, "conflict", Some("style"), smsg::HELP_CONFLICT, |v, unset| {
                *conflict.borrow_mut() = (!unset).then(|| v.unwrap_or_default().to_owned());
                Ok(())
            }),
            Opt::set_int('2', "ours", &stage, smsg::HELP_OURS, 2).noneg(),
            Opt::set_int('3', "theirs", &stage, smsg::HELP_THEIRS, 3).noneg(),
            Opt::flag('p', "patch", &patch, rmsg::HELP_PATCH),
            Opt::integer('U', "unified", &unified, rmsg::HELP_UNIFIED).noneg(),
            Opt::integer(None, "inter-hunk-context", &inter_hunk, rmsg::HELP_INTER_HUNK).noneg(),
            Opt::flag(
                None,
                "ignore-skip-worktree-bits",
                &skip_worktree_bits,
                smsg::HELP_SKIP_WORKTREE_BITS,
            ),
            Opt::string(None, "pathspec-from-file", &from_file, "file", rmsg::HELP_PATHSPEC_FROM_FILE),
            Opt::flag(None, "pathspec-file-nul", &file_nul, rmsg::HELP_PATHSPEC_FILE_NUL),
        ],
    );
    let args = parser.parse(argv)?.args;
    drop(parser);
    check_conflict_style(conflict.borrow().as_deref())?;
    let from_file = from_file.borrow().clone();
    let merge = merge.get() || conflict.borrow().is_some();
    let stage = Stage::new(stage.get() as u8).filter(|s| s.is_conflict());

    if from_file.is_some() && !args.is_empty() {
        return Err(Die::Fatal(rmsg::FROM_FILE_WITH_ARGS.to_owned()));
    }
    if patch.get() {
        if from_file.is_some() {
            return Err(Die::Fatal(rmsg::FROM_FILE_WITH_PATCH.to_owned()));
        }
        if overlay.get() {
            return Err(Die::Fatal(msg::PATCH_WITH_OVERLAY.to_owned()));
        }
    }
    if file_nul.get() && from_file.is_none() {
        return Err(Die::Fatal(rmsg::FILE_NUL_WITHOUT_FROM_FILE.to_owned()));
    }
    crate::interactive::patch::check_options(
        patch.get(),
        unified.get(),
        inter_hunk.get(),
        false,
        "--patch",
    )?;
    crate::recurse_submodules::declare(recurse.get());

    let repo = Repo::open(ctx, Mode::Required)?;
    let objects = Objects::open(&repo.setup);
    let mut revs = Revs::from_config(ctx, &repo.setup, repo.config.clone())?;
    revs.use_commit_graph(&repo.setup);
    let staged = staged.get();
    // Without -S/-W, the work tree; -S alone restores only the index.
    let worktree = worktree.get() || !staged;
    let source_name = source.borrow().clone().or_else(|| staged.then(|| "HEAD".to_owned()));
    let tree = match &source_name {
        Some(name) => Some(resolve_source(&repo, &revs, &objects, name)?),
        None => None,
    };
    if patch.get() {
        let paths = match &from_file {
            Some(name) => read_pathspec_file(&repo, name, file_nul.get())?
                .into_iter()
                .map(|p| String::from_utf8_lossy(&p).into_owned())
                .collect(),
            None => args,
        };
        let opts = patch_options(&repo, &revs, tree, staged, worktree, paths)?;
        let mut opts = opts;
        opts.set_context(unified.get(), inter_hunk.get());
        crate::interactive::patch::run(ctx, &repo, &opts)?;
        return Ok(0);
    }
    let specs: Vec<Vec<u8>> = match &from_file {
        Some(name) => read_pathspec_file(&repo, name, file_nul.get())?,
        None => args.into_iter().map(String::into_bytes).collect(),
    };
    if specs.is_empty() {
        return Err(Die::Fatal(msg::NO_PATHS.to_owned()));
    }
    if stage.is_some() && merge {
        return Err(Die::Fatal(msg::INDEX_MODES.to_owned()));
    }
    if staged && stage.is_some() {
        return Err(Die::Fatal(msg::OURS_WITH_STAGED.to_owned()));
    }
    if staged && merge {
        return Err(Die::Fatal(msg::MERGE_WITH_STAGED.to_owned()));
    }
    if tree.is_some() && (stage.is_some() || merge) {
        return Err(Die::Fatal(msg::FROM_TREE.to_owned()));
    }
    checkout_paths(
        repository::pathspec_globals(ctx),
        &repo,
        &objects,
        &specs,
        &PathCheckout {
            how: rgit_porcelain::restore::PathCheckout {
                source: tree,
                worktree,
                index: staged,
                overlay: overlay.get(),
                stage,
                ignore_unmerged: ignore_unmerged.get(),
                ignore_skip_worktree: skip_worktree_bits.get(),
                quiet: quiet.get() > 0,
                merge: merge.then(|| conflict_style(&repo.config, conflict.borrow().as_deref())),
            },
            report: false,
        },
    )
}

impl rgit_porcelain::restore::Submodules for crate::recurse_submodules::Updater<'_> {
    fn active(&self, path: &[u8]) -> bool {
        rgit_unpack::Submodules::active(self, path)
    }

    fn refuse_symlinks(&self, path: &[u8]) {
        crate::recurse_submodules::Updater::refuse_symlinks(self, path);
    }

    fn update(&self, path: &[u8], id: &ObjectId) -> Result<(), String> {
        rgit_unpack::Submodules::update(self, path, None, Some(id), true).map_err(|e| e.to_string())
    }
}
