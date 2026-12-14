// SPDX-License-Identifier: MIT
//! `stash apply`, `stash pop` and `stash branch`: merging the stashed
//! work tree into the current state with the merge engine (base: the
//! commit the entry was made on; ours: the current index; theirs: the
//! stashed work tree), restoring the untracked files and, with
//! `--index`, the stashed index.

use rgit_hash::ObjectId;
use rgit_index::AddOptions;
use rgit_merge::{MergeResult, Options as MergeOptions};
use rgit_unpack::{Merge, Options as UnpackOptions, Porcelain, Worktree};
use rgit_worktree::stat::smudge_racy_entries;

use rgit_porcelain::stash::{self as ps, Out};

use super::{Info, drop_entry, get_info, open, parse, refresh_index, say};
use crate::commands::read_tree::{lock_failed, path_options, unpack_failed};
use crate::messages::stash as msg;
use crate::prelude::*;
use crate::repository::Repo;

/// Conflict marker labels.
pub(crate) struct Labels {
    ours: String,
    theirs: String,
    base: String,
}

impl Default for Labels {
    fn default() -> Self {
        Labels {
            ours: msg::LABEL_OURS.to_owned(),
            theirs: msg::LABEL_THEIRS.to_owned(),
            base: msg::LABEL_BASE.to_owned(),
        }
    }
}

use ps::Applied as Outcome;

pub(crate) fn apply_cmd(ctx: &mut Context, args: &[String], pop: bool) -> CmdResult {
    let quiet = Cell::new(0);
    let index = Cell::new(-1);
    let ours = RefCell::new(None);
    let theirs = RefCell::new(None);
    let base = RefCell::new(None);
    let mut opts = vec![
        Opt::quiet(&quiet, msg::HELP_QUIET),
        Opt::bool(None, "index", &index, msg::HELP_INDEX),
    ];
    if !pop {
        opts.push(Opt::string(
            None,
            "label-ours",
            &ours,
            "label",
            msg::HELP_LABEL_OURS,
        ));
        opts.push(Opt::string(
            None,
            "label-theirs",
            &theirs,
            "label",
            msg::HELP_LABEL_THEIRS,
        ));
        opts.push(Opt::string(
            None,
            "label-base",
            &base,
            "label",
            msg::HELP_LABEL_BASE,
        ));
    }
    let usage = if pop { msg::USAGE_POP } else { msg::USAGE_APPLY };
    let mut parser = Parser::new(&[usage], opts);
    let rest = match parse(&mut parser, args) {
        Ok(r) => r,
        Err(Die::Exit(0)) => return Ok(0),
        Err(e) => return Err(e),
    };
    drop(parser);
    let mut labels = Labels::default();
    if let Some(l) = ours.into_inner() {
        labels.ours = l;
    }
    if let Some(l) = theirs.into_inner() {
        labels.theirs = l;
    }
    if let Some(l) = base.into_inner() {
        labels.base = l;
    }
    let quiet = quiet.get() > 0;

    let mut repo = open(ctx)?;
    repo.work_tree()?;
    let info = get_info(&mut repo, &rest)?;
    if pop && !info.is_stash_ref {
        return Err(Die::Error(msg::not_stash_reference(&info.revision), 128));
    }
    let index = match index.get() {
        -1 => repo
            .config
            .bool("stash.index")
            .ok()
            .flatten()
            .unwrap_or(false),
        v => v > 0,
    };
    match do_apply(ctx, &repo, &info, index, quiet, &labels)? {
        Outcome::Clean => {
            if pop {
                drop_entry(&repo, &info, quiet)?;
            }
            Ok(0)
        }
        Outcome::Conflicts => {
            if pop {
                say(msg::ENTRY_KEPT);
            }
            Ok(1)
        }
        Outcome::Failed(code) => {
            if pop {
                say(msg::ENTRY_KEPT);
            }
            Err(Die::Exit(code))
        }
    }
}

/// `git stash branch <name> [<stash>]`.
pub(crate) fn branch(ctx: &mut Context, args: &[String]) -> CmdResult {
    let mut parser = Parser::new(&[msg::USAGE_BRANCH], vec![]);
    let rest = match parse(&mut parser, args) {
        Ok(r) => r,
        Err(Die::Exit(0)) => return Ok(0),
        Err(e) => return Err(e),
    };
    drop(parser);
    let Some(name) = rest.first() else {
        eprintln!("{}", msg::NO_BRANCH_NAME);
        return Err(Die::Exit(128));
    };
    let mut repo = open(ctx)?;
    repo.work_tree()?;
    let info = get_info(&mut repo, &rest[1..])?;
    let argv = [
        "checkout".to_owned(),
        "-b".to_owned(),
        name.clone(),
        info.b_commit.to_hex(),
    ];
    let code = match crate::commands::checkout::run(ctx, &argv) {
        Ok(code) => code,
        Err(e) => e.emit(),
    };
    if code != 0 {
        return Err(Die::Exit(code));
    }
    // The checkout changed HEAD and the index; read them again.
    let repo = open(ctx)?;
    match do_apply(ctx, &repo, &info, true, false, &Labels::default())? {
        Outcome::Clean => {
            if info.is_stash_ref {
                drop_entry(&repo, &info, false)?;
            }
            Ok(0)
        }
        Outcome::Conflicts => Ok(1),
        Outcome::Failed(code) => Err(Die::Exit(code)),
    }
}

/// Appends `reset: moving to HEAD` to the reflog of `HEAD`.
fn log_head_reset(repo: &Repo) {
    let objects = crate::refs_support::Objects::open(&repo.setup);
    let hooks = crate::refs_support::UpdateHooks::new(&repo.setup, &repo.config, &objects);
    if let Some(head) = repo.refs.resolve("HEAD") {
        let message = crate::messages::reset::moving_to("HEAD");
        hooks.log("HEAD", head, head, &message, false);
    }
}

fn index_tree(repo: &Repo) -> Option<ObjectId> {
    let (index, _) = repo.read_index_sparse().ok()?;
    rgit_commit::write_tree(repo.odb(), &index, &Default::default()).ok()
}

fn merge(
    repo: &Repo,
    base: ObjectId,
    ours: ObjectId,
    theirs: ObjectId,
    labels: &Labels,
) -> Result<MergeResult, Die> {
    let mut opts = MergeOptions {
        branch1: labels.ours.as_bytes().to_vec(),
        branch2: labels.theirs.as_bytes().to_vec(),
        ancestor: labels.base.as_bytes().to_vec(),
        style: crate::commands::merge_file::config_style(&repo.config)?,
        ..MergeOptions::default()
    };
    crate::commands::merge_tree::apply_rename_config(&repo.config, &mut opts);
    // Merge attributes, drivers and `merge.renormalize` apply like in a
    // merge.
    let renormalize = repo
        .config
        .bool("merge.renormalize")
        .ok()
        .flatten()
        .unwrap_or(false);
    opts.renormalize = renormalize;
    if let Ok(pm) = crate::commands::merge::attrs::RepoPathMerge::open(
        &crate::Context::default(),
        repo,
        renormalize,
        Some(&theirs),
        None,
    ) {
        opts.path_merge = Some(pm);
    }
    rgit_merge::merge_trees(repo.odb(), &base, &ours, &theirs, &opts)
        .map_err(|e| Die::from_error(&e))
}

/// The command line's side of [`rgit_porcelain::stash::apply`].
struct Steps<'a> {
    ctx: &'a mut Context,
    repo: &'a Repo,
    labels: &'a Labels,
}

impl ps::ApplySteps for Steps<'_> {
    type Error = Die;

    fn say(&mut self, to: Out, text: &[u8]) {
        use std::io::Write;
        match to {
            Out::Stdout => {
                let mut o = rgit_fs::stdio::stdout().lock();
                let _ = o.write_all(text);
                let _ = o.write_all(b"\n");
                let _ = o.flush();
            }
            Out::Stderr | Out::Error => {
                let mut e = crate::argv::stderr();
                if to == Out::Error {
                    let _ = e.write_all(b"error: ");
                }
                let _ = e.write_all(text);
                let _ = e.write_all(b"\n");
            }
        }
    }

    fn refresh(&mut self) -> Result<bool, Die> {
        Ok(refresh_index(self.repo).is_ok())
    }

    fn index_tree(&mut self) -> Result<Option<ObjectId>, Die> {
        Ok(index_tree(self.repo))
    }

    fn merge(&mut self, base: &ObjectId, ours: &ObjectId, theirs: &ObjectId) -> Result<MergeResult, Die> {
        merge(self.repo, *base, *ours, *theirs, self.labels)
    }

    fn log_head_reset(&mut self) {
        log_head_reset(self.repo);
    }

    fn checkout(&mut self, c_tree: &ObjectId, result: &MergeResult) -> Result<Option<i32>, Die> {
        Ok(checkout_result(self.repo, *c_tree, result)?.err())
    }

    fn auto_merge(&mut self, tree: &ObjectId) {
        let _ = rgit_refs::write_root_ref_file(
            &self.repo.setup.cwd.join(&self.repo.setup.git_dir),
            "AUTO_MERGE",
            format!("{}\n", tree.to_hex()).as_bytes(),
            self.repo.shared(),
        );
    }

    fn rerere(&mut self) -> Result<(), Die> {
        crate::commands::rerere::run(self.ctx, &["rerere".to_owned()]).map(|_| ())
    }

    fn restore_untracked(&mut self, u: &ObjectId) -> Result<bool, Die> {
        restore_untracked(self.repo, *u)
    }

    fn set_index(&mut self, tree: &ObjectId) -> Result<(), Die> {
        set_index(self.repo, *tree)
    }

    fn reset_index_keep_new(&mut self, c_tree: &ObjectId) -> Result<(), Die> {
        reset_index_keep_new(self.repo, *c_tree)
    }

    fn refresh_after(&mut self) {
        super::refresh_after(self.repo);
    }

    fn status(&mut self) -> Result<(), Die> {
        let _ = std::io::Write::flush(&mut rgit_fs::stdio::stdout());
        // Paths relative to the directory the command started in.
        let _ = std::env::set_current_dir(&self.repo.setup.original_cwd);
        let r = crate::commands::status::run(self.ctx, &["status".to_owned()]).map(|_| ());
        let _ = std::env::set_current_dir(&self.repo.setup.cwd);
        r
    }
}

fn do_apply(
    ctx: &mut Context,
    repo: &Repo,
    info: &Info,
    restore_index: bool,
    quiet: bool,
    labels: &Labels,
) -> Result<Outcome, Die> {
    let parts = ps::Parts {
        w: info.w,
        w_tree: info.w_tree,
        b_commit: info.b_commit,
        b_tree: info.b_tree,
        i_tree: info.i_tree,
        u_tree: info.u_tree,
    };
    let mut steps = Steps { ctx, repo, labels };
    ps::apply(
        &mut steps,
        &parts,
        ps::ApplyOptions {
            index: restore_index,
            quiet,
        },
    )
}

/// Moves the index and work tree from `c_tree` to the merge result,
/// leaving conflicted paths at stages 1 to 3. `Err(code)` when local
/// changes would be overwritten (the messages are printed).
fn checkout_result(
    repo: &Repo,
    c_tree: ObjectId,
    result: &MergeResult,
) -> Result<Result<(), i32>, Die> {
    let work_tree = repo.work_tree()?;
    let index_path = repo.setup.cwd.join(repo.index_path());
    let lock = rgit_fs::LockFile::acquire(&index_path, &repo.index_lock_options())
        .map_err(lock_failed)?;
    let (index, mtime) = repo.read_index_sparse()?;
    let checker = repo.checker(mtime)?;
    let mut excludes = crate::commands::add::build_excludes(repo, &work_tree);
    let wt = Worktree {
        root: &work_tree,
        checker: &checker,
        sink: &crate::callbacks::stderr_sink(),
    };
    let sparse_patterns = crate::sparse::load(repo);
    // Files the merge changes are written even outside the sparse
    // checkout (and stay visible), as git's merge does.
    let visible = match &sparse_patterns {
        Some(_) => changed_paths(repo, c_tree, result.tree)?,
        None => Vec::new(),
    };
    let sparse_dirs = crate::sparse_index::sparse_dirs();
    let mut opts = UnpackOptions {
        sparse: sparse_patterns.as_ref(),
        sparse_dirs: &sparse_dirs,
        visible: &visible,
        update: true,
        show_all_errors: true,
        paths: path_options(repo),
        excludes: Some(&mut excludes),
        ..UnpackOptions::default()
    };
    let merge = Merge::TwoWay {
        old: c_tree,
        new: result.tree,
    };
    let plan = match rgit_unpack::plan(repo.odb(), &index, &merge, Some(&wt), &mut opts) {
        Ok(p) => p,
        Err(rgit_unpack::Error::Rejected(r)) => {
            for m in r.porcelain_messages(Porcelain::Merge) {
                eprintln!("error: {m}");
            }
            if r.aborts() {
                eprintln!("{}", rgit_unpack::messages::ABORTING);
            }
            return Ok(Err(128));
        }
        Err(e) => return Err(unpack_failed(e)),
    };
    crate::sparse_index::unpacked();
    let conv = crate::convert::Converter::checkout(repo, plan.index())?;
    let applied = plan.apply(repo.odb(), &wt, &conv);
    crate::sparse::print_warnings(&applied.sparse_warnings, true);
    let mut index = applied.index;
    repo.converter()?.use_index(&index);
    if !result.clean {
        let entries = result
            .index_entries(repo.odb())
            .map_err(|e| Die::from_error(&e))?;
        for c in &result.conflicts {
            index.remove_path(&c.path);
        }
        for e in entries {
            if e.stage().is_conflict() {
                index
                    .add(
                        e,
                        AddOptions {
                            paths: crate::index_config::path_options(),
                            ok_to_replace: true,
                            skip_df_check: true,
                            ..Default::default()
                        },
                    )
                    .map_err(|e| Die::from_error(&e))?;
            }
        }
    }
    if let Some(reference) = mtime {
        let _ = smudge_racy_entries(&mut index, reference, &checker);
    }
    crate::switch_branch::write_index(repo, &index, lock)?;
    if !applied.errors.is_empty() {
        for e in &applied.errors {
            eprintln!("error: {e}");
        }
        return Ok(Err(128));
    }
    Ok(Ok(()))
}

/// Writes the files of the untracked tree `u` into the work tree
/// (`checkout-index --all` from an index of `u`); false when one of them
/// is in the way.
fn restore_untracked(repo: &Repo, u: ObjectId) -> Result<bool, Die> {
    let root = repo.work_tree()?;
    let entries = rgit_unpack::tree_entries(repo.odb(), &u).map_err(unpack_failed)?;
    let exists = |p: &[u8]| std::fs::symlink_metadata(crate::diff::collect::os_path(&root, p)).is_ok();
    let mut write = |entries: Vec<rgit_index::Entry>| -> Result<(), Die> {
        let mut index = rgit_index::Index::new(repo.hash);
        let mut paths = Vec::with_capacity(entries.len());
        for e in entries {
            paths.push(e.path().to_vec());
            index
                .add(
                    e,
                    AddOptions {
                        paths: crate::index_config::path_options(),
                        ok_to_replace: true,
                        ..Default::default()
                    },
                )
                .map_err(|e| Die::from_error(&e))?;
        }
        let conv = crate::convert::Converter::checkout(repo, &index)?;
        let symlinks = repo.config.bool("core.symlinks").ok().flatten().unwrap_or(true);
        rgit_porcelain::mv::write_entries(
            &root,
            &mut index,
            repo.odb(),
            &paths,
            &conv,
            symlinks,
            &crate::callbacks::stderr_sink(),
        );
        Ok(())
    };
    ps::restore_untracked(entries, &exists, &mut |m| eprintln!("{m}"), &mut write)
}

/// Without `--index`: the index goes back to `c_tree`, except that
/// files the stash added stay added.
fn reset_index_keep_new(repo: &Repo, c_tree: ObjectId) -> Result<(), Die> {
    let index_path = repo.setup.cwd.join(repo.index_path());
    let lock = rgit_fs::LockFile::acquire(&index_path, &repo.index_lock_options())
        .map_err(lock_failed)?;
    let (merged, mtime) = repo.read_index_sparse()?;
    let mut flat = crate::tree_changes::Flat::new();
    crate::tree_changes::flatten_tree_sparse(repo, &c_tree, &merged, &mut flat)?;
    let old: Vec<(Vec<u8>, u32, ObjectId)> = flat
        .into_iter()
        .map(|(p, s)| (p, s.mode, s.oid))
        .collect();
    let mut index =
        rgit_porcelain::stash::keep_new(&merged, old, crate::index_config::path_options())
            .map_err(crate::repo_objects::die)?;
    if let Some(reference) = mtime {
        let checker = repo.checker(mtime)?;
        let _ = smudge_racy_entries(&mut index, reference, &checker);
    }
    crate::switch_branch::write_index(repo, &index, lock)
}

/// The paths whose entries differ between trees `a` and `b`, sorted.
fn changed_paths(repo: &Repo, a: ObjectId, b: ObjectId) -> Result<Vec<Vec<u8>>, Die> {
    rgit_porcelain::stash::changed_paths(repo.odb(), &a, &b).map_err(unpack_failed)
}

/// With `--index`: the index becomes `tree` (stat data kept where the
/// entry does not change); the work tree is left alone.
fn set_index(repo: &Repo, tree: ObjectId) -> Result<(), Die> {
    let index_path = repo.setup.cwd.join(repo.index_path());
    let lock = rgit_fs::LockFile::acquire(&index_path, &repo.index_lock_options())
        .map_err(lock_failed)?;
    let (index, mtime) = repo.read_index()?;
    let sparse_patterns = crate::sparse::load(repo);
    let mut opts = UnpackOptions {
        sparse: sparse_patterns.as_ref(),
        reset: true,
        ..UnpackOptions::default()
    };
    let plan = rgit_unpack::plan(repo.odb(), &index, &Merge::OneWay(tree), None, &mut opts)
        .map_err(unpack_failed)?;
    let mut index = plan.into_index();
    if let Some(reference) = mtime {
        let checker = repo.checker(mtime)?;
        let _ = smudge_racy_entries(&mut index, reference, &checker);
    }
    crate::switch_branch::write_index(repo, &index, lock)
}
