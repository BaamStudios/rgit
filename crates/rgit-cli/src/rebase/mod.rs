// SPDX-License-Identifier: MIT
//! `git rebase` with the merge back end (Documentation/git-rebase.adoc,
//! config/rebase.adoc, config/sequencer.adoc): #154, and the interactive
//! rebase on the same state and todo list (#155).
//!
//! - Choosing the commits: `<upstream>..<branch>` without merges, oldest
//!   first, dropping commits whose change is already upstream (patch
//!   equivalence, [`crate::patch_id`]) unless `--reapply-cherry-picks`, and
//!   commits that start empty with `--no-keep-empty`; `--onto`,
//!   `--keep-base`, `--root`, `--fork-point` and the configured upstream;
//! - "up to date" and fast-forward detection, `--force-rebase`;
//! - replaying the commits like `cherry-pick` (the merge, the two-way
//!   update of the index and work tree and the conflict stages come from
//!   [`crate::sequencer`]), the original author, `--signoff`,
//!   `--committer-date-is-author-date`, `--reset-author-date`, `--empty`,
//!   signing with `-S[<keyid>]`, `--no-gpg-sign` and `commit.gpgSign`
//!   ([`crate::signing`], state file `gpg_sign_opt`);
//! - the state in `.git/rebase-merge/` in git's layout (`head-name`,
//!   `onto`, `orig-head`, `git-rebase-todo`, `done`, `msgnum`, `end`,
//!   `message`, `author-script`, `stopped-sha`, `patch`, option files),
//!   `REBASE_HEAD`, `MERGE_MSG`, `AUTO_MERGE`, `ORIG_HEAD` and the
//!   reflog messages `rebase (start|pick|continue|finish|abort)`;
//! - `--continue`, `--skip`, `--abort`, `--quit`, `--autostash`, the
//!   `pre-rebase` and `post-rewrite` hooks;
//! - the interactive machinery: the todo list ([`todo`]) with all its
//!   commands, the sequence editor (`-i`, `--edit-todo`, the help below
//!   the list, `git-rebase-todo.backup`, `rebase.abbreviateCommands`,
//!   `rebase.instructionFormat`, `rebase.missingCommitsCheck`),
//!   `--autosquash`, `--exec`, `--reschedule-failed-exec`, `reword`,
//!   `edit`, `break`, `squash`/`fixup [-C|-c]` chains with their message
//!   template, `label`/`reset`/`merge` (octopus merges and merge
//!   strategies other than `ort` through a `merge` child), `--update-refs`
//!   ([`update_refs`]) and the todo list of `--rebase-merges`
//!   ([`merges`]).
//!
//! The behaviour was derived from the documentation and differential
//! tests against the `git` binary (`tests/rebase.rs`,
//! `tests/rebase_interactive.rs`).
//!
//! [`start`], [`continue_rebase`], [`skip`], [`abort`], [`quit`] and
//! [`edit_todo`] are the entry points for `git rebase` and
//! `git pull --rebase`.

use crate::argv::CommandArgs as _;
mod apply;
mod merges;
pub(crate) mod todo;
mod update_refs;

use std::collections::HashSet;
use std::io::Write as _;
use std::path::{Path, PathBuf};

use rgit_hash::ObjectId;
use rgit_hook::{Input, RunOptions};
use rgit_ident::ident::Role;
use rgit_object::{Commit, Object, ObjectKind, Signature};
use rgit_refs::{RefUpdate, Transaction};

use crate::messages::rebase as msg;
use crate::messages::sequencer as seqmsg;
use crate::prelude::*;
use crate::refs_support::{self, Objects, UpdateHooks};
use crate::repo::Mode;
use crate::repository::Repo;
use crate::sequencer::{self, Fail};
use crate::signing::{self, Sign, SignError};
use rgit_porcelain::sequencer::steps::{self, CURRENT_FIXUPS, MESSAGE_SQUASH, SQUASH_FIRST};
use rgit_porcelain::sequencer::{
    self as sequencer_state, author_script, engine, parse_quoted_list, sq_quote,
};

/// What happens to commits that become empty (`--empty`).
pub use rgit_porcelain::sequencer::steps::Empty;

/// The options of a new rebase.
#[derive(Debug, Clone, Default)]
pub struct Options {
    /// `<upstream>` as given; `None` uses the configured upstream.
    pub upstream: Option<String>,
    /// `<branch>`: switch to it first.
    pub branch: Option<String>,
    /// `--onto <newbase>`.
    pub onto: Option<String>,
    pub keep_base: bool,
    pub root: bool,
    /// `--[no-]fork-point`; `None`: on when `<upstream>` is not given.
    pub fork_point: Option<bool>,
    /// `--force-rebase`, `--no-ff`.
    pub force: bool,
    pub quiet: bool,
    pub verbose: bool,
    /// `--[no-]stat`; `None`: `rebase.stat`.
    pub stat: Option<bool>,
    pub no_verify: bool,
    pub signoff: bool,
    pub committer_date_is_author_date: bool,
    /// `--reset-author-date`, `--ignore-date`.
    pub ignore_date: bool,
    /// `--empty`; `None`: drop.
    pub empty: Option<Empty>,
    pub no_keep_empty: bool,
    /// `--[no-]reapply-cherry-picks`; `None`: on with `--keep-base`.
    pub reapply_cherry_picks: Option<bool>,
    pub strategy: Option<String>,
    pub xopts: Vec<String>,
    /// `--[no-]autostash`; `None`: `rebase.autoStash`.
    pub autostash: Option<bool>,
    /// `-i`: let the user edit the todo list (sequence editor).
    pub interactive: bool,
    /// `--exec <cmd>`, in order.
    pub exec: Vec<String>,
    /// `--[no-]autosquash`; `None`: `rebase.autoSquash` with `-i`.
    pub autosquash: Option<bool>,
    /// `--[no-]rebase-merges[=<mode>]`; `None`: `rebase.rebaseMerges`.
    pub rebase_merges: Option<RebaseMerges>,
    /// `--[no-]reschedule-failed-exec`; `None`: `rebase.rescheduleFailedExec`.
    pub reschedule_failed_exec: Option<bool>,
    /// `-S[<keyid>]` (`Some(Some(_))`), `--no-gpg-sign` (`Some(None)`);
    /// `None`: `commit.gpgSign`.
    pub gpg_sign: Option<Option<Sign>>,
    /// `--[no-]update-refs`; `None`: `rebase.updateRefs`.
    pub update_refs: Option<bool>,
    /// The apply back end (`--apply`, `-C`, `--whitespace`).
    pub apply: bool,
    /// Options for its `am` (`-C<n>`, `--whitespace=`, `--ignore-whitespace`).
    pub am_opts: Vec<String>,
    /// `--trailer <trailer>`: added to every replayed commit.
    pub trailers: Vec<String>,
    /// `--[no-]rerere-autoupdate`.
    pub rerere_autoupdate: Option<bool>,
}

/// `--rebase-merges[=<mode>]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RebaseMerges {
    Off,
    NoRebaseCousins,
    RebaseCousins,
}

impl RebaseMerges {
    /// The mode named by `value` (`--rebase-merges=<mode>`,
    /// `rebase.rebaseMerges`).
    pub fn parse(value: &str) -> Option<RebaseMerges> {
        match value {
            "" | "no-rebase-cousins" => Some(RebaseMerges::NoRebaseCousins),
            "rebase-cousins" => Some(RebaseMerges::RebaseCousins),
            _ => None,
        }
    }
}

/// The state of a rebase in progress (`.git/rebase-merge`).
#[derive(Debug, Clone)]
struct State {
    /// `refs/heads/<branch>` or `detached HEAD`.
    head_name: String,
    onto: ObjectId,
    orig_head: ObjectId,
    quiet: bool,
    verbose: bool,
    signoff: bool,
    cdate_is_adate: bool,
    ignore_date: bool,
    empty: Empty,
    strategy: Option<String>,
    xopts: Vec<String>,
    autostash: Option<String>,
    squash_onto: Option<ObjectId>,
    force: bool,
    reschedule_failed_exec: bool,
    /// Sign the new commits (`gpg_sign_opt`).
    gpg_sign: Option<Sign>,
    /// `--trailer`s (state file `trailer`, one per line).
    trailers: Vec<String>,
    /// `--[no-]rerere-autoupdate` (state file `allow_rerere_autoupdate`).
    rerere: Option<bool>,
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn io_die(e: std::io::Error) -> Die {
    Die::from_error(&e)
}

fn fail_die(f: Fail) -> Die {
    match f {
        Fail::Error(m) => Die::Error(m, 1),
        Fail::Printed => Die::Exit(1),
        Fail::Die(d) => d,
    }
}

/// The absolute git directory of `repo`.
fn git_dir(repo: &Repo) -> PathBuf {
    repo.setup.cwd.join(&repo.setup.git_dir)
}

fn state_dir(repo: &Repo) -> PathBuf {
    git_dir(repo).join("rebase-merge")
}

/// The state directory of a rebase with the apply back end (started by
/// git), if one is in progress. `git am` uses the same directory without
/// the `rebasing` marker.
fn apply_state_dir(repo: &Repo) -> Option<PathBuf> {
    let dir = git_dir(repo).join("rebase-apply");
    dir.join("rebasing").exists().then_some(dir)
}

/// Whether a rebase with the merge back end is in progress.
pub fn in_progress(git_dir: &Path) -> bool {
    git_dir.join("rebase-merge").is_dir()
}

/// The reflog action: `GIT_REFLOG_ACTION` or `rebase`.
fn reflog_action() -> String {
    crate::argv::env_string("GIT_REFLOG_ACTION")
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| "rebase".to_owned())
}

fn parse_oid(repo: &Repo, text: &str) -> Option<ObjectId> {
    ObjectId::from_hex(repo.hash, text.trim().as_bytes()).ok()
}

/// Checks that `author-script` names the author's name, email and date
/// exactly once each and nothing else.
fn check_author_script(path: &Path) -> Result<(), String> {
    const KEYS: [&str; 3] = ["GIT_AUTHOR_NAME", "GIT_AUTHOR_EMAIL", "GIT_AUTHOR_DATE"];
    let mut seen = [false; 3];
    for (k, _) in read_author_script(path) {
        let Some(i) = KEYS.iter().position(|x| *x == k) else {
            return Err(msg::unknown_author_variable(&k));
        };
        if seen[i] {
            return Err(msg::author_variable_twice(&k));
        }
        seen[i] = true;
    }
    match seen.iter().position(|s| !s) {
        Some(i) => Err(msg::missing_author_variable(KEYS[i])),
        None => Ok(()),
    }
}

fn read_author_script(path: &Path) -> Vec<(String, String)> {
    rgit_porcelain::sequencer::parse_author_script(&read_text(path).unwrap_or_default())
}

/// The current time in the local time zone (`--reset-author-date`).
fn now() -> rgit_object::Time {
    steps::now()
}

/// The commit `name` names, if any.
fn resolve_commit(repo: &mut Repo, name: &str) -> Option<ObjectId> {
    let id = repo.resolve(name)?;
    repo.peel_to(id, ObjectKind::Commit)
}

/// The commit a todo line names, and whether it is a merge.
fn resolve_named(repo: &mut Repo, name: &str) -> Option<todo::Named> {
    let id = resolve_commit(repo, name)?;
    let merge = matches!(repo.read_object(&id), Some(Object::Commit(c))
        if c.parents().unwrap_or_default().len() > 1);
    Some(todo::Named { id, merge })
}

/// Prints the lines of a todo list that could not be parsed.
fn print_bad(ctx: &Context, repo: &Repo, bad: &[todo::BadLine]) -> Result<(), Die> {
    let advisor = ctx.advisor(&repo.config)?;
    let advise = |h: &str| {
        let _ = advisor.advise(Advice::RebaseTodoError, h);
    };
    for b in bad {
        todo::print_bad_line(b, &advise);
    }
    Ok(())
}

fn commits_of(repo: &Repo) -> rgit_merge::ObjectCommits<'_> {
    let shallow = read_text(repo.setup.common_dir.join("shallow"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| ObjectId::from_hex(repo.hash, l.trim().as_bytes()).ok())
        .collect();
    let len = repo.default_abbrev();
    rgit_merge::ObjectCommits {
        objects: repo.odb(),
        shallow,
        label: Box::new(move |id| repo.abbrev(id, len).into_bytes()),
        graph: repo.merge_graph(),
    }
}

fn merge_bases(repo: &Repo, a: &ObjectId, b: &ObjectId) -> Result<Vec<ObjectId>, Die> {
    let commits = commits_of(repo);
    rgit_merge::merge_bases(&commits, a, b).map_err(|e| Die::from_error(&e))
}

fn is_ancestor(repo: &Repo, a: &ObjectId, b: &ObjectId) -> Result<bool, Die> {
    Ok(a == b || merge_bases(repo, a, b)?.contains(a))
}

/// `--onto`: a commit, or `A...B` for the single merge base of `A` and
/// `B` (either defaults to `HEAD`).
fn resolve_onto(repo: &mut Repo, name: &str) -> Result<ObjectId, Die> {
    if let Some((a, b)) = name.split_once("...") {
        let a = if a.is_empty() { "HEAD" } else { a };
        let b = if b.is_empty() { "HEAD" } else { b };
        let (Some(a), Some(b)) = (resolve_commit(repo, a), resolve_commit(repo, b)) else {
            return Err(Die::Fatal(msg::invalid_onto(name)));
        };
        let bases = merge_bases(repo, &a, &b)?;
        if bases.len() != 1 {
            return Err(Die::Fatal(msg::need_one_merge_base(name)));
        }
        return Ok(bases[0]);
    }
    resolve_commit(repo, name).ok_or_else(|| Die::Fatal(msg::invalid_onto(name)))
}

/// The commits of a revision walk (`rev-list` arguments), oldest first.
fn walk(ctx: &Context, args: &[String]) -> Result<Vec<ObjectId>, Die> {
    let mut all = vec!["--do-walk".to_owned()];
    all.extend(args.iter().cloned());
    Ok(crate::history::sequencer_commits(ctx, &all, true)?.commits)
}

/// `merge-base --fork-point <ref> <head>`: the newest entry of `<ref>`'s
/// reflog (or its current value) that is an ancestor of `head`. The old
/// value of an entry counts too, so a ref whose reflog starts with an
/// update (not its creation) still knows where it was before.
pub(crate) fn fork_point(
    repo: &Repo,
    refname: &str,
    head: &ObjectId,
) -> Result<Option<ObjectId>, Die> {
    let text =
        rgit_refs::reflog::FilesReflog::new(&repo.setup.git_dir, &repo.setup.common_dir, repo.hash)
            .read_raw(refname)
            .ok()
            .flatten()
            .unwrap_or_default();
    rgit_porcelain::history::fork_point(
        repo.refs.resolve(refname),
        &text,
        repo.hash,
        head,
        |c| matches!(repo.read_object(c), Some(Object::Commit(_))),
        |a, b| is_ancestor(repo, a, b),
    )
}

/// Whether the index or the work tree differ from `HEAD`: (unstaged,
/// uncommitted).
fn local_changes(repo: &mut Repo) -> Result<(bool, bool), Die> {
    let head = sequencer::head_commit(repo);
    let (mut index, mtime) = repo.read_index_sparse()?;
    let checker = repo.checker(mtime)?;
    // Like git's refresh: fresh stat data for touched files, racily clean
    // entries smudged, and the index written when that changed anything.
    let before: Vec<_> = index.entries().iter().map(|e| e.stat).collect();
    crate::switch_branch::refresh_stat(&mut index, &checker);
    let smudged = mtime.map_or(0, |t| {
        rgit_worktree::stat::smudge_racy_entries(&mut index, t, &checker).unwrap_or(0)
    });
    let path = repo.setup.cwd.join(repo.index_path());
    if smudged > 0 || index.entries().iter().map(|e| e.stat).ne(before) {
        if let Ok(opts) = crate::index_config::write_options(&repo.config, &index) {
            // A failure to write is not reported, except that a lock whose
            // permission bits could not be fixed says so.
            if let Err(e) =
                crate::sparse_index::write_file(&index, &path, &repo.index_lock_options(), &opts)
            {
                crate::argv::noted(&e, String::new());
            }
        }
    } else {
        // git takes the lock for its refresh whether or not it writes.
        match rgit_fs::LockFile::acquire(&path, &repo.index_lock_options()) {
            Ok(lock) => lock.rollback(),
            Err(e) => {
                crate::argv::noted(&e, String::new());
            }
        }
    }
    let staged = match head {
        Some(h) => {
            let tree = sequencer::tree_of(repo, &h).map_err(fail_die)?;
            !sequencer::index_matches_tree(repo, &index, &tree)?
        }
        None => !index.entries().is_empty(),
    };
    let mut unstaged = false;
    for e in index.entries() {
        if e.stage().is_conflict() {
            unstaged = true;
            break;
        }
        // Sparse directories are outside the cone: nothing to compare.
        if e.mode.is_gitlink() || e.mode.is_dir() {
            continue;
        }
        match checker.check(e) {
            Ok(rgit_worktree::stat::Status::Unchanged | rgit_worktree::stat::Status::StatOnly) => {}
            _ => {
                unstaged = true;
                break;
            }
        }
    }
    Ok((unstaged, staged))
}

// ----------------------------------------------------------------------
// Reference updates.

fn ref_tx(ctx: &Context, repo: &Repo, update: RefUpdate, symbolic_head: bool) -> Result<(), Die> {
    let setup = &repo.setup;
    let config = refs_support::load_config(ctx, setup)?;
    let store = refs_support::ref_store(setup, &config);
    let objects = Objects::open(setup);
    let mut hooks = UpdateHooks::new(setup, &config, &objects);
    if symbolic_head {
        hooks.mark_symbolic("HEAD");
    }
    let mut tx = Transaction::new(&store);
    tx.push(update)
        .and_then(|()| tx.commit(&mut hooks))
        .map_err(|e| Die::from_error(&e))
}

/// Detaches `HEAD` at `new`.
fn detach_head(ctx: &Context, repo: &Repo, new: ObjectId, message: &str) -> Result<(), Die> {
    ref_tx(
        ctx,
        repo,
        RefUpdate::update("HEAD", new, None)
            .no_deref(true)
            .message(message.to_owned()),
        false,
    )
}

/// Points `HEAD` at the branch `full`.
fn attach_head(ctx: &Context, repo: &Repo, full: &str, message: &str) -> Result<(), Die> {
    ref_tx(
        ctx,
        repo,
        RefUpdate::symref_update("HEAD", full, None)
            .no_deref(true)
            .message(message.to_owned()),
        true,
    )
}

fn write_orig_head(ctx: &Context, repo: &Repo, id: ObjectId) -> Result<(), Die> {
    ref_tx(
        ctx,
        repo,
        RefUpdate::update("ORIG_HEAD", id, None)
            .no_deref(true)
            .message(crate::messages::reset::UPDATING_ORIG_HEAD),
        false,
    )
}

// ----------------------------------------------------------------------
// Autostash.

/// Runs `rgit <args>`; (exit code, stdout).
fn run_child(ctx: &Context, args: &[&str], capture: bool) -> Result<(i32, Vec<u8>), Die> {
    let _ = rgit_fs::stdio::stdout().flush();
    let exe = rgit_fs::spawn::self_exe().map_err(io_die)?;
    let mut cmd = std::process::Command::new(exe);
    cmd.raw_args(args).envs(ctx.child_env());
    if capture {
        cmd.stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped());
        let out = cmd.output().map_err(io_die)?;
        Ok((out.status.code().unwrap_or(128), out.stdout))
    } else {
        let status = cmd.status().map_err(io_die)?;
        Ok((status.code().unwrap_or(128), Vec::new()))
    }
}

/// Stashes the local changes, if there are any, as [`create_autostash`]
/// does (`merge --autostash`).
pub(crate) fn autostash_local_changes(ctx: &Context) -> Result<Option<String>, Die> {
    let (unstaged, staged) = local_changes(&mut Repo::open(ctx, Mode::Required)?)?;
    if unstaged || staged {
        create_autostash(ctx)
    } else {
        Ok(None)
    }
}

/// `--autostash`: stashes the local changes and resets to `HEAD`;
/// returns the stash commit.
fn create_autostash(ctx: &Context) -> Result<Option<String>, Die> {
    let (code, out) = run_child(ctx, &["stash", "create", msg::AUTOSTASH_MESSAGE], true)?;
    let hex = lossy(&out).trim().to_owned();
    if code != 0 || hex.is_empty() {
        return Err(Die::Fatal(seqmsg::could_not_read("stash")));
    }
    let mut repo = Repo::open(ctx, Mode::Required)?;
    if let Some(id) = parse_oid(&repo, &hex) {
        println!(
            "{}",
            msg::created_autostash(&repo.abbrev(&id, repo.default_abbrev()))
        );
    }
    if let Some(h) = sequencer::head_commit(&mut repo) {
        let tree = sequencer::tree_of(&repo, &h).map_err(fail_die)?;
        crate::switch_branch::move_index(&repo, tree, tree, true)?;
    }
    Ok(Some(hex))
}

/// Applies the autostash `hex`; on conflicts it is kept in the stash list.
pub(crate) fn apply_autostash(ctx: &Context, hex: &str) -> Result<(), Die> {
    let (code, _) = run_child(ctx, &["stash", "apply", hex], true)?;
    if code == 0 {
        eprintln!("{}", msg::APPLIED_AUTOSTASH);
        return Ok(());
    }
    run_child(
        ctx,
        &["stash", "store", "-q", "-m", msg::AUTOSTASH_MESSAGE, hex],
        true,
    )?;
    // Conflicts left in the index and work tree get their own message.
    let conflicted = Repo::open(ctx, Mode::Required)
        .and_then(|r| r.read_index_sparse())
        .is_ok_and(|(index, _)| index.has_conflicts());
    if conflicted {
        eprintln!("{}", msg::AUTOSTASH_APPLIED_WITH_CONFLICTS);
    } else {
        eprint!("{}", msg::AUTOSTASH_CONFLICTS);
    }
    Ok(())
}

// ----------------------------------------------------------------------
// Starting a rebase.

/// The upstream configured for the current branch; prints git's
/// explanation and fails when there is none.
fn configured_upstream(repo: &Repo) -> Result<String, Die> {
    let Some(branch) = repo
        .refs
        .head_target()
        .and_then(|b| b.strip_prefix("refs/heads/").map(str::to_owned))
    else {
        print!("{}", msg::NOT_ON_BRANCH);
        println!();
        return Err(Die::Exit(1));
    };
    let config = &repo.config;
    let up = rgit_remote::BranchConfig::from_config(config, &rgit_bstr::to_bytes(&branch))
        .ok()
        .and_then(|b| {
            let remotes = rgit_remote::Remotes::from_config(config).ok()?;
            rgit_remote::upstream_ref(&remotes, Some(&repo.setup.git_dir), Some(&b)).ok()
        });
    match up {
        Some(r) => Ok(rgit_bstr::from_vec(r.into())),
        None => {
            crate::argv::outln(&msg::no_tracking(&branch));
            Err(Die::Exit(1))
        }
    }
}

/// Starts a rebase.
pub fn start(ctx: &mut Context, o: &Options) -> CmdResult {
    let mut repo = Repo::open(ctx, Mode::Required)?;
    repo.work_tree()?;
    crate::commands::commit::warn_comment_char_auto(&repo);
    for name in ["rebase-merge", "rebase-apply"] {
        if git_dir(&repo).join(name).is_dir() {
            let shown = rgit_fs::path::join(&repo.setup.git_dir, name);
            return Err(Die::Fatal(msg::already_in_progress(
                name,
                &shown.to_string_lossy(),
            )));
        }
    }
    let config_bool = |repo: &Repo, key: &str| repo.config.bool(key).ok().flatten();
    let quiet = o.quiet;
    let stat = !quiet
        && (o.verbose
            || o.stat
                .unwrap_or_else(|| config_bool(&repo, "rebase.stat").unwrap_or(false)));
    let autostash = o
        .autostash
        .unwrap_or_else(|| config_bool(&repo, "rebase.autostash").unwrap_or(false));

    // The upstream.
    let (upstream_name, upstream) = if o.root {
        (None, None)
    } else {
        let name = match &o.upstream {
            Some(u) => u.clone(),
            None => configured_upstream(&repo)?,
        };
        let shown = if name == "-" {
            "@{-1}".to_owned()
        } else {
            name.clone()
        };
        let id = resolve_commit(&mut repo, &shown)
            .ok_or_else(|| Die::Fatal(msg::invalid_upstream(&name)))?;
        (Some(name), Some(id))
    };

    // The branch to rebase.
    let (head_name, orig_head, switch_to) = match &o.branch {
        Some(b) => {
            let full = format!("refs/heads/{b}");
            match repo.refs.resolve(&full) {
                Some(id) => {
                    if let Some(path) =
                        crate::worktrees::checked_out_elsewhere(&repo.setup, &repo.config, &full)
                    {
                        return Err(Die::Fatal(crate::messages::worktree::already_used_by(
                            b,
                            &path.display().to_string(),
                        )));
                    }
                    (full, id, Some(b.clone()))
                }
                None => {
                    let id = resolve_commit(&mut repo, b)
                        .ok_or_else(|| Die::Fatal(msg::no_such_branch(b)))?;
                    (msg::DETACHED_HEAD.to_owned(), id, Some(b.clone()))
                }
            }
        }
        None => {
            let head = sequencer::head_commit(&mut repo)
                .ok_or_else(|| Die::Fatal(msg::invalid_upstream("HEAD")))?;
            let name = repo
                .refs
                .head_target()
                .unwrap_or_else(|| msg::DETACHED_HEAD.to_owned());
            (name, head, None)
        }
    };

    // The new base.
    let mut squash_onto = None;
    let (onto, onto_name) = if let Some(on) = &o.onto {
        (resolve_onto(&mut repo, on)?, on.clone())
    } else if o.keep_base {
        let up = upstream.expect("upstream with --keep-base");
        let bases = merge_bases(&repo, &up, &orig_head)?;
        let branch = o.branch.clone().unwrap_or_else(|| {
            head_name
                .strip_prefix("refs/heads/")
                .unwrap_or("HEAD")
                .to_owned()
        });
        let name = format!("{}...{branch}", upstream_name.clone().unwrap_or_default());
        if bases.len() != 1 {
            return Err(Die::Fatal(msg::need_one_merge_base_with_branch(&name)));
        }
        (bases[0], name)
    } else if o.root {
        let id = squash_onto_commit(&repo)?;
        squash_onto = Some(id);
        (id, id.to_hex())
    } else {
        let up = upstream.expect("upstream");
        (up, upstream_name.clone().unwrap_or_default())
    };

    // The commits after the fork point.
    // With --root and --onto, the commits already in the new base are
    // left out.
    let root_onto = (o.root && o.onto.is_some()).then_some(onto);
    let mut restrict = upstream.or(root_onto);
    let fork = o
        .fork_point
        .unwrap_or(o.upstream.is_none() && !o.keep_base && !o.root)
        && o.fork_point != Some(false)
        && !(o.fork_point.is_none() && config_bool(&repo, "rebase.forkpoint") == Some(false));
    if fork && let (Some(name), Some(_)) = (&upstream_name, upstream) {
        if ref_matches(&repo, name) > 1 {
            return Err(Die::Fatal(msg::ambiguous_refname(name)));
        }
        let full = full_ref_name(&repo, name);
        if let Some(fp) = fork_point(&repo, &full, &orig_head)? {
            restrict = Some(fp);
        }
    }

    // Local changes.
    let mut stash = None;
    {
        let (unstaged, staged) = local_changes(&mut repo)?;
        if unstaged || staged {
            if autostash {
                drop(repo);
                stash = create_autostash(ctx)?;
                repo = Repo::open(ctx, Mode::Required)?;
            } else {
                eprintln!(
                    "error: {}",
                    if unstaged {
                        msg::UNSTAGED_CHANGES
                    } else {
                        msg::UNCOMMITTED_CHANGES
                    }
                );
                eprintln!("error: {}", msg::COMMIT_OR_STASH);
                return Ok(1);
            }
        }
    }

    // The interactive machinery.
    let autosquash = o.autosquash.unwrap_or_else(|| {
        o.interactive && config_bool(&repo, "rebase.autosquash").unwrap_or(false)
    });
    let configured = match repo.config.string("rebase.rebasemerges").ok().flatten() {
        Some(v) => {
            let v = v.to_string();
            match v.to_ascii_lowercase().as_str() {
                "true" | "yes" | "on" | "1" => RebaseMerges::NoRebaseCousins,
                "false" | "no" | "off" | "0" => RebaseMerges::Off,
                _ => RebaseMerges::parse(&v)
                    .ok_or_else(|| Die::Fatal(msg::invalid_rebase_merges(&v)))?,
            }
        }
        None => RebaseMerges::Off,
    };
    let rebase_merges = o.rebase_merges.unwrap_or(configured);
    let rebase_merges = (rebase_merges != RebaseMerges::Off).then_some(rebase_merges);
    let skip_up_to_date = o.interactive || !o.exec.is_empty() || o.autosquash == Some(true);

    // Up to date?
    let branch_short = head_name.strip_prefix("refs/heads/").map(str::to_owned);
    if let Some(r) = restrict
        && !o.root
        && !skip_up_to_date
    {
        let bases = merge_bases(&repo, &r, &orig_head)?;
        let linear = bases.len() == 1
            && bases[0] == onto
            && walk(
                ctx,
                &[
                    "--merges".to_owned(),
                    format!("^{}", r.to_hex()),
                    orig_head.to_hex(),
                ],
            )?
            .is_empty();
        if linear {
            if !(o.force
                || o.signoff
                || o.committer_date_is_author_date
                || o.ignore_date
                || !o.trailers.is_empty())
            {
                if let Some(b) = &switch_to {
                    let current = sequencer::head_commit(&mut repo);
                    let old_tree = match current {
                        Some(c) => sequencer::tree_of(&repo, &c).map_err(fail_die)?,
                        None => ObjectId::empty_tree(repo.hash),
                    };
                    let new_tree = sequencer::tree_of(&repo, &orig_head).map_err(fail_die)?;
                    let refname = head_name.starts_with("refs/").then(|| head_name.clone());
                    crate::convert::set_checkout_meta(refname, Some(&orig_head));
                    let moved = crate::switch_branch::move_index(&repo, old_tree, new_tree, false);
                    crate::convert::set_checkout_meta(None, None);
                    if let Err(e) = moved {
                        // The branch cannot be checked out: the autostash
                        // comes back.
                        if !matches!(e, Die::Exit(_)) {
                            return Err(e);
                        }
                        eprintln!("error: {}", msg::could_not_switch(b));
                        drop(repo);
                        if let Some(s) = stash {
                            apply_autostash(ctx, &s)?;
                        }
                        return Ok(1);
                    }
                    let what = format!("{}: {}", reflog_action(), msg::checkout(b));
                    if head_name.starts_with("refs/") {
                        attach_head(ctx, &repo, &head_name, &what)?;
                    } else {
                        detach_head(ctx, &repo, orig_head, &what)?;
                    }
                    crate::hooks::post_checkout(&repo, current, Some(orig_head), true)?;
                }
                if orig_head != onto {
                    probe_replay_locks(&repo);
                }
                crate::maintenance::run_auto(ctx);
                if !quiet {
                    crate::argv::outln(&msg::up_to_date(branch_short.as_deref(), false));
                }
                if let Some(s) = stash {
                    apply_autostash(ctx, &s)?;
                }
                return Ok(0);
            }
            if !quiet {
                crate::argv::outln(&msg::up_to_date(branch_short.as_deref(), true));
            }
        }
    }

    // The pre-rebase hook.
    if !o.no_verify {
        let hooks = crate::hooks::for_repo(ctx, &repo.setup, &repo.config)?;
        if hooks.exists("pre-rebase") {
            let args = steps::pre_rebase_args(
                o.upstream.as_deref(),
                o.root,
                upstream_name.as_deref(),
                o.branch.as_deref(),
            );
            let outcome = crate::hooks::run(&hooks, "pre-rebase", &RunOptions::with_args(args))?;
            if !outcome.ok() {
                if let Some(s) = stash {
                    apply_autostash(ctx, &s)?;
                }
                return Err(Die::Error(msg::HOOK_REFUSED.to_owned(), 1));
            }
        }
    }

    // The diffstat of what changed upstream.
    if stat {
        let bases = merge_bases(&repo, &onto, &orig_head)?;
        let n = onto.to_hex();
        let b = match bases.first() {
            Some(base) => {
                if o.verbose {
                    crate::argv::outln(&msg::changes_from(&base.to_hex(), &n));
                }
                base.to_hex()
            }
            // Unrelated histories: everything up to the new base.
            None => {
                if o.verbose {
                    crate::argv::outln(&msg::changes_to(&n));
                }
                ObjectId::empty_tree(repo.hash).to_hex()
            }
        };
        run_child(ctx, &["diff", "--stat", "--summary", &b, &n], false)?;
    }

    // The apply back end.
    if o.apply {
        let state = State {
            head_name,
            onto,
            orig_head,
            quiet,
            verbose: o.verbose,
            signoff: o.signoff,
            cdate_is_adate: o.committer_date_is_author_date,
            ignore_date: o.ignore_date,
            empty: Empty::Drop,
            strategy: None,
            xopts: Vec::new(),
            autostash: stash,
            squash_onto: None,
            force: o.force,
            reschedule_failed_exec: false,
            gpg_sign: signing::resolve(&repo.config, o.gpg_sign.clone()),
            trailers: Vec::new(),
            rerere: o.rerere_autoupdate,
        };
        if !quiet {
            println!("{}", msg::REWINDING);
        }
        let action = reflog_action();
        let fast_forward = is_ancestor(&repo, &orig_head, &onto)?;
        if let Some(code) = checkout_onto(
            ctx,
            &mut repo,
            onto,
            orig_head,
            (&action, &onto_name),
            state.autostash.as_deref(),
        )? {
            return Ok(code);
        }
        drop(repo);
        if fast_forward {
            // Nothing to replay: the branch moves to the new base.
            let branch = branch_short.as_deref().unwrap_or("HEAD");
            crate::argv::outln(&msg::fast_forwarded(branch, &onto_name));
            return apply::finish(ctx, &state);
        }
        return apply::start(
            ctx,
            &apply::Start {
                restrict,
                state: &state,
                am_opts: &o.am_opts,
            },
        );
    }

    // The todo list.
    let reapply = o.reapply_cherry_picks.unwrap_or(o.keep_base);
    let comment = crate::commands::commit::comment_string(&repo, b"")?;
    let mut todo = match rebase_merges {
        Some(mode) => merges::todo_list(
            ctx,
            &repo,
            &merges::Params {
                restrict,
                upstream: upstream.or(root_onto),
                head: orig_head,
                reapply,
                keep_empty: !o.no_keep_empty,
                quiet,
                cousins: mode == RebaseMerges::RebaseCousins,
                root_onto: root_onto.is_some(),
            },
        )?,
        None => todo::Todo::from_items(todo_list(
            ctx,
            &repo,
            restrict,
            upstream.or(root_onto),
            orig_head,
            reapply,
            !o.no_keep_empty,
            quiet,
        )?),
    };
    let update_refs = o
        .update_refs
        .unwrap_or_else(|| config_bool(&repo, "rebase.updaterefs").unwrap_or(false));
    if update_refs {
        update_refs::add_commands(&repo, &mut todo, &head_name, &comment);
    }
    if let Err(e) = instruction_format(ctx, &repo, &mut todo) {
        if let Some(s) = &stash {
            drop(repo);
            apply_autostash(ctx, s)?;
        }
        return Err(e);
    }
    if autosquash {
        todo::autosquash(&mut repo, &mut todo);
    }
    todo::add_exec(&mut todo, &o.exec);
    if o.interactive && todo.count() == 0 {
        todo.lines
            .push(todo::Line::Cmd(todo::Item::new(todo::Cmd::Noop, "")));
    }

    let empty = o.empty.unwrap_or(if o.interactive {
        Empty::Stop
    } else if !o.exec.is_empty() {
        Empty::Keep
    } else {
        Empty::Drop
    });
    let reschedule_failed_exec = o
        .reschedule_failed_exec
        .unwrap_or_else(|| config_bool(&repo, "rebase.reschedulefailedexec").unwrap_or(false));
    let state = State {
        head_name,
        onto,
        orig_head,
        quiet,
        verbose: o.verbose,
        signoff: o.signoff,
        cdate_is_adate: o.committer_date_is_author_date,
        ignore_date: o.ignore_date,
        empty,
        strategy: o.strategy.clone(),
        xopts: o.xopts.clone(),
        autostash: stash,
        squash_onto,
        force: o.force
            || o.signoff
            || o.committer_date_is_author_date
            || o.ignore_date
            || !o.trailers.is_empty(),
        reschedule_failed_exec,
        gpg_sign: signing::resolve(&repo.config, o.gpg_sign.clone()),
        trailers: o.trailers.clone(),
        rerere: o.rerere_autoupdate,
    };
    if o.interactive {
        // git reads the setting once more before writing the list.
        let _ = missing_commits_check(&repo);
    }
    let help = {
        let len = repo.default_abbrev();
        let from = if o.keep_base { Some(onto) } else { upstream };
        let range = match from {
            Some(f) => format!("{}..{}", repo.abbrev(&f, len), repo.abbrev(&orig_head, len)),
            None => repo.abbrev(&orig_head, len),
        };
        let short_onto = repo.abbrev(&onto, len);
        todo_help(
            &repo,
            &comment,
            Some(&msg::todo_header(&range, &short_onto, todo.count())),
        )
    };
    write_state(&repo, &state, &todo, &help, o.interactive)?;
    if !o.interactive {
        // The comments of the generated list stay in the backup only.
        todo.strip_comments(&comment);
        write_todo(
            &repo.setup.cwd,
            &state_dir(&repo).join("git-rebase-todo"),
            todo.text(),
            repo.shared(),
        )?;
    }
    let action = reflog_action();
    let onto_name = onto_name.clone();

    // Let the user edit the list.
    if o.interactive {
        let path = state_dir(&repo).join("git-rebase-todo");
        let shown = render_for_edit(&repo, &todo) + &help;
        write(&path, shown)?;
        if let Err(code) = sequence_edit(ctx, &repo, &path) {
            // The rebase does not start.
            let _ = std::fs::remove_dir_all(state_dir(&repo));
            drop(repo);
            if let Some(s) = &state.autostash {
                apply_autostash(ctx, s)?;
            }
            return Ok(code);
        }
        let text = read_text(&path).map_err(io_die)?;
        let has_commands = text.lines().any(|l| {
            let t = l.trim_start();
            !t.is_empty() && !t.starts_with(comment.as_str())
        });
        if !has_commands {
            eprintln!("error: {}", msg::NOTHING_TO_DO);
            let _ = std::fs::remove_dir_all(state_dir(&repo));
            drop(repo);
            if let Some(s) = &state.autostash {
                apply_autostash(ctx, s)?;
            }
            return Ok(1);
        }
        match validate(ctx, &mut repo, &text, &comment, None) {
            Ok(t) => todo = t,
            Err(()) => {
                let autostash = state.autostash.as_deref();
                checkout_onto(
                    ctx,
                    &mut repo,
                    onto,
                    orig_head,
                    (&action, &onto_name),
                    autostash,
                )?;
                return Ok(1);
            }
        }
        write(&path, todo.text())?;
    }
    update_refs::sync(&repo, &todo)?;

    // Commits that need not be replayed: the new base moves on to them.
    let mut start_at = onto;
    let mut skipped = Vec::new();
    if !state.force {
        while let Some(first) = todo.peek() {
            if first.cmd == todo::Cmd::Drop {
                skipped.push(todo.pop().expect("peeked"));
                continue;
            }
            if first.cmd != todo::Cmd::Pick {
                break;
            }
            let Some(c) = first.commit else {
                break;
            };
            if !matches!(repo.read_object(&c), Some(Object::Commit(cm))
                if cm.parents().unwrap_or_default() == [start_at])
            {
                break;
            }
            skipped.push(todo.pop().expect("peeked"));
            start_at = c;
        }
    }
    if !skipped.is_empty() {
        let dir = state_dir(&repo);
        let mut done = String::new();
        for i in &skipped {
            done.push_str(&i.line());
            done.push('\n');
        }
        write(&dir.join("done"), done)?;
        write_adj(&dir.join("git-rebase-todo"), todo.text(), repo.shared())?;
    }

    // Check out the new base.
    let autostash = state.autostash.as_deref();
    if let Some(code) = checkout_onto(
        ctx,
        &mut repo,
        start_at,
        orig_head,
        (&action, &onto_name),
        autostash,
    )? {
        return Ok(code);
    }
    let mut rb = Rebase::new(ctx, &repo, state, action, false);
    drop(repo);
    if let (Some(last), Some(next)) = (skipped.last(), todo.peek())
        && last.cmd == todo::Cmd::Pick
        && next.cmd.melds()
        && let Some(c) = last.commit
    {
        rb.record_rewritten(&c, &c, Some(next))?;
    }
    // A list of nothing but `noop` has nothing to run.
    if todo.items().all(|i| i.cmd == todo::Cmd::Noop) {
        return rb.finish();
    }
    rb.run(todo)
}

/// Detaches `HEAD` at `onto` to start replaying; `Some(code)` when the
/// work tree could not be updated (the rebase is cancelled).
fn checkout_onto(
    ctx: &mut Context,
    repo: &mut Repo,
    onto: ObjectId,
    orig_head: ObjectId,
    (action, onto_name): (&str, &str),
    autostash: Option<&str>,
) -> Result<Option<i32>, Die> {
    let current = sequencer::head_commit(repo);
    let old_tree = match current {
        Some(c) => sequencer::tree_of(repo, &c).map_err(fail_die)?,
        None => ObjectId::empty_tree(repo.hash),
    };
    let onto_tree = sequencer::tree_of(repo, &onto).map_err(fail_die)?;
    if let Err(e) = crate::switch_branch::move_index(repo, old_tree, onto_tree, false) {
        let _ = std::fs::remove_dir_all(state_dir(repo));
        if let Some(s) = autostash {
            apply_autostash(ctx, s)?;
        }
        if let Die::Exit(code) = e {
            eprintln!("error: {}", msg::COULD_NOT_DETACH);
            return Ok(Some(code));
        }
        return Err(e);
    }
    // ORIG_HEAD only once the checkout worked (git leaves it alone when
    // local changes are in the way).
    write_orig_head(ctx, repo, orig_head)?;
    detach_head(
        ctx,
        repo,
        onto,
        &msg::reflog(action, "start", &msg::checkout(onto_name)),
    )?;
    crate::hooks::post_checkout(repo, Some(orig_head), Some(onto), true)?;
    Ok(None)
}

/// `rebase.instructionFormat`: the description after each picked
/// commit.
fn instruction_format(ctx: &Context, repo: &Repo, todo: &mut todo::Todo) -> Result<(), Die> {
    let ids: Vec<ObjectId> = todo
        .items()
        .filter(|i| i.cmd.picks())
        .filter_map(|i| i.commit)
        .collect();
    let Some(by_id) = formatted_onelines(ctx, repo, &ids)? else {
        return Ok(());
    };
    let empty_mark = format!(
        " {} empty",
        crate::commands::commit::comment_string(repo, b"")?
    );
    for l in &mut todo.lines {
        if let todo::Line::Cmd(i) = l
            && i.cmd.picks()
            && let Some(c) = i.commit
            && let Some(d) = by_id.get(&c)
        {
            let empty = i.arg.ends_with(&empty_mark);
            i.arg = format!("# {d}");
            if empty {
                i.arg.push_str(&empty_mark);
            }
        }
    }
    Ok(())
}

/// The descriptions of `ids` in `rebase.instructionFormat`; `None` when
/// it is not set.
fn formatted_onelines(
    ctx: &Context,
    repo: &Repo,
    ids: &[ObjectId],
) -> Result<Option<std::collections::HashMap<ObjectId, String>>, Die> {
    let Some(fmt) = repo
        .config
        .string("rebase.instructionformat")
        .ok()
        .flatten()
        .map(|f| f.to_string())
        .filter(|f| !f.is_empty())
    else {
        return Ok(None);
    };
    // git formats `# <format>`: without a placeholder that is taken for
    // the name of a pretty format, which does not exist.
    if !fmt.contains('%') {
        return Err(Die::Fatal(crate::messages::rev_list::invalid_pretty(
            &format!("# {fmt}"),
        )));
    }
    let mut by_id = std::collections::HashMap::new();
    if ids.is_empty() {
        return Ok(Some(by_id));
    }
    let mut args = vec![
        "log".to_owned(),
        "--no-walk=unsorted".to_owned(),
        "--no-color".to_owned(),
        "-z".to_owned(),
        // `%h` shows the full id, as in git.
        "--no-abbrev".to_owned(),
        format!("--format=%H {fmt}"),
    ];
    args.extend(ids.iter().map(ObjectId::to_hex));
    let refs: Vec<&str> = args.iter().map(String::as_str).collect();
    let (_, out) = run_child(ctx, &refs, true)?;
    for entry in out.split(|&b| b == 0) {
        let text = lossy(entry);
        if let Some((id, rest)) = text.split_once(' ')
            && let Some(id) = parse_oid(repo, id)
        {
            let line = rest.lines().next().unwrap_or_default().to_owned();
            by_id.insert(id, line);
        }
    }
    Ok(Some(by_id))
}

/// The help appended to the todo list the user edits; `header` is the
/// "Rebase a..b onto c" line of a new rebase (`None` for `--edit-todo`).
fn todo_help(repo: &Repo, comment: &str, header: Option<&str>) -> String {
    let mut text = String::new();
    if let Some(h) = header {
        text.push('\n');
        text.push_str(h);
        text.push('\n');
    }
    text.push_str(msg::TODO_HELP);
    if missing_commits_check(repo) != Check::Error {
        text.push_str(msg::TODO_HELP_LOST);
    } else {
        text.push_str(msg::TODO_HELP_DROP);
    }
    text.push_str(if header.is_some() {
        msg::TODO_HELP_ABORT
    } else {
        msg::TODO_HELP_EDIT_TODO
    });
    let mut out = String::new();
    let mut first = true;
    for line in text.split_inclusive('\n') {
        let body = line.trim_end_matches('\n');
        if first && header.is_some() && body.is_empty() {
            // The blank line between the list and the help.
            out.push('\n');
        } else if body.is_empty() {
            out.push_str(comment);
            out.push('\n');
        } else {
            out.push_str(comment);
            out.push(' ');
            out.push_str(body);
            out.push('\n');
        }
        first = false;
    }
    out
}

/// The todo list as the user edits it: abbreviated object names, and
/// one-letter commands with `rebase.abbreviateCommands`.
fn render_for_edit(repo: &Repo, todo: &todo::Todo) -> String {
    let abbrev_cmd = repo
        .config
        .bool("rebase.abbreviatecommands")
        .ok()
        .flatten()
        .unwrap_or(false);
    let len = repo.default_abbrev();
    let mut t = todo.clone();
    // Leading blank lines are not shown.
    while matches!(t.lines.first(), Some(todo::Line::Comment(c)) if c.trim().is_empty()) {
        t.lines.remove(0);
    }
    t.render(abbrev_cmd, &|id: &ObjectId| repo.abbrev(id, len))
}

/// Runs the sequence editor on `path`; `Err(code)` when it failed.
fn sequence_edit(ctx: &Context, repo: &Repo, path: &Path) -> Result<(), i32> {
    let env = rgit_config::SystemEnv::default();
    let editor = match rgit_ident::editor::sequence_editor(&repo.config, &env) {
        Ok(e) => e,
        Err(p) => {
            eprint!("{}", p.stderr_text());
            return Err(rgit_options::EXIT_FATAL);
        }
    };
    let hint = ctx
        .advisor(&repo.config)
        .ok()
        .and_then(|a| a.enabled(Advice::WaitingForEditor).ok())
        .unwrap_or(true);
    let opts = rgit_ident::editor::LaunchOptions {
        hint,
        env: ctx.child_env(),
        cwd: None,
    };
    let _ = rgit_fs::stdio::stdout().flush();
    if let Err(e) = crate::callbacks::launch_editor(editor.as_deref(), path, &opts) {
        eprint!("{}", e.stderr_text());
        return Err(1);
    }
    Ok(())
}

/// `rebase.missingCommitsCheck`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Check {
    Ignore,
    Warn,
    Error,
}

/// `rebase.missingCommitsCheck`; an unknown value is ignored with a
/// warning.
fn missing_commits_check(repo: &Repo) -> Check {
    let Some(value) = repo
        .config
        .string("rebase.missingcommitscheck")
        .ok()
        .flatten()
        .map(|v| v.to_string())
    else {
        return Check::Ignore;
    };
    match value.to_ascii_lowercase().as_str() {
        "warn" => Check::Warn,
        "error" => Check::Error,
        "ignore" => Check::Ignore,
        _ => {
            eprintln!("warning: {}", msg::unrecognized_check_level(&value));
            Check::Ignore
        }
    }
}

/// Parses the edited todo list and checks it: unparsable lines and, with
/// `rebase.missingCommitsCheck`, commits that disappeared from the list
/// (compared with `git-rebase-todo.backup`, plus `done` lines given in
/// `done`). Problems are printed; `Err` when the rebase cannot go on.
fn validate(
    ctx: &Context,
    repo: &mut Repo,
    text: &str,
    comment: &str,
    extra: Option<&str>,
) -> Result<todo::Todo, ()> {
    let mut resolve = |name: &str| resolve_named(repo, name);
    let mut todo = match todo::parse(text, comment, &mut resolve) {
        Ok(t) => t,
        Err(bad) => {
            let _ = print_bad(ctx, repo, &bad);
            match extra {
                Some(e) => eprintln!("error: {e}"),
                None => eprintln!("{}", msg::FIX_WITH_EDIT_TODO),
            }
            return Err(());
        }
    };
    todo.strip_comments(comment);
    let dir = state_dir(repo);
    let done_text = read_text(dir.join("done")).unwrap_or_default();
    if done_text.trim().is_empty()
        && let Some(first) = todo.peek()
        && first.cmd.melds()
    {
        eprintln!("error: {}", msg::meld_first(first.cmd.name()));
        match extra {
            Some(e) => eprintln!("error: {e}"),
            None => eprintln!("{}", msg::FIX_WITH_EDIT_TODO),
        }
        return Err(());
    }
    let check = missing_commits_check(repo);
    if check == Check::Ignore {
        return Ok(todo);
    }
    let backup = read_text(dir.join("git-rebase-todo.backup")).unwrap_or_default();
    let done = done_text;
    let mut resolve = |name: &str| resolve_named(repo, name);
    let original = todo::parse(&backup, comment, &mut resolve).unwrap_or_default();
    let done = todo::parse(&done, comment, &mut resolve).unwrap_or_default();
    let present: HashSet<ObjectId> = todo::commits(&todo)
        .into_iter()
        .chain(todo::commits(&done))
        .collect();
    let missing: Vec<&todo::Item> = original
        .items()
        .filter(|i| i.cmd.picks() || i.cmd == todo::Cmd::Drop)
        .filter(|i| i.commit.is_some_and(|c| !present.contains(&c)))
        .collect();
    if missing.is_empty() {
        let _ = std::fs::remove_file(dir.join("dropped"));
        return Ok(todo);
    }
    let len = repo.default_abbrev();
    let mut out = format!("{}\n", msg::DROPPED_WARNING);
    for i in missing.iter().rev() {
        let c = i.commit.expect("commit");
        out.push_str(&format!(" - {} {}\n", repo.abbrev(&c, len), i.arg));
    }
    out.push_str(msg::DROPPED_HINT);
    out.push('\n');
    out.push_str(msg::FIX_WITH_EDIT_TODO);
    eprintln!("{out}");
    if check == Check::Error {
        let mut list = String::new();
        for i in &missing {
            list.push_str(&i.commit.expect("commit").to_hex());
            list.push('\n');
        }
        let _ = std::fs::write(dir.join("dropped"), list);
        return Err(());
    }
    Ok(todo)
}

/// The full name of the ref `name` (for its reflog).
/// How many refs the short name `name` could mean (`refs/<name>`,
/// `refs/tags/<name>`, `refs/heads/<name>`, ...).
fn ref_matches(repo: &Repo, name: &str) -> usize {
    rgit_porcelain::refs::ref_matches(&repo.refs, name)
}

fn full_ref_name(repo: &Repo, name: &str) -> String {
    rgit_porcelain::refs::full_ref_name(&repo.refs, name)
}

/// `--root` without `--onto`: an empty root commit to replay onto.
fn squash_onto_commit(repo: &Repo) -> Result<ObjectId, Die> {
    let empty = ObjectId::empty_tree(repo.hash);
    let author = sequencer::ident(repo, Role::Author)?;
    let committer = sequencer::ident(repo, Role::Committer)?;
    let new = rgit_commit::NewCommit {
        tree: empty,
        parents: &[],
        author: &author,
        committer: &committer,
        encoding: None,
        message: b"",
    };
    rgit_commit::create_commit(repo.odb(), &new).map_err(|e| Die::from_error(&e))
}

/// The commits to replay, oldest first.
#[allow(clippy::too_many_arguments)]
fn todo_list(
    ctx: &Context,
    repo: &Repo,
    restrict: Option<ObjectId>,
    upstream: Option<ObjectId>,
    head: ObjectId,
    reapply: bool,
    keep_empty: bool,
    quiet: bool,
) -> Result<Vec<todo::Item>, Die> {
    let mut args = vec!["--topo-order".to_owned(), "--no-merges".to_owned()];
    if let Some(r) = restrict {
        args.push(format!("^{}", r.to_hex()));
    }
    args.push(head.to_hex());
    let commits = walk(ctx, &args)?;
    let skipped = if reapply {
        HashSet::new()
    } else {
        upstream_equivalents(ctx, repo, &commits, upstream, head)?
    };

    let mut items = Vec::new();
    let mut warned = false;
    for c in commits {
        if skipped.contains(&c) {
            warn_skipped(repo, &c, quiet);
            warned = true;
            continue;
        }
        let Some(Object::Commit(commit)) = repo.read_object(&c) else {
            continue;
        };
        if !keep_empty && is_empty_commit(repo, &commit) {
            continue;
        }
        items.push(todo::Item::pick(c, pick_description(repo, &commit)?));
    }
    if warned {
        advise_skipped(ctx, repo)?;
    }
    Ok(items)
}

/// The commits of `commits` (not merges) whose change is already in
/// `upstream` (patch equivalence).
fn upstream_equivalents(
    ctx: &Context,
    repo: &Repo,
    commits: &[ObjectId],
    upstream: Option<ObjectId>,
    head: ObjectId,
) -> Result<HashSet<ObjectId>, Die> {
    let mut skipped: HashSet<ObjectId> = HashSet::new();
    let Some(up) = upstream else {
        return Ok(skipped);
    };
    if commits.is_empty() {
        return Ok(skipped);
    }
    let theirs = walk(
        ctx,
        &[
            "--no-merges".to_owned(),
            format!("^{}", head.to_hex()),
            up.to_hex(),
        ],
    )?;
    if !theirs.is_empty() {
        // Commits without changes never match.
        let ids = crate::patch_id::CommitIds::new(repo);
        let changing = |list: &[ObjectId]| -> Vec<ObjectId> {
            list.iter()
                .copied()
                .filter(|c| {
                    matches!(repo.read_object(c), Some(Object::Commit(cm))
                        if cm.parents().unwrap_or_default().len() <= 1)
                })
                .filter(|c| ids.header_key(c).is_some_and(|k| !k.is_empty()))
                .collect()
        };
        let same = ids.equivalent(&changing(commits), &changing(&theirs));
        skipped.extend(commits.iter().filter(|c| same.contains(c)));
    }
    Ok(skipped)
}

/// "skipped previously applied commit".
fn warn_skipped(repo: &Repo, c: &ObjectId, quiet: bool) {
    if !quiet {
        eprintln!(
            "warning: {}",
            msg::skipped_cherry_pick(&repo.abbrev(c, repo.default_abbrev()))
        );
    }
}

fn advise_skipped(ctx: &Context, repo: &Repo) -> Result<(), Die> {
    ctx.advisor(&repo.config)?
        .advise(Advice::SkippedCherryPicks, msg::SKIPPED_CHERRY_PICK_HINT)
        .map_err(Die::Fatal)
}

/// `# <subject>` after a picked commit, with the mark of an empty commit
/// (a comment).
fn pick_description(repo: &Repo, commit: &Commit) -> Result<String, Die> {
    let mut arg = format!(
        "# {}",
        lossy(&rgit_commit::message::subject(commit.message()))
    );
    if is_empty_commit(repo, commit) {
        arg.push_str(&format!(
            " {} empty",
            crate::commands::commit::comment_string(repo, b"")?
        ));
    }
    Ok(arg)
}

/// Whether `commit` changes nothing against its first parent.
fn is_empty_commit(repo: &Repo, commit: &Commit) -> bool {
    let tree = commit.tree().ok();
    let parent_tree = match commit.parents().unwrap_or_default().first() {
        Some(p) => crate::switch_branch::commit_tree(repo, p),
        None => Some(ObjectId::empty_tree(repo.hash)),
    };
    tree.is_some() && tree == parent_tree
}

/// [`write`] for the state files git gives the `core.sharedRepository`
/// permissions (`git-rebase-todo`, `author-script`, ...).
fn write_adj(
    path: &Path,
    data: impl AsRef<[u8]>,
    shared: rgit_fs::SharedRepository,
) -> Result<(), Die> {
    write(path, data)?;
    shared.apply(path).map_err(io_die)
}

/// Writes the todo list through its lock file, as git does: a lock that
/// cannot be taken (or fixed up for `core.sharedRepository`) is reported
/// as `could not lock '<file>'` and `could not write '<file>'`, and the
/// rebase stops with exit code 1 (what was written stays).
fn write_todo(
    cwd: &Path,
    path: &Path,
    data: impl AsRef<[u8]>,
    shared: rgit_fs::SharedRepository,
) -> Result<(), Die> {
    let mut lock = match rgit_fs::LockFile::acquire(path, &rgit_fs::LockOptions::new(shared)) {
        Ok(l) => l,
        Err(e) => {
            crate::argv::noted(&e, String::new());
            let reason = match &e {
                rgit_fs::LockError::Io { source, .. } => rgit_fs::messages::strerror(source),
                other => other.to_string(),
            };
            let shown = path.strip_prefix(cwd).unwrap_or(path).display().to_string();
            eprintln!("error: could not lock '{shown}': {reason}");
            eprintln!("error: could not write '{shown}': {reason}");
            return Err(Die::Exit(1));
        }
    };
    std::io::Write::write_all(lock.file_mut(), &unescape(data.as_ref())).map_err(io_die)?;
    lock.commit().map_err(io_die)
}

fn write(path: &Path, data: impl AsRef<[u8]>) -> Result<(), Die> {
    std::fs::write(path, unescape(data.as_ref())).map_err(io_die)
}

/// Text written into the state files (`head-name`, the todo list, ...):
/// names that are not UTF-8 (escaped by [`rgit_bstr`]) go in as their raw
/// bytes, as git writes them. Data that is not UTF-8 is written as it is.
pub(crate) fn unescape(data: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    rgit_porcelain::sequencer::unescape(data)
}

/// A state file as text, bytes that are not UTF-8 escaped
/// ([`rgit_bstr::from_vec`]): the counterpart of [`write`].
pub(crate) fn read_text(path: impl AsRef<Path>) -> std::io::Result<String> {
    std::fs::read(path).map(rgit_bstr::from_vec)
}

/// What git takes locks for while it replays commits that need no change
/// (a fast-forward), after the index it wrote when refreshing:
/// `REBASE_HEAD` and `AUTO_MERGE` (a failure is reported as an `error:`
/// and goes on). The locks are given back at once.
fn probe_replay_locks(repo: &Repo) {
    for name in ["REBASE_HEAD", "AUTO_MERGE"] {
        let path = rgit_fs::path::join(&repo.setup.git_dir, name);
        match rgit_fs::LockFile::acquire(&path, &repo.index_lock_options()) {
            Ok(l) => l.rollback(),
            Err(e) => {
                let text = format!("error: cannot lock ref '{name}': {e}");
                crate::argv::errln(&crate::argv::noted(&e, text));
            }
        }
    }
}

/// Writes the root reference `name` (`REBASE_HEAD`, `AUTO_MERGE`, ...) of
/// the git directory `git_dir`: a file, or in a reftable repository a
/// record in the stack.
fn write_root_ref(
    git_dir: &Path,
    shared: rgit_fs::SharedRepository,
    name: &str,
    data: impl AsRef<[u8]>,
) -> Result<(), Die> {
    rgit_refs::write_root_ref_file(git_dir, name, data.as_ref(), shared).map_err(io_die)
}

/// Creates `.git/rebase-merge` for a new rebase; `help` is appended to
/// the todo list of an interactive rebase (the user edits it next).
fn write_state(
    repo: &Repo,
    s: &State,
    todo: &todo::Todo,
    help: &str,
    interactive: bool,
) -> Result<(), Die> {
    let dir = state_dir(repo);
    rgit_fs::create_dir_all_shared(&dir, repo.shared()).map_err(io_die)?;
    let f = |name: &str| dir.join(name);
    write(&f("head-name"), format!("{}\n", s.head_name))?;
    write(&f("onto"), format!("{}\n", s.onto.to_hex()))?;
    write(&f("orig-head"), format!("{}\n", s.orig_head.to_hex()))?;
    write(&f("interactive"), "")?;
    if s.quiet {
        write(&f("quiet"), "")?;
    }
    if s.verbose {
        write(&f("verbose"), "")?;
    }
    steps::Settings {
        signoff: s.signoff,
        cdate_is_adate: s.cdate_is_adate,
        ignore_date: s.ignore_date,
        empty: s.empty,
        gpg_sign: s.gpg_sign.as_ref().map(Sign::to_opt),
        trailers: s.trailers.clone(),
        rerere: s.rerere,
        reschedule_failed_exec: s.reschedule_failed_exec,
    }
    .write(&dir)
    .map_err(io_die)?;
    if let Some(st) = &s.strategy {
        write(&f("strategy"), format!("{st}\n"))?;
    }
    if !s.xopts.is_empty() {
        write(&f("strategy_opts"), sequencer_state::quoted_list(&s.xopts))?;
    }
    if let Some(a) = &s.autostash {
        write(&f("autostash"), format!("{a}\n"))?;
    }
    if let Some(sq) = &s.squash_onto {
        write(&f("squash-onto"), format!("{}\n", sq.to_hex()))?;
    }
    let text = todo.text();
    write_adj(
        &f("git-rebase-todo.backup"),
        text.clone() + help,
        repo.shared(),
    )?;
    if interactive {
        write_todo(
            &repo.setup.cwd,
            &f("git-rebase-todo"),
            text + help,
            repo.shared(),
        )?;
    } else {
        write_todo(&repo.setup.cwd, &f("git-rebase-todo"), &text, repo.shared())?;
        write(&f("done"), "")?;
        write(&f("msgnum"), "0\n")?;
        write(&f("end"), format!("{}\n", todo.count()))?;
    }
    Ok(())
}

/// Reads the state of the rebase in progress.
fn read_state(repo: &Repo, dir: &Path) -> Result<State, Die> {
    let read = |name: &str| read_text(dir.join(name)).ok();
    let exists = |name: &str| dir.join(name).exists();
    let oid = |name: &str| read(name).and_then(|s| parse_oid(repo, &s));
    let head_name = read("head-name")
        .map(|s| s.trim_end().to_owned())
        .unwrap_or_else(|| msg::DETACHED_HEAD.to_owned());
    let (Some(onto), Some(orig_head)) = (oid("onto"), oid("orig-head")) else {
        return Err(Die::Fatal(seqmsg::could_not_read(
            &repo
                .setup
                .git_dir
                .join("rebase-merge/onto")
                .to_string_lossy(),
        )));
    };
    let settings = steps::Settings::read(dir);
    let xopts = read("strategy_opts")
        .map(|s| parse_quoted_list(&s))
        .unwrap_or_default();
    let forces = settings.forces();
    let steps::Settings {
        signoff,
        cdate_is_adate,
        ignore_date,
        empty,
        gpg_sign,
        trailers,
        rerere,
        reschedule_failed_exec,
    } = settings;
    Ok(State {
        head_name,
        onto,
        orig_head,
        quiet: exists("quiet"),
        verbose: exists("verbose"),
        signoff,
        cdate_is_adate,
        ignore_date,
        empty,
        strategy: read("strategy").map(|s| s.trim_end().to_owned()),
        xopts,
        autostash: read("autostash").map(|s| s.trim().to_owned()),
        squash_onto: oid("squash-onto"),
        force: forces,
        reschedule_failed_exec,
        gpg_sign: gpg_sign.as_deref().and_then(Sign::from_opt),
        trailers,
        rerere,
    })
}

// ----------------------------------------------------------------------
// Replaying.

/// A rebase in progress, run by the command line.
struct Rebase<'c> {
    ctx: &'c mut Context,
    state: State,
    action: String,
    /// The rebase in progress uses the apply back end (`rebase-apply`).
    apply: bool,
    /// The absolute git directory and `.git/rebase-merge` in it.
    gd: PathBuf,
    merge_dir: PathBuf,
    hash: rgit_hash::HashKind,
    /// The repository as the current command reads it; opened again after
    /// anything that may change it behind the handle (a child process).
    cache: Option<Repo>,
    /// `core.sharedRepository` of the repository.
    shared: rgit_fs::SharedRepository,
}

impl<'c> Rebase<'c> {
    fn new(ctx: &'c mut Context, repo: &Repo, state: State, action: String, apply: bool) -> Self {
        Rebase {
            ctx,
            state,
            action,
            apply,
            gd: git_dir(repo),
            merge_dir: state_dir(repo),
            hash: repo.hash,
            cache: None,
            shared: repo.shared(),
        }
    }

    fn load(ctx: &'c mut Context) -> Result<Rebase<'c>, Die> {
        let repo = Repo::open(ctx, Mode::Required)?;
        repo.work_tree()?;
        let merge_dir = state_dir(&repo);
        let (dir, apply) = if merge_dir.is_dir() {
            (merge_dir, false)
        } else if let Some(dir) = apply_state_dir(&repo) {
            (dir, true)
        } else {
            return Err(Die::Fatal(msg::NO_REBASE_IN_PROGRESS.to_owned()));
        };
        let state = read_state(&repo, &dir)?;
        Ok(Rebase::new(ctx, &repo, state, reflog_action(), apply))
    }

    fn repo(&self) -> Result<Repo, Die> {
        Repo::open(self.ctx, Mode::Required)
    }

    /// The context and the cached repository.
    fn parts(&mut self) -> Result<(&mut Context, &mut Repo), Die> {
        if self.cache.is_none() {
            self.cache = Some(Repo::open(self.ctx, Mode::Required)?);
        }
        Ok((&mut *self.ctx, self.cache.as_mut().expect("opened")))
    }

    fn cached(&mut self) -> Result<&mut Repo, Die> {
        Ok(self.parts()?.1)
    }

    /// "You can amend the commit now", with the signing option.
    fn edit_advice(&self) -> String {
        let sign = match &self.state.gpg_sign {
            Some(s) => sq_quote(s.to_opt().as_bytes()),
            None => String::new(),
        };
        msg::edit_advice(&sign)
    }

    fn dir(&self) -> Result<PathBuf, Die> {
        Ok(if self.apply {
            self.gd.join("rebase-apply")
        } else {
            self.merge_dir.clone()
        })
    }

    fn remove_git_file(&self, name: &str) -> Result<(), Die> {
        let _ = rgit_refs::remove_root_ref_file(&self.gd, name);
        Ok(())
    }

    /// The remaining todo list; unparsable lines are printed with
    /// `extra`, and give `Err(())`.
    fn read_todo(&self) -> Result<Result<todo::Todo, ()>, Die> {
        let mut repo = self.repo()?;
        let comment = crate::commands::commit::comment_string(&repo, b"")?;
        let text = read_text(state_dir(&repo).join("git-rebase-todo")).unwrap_or_default();
        let mut resolve = |name: &str| resolve_named(&mut repo, name);
        Ok(match todo::parse(&text, &comment, &mut resolve) {
            Ok(mut t) => {
                t.strip_comments(&comment);
                Ok(t)
            }
            Err(bad) => {
                print_bad(self.ctx, &repo, &bad)?;
                eprintln!("error: {}", msg::PLEASE_FIX_WITH_EDIT_TODO);
                Err(())
            }
        })
    }

    /// Runs the commands of `todo` through the shared loop
    /// ([`engine::run_todo`]), then finishes the rebase.
    fn run(&mut self, todo: todo::Todo) -> CmdResult {
        let dir = self.dir()?;
        engine::run_todo(&mut Steps { rb: self, dir }, todo)
    }

    /// Runs one command of the todo list (`todo` holds the rest) with the
    /// shared step bodies ([`steps::step`]).
    fn step(&mut self, item: &todo::Item, todo: &mut todo::Todo) -> Result<engine::Flow<i32>, Die> {
        self.cache = None;
        Ok(match steps::step(self, item, todo)? {
            steps::Step::Done => engine::Flow::Next,
            steps::Step::Stop(stop) => engine::Flow::Stop(stop.exit_code()),
            steps::Step::Rescheduled => engine::Flow::Reschedule,
        })
    }

    /// A pick with a custom strategy: the `git-merge-<name>` program
    /// merges in the index and work tree (`--<option>`s, the parent, `--`,
    /// `HEAD`, the commit). `None` when there is no such program (the
    /// built-in merge reports the strategy), `Some(None)` when the
    /// program failed other than with conflicts.
    fn custom_strategy(
        &mut self,
        name: &str,
        parent: Option<ObjectId>,
        id: &ObjectId,
        head_tree: ObjectId,
    ) -> Result<Option<Option<rgit_merge::MergeResult>>, Fail> {
        let mut cmd = rgit_fs::spawn::command(format!("git-merge-{name}"));
        for x in &self.state.xopts {
            rgit_fs::spawn::push_arg(&mut cmd, format!("--{x}"));
        }
        if let Some(p) = parent {
            cmd.raw_arg(p.to_hex());
        }
        cmd.raw_arg("--").raw_arg("HEAD").raw_arg(id.to_hex());
        cmd.envs(self.ctx.child_env());
        let _ = rgit_fs::stdio::stdout().flush();
        let code = match cmd.status() {
            Ok(status) => status.code().unwrap_or(2),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(Fail::Die(io_die(e))),
        };
        let repo2 = Repo::open(self.ctx, Mode::Required).map_err(Fail::Die)?;
        let (index, _) = repo2.read_index_sparse().map_err(Fail::Die)?;
        let conflicts: Vec<rgit_merge::ConflictedPath> = index
            .unmerged()
            .filter_map(|e| e.first())
            .map(|e| rgit_merge::ConflictedPath {
                path: e.path().to_vec(),
                stages: [None, None, None],
            })
            .collect();
        let clean = code == 0 && conflicts.is_empty();
        let tree = if clean {
            crate::commands::write_tree::write_tree(&repo2, &index, false, None)
                .map_err(Fail::Die)?
        } else {
            head_tree
        };
        if code > 1 {
            return Ok(Some(None));
        }
        Ok(Some(Some(rgit_merge::MergeResult {
            tree,
            clean,
            conflicts,
            messages: Vec::new(),
            rename_limit_needed: None,
        })))
    }

    /// Runs `git commit` with `args` (and the environment `env`); with
    /// `to_stderr` its standard output goes to standard error.
    fn commit_child(
        &self,
        args: &[String],
        env: &[(String, String)],
        to_stderr: bool,
    ) -> Result<i32, Die> {
        let _ = rgit_fs::stdio::stdout().flush();
        let exe = rgit_fs::spawn::self_exe().map_err(io_die)?;
        let sign = match &self.state.gpg_sign {
            Some(sign) => sign.to_opt(),
            None => "--no-gpg-sign".to_owned(),
        };
        let mut cmd = std::process::Command::new(exe);
        cmd.raw_arg("commit")
            .raw_arg(sign)
            .raw_args(args)
            .envs(self.ctx.child_env())
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
        // `--committer-date-is-author-date`: the date of the author the
        // commit gets (the amended commit's, else `author-script`'s).
        if self.state.cdate_is_adate
            && let Some(date) = self.author_date_for(args.iter().any(|a| a == "--amend"))
        {
            cmd.env("GIT_COMMITTER_DATE", date);
        }
        if to_stderr {
            let out = cmd
                .stdout(std::process::Stdio::piped())
                .stderr(std::process::Stdio::inherit())
                .output()
                .map_err(io_die)?;
            let mut e = crate::argv::stderr();
            let _ = e.write_all(&out.stdout);
            let _ = e.flush();
            return Ok(out.status.code().unwrap_or(128));
        }
        let status = cmd.status().map_err(io_die)?;
        Ok(status.code().unwrap_or(128))
    }

    /// The author date of the commit `commit_child` makes: `HEAD`'s with
    /// `--amend`, else the one in `author-script`.
    fn author_date_for(&self, amend: bool) -> Option<String> {
        let mut repo = self.repo().ok()?;
        if amend {
            let head = sequencer::head_commit(&mut repo)?;
            let Some(Object::Commit(c)) = repo.read_object(&head) else {
                return None;
            };
            let a = c.author()?.to_owned()?;
            return Some(format!("@{}", a.time));
        }
        if self.state.ignore_date {
            // The author date is now, so is the committer's.
            return None;
        }
        let dir = state_dir(&repo);
        read_author_script(&dir.join("author-script"))
            .into_iter()
            .find(|(k, _)| k == "GIT_AUTHOR_DATE")
            .map(|(_, v)| v)
    }

    /// Puts the command that could not run back on the todo list.
    fn reschedule(&mut self, todo: &todo::Todo) -> CmdResult {
        let repo = self.repo()?;
        let dir = state_dir(&repo);
        write_adj(&dir.join("git-rebase-todo"), todo.text(), self.shared)?;
        let item = todo.peek().expect("rescheduled command").clone();
        if let Some(c) = item.commit
            && (item.cmd.picks() || item.cmd == todo::Cmd::Merge)
        {
            write_root_ref(
                &git_dir(&repo),
                repo.shared(),
                "REBASE_HEAD",
                format!("{}\n", c.to_hex()),
            )?;
            if let Some(Object::Commit(cm)) = repo.read_object(&c)
                && let Some(a) = cm.author().and_then(|a| a.to_owned())
            {
                write_adj(&dir.join("author-script"), author_script(&a), self.shared)?;
            }
        }
        let advisor = self.ctx.advisor(&repo.config)?;
        eprint!("{}", advisor.hint(&msg::rescheduled(&item.line())));
        Ok(1)
    }

    /// Records that `old` became `new` ([`steps::record_rewritten`]).
    fn record_rewritten(
        &self,
        old: &ObjectId,
        new: &ObjectId,
        next: Option<&todo::Item>,
    ) -> Result<(), Die> {
        steps::record_rewritten(self, old, new, next)
    }

    /// Forgets the `squash`/`fixup` chain.
    fn end_chain(&self, _repo: &Repo) -> Result<(), Die> {
        steps::end_chain(self);
        Ok(())
    }

    /// Forgets the stop ([`steps::clear_stop`]).
    fn clear_stop(&self) -> Result<(), Die> {
        steps::clear_stop(self);
        Ok(())
    }

    /// Updates the branch, runs `post-rewrite`, removes the state and
    /// applies the autostash.
    fn finish(&mut self) -> CmdResult {
        let mut repo = self.repo()?;
        let head = sequencer::head_commit(&mut repo)
            .ok_or_else(|| Die::Fatal(seqmsg::could_not_read("HEAD")))?;
        let head_name = self.state.head_name.clone();
        let dir = state_dir(&repo);
        // The refs of `update-ref` commands move after the branch.
        let ref_updates = update_refs::read(&repo);
        if head_name.starts_with("refs/") {
            let old = repo.refs.resolve(&head_name);
            let what = msg::reflog(
                &self.action,
                "finish",
                &msg::finish_onto(&head_name, &self.state.onto.to_hex()),
            );
            let update = match old {
                Some(o) => RefUpdate::update(head_name.as_str(), head, Some(o)),
                None => RefUpdate::create(head_name.as_str(), head),
            };
            ref_tx(self.ctx, &repo, update.message(what), false)?;
            let what = msg::reflog(&self.action, "finish", &msg::returning_to(&head_name));
            attach_head(self.ctx, &repo, &head_name, &what)?;
        }
        if self.state.verbose {
            let (from, to) = (self.state.orig_head.to_hex(), head.to_hex());
            run_child(self.ctx, &["diff", "--stat", &from, &to], false)?;
        }
        let rewritten = std::fs::read(dir.join("rewritten-list")).unwrap_or_default();
        if !rewritten.is_empty() {
            crate::notes::rewrite_list(
                self.ctx,
                "rebase",
                &rewritten,
                &crate::messages::notes::added_by("notes copy"),
            )?;
            let hooks = crate::hooks::for_repo(self.ctx, &repo.setup, &repo.config)?;
            if hooks.exists("post-rewrite") {
                let mut o = RunOptions::with_args(["rebase"]);
                o.stdin = Input::Data(&rewritten);
                crate::hooks::run(&hooks, "post-rewrite", &o)?;
            }
        }
        delete_labels(self.ctx, &repo)?;
        let applied = update_refs::apply(self.ctx, &repo, &ref_updates);
        // A ref that could not be updated keeps the state (as git does).
        if applied.ok() {
            let _ = std::fs::remove_dir_all(&dir);
        }
        drop(repo);
        if let Some(s) = self.state.autostash.clone() {
            apply_autostash(self.ctx, &s)?;
        }
        if !self.state.quiet {
            eprintln!("{}", msg::success(&head_name));
        }
        applied.report();
        Ok(if applied.ok() { 0 } else { 1 })
    }
}

/// `--trailer`: the trailers added to a replayed commit's message (as
/// `interpret-trailers --trailer` does, following `trailer.*`).
fn add_trailers(
    trailers: &[String],
    repo: &Repo,
    message: Vec<u8>,
    comment: &str,
) -> Result<Vec<u8>, Die> {
    if trailers.is_empty() {
        return Ok(message);
    }
    let conf = sequencer::trailer_config(repo)?;
    let mut on_error = |m: &str| eprintln!("error: {m}");
    Ok(steps::add_trailers(
        &message,
        trailers,
        &conf,
        comment,
        &mut on_error,
    ))
}

/// The command line's side of the shared step bodies: its merge
/// strategies, `git commit` as the editor, hooks, signing, `exec` and
/// git's messages.
impl steps::StepHost for Rebase<'_> {
    type Error = Die;

    fn shared(&self) -> rgit_fs::SharedRepository {
        self.shared
    }

    fn dir(&self) -> &Path {
        &self.merge_dir
    }

    fn git_dir(&self) -> &Path {
        &self.gd
    }

    fn hash(&self) -> rgit_hash::HashKind {
        self.hash
    }

    fn flags(&self) -> steps::Flags {
        let s = &self.state;
        steps::Flags {
            force: s.force,
            signoff: s.signoff,
            ignore_date: s.ignore_date,
            cdate_is_adate: s.cdate_is_adate,
            empty: s.empty,
            quiet: s.quiet,
            reschedule_failed_exec: s.reschedule_failed_exec,
            squash_onto: s.squash_onto,
        }
    }

    fn action(&self) -> &str {
        &self.action
    }

    fn strategy(&self) -> Option<&str> {
        self.state.strategy.as_deref()
    }

    fn set_squash_onto(&mut self, id: ObjectId) {
        self.state.squash_onto = Some(id);
    }

    fn io_error(&self, _path: &Path, error: std::io::Error) -> Die {
        io_die(error)
    }

    fn error(&self, message: String) -> Die {
        Die::Error(message, 1)
    }

    fn fatal(&self, message: String) -> Die {
        Die::Fatal(message)
    }

    fn repo(&mut self) -> Result<&rgit_porcelain::Repo, Die> {
        Ok(self.cached()?)
    }

    fn head(&mut self) -> Result<Option<ObjectId>, Die> {
        Ok(sequencer::head_commit(self.cached()?))
    }

    fn read_commit(&mut self, id: &ObjectId) -> Result<Commit, Die> {
        sequencer::read_commit(self.cached()?, id).map_err(fail_die)
    }

    fn tree_of(&mut self, id: &ObjectId) -> Result<ObjectId, Die> {
        sequencer::tree_of(self.cached()?, id).map_err(fail_die)
    }

    fn abbrev(&mut self, id: &ObjectId) -> Result<String, Die> {
        let repo = self.cached()?;
        Ok(repo.abbrev(id, repo.default_abbrev()))
    }

    fn comment(&mut self) -> Result<String, Die> {
        crate::commands::commit::comment_string(self.cached()?, b"")
    }

    fn ident(&mut self, role: Role) -> Result<Signature, Die> {
        sequencer::ident(self.cached()?, role)
    }

    fn now(&mut self) -> rgit_object::Time {
        now()
    }

    fn resolve(&mut self, name: &str) -> Result<Option<ObjectId>, Die> {
        let repo = self.cached()?;
        let Some(id) = repo.resolve(name) else {
            return Ok(None);
        };
        let commit = repo.peel_to(id, ObjectKind::Commit);
        if commit.is_none()
            && let Some(kind) = repo.object_kind(&id)
        {
            eprintln!("error: {}", msg::not_a_commit(&id.to_hex(), kind.as_str()));
        }
        Ok(commit)
    }

    fn is_ancestor(&mut self, a: &ObjectId, b: &ObjectId) -> Result<bool, Die> {
        is_ancestor(self.cached()?, a, b)
    }

    fn new_root(&mut self) -> Result<ObjectId, Die> {
        squash_onto_commit(self.cached()?)
    }

    fn checkout(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        result: Option<&rgit_merge::MergeResult>,
    ) -> Result<bool, Die> {
        match sequencer::two_way(self.cached()?, old, new, result, true) {
            Err(Fail::Printed) => Ok(false),
            r => r.map(|()| true).map_err(fail_die),
        }
    }

    fn move_head(&mut self, new: ObjectId, old: Option<ObjectId>, reflog: &str) -> Result<(), Die> {
        let (ctx, repo) = self.parts()?;
        sequencer::update_head(ctx, repo, new, old, reflog)
    }

    fn detach_head(&mut self, new: ObjectId, reflog: &str) -> Result<(), Die> {
        let (ctx, repo) = self.parts()?;
        detach_head(ctx, repo, new, reflog)
    }

    fn set_ref(
        &mut self,
        name: &str,
        new: ObjectId,
        old: Option<ObjectId>,
        reflog: &str,
    ) -> Result<(), Die> {
        let update = match old {
            Some(o) => RefUpdate::update(name, new, Some(o)),
            None => RefUpdate::create(name, new),
        };
        let (ctx, repo) = self.parts()?;
        ref_tx(ctx, repo, update.message(reflog.to_owned()), false)
    }

    fn custom_pick(
        &mut self,
        parent: Option<ObjectId>,
        id: &ObjectId,
        head_tree: ObjectId,
        _label: &str,
    ) -> Result<Option<Option<rgit_merge::MergeResult>>, Die> {
        let Some(name) = self
            .state
            .strategy
            .clone()
            .filter(|s| !matches!(s.as_str(), "ort" | "recursive" | "subtree"))
        else {
            return Ok(None);
        };
        let r = self
            .custom_strategy(&name, parent, id, head_tree)
            .map_err(fail_die)?;
        self.cache = None;
        let Some(result) = r else {
            return Ok(None);
        };
        if result.is_none() {
            // The strategy failed: the pick is rescheduled.
            let (ctx, repo) = self.parts()?;
            let commit = sequencer::read_commit(repo, id).map_err(fail_die)?;
            let subject = lossy(sequencer::subject_line(commit.message()));
            let abbrev = repo.abbrev(id, repo.default_abbrev());
            eprintln!("error: {}", seqmsg::could_not_apply(&abbrev, &subject));
            ctx.advisor(&repo.config)?
                .advise(Advice::MergeConflict, msg::CONFLICT_ADVICE)
                .map_err(Die::Fatal)?;
        }
        Ok(Some(result))
    }

    fn merge_trees(
        &mut self,
        base: &ObjectId,
        ours: &ObjectId,
        theirs: &ObjectId,
        labels: [&str; 3],
    ) -> Result<rgit_merge::MergeResult, Die> {
        self.parts()?;
        let repo = self.cache.as_ref().expect("opened");
        sequencer::merge_with(
            repo,
            self.state.strategy.as_deref(),
            &self.state.xopts,
            base,
            ours,
            theirs,
            (labels[0], labels[1], labels[2]),
        )
        .map_err(fail_die)
    }

    fn merge_commits(
        &mut self,
        head: &ObjectId,
        target: &ObjectId,
        name: &str,
    ) -> Result<rgit_merge::MergeResult, Die> {
        self.parts()?;
        let repo = self.cache.as_ref().expect("opened");
        let mut opts = rgit_merge::Options {
            branch1: b"HEAD".to_vec(),
            branch2: name.as_bytes().to_vec(),
            style: crate::commands::merge_file::config_style(&repo.config)?,
            allow_unrelated_histories: true,
            ..rgit_merge::Options::default()
        };
        crate::commands::merge_tree::apply_rename_config(&repo.config, &mut opts);
        for x in &self.state.xopts {
            let _ = crate::commands::merge_tree::apply_strategy_option(&mut opts, x);
        }
        let commits = commits_of(repo);
        rgit_merge::merge_commits(repo.odb(), &commits, head, target, &opts)
            .map_err(|e| Die::from_error(&e))
    }

    fn merge_messages(&mut self, result: &rgit_merge::MergeResult, show: bool) -> Result<(), Die> {
        let mut out = Vec::new();
        for m in result.messages.iter().filter(|_| show) {
            out.extend_from_slice(&m.text);
            out.push(b'\n');
        }
        {
            let mut o = rgit_fs::stdio::stdout().lock();
            let _ = o.write_all(&out);
            let _ = o.flush();
        }
        let (ctx, repo) = self.parts()?;
        crate::commands::merge_tree::advise_submodules(ctx, repo, result)
    }

    fn merge_heads(
        &mut self,
        targets: &[ObjectId],
        strategy: &str,
        author: &Signature,
        edit: bool,
    ) -> Result<bool, Die> {
        let mut args: Vec<String> = [
            "merge",
            if edit { "--edit" } else { "--no-edit" },
            "--no-ff",
            "--no-log",
            "--no-stat",
            "--no-verify",
            "--allow-unrelated-histories",
        ]
        .map(str::to_owned)
        .to_vec();
        args.push(match &self.state.gpg_sign {
            Some(sign) => sign.to_opt(),
            None => "--no-gpg-sign".to_owned(),
        });
        args.push(format!("--strategy={strategy}"));
        for x in &self.state.xopts {
            args.push(format!("-X{x}"));
        }
        args.push("-F".to_owned());
        args.push(
            self.merge_dir
                .join("message")
                .to_string_lossy()
                .into_owned(),
        );
        args.extend(targets.iter().map(ObjectId::to_hex));
        let mut env: Vec<(String, String)> = vec![
            ("GIT_AUTHOR_NAME".into(), lossy(&author.name)),
            ("GIT_AUTHOR_EMAIL".into(), lossy(&author.email)),
            ("GIT_AUTHOR_DATE".into(), format!("@{}", author.time)),
        ];
        if self.state.cdate_is_adate {
            env.push(("GIT_COMMITTER_DATE".into(), format!("@{}", author.time)));
        }
        let _ = rgit_fs::stdio::stdout().flush();
        let exe = rgit_fs::spawn::self_exe().map_err(io_die)?;
        let status = std::process::Command::new(exe)
            .raw_args(&args)
            .envs(self.ctx.child_env())
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .status()
            .map_err(io_die)?;
        self.cache = None;
        Ok(status.success())
    }

    fn prepare_message(&mut self, message: Vec<u8>, comment: &str) -> Result<Vec<u8>, Die> {
        let gd = self.gd.clone();
        let (ctx, repo) = self.parts()?;
        let hooks = crate::hooks::for_repo(ctx, &repo.setup, &repo.config)?;
        if !hooks.exists("prepare-commit-msg") {
            return Ok(message);
        }
        let editmsg = gd.join("COMMIT_EDITMSG");
        write(&editmsg, &message)?;
        let shown = rgit_fs::path::join(&repo.setup.git_dir, "COMMIT_EDITMSG");
        let shown = shown.to_string_lossy().into_owned();
        let mut o = RunOptions::with_args([shown.as_str(), "message"]);
        o.env.push(("GIT_EDITOR".into(), ":".into()));
        let _ = rgit_fs::stdio::stdout().flush();
        let outcome = crate::hooks::run(&hooks, "prepare-commit-msg", &o)?;
        if !outcome.ok() {
            return Err(Die::Exit(1));
        }
        let edited = std::fs::read(&editmsg).map_err(io_die)?;
        Ok(rgit_commit::message::cleanup(
            &edited,
            rgit_commit::message::Cleanup::Verbatim.resolve(false),
            comment,
        ))
    }

    fn sign(&mut self, commit: &mut Commit, committer: &Signature) -> Result<bool, Die> {
        self.parts()?;
        let Some(sign) = &self.state.gpg_sign else {
            return Ok(true);
        };
        let repo = self.cache.as_ref().expect("opened");
        match signing::sign_commit(&repo.config, repo.hash, commit, sign, committer) {
            Ok(()) => Ok(true),
            Err(SignError::Failed) => {
                eprintln!(
                    "error: {}",
                    crate::messages::signing::FAILED_TO_WRITE_COMMIT
                );
                Ok(false)
            }
            Err(SignError::Die(d)) => Err(d),
        }
    }

    fn record(
        &mut self,
        commit: Commit,
        head: Option<ObjectId>,
        reflog: String,
    ) -> Result<ObjectId, Die> {
        use rgit_porcelain::commit::RecordError;
        let (ctx, repo) = self.parts()?;
        let setup = &repo.setup;
        let config = refs_support::load_config(ctx, setup)?;
        let store = refs_support::ref_store(setup, &config);
        let objects = Objects::open(setup);
        let mut hooks = UpdateHooks::new(setup, &config, &objects);
        rgit_porcelain::commit::record_head::<std::convert::Infallible>(
            repo.odb(),
            &store,
            &mut hooks,
            commit,
            head,
            reflog,
            None,
        )
        .map_err(|e| match e {
            RecordError::Write(e) => Die::from_error(&e),
            RecordError::Ref(e) => Die::from_error(&e),
            RecordError::Sign(never) => match never {},
        })
    }

    fn post_commit(&mut self) -> Result<(), Die> {
        let (ctx, repo) = self.parts()?;
        let hooks = crate::hooks::for_repo(ctx, &repo.setup, &repo.config)?;
        let o = RunOptions::with_args(std::iter::empty::<&str>());
        crate::hooks::run(&hooks, "post-commit", &o)?;
        Ok(())
    }

    fn post_rewrite_amend(&mut self, old: &ObjectId, new: &ObjectId) -> Result<(), Die> {
        let (ctx, repo) = self.parts()?;
        let hooks = crate::hooks::for_repo(ctx, &repo.setup, &repo.config)?;
        if hooks.exists("post-rewrite") {
            let data = format!("{} {}\n", old.to_hex(), new.to_hex());
            let mut o = RunOptions::with_args(["amend"]);
            o.stdin = Input::Data(data.as_bytes());
            crate::hooks::run(&hooks, "post-rewrite", &o)?;
        }
        Ok(())
    }

    fn edit_commit(&mut self, edit: steps::EditCommit<'_>) -> Result<i32, Die> {
        use steps::EditCommit as E;
        let squash = self
            .merge_dir
            .join(steps::MESSAGE_SQUASH)
            .to_string_lossy()
            .into_owned();
        let env = |what: &str| {
            vec![(
                "GIT_REFLOG_ACTION".to_owned(),
                format!("{} ({what})", self.action),
            )]
        };
        let (args, env, to_stderr): (Vec<&str>, _, bool) = match edit {
            E::Reword => (vec!["--amend", "--allow-empty", "-e"], env("reword"), false),
            E::StopEmpty => (vec!["-n", "--no-edit"], Vec::new(), true),
            E::MeldEmpty { what, to_stderr } => (
                vec!["--amend", "-n", "--cleanup=strip", "-F", &squash],
                env(what),
                to_stderr,
            ),
            E::Meld {
                what,
                edit,
                to_stderr,
            } => (
                vec![
                    "--amend",
                    "--allow-empty",
                    "-n",
                    if edit { "-e" } else { "--cleanup=strip" },
                    "-F",
                    &squash,
                ],
                env(what),
                to_stderr,
            ),
            E::Merge => (
                vec!["--amend", "--allow-empty", "-n", "-e"],
                env("merge"),
                false,
            ),
        };
        let args: Vec<String> = args.into_iter().map(str::to_owned).collect();
        let code = self.commit_child(&args, &env, to_stderr)?;
        self.cache = None;
        Ok(code)
    }

    fn signoff(&mut self, message: &[u8], comment: &str) -> Result<Vec<u8>, Die> {
        sequencer::signoff_message(self.cached()?, message, comment).map_err(fail_die)
    }

    fn add_trailers(&mut self, message: Vec<u8>, comment: &str) -> Result<Vec<u8>, Die> {
        if self.state.trailers.is_empty() {
            return Ok(message);
        }
        self.parts()?;
        let repo = self.cache.as_ref().expect("opened");
        add_trailers(&self.state.trailers, repo, message, comment)
    }

    fn write_patch(&mut self, parent: &ObjectId, id: &ObjectId) -> Result<(), Die> {
        let (_, patch) = run_child(
            self.ctx,
            &[
                "diff",
                "--no-color",
                "--no-ext-diff",
                &parent.to_hex(),
                &id.to_hex(),
            ],
            true,
        )?;
        write(&self.merge_dir.join("patch"), patch)
    }

    fn rerere(&mut self) -> Result<(), Die> {
        crate::rerere::auto(self.ctx, self.state.rerere)?;
        self.cache = None;
        Ok(())
    }

    fn exec(&mut self, cmd: &str) -> Result<bool, Die> {
        let _ = rgit_fs::stdio::stdout().flush();
        let work_tree = self.cached()?.work_tree()?;
        self.cache = None;
        // A plain program runs directly, anything else through the shell.
        let plain = !cmd.is_empty()
            && cmd
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_./+,:@".contains(&b));
        let mut command = if plain {
            rgit_fs::spawn::command(cmd)
        } else {
            let mut c = std::process::Command::new(rgit_fs::spawn::shell_path());
            c.raw_arg("-c").raw_arg(cmd);
            c
        };
        command.current_dir(&work_tree).envs(self.ctx.child_env());
        Ok(match command.status() {
            Ok(s) => s.success(),
            Err(e) => {
                if cfg!(windows) && plain {
                    // Git for Windows says "spawn", with the C library's reason.
                    let reason = if e.kind() == std::io::ErrorKind::NotFound {
                        "No such file or directory".to_owned()
                    } else {
                        rgit_fs::messages::strerror(&e)
                    };
                    eprintln!("error: cannot spawn {cmd}: {reason}");
                } else {
                    let reason = rgit_fs::messages::strerror(&e);
                    eprintln!("error: {}", msg::cannot_run(cmd, &reason));
                }
                false
            }
        })
    }

    fn local_changes(&mut self) -> Result<(bool, bool), Die> {
        local_changes(self.cached()?)
    }

    fn note(&mut self, note: steps::Note<'_>) -> Result<(), Die> {
        use steps::Note as N;
        match note {
            N::StoppedAt { abbrev, subject } => eprintln!("{}", msg::stopped_at(abbrev, subject)),
            N::StoppedAtEdit { abbrev, rest } => {
                eprintln!("{}", msg::stopped_at_edit(abbrev, rest));
            }
            N::EditAdvice => eprint!("{}", self.edit_advice()),
            N::Conflict { abbrev, subject } => {
                eprintln!("error: {}", seqmsg::could_not_apply(abbrev, subject));
                let (ctx, repo) = self.parts()?;
                ctx.advisor(&repo.config)?
                    .advise(Advice::MergeConflict, msg::CONFLICT_ADVICE)
                    .map_err(Die::Fatal)?;
            }
            N::CouldNotApply { label, rest } => eprintln!("{}", msg::could_not_apply(label, rest)),
            N::Dropping { id, subject } => {
                eprintln!("{}", seqmsg::dropping(&id.to_hex(), subject));
            }
            N::Executing { command } => eprintln!("{}", msg::executing(command)),
            N::ExecFailed { command } => {
                eprintln!("warning: {}", msg::execution_failed(command));
                eprintln!("{}", msg::EXEC_FAILED_ADVICE);
            }
            N::Rescheduled { line } => {
                let (ctx, repo) = self.parts()?;
                let advisor = ctx.advisor(&repo.config)?;
                eprint!("{}", advisor.hint(&msg::rescheduled(line)));
            }
            N::ExecLeftChanges { command, unstaged } => {
                eprintln!(
                    "error: {}",
                    if unstaged {
                        msg::UNSTAGED_CHANGES
                    } else {
                        msg::UNCOMMITTED_CHANGES
                    }
                );
                eprintln!("warning: {}", msg::execution_left_changes(command));
            }
            N::InvalidLabel { name } => eprintln!("error: {}", msg::invalid_label(name)),
            N::CouldNotResolve { name } => eprintln!("error: {}", msg::could_not_resolve(name)),
            N::UnableToParse { name } => eprintln!("error: {}", msg::unable_to_parse(name)),
            _ => {}
        }
        Ok(())
    }
}

/// The commands of a rebase for the shared loop: the editor, hooks,
/// `exec`, signing and the messages are the command line's.
struct Steps<'r, 'c> {
    rb: &'r mut Rebase<'c>,
    dir: PathBuf,
}

impl engine::TodoSteps for Steps<'_, '_> {
    type Stop = i32;
    type Error = Die;

    fn dir(&self) -> &Path {
        &self.dir
    }

    fn io_error(&self, _path: &Path, error: std::io::Error) -> Die {
        io_die(error)
    }

    fn progress(&mut self, done: usize, total: usize) {
        if !self.rb.state.quiet {
            let end = if self.rb.state.verbose { "\n" } else { "\r" };
            eprint!("{}{end}", msg::progress(done, total));
        }
    }

    fn step(&mut self, item: &todo::Item, todo: &mut todo::Todo) -> Result<engine::Flow<i32>, Die> {
        self.rb.step(item, todo)
    }

    fn reread(&mut self) -> Result<Result<todo::Todo, i32>, Die> {
        Ok(self.rb.read_todo()?.map_err(|()| 1))
    }

    fn reschedule(&mut self, todo: &todo::Todo) -> CmdResult {
        self.rb.reschedule(todo)
    }

    fn finish(&mut self) -> CmdResult {
        self.rb.finish()
    }
}

/// Removes the labels (`refs/rewritten/*`) of `--rebase-merges`.
fn delete_labels(ctx: &Context, repo: &Repo) -> Result<(), Die> {
    for (name, id) in repo.refs.list("refs/rewritten/") {
        ref_tx(
            ctx,
            repo,
            RefUpdate::delete(name.as_str(), repo.hash, Some(id)),
            false,
        )?;
    }
    Ok(())
}

/// Resets the index and work tree from `old` to the tree `new`, throwing
/// away local changes to tracked files but refusing to overwrite
/// untracked ones (`--abort`, `--skip`); `fatal` is the message then.
fn reset_protecting_untracked(
    repo: &Repo,
    old: ObjectId,
    new: ObjectId,
    fatal: String,
) -> Result<(), Die> {
    let (index, _) = repo.read_index()?;
    let tracked: HashSet<&[u8]> = index.entries().iter().map(|e| e.path()).collect();
    let mut flat = crate::tree_changes::Flat::new();
    crate::tree_changes::flatten_tree(repo, &new, &mut flat)?;
    let work_tree = repo.work_tree()?;
    let mut in_the_way = Vec::new();
    for path in flat.keys() {
        if tracked.contains(path.as_slice()) {
            continue;
        }
        let p = work_tree.join(lossy(path));
        if std::fs::symlink_metadata(&p).is_ok_and(|m| !m.is_dir()) {
            in_the_way.push(path.clone());
        }
    }
    drop(index);
    if !in_the_way.is_empty() {
        let mut text = format!("error: {}\n", msg::UNTRACKED_OVERWRITTEN_BY_RESET);
        for p in &in_the_way {
            let mut q = Vec::new();
            crate::quote::write_quoted(&mut q, p, repo.quote_path());
            text.push('\t');
            text.push_str(&lossy(&q));
            text.push('\n');
        }
        text.push_str(msg::MOVE_OR_REMOVE_BEFORE_RESET);
        eprintln!("{text}");
        eprintln!("{}", rgit_unpack::messages::ABORTING);
        return Err(Die::Fatal(fatal));
    }
    crate::switch_branch::move_index(repo, old, new, true)?;
    Ok(())
}

/// `git rebase --continue`.
pub fn continue_rebase(ctx: &mut Context) -> CmdResult {
    let mut rb = Rebase::load(ctx)?;
    if rb.apply {
        let state = rb.state.clone();
        return apply::resume(rb.ctx, &state, "--continue");
    }
    let mut repo = rb.repo()?;
    let dir = state_dir(&repo);

    // The edited todo list was rejected: check it again and start.
    if !dir.join("msgnum").exists() {
        let comment = crate::commands::commit::comment_string(&repo, b"")?;
        let text = read_text(dir.join("git-rebase-todo")).unwrap_or_default();
        {
            let mut resolve = |name: &str| resolve_named(&mut repo, name);
            if let Ok(t) = todo::parse(&text, &comment, &mut resolve) {
                write(&dir.join("end"), format!("{}\n", t.count()))?;
            }
        }
        let todo = match validate(
            rb.ctx,
            &mut repo,
            &text,
            &comment,
            Some(msg::PLEASE_FIX_WITH_EDIT_TODO),
        ) {
            Ok(t) => t,
            Err(()) => return Ok(1),
        };
        write_adj(&dir.join("git-rebase-todo"), todo.text(), repo.shared())?;
        update_refs::sync(&repo, &todo)?;
        drop(repo);
        return rb.run(todo);
    }

    let (index, mtime) = repo.read_index_sparse()?;
    let mut unmerged: Vec<Vec<u8>> = Vec::new();
    for e in index.entries() {
        if e.stage().is_conflict() && unmerged.last().map(Vec::as_slice) != Some(e.path()) {
            unmerged.push(e.path().to_vec());
        }
    }
    let checker = repo.checker(mtime)?;
    let dirty = index.entries().iter().any(|e| {
        !e.stage().is_conflict()
            && !e.mode.is_gitlink()
            && !e.mode.is_dir()
            && !matches!(
                checker.check(e),
                Ok(rgit_worktree::stat::Status::Unchanged | rgit_worktree::stat::Status::StatOnly)
            )
    });
    if !unmerged.is_empty() || dirty {
        for p in &unmerged {
            let mut q = Vec::new();
            crate::quote::write_quoted(&mut q, p, repo.quote_path());
            println!("{}", msg::needs_merge(&lossy(&q)));
        }
        println!("{}", msg::MUST_EDIT_CONFLICTS);
        return Ok(1);
    }
    let head = sequencer::head_commit(&mut repo)
        .ok_or_else(|| Die::Fatal(seqmsg::could_not_read("HEAD")))?;
    let head_tree = sequencer::tree_of(&repo, &head).map_err(fail_die)?;
    let staged = !sequencer::index_matches_tree(&repo, &index, &head_tree)?;
    drop(index);
    let stopped = read_text(dir.join("stopped-sha"))
        .ok()
        .and_then(|s| parse_oid(&repo, &s));
    let amend = read_text(dir.join("amend"))
        .ok()
        .and_then(|s| parse_oid(&repo, &s));
    let in_chain = dir.join(CURRENT_FIXUPS).exists();
    let next = match rb.read_todo()? {
        Ok(t) => t,
        Err(()) => return Ok(1),
    };
    let next_item = next.peek().cloned();
    let chain_ends = !next_item.as_ref().is_some_and(|i| i.cmd.melds());
    let continue_env = || {
        vec![(
            "GIT_REFLOG_ACTION".to_owned(),
            format!("{} (continue)", reflog_action()),
        )]
    };
    if staged && !in_chain {
        if amend.is_some_and(|a| a != head) {
            eprintln!("error: {}", msg::UNCOMMITTED_AFTER_EDIT);
            return Ok(1);
        }
        if amend.is_none() && stopped.is_none() {
            eprintln!("error: {}", msg::STAGED_CHANGES);
            return Ok(1);
        }
    }
    if staged {
        if in_chain {
            // A conflicted `squash`/`fixup`: the user edits the message.
            let comment = crate::commands::commit::comment_string(&repo, b"")?;
            let (template, _) = steps::squash_message(&mut rb, &comment)?;
            write(&dir.join(MESSAGE_SQUASH), &template)?;
            let args = vec![
                "--amend".to_owned(),
                "--allow-empty".to_owned(),
                "-n".to_owned(),
                "-e".to_owned(),
                "-F".to_owned(),
                dir.join(MESSAGE_SQUASH).to_string_lossy().into_owned(),
            ];
            drop(repo);
            let code = rb.commit_child(&args, &continue_env(), false)?;
            if code != 0 {
                return Ok(code);
            }
        } else if amend.is_some() {
            // `edit`: the changes amend the stopped commit, with the
            // message recorded at the stop.
            drop(repo);
            let mut args = ["--amend", "-n", "-e"].map(str::to_owned).to_vec();
            let message = dir.join("message");
            if message.exists() {
                args.push("-F".to_owned());
                args.push(message.to_string_lossy().into_owned());
            }
            let code = rb.commit_child(&args, &continue_env(), false)?;
            if code != 0 {
                return Ok(code);
            }
        } else {
            if let Err(e) = check_author_script(&dir.join("author-script")) {
                eprintln!("error: {e}");
                eprintln!("error: {}", msg::STAGED_CHANGES);
                eprintln!("error: {}", msg::COULD_NOT_COMMIT_STAGED);
                return Ok(1);
            }
            let mut env: Vec<(String, String)> = read_author_script(&dir.join("author-script"));
            if rb.state.ignore_date {
                env.retain(|(k, _)| k != "GIT_AUTHOR_DATE");
                env.push(("GIT_AUTHOR_DATE".to_owned(), format!("@{}", now())));
            }
            if rb.state.cdate_is_adate
                && let Some((_, d)) = env.iter().find(|(k, _)| k == "GIT_AUTHOR_DATE")
            {
                env.push(("GIT_COMMITTER_DATE".to_owned(), d.clone()));
            }
            env.extend(continue_env());
            let message = dir.join("message");
            // git lets the user edit the message (when an editor is set up).
            let mut args = vec!["-n".to_owned(), "-e".to_owned()];
            if message.exists() {
                args.push("-F".to_owned());
                args.push(message.to_string_lossy().into_owned());
            }
            drop(repo);
            let code = rb.commit_child(&args, &env, false)?;
            if code != 0 {
                return Ok(code);
            }
        }
        let mut repo = rb.repo()?;
        if let (Some(old), Some(new)) = (stopped, sequencer::head_commit(&mut repo)) {
            rb.record_rewritten(&old, &new, next_item.as_ref())?;
        }
        if in_chain && chain_ends {
            rb.end_chain(&repo)?;
        } else if in_chain && let Some(h) = sequencer::head_commit(&mut repo) {
            // The edited message starts the rest of the chain.
            let commit = sequencer::read_commit(&repo, &h).map_err(fail_die)?;
            write(&dir.join(SQUASH_FIRST), commit.message())?;
            let _ = std::fs::remove_file(dir.join(CURRENT_FIXUPS));
        }
    } else if in_chain {
        rb.clear_stop()?;
        if let Some(code) = steps::drop_from_chain(&mut rb, &next, "continue")? {
            return Ok(code);
        }
    } else if amend.is_some()
        && let Some(old) = stopped
    {
        let mut repo = rb.repo()?;
        if let Some(new) = sequencer::head_commit(&mut repo) {
            rb.record_rewritten(&old, &new, next_item.as_ref())?;
        }
    }
    rb.clear_stop()?;
    rb.run(next)
}

/// `git rebase --skip`.
pub fn skip(ctx: &mut Context) -> CmdResult {
    let mut rb = Rebase::load(ctx)?;
    if rb.apply {
        let state = rb.state.clone();
        return apply::resume(rb.ctx, &state, "--skip");
    }
    crate::rerere::clear(rb.ctx)?;
    let mut repo = rb.repo()?;
    let head = sequencer::head_commit(&mut repo);
    if let Some(h) = head {
        let tree = sequencer::tree_of(&repo, &h).map_err(fail_die)?;
        reset_protecting_untracked(&repo, tree, tree, msg::COULD_NOT_DISCARD.to_owned())?;
    }
    // A pick skipped after it stopped on conflicts counts as rewritten to
    // the commit it was dropped on (the `post-rewrite` input, t5407); an
    // `edit` stop was recorded already, and an empty pick is not recorded.
    let dir = state_dir(&repo);
    let gd = git_dir(&repo);
    let skipped = read_text(dir.join("stopped-sha"))
        .ok()
        .and_then(|s| parse_oid(&repo, &s))
        .filter(|_| {
            !dir.join("amend").exists()
                && !dir.join(CURRENT_FIXUPS).exists()
                && !gd.join("CHERRY_PICK_HEAD").exists()
        });
    drop(repo);
    let todo = match rb.read_todo()? {
        Ok(t) => t,
        Err(()) => return Ok(1),
    };
    if let (Some(old), Some(new)) = (skipped, head) {
        rb.record_rewritten(&old, &new, todo.peek())?;
    }
    rb.clear_stop()?;
    // The skipped commit's merge result goes with it.
    rb.remove_git_file("AUTO_MERGE")?;
    if let Some(code) = steps::drop_from_chain(&mut rb, &todo, "skip")? {
        return Ok(code);
    }
    rb.run(todo)
}

/// `git rebase --abort`.
pub fn abort(ctx: &mut Context) -> CmdResult {
    let rb = Rebase::load(ctx)?;
    let dir = rb.dir()?;
    crate::rerere::clear(rb.ctx)?;
    let mut repo = rb.repo()?;
    let head = sequencer::head_commit(&mut repo);
    let head_tree = match head {
        Some(h) => sequencer::tree_of(&repo, &h).map_err(fail_die)?,
        None => ObjectId::empty_tree(repo.hash),
    };
    let orig = rb.state.orig_head;
    let orig_tree = sequencer::tree_of(&repo, &orig).map_err(fail_die)?;
    reset_protecting_untracked(
        &repo,
        head_tree,
        orig_tree,
        msg::could_not_move_back(&orig.to_hex()),
    )?;
    let head_name = rb.state.head_name.clone();
    if head_name.starts_with("refs/") {
        let what = msg::reflog(&rb.action, "abort", &msg::returning_to(&head_name));
        // The branch goes back to where the rebase started, also when it
        // was moved meanwhile.
        let old = repo.refs.resolve(&head_name);
        if old != Some(orig) {
            let update = match old {
                Some(o) => RefUpdate::update(head_name.as_str(), orig, Some(o)),
                None => RefUpdate::create(head_name.as_str(), orig),
            };
            ref_tx(rb.ctx, &repo, update.message(what.clone()), false)?;
        }
        attach_head(rb.ctx, &repo, &head_name, &what)?;
    } else {
        let what = msg::reflog(&rb.action, "abort", &msg::returning_to(&orig.to_hex()));
        detach_head(rb.ctx, &repo, orig, &what)?;
    }
    rb.clear_stop()?;
    delete_labels(rb.ctx, &repo)?;
    for f in ["REBASE_HEAD", "AUTO_MERGE"] {
        let _ = rgit_refs::remove_root_ref_file(&git_dir(&repo), f);
    }
    let _ = std::fs::remove_dir_all(dir);
    drop(repo);
    crate::maintenance::run_auto(rb.ctx);
    if let Some(s) = rb.state.autostash.clone() {
        apply_autostash(rb.ctx, &s)?;
    }
    Ok(0)
}

/// `git rebase --quit`.
pub fn quit(ctx: &mut Context) -> CmdResult {
    let rb = Rebase::load(ctx)?;
    let dir = rb.dir()?;
    if let Some(s) = rb.state.autostash.clone() {
        store_autostash(rb.ctx, &s)?;
    }
    let repo = rb.repo()?;
    delete_labels(rb.ctx, &repo)?;
    let _ = std::fs::remove_dir_all(dir);
    Ok(0)
}

/// `git rebase --edit-todo`.
/// `--show-current-patch`: `am --show-current-patch` for the apply back
/// end, else `show REBASE_HEAD`, run as a child `git`.
pub fn show_current_patch(ctx: &mut Context) -> CmdResult {
    let rb = Rebase::load(ctx)?;
    let argv: &[&str] = if rb.apply {
        &["am", "--show-current-patch"]
    } else {
        &["show", "REBASE_HEAD", "--"]
    };
    let argv: Vec<String> = argv.iter().map(|&a| a.to_owned()).collect();
    crate::alias::run_git_child(rb.ctx, &argv, "git")
}

pub fn edit_todo(ctx: &mut Context) -> CmdResult {
    let rb = Rebase::load(ctx)?;
    if rb.apply {
        return Err(Die::Fatal(msg::EDIT_TODO_NOT_INTERACTIVE.to_owned()));
    }
    let mut repo = rb.repo()?;
    let dir = state_dir(&repo);
    let path = dir.join("git-rebase-todo");
    let comment = crate::commands::commit::comment_string(&repo, b"")?;
    let text = read_text(&path).unwrap_or_default();
    let parsed = {
        let mut resolve = |name: &str| resolve_named(&mut repo, name);
        todo::parse(&text, &comment, &mut resolve)
    };
    let help = todo_help(&repo, &comment, None);
    let mut shown = match parsed {
        Ok(t) => {
            // Once the rebase runs, missing commits are those removed now.
            if dir.join("msgnum").exists() {
                write_adj(
                    &dir.join("git-rebase-todo.backup"),
                    t.text() + &help,
                    repo.shared(),
                )?;
            }
            render_for_edit(&repo, &t)
        }
        Err(bad) => {
            print_bad(rb.ctx, &repo, &bad)?;
            text.clone()
        }
    };
    shown.push_str(&help);
    write(&path, shown)?;
    if let Err(code) = sequence_edit(rb.ctx, &repo, &path) {
        return Ok(code);
    }
    let edited = read_text(&path).map_err(io_die)?;
    match validate(rb.ctx, &mut repo, &edited, &comment, None) {
        Ok(t) => {
            write(&path, t.text())?;
            update_refs::sync(&repo, &t)?;
            Ok(0)
        }
        Err(()) => Ok(1),
    }
}

/// Keeps the autostash `hex` in the stash list (`--quit`).
pub(crate) fn store_autostash(ctx: &Context, hex: &str) -> Result<(), Die> {
    run_child(
        ctx,
        &["stash", "store", "-q", "-m", msg::AUTOSTASH_MESSAGE, hex],
        true,
    )?;
    eprint!("{}", msg::AUTOSTASH_KEPT);
    Ok(())
}
