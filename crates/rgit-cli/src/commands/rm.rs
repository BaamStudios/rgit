// SPDX-License-Identifier: MIT
//! `git rm` (Documentation/git-rm.adoc), basic slice: remove index entries
//! matching the pathspecs and (without `--cached`) their work tree files,
//! with the up-to-date checks against HEAD and the work tree. Options:
//! `--cached`, `-r`, `-f`, `-n`, `-q`, `--ignore-unmatch`.
//!
//! Submodules: a populated submodule counts as locally modified when it
//! has new commits, modified or untracked content. Without `--cached` its
//! directory is removed (an embedded `.git` directory is first moved to
//! `$GIT_DIR/modules/<name>`), and its section in `.gitmodules` is removed
//! and staged.
//!
//! `--pathspec-from-file`/`--pathspec-file-nul`. Without `--sparse`,
//! paths outside the sparse checkout (skip-worktree entries, and paths
//! outside the patterns) are left alone; pathspecs that only match such
//! paths are reported with the `updateSparsePath` advice.

use std::path::{Path, PathBuf};

use rgit_hash::ObjectId;
use rgit_index::Stage;
use rgit_object::{Object, ObjectKind};
use rgit_pathspec::{ParseOptions, Pathspec};
use rgit_worktree::stat::{Status, smudge_racy_entries};

use crate::messages::rm as msg;
use crate::prelude::*;
use crate::repo::Mode;
use crate::repository::{self, Repo};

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

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let dry_run = Cell::new(false);
    let quiet = Cell::new(false);
    let cached = Cell::new(false);
    let force = Cell::new(false);
    let recursive = Cell::new(false);
    let ignore_unmatch = Cell::new(false);
    let sparse = Cell::new(false);
    let from_file = RefCell::new(None::<String>);
    let file_nul = Cell::new(false);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::flag('n', "dry-run", &dry_run, msg::HELP_DRY_RUN),
            Opt::flag('q', "quiet", &quiet, msg::HELP_QUIET),
            Opt::flag(None, "cached", &cached, msg::HELP_CACHED),
            Opt::flag('f', "force", &force, msg::HELP_FORCE),
            Opt::flag('r', None, &recursive, msg::HELP_R),
            Opt::flag(None, "ignore-unmatch", &ignore_unmatch, msg::HELP_IGNORE_UNMATCH),
            Opt::flag(None, "sparse", &sparse, msg::HELP_SPARSE),
            Opt::string(
                None,
                "pathspec-from-file",
                &from_file,
                "file",
                crate::messages::reset::HELP_PATHSPEC_FROM_FILE,
            ),
            Opt::flag(
                None,
                "pathspec-file-nul",
                &file_nul,
                crate::messages::reset::HELP_PATHSPEC_FILE_NUL,
            ),
        ],
    );
    let mut args = parser.parse(argv)?.args;
    drop(parser);
    let from_file = from_file.into_inner();
    if from_file.is_some() && !args.is_empty() {
        return Err(Die::Fatal(crate::messages::reset::FROM_FILE_WITH_ARGS.to_owned()));
    }
    if file_nul.get() && from_file.is_none() {
        return Err(Die::Fatal(
            crate::messages::reset::FILE_NUL_WITHOUT_FROM_FILE.to_owned(),
        ));
    }
    let (dry_run, quiet, cached, force, recursive, ignore_unmatch) = (
        dry_run.get(),
        quiet.get(),
        cached.get(),
        force.get(),
        recursive.get(),
        ignore_unmatch.get(),
    );

    let mut repo = Repo::open(ctx, Mode::Required)?;
    let advisor = ctx.advisor(&repo.config)?;
    if let Some(name) = &from_file {
        args = super::restore::read_pathspec_file(&repo, name, file_nul.get())?
            .into_iter()
            .map(|p| String::from_utf8_lossy(&p).into_owned())
            .collect();
    }
    if args.is_empty() {
        return Err(Die::Fatal(msg::NO_PATHSPEC.to_string()));
    }
    let root = repo.work_tree()?;
    let opts = ParseOptions {
        prefix: repo.prefix(),
        root: Some(root.as_os_str().as_encoded_bytes().to_vec()),
        globals: repository::pathspec_globals(ctx),
        ..Default::default()
    };
    let pathspec = Pathspec::parse(&args, &opts).map_err(|e| Die::Fatal(e.to_string()))?;
    let (mut index, index_mtime) = repo.read_index_sparse()?;
    let checker = repo.checker(index_mtime)?;
    // A sparse index: pathspecs reaching into sparse directories need
    // their files, others see (and remove) the sparse directory entries.
    crate::sparse_index::expand_for_pathspec_in(&repo, &mut index, &pathspec)?;
    let view = if index.is_sparse() {
        None
    } else {
        crate::sparse_index::sparse_view(&index)
    };

    // Paths outside the sparse checkout stay without --sparse.
    let outside = crate::sparse::outside(&repo, sparse.get());
    let attr_tree = crate::attributes::PathspecAttrs::prepare(ctx, &mut repo, &pathspec)?;
    let selection = {
        let mut attrs =
            attr_tree.map(|t| crate::attributes::PathspecAttrs::new(&repo, &index, t));
        rgit_porcelain::rm::select_with(
            view.as_ref().unwrap_or(&index),
            &pathspec,
            &outside,
            recursive,
            ignore_unmatch,
            &mut |p, spec| attrs.as_mut().is_none_or(|a| a.check(p, spec)),
        )
        .map_err(|e| Die::Fatal(e.message()))?
    };
    let chosen = selection.chosen;
    let refused = selection.outside_sparse;

    // Submodules to remove from the work tree: an embedded repository
    // needs its name from `.gitmodules` to be moved away first.
    let gitlinks: Vec<Vec<u8>> = chosen
        .iter()
        .filter(|p| index.entries_for_path(p).iter().any(|e| e.mode.is_gitlink()))
        .cloned()
        .collect();
    // Removing a submodule edits `.gitmodules`; unstaged changes there
    // would be staged with it.
    if !gitlinks.is_empty() {
        if let Some(e) = index.get(rgit_submodule::GITMODULES.as_bytes(), Stage::MERGED) {
            if std::fs::symlink_metadata(root.join(rgit_submodule::GITMODULES)).is_ok()
                && matches!(
                    checker.check(e),
                    Ok(Status::Modified | Status::TypeChanged)
                )
            {
                return Err(Die::Fatal(msg::GITMODULES_UNSTAGED.to_owned()));
            }
        }
    }
    let gitmodules = if gitlinks.is_empty() || cached {
        None
    } else {
        Some(crate::submodules::load_gitmodules(&repo, Some(&index))?)
    };
    if let Some(gm) = &gitmodules {
        for p in &gitlinks {
            let dot_git = os_path(&root, p).join(".git");
            if std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_dir())
                && gm.by_path(p).is_none()
            {
                return Err(Die::Fatal(crate::messages::submodule::no_name_for(&lossy(p))));
            }
        }
        // Embedded git directories move to `.git/modules` first (also when
        // a check below fails).
        for p in &gitlinks {
            if let Some(sub) = gm.by_path(p) {
                crate::submodules::absorb_git_dir(&repo, &os_path(&root, p), &sub.name, Some(p))?;
            }
        }
    }
    if !force {
        let head_tree = repo
            .resolve("HEAD")
            .map(|id| repo.peel_to(id, ObjectKind::Tree));
        // Only the paths chosen are looked up (the trees along them).
        let mut head_lookup = head_tree.map(|tree| {
            let mut read = |t: &ObjectId| match repo.read_object(t) {
                Some(Object::Tree(t)) => Some(t),
                _ => None,
            };
            move |path: &[u8]| {
                tree.as_ref()
                    .and_then(|tree| rgit_porcelain::rm::tree_lookup(&mut read, tree, path))
            }
        });
        let mut submodule_changed = |path: &[u8], id: &ObjectId| {
            crate::submodules::worktree_state(
                &os_path(&root, path),
                id,
                repo.hash,
                rgit_submodule::Ignore::None,
                true,
            )
            .changed()
        };
        let problems = rgit_porcelain::rm::check(
            &mut rgit_porcelain::rm::CheckContext {
                root: &root,
                head: head_lookup
                    .as_mut()
                    .map(|f| f as &mut dyn FnMut(&[u8]) -> Option<ObjectId>),
                checker: &checker,
                cached,
                submodule_changed: &mut submodule_changed,
            },
            &index,
            &chosen,
        )
        .map_err(crate::repo_objects::die)?;
        for (k, paths) in &problems {
            let hints = advisor.enabled(Advice::RmHints).map_err(Die::Fatal)?;
            eprintln!("error: {}", msg::problem(*k, paths, cached, hints));
        }
        if !problems.is_empty() {
            return Ok(1);
        }
    }

    let code = if refused.is_empty() || ignore_unmatch {
        0
    } else {
        crate::sparse::report_outside(&advisor, &refused)?;
        1
    };
    if !quiet {
        let mut out = String::new();
        for p in &chosen {
            out.push_str(&msg::rm(&lossy(p)));
            out.push('\n');
        }
        print!("{out}");
    }
    if dry_run || chosen.is_empty() {
        return Ok(code);
    }
    rgit_porcelain::rm::remove_from_index(&mut index, &chosen);
    let cwd = rgit_fs::path::canonicalize(os_path(&root, &repo.prefix())).ok();
    // `.gitmodules` removed in the same call stays removed: its sections are
    // not edited and it is not staged again.
    let gitmodules_removed = chosen
        .iter()
        .any(|p| p.as_slice() == rgit_submodule::GITMODULES.as_bytes());
    if let Some(gm) = &gitmodules {
        let mut changed = false;
        for p in &gitlinks {
            let dir = os_path(&root, p);
            if let Some(sub) = gm.by_path(p) {
                crate::submodules::absorb_git_dir(&repo, &dir, &sub.name, None)?;
                // Without --force the directory rm was started in is only
                // emptied, and nothing else changes.
                if !force && rgit_fs::cwd::is_startup_dir(&dir) {
                    rgit_porcelain::rm::empty_dir(&dir);
                    return Err(Die::Fatal(msg::could_not_remove(&lossy(p))));
                }
                if !gitmodules_removed {
                    changed |= crate::submodules::remove_section(&repo, &sub.name)?;
                }
            } else if root.join(rgit_submodule::GITMODULES).exists() {
                eprintln!("warning: {}", msg::no_gitmodules_section(&lossy(p)));
            }
            if dir.join(".git").exists() {
                let _ = std::fs::remove_dir_all(&dir);
            } else {
                let _ = std::fs::remove_dir(&dir);
            }
        }
        if changed {
            crate::submodules::stage_gitmodules(&repo, &mut index)?;
        }
    }
    if !cached {
        if let Err((p, err)) = rgit_porcelain::rm::remove_files(&root, &chosen, cwd.as_deref()) {
            // git stops at the first failure and keeps the index.
            return Err(Die::Fatal(msg::unlink_failed(
                &lossy(&p),
                &crate::global::strerror(&err),
            )));
        }
    }
    if let Some(reference) = index_mtime {
        let _ = smudge_racy_entries(&mut index, reference, &checker);
    }
    let path = repo.setup.cwd.join(repo.index_path());
    let opts = crate::index_config::write_options(&repo.config, &index)?;
    crate::sparse_index::write_file(&index, &path, &repo.index_lock_options(), &opts)
        .map_err(|e| Die::Fatal(e.to_string()))?;
    Ok(code)
}
