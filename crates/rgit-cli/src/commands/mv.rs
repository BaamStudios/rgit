// SPDX-License-Identifier: MIT
//! `git mv` (Documentation/git-mv.adoc): move or rename files, symbolic
//! links and directories in the work tree and the index. Options `-f`,
//! `-k`, `-n`, `-v`; `--sparse` is accepted.
//!
//! Behaviour determined against the reference git (spec gaps of the
//! documentation, see issue #41):
//!
//! - All sources are checked before anything moves. A failed check is
//!   fatal (`<reason>, source=<src>, destination=<dst>`), or with `-k` the
//!   source is skipped silently.
//! - A tracked directory moves as a whole (untracked files included); its
//!   index entries are appended to the list of moves and checked after the
//!   given sources. Empty leading directories of a source stay.
//! - With `-n`, every checked move prints `Checking rename of ...`; with
//!   `-n` or `-v`, every move prints `Renaming ...`.
//! - With `-k`, a failing `rename()` is ignored and the index is updated
//!   as if it had worked. Deliberate difference: when a directory cannot
//!   be renamed (for example because the destination's parent is missing),
//!   the reference git (2.56) also deletes the source directory, untracked
//!   files included; rgit leaves the work tree alone.
//! - Index entries keep their object, mode and flags; the cached stat data
//!   is refreshed when the moved file still matches the entry.
//!
//! - A submodule (gitlink) moves like a file; its `.git` file and the
//!   `core.worktree` of an absorbed git directory are rewritten for the new
//!   place, and its `path` in `.gitmodules` is changed and staged.
//!
//! Sparse checkouts (git-mv(1) `--sparse`): without `--sparse`, a source
//! outside the sparse checkout (skip-worktree, or outside the patterns)
//! and a destination outside the patterns are refused and listed with the
//! `updateSparsePath` advice (with `-k` the move is just skipped). With
//! `--sparse`, a skip-worktree source moving into the checkout gets its
//! file written, and a clean file moving out of it is removed and marked
//! skip-worktree; a modified one stays and is reported.

use rgit_porcelain::mv::{self as pm, MoveOptions, Report};
use rgit_worktree::stat::{Status, smudge_racy_entries};

use crate::messages::mv as msg;
use crate::prelude::*;
use crate::repo::Mode;
use crate::repository::Repo;

fn lossy(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let verbose = Cell::new(false);
    let dry_run = Cell::new(false);
    let force = Cell::new(false);
    let keep_going = Cell::new(false);
    let sparse = Cell::new(false);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::flag('v', "verbose", &verbose, msg::HELP_VERBOSE),
            Opt::flag('n', "dry-run", &dry_run, msg::HELP_DRY_RUN),
            Opt::flag('f', "force", &force, msg::HELP_FORCE),
            Opt::flag('k', None, &keep_going, msg::HELP_K),
            Opt::flag(None, "sparse", &sparse, msg::HELP_SPARSE),
        ],
    );
    let args = parser.parse(argv)?.args;
    if args.len() < 2 {
        return Err(Die::Output(parser.usage_error()));
    }
    drop(parser);
    let options = MoveOptions {
        force: force.get(),
        keep_going: keep_going.get(),
        dry_run: dry_run.get(),
        verbose: verbose.get(),
        sparse: sparse.get(),
    };

    let repo = Repo::open(ctx, Mode::Required)?;
    let root = repo.work_tree()?;
    let index_path = repo.setup.cwd.join(repo.index_path());
    let mut lock = rgit_fs::LockFile::acquire(&index_path, &repo.index_lock_options())
        .map_err(|e| {
            if let Some(w) = e.warning() {
                eprintln!("warning: {w}");
            }
            Die::Fatal(e.to_string())
        })?;
    let (mut index, index_mtime) = repo.read_index()?;
    let sparse_dirs = crate::sparse_index::sparse_dirs();
    // Moving needs the files of every sparse directory.
    crate::sparse_index::ensure_full();
    let checker = repo.checker(index_mtime)?;
    let patterns = crate::sparse::load(&repo);
    let advisor = ctx.advisor(&repo.config)?;

    let root_shown = lossy(root.as_os_str().as_encoded_bytes());
    let normalize = |arg: &String| -> Result<Vec<u8>, Die> {
        repo.prefix_path(&crate::argv::bytes(arg))
            .map_err(|()| Die::Fatal(msg::outside_repository(arg, &root_shown)))
    };
    let (dest_arg, src_args) = args.split_last().expect("two arguments");
    let mut sources = Vec::with_capacity(src_args.len());
    for a in src_args {
        sources.push(pm::trim_slashes(&normalize(a)?).to_vec());
    }
    let dest = normalize(dest_arg)?;

    let cx = pm::Context {
        root: &root,
        patterns: patterns.as_ref(),
        ignore_case: repo.ignore_case(),
        options,
        sparse_dirs: &sparse_dirs,
    };
    let mut out = rgit_fs::stdio::stdout().lock();
    let mut report = |r: Report<'_>| {
        use std::io::Write;
        match r {
            Report::Checking(m) => {
                let _ = writeln!(out, "{}", msg::checking(&lossy(&m.src), &lossy(&m.dst)));
                let _ = out.flush();
            }
            Report::Overwriting(dst) => eprintln!("warning: {}", msg::overwriting(&lossy(dst))),
            Report::Renaming(m) => {
                let _ = writeln!(out, "{}", msg::renaming(&lossy(&m.src), &lossy(&m.dst)));
            }
        }
    };
    let mut plan = pm::plan(&cx, &index, sources, &dest, &mut report)
        .map_err(|e| Die::Fatal(e.message()))?;
    if !plan.outside_sparse.is_empty() {
        crate::sparse::report_outside(&advisor, &plan.outside_sparse)?;
        if !options.keep_going {
            return Ok(1);
        }
        plan.drop_refused();
    }
    plan.check_parents().map_err(|e| Die::Fatal(e.message()))?;

    // Moving a submodule edits `.gitmodules`; unstaged changes there
    // would be staged with it.
    if plan.moves_gitlink(&index) {
        if let Some(e) = index.get(rgit_submodule::GITMODULES.as_bytes(), rgit_index::Stage::MERGED) {
            if std::fs::symlink_metadata(root.join(rgit_submodule::GITMODULES)).is_ok()
                && matches!(checker.check(e), Ok(Status::Modified | Status::TypeChanged))
            {
                return Err(Die::Fatal(
                    crate::messages::rm::GITMODULES_UNSTAGED.to_owned(),
                ));
            }
        }
    }

    let sink = crate::callbacks::stderr_sink();
    let done = pm::execute(
        &cx,
        &plan,
        &mut index,
        &checker,
        crate::index_config::path_options(),
        &sink,
        &mut report,
    )
    .map_err(|e| Die::Fatal(e.message()))?;
    drop(out);
    if options.dry_run {
        lock.rollback();
        return Ok(0);
    }
    if !done.to_write.is_empty() {
        let conv = crate::convert::Converter::checkout(&repo, &index)?;
        let symlinks = checker.options().symlinks;
        pm::write_entries(&root, &mut index, repo.odb(), &done.to_write, &conv, symlinks, &sink);
    }
    if !done.dirty.is_empty() {
        let mut text = String::from(msg::DIRTY_OUTSIDE_HEADER);
        text.push('\n');
        for d in &done.dirty {
            text.push_str(&lossy(d));
            text.push('\n');
        }
        eprint!("{text}");
        advisor
            .advise(Advice::UpdateSparsePath, msg::DIRTY_OUTSIDE_HINT)
            .map_err(Die::Fatal)?;
    }
    for (src, dst) in &done.moved_links {
        crate::submodules::moved(&repo, &mut index, src, dst)?;
    }
    if let Some(reference) = index_mtime {
        let _ = smudge_racy_entries(&mut index, reference, &checker);
    }
    let opts = crate::index_config::write_options(&repo.config, &index)?;
    crate::sparse_index::write_locked(&index, &mut lock, &opts)
        .and_then(|()| lock.commit())
        .map_err(|e| Die::Fatal(e.to_string()))?;
    Ok(0)
}
