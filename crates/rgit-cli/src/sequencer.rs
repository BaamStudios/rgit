// SPDX-License-Identifier: MIT
//! The sequencer behind `git cherry-pick` and `git revert`
//! (Documentation/git-cherry-pick.adoc, git-revert.adoc, sequencer.adoc,
//! config/revert.adoc), part of #58.
//!
//! - Picking or reverting one commit after the other: a three-way merge of
//!   the commit's change (`rgit-merge`, labels "HEAD", "<abbrev>
//!   (<subject>)" and "parent of ..."), the two-way update of the index and
//!   work tree from `HEAD` (refusing to lose local changes), the commit with
//!   the original author (cherry-pick) or the revert message, the summary
//!   and the reflog entry "<action>: <subject>";
//! - the state of a sequence in `.git/sequencer/` (`todo` with the current
//!   commit first, `head`, `abort-safety`, `opts`), `CHERRY_PICK_HEAD`,
//!   `REVERT_HEAD` and `MERGE_MSG` after a conflict, and `--continue`,
//!   `--skip`, `--abort`, `--quit`;
//! - a single commit given on its own is picked without sequencer state, so
//!   that it can be used in the middle of a sequence.
//!
//! The behaviour was derived from the documentation and differential tests
//! against the `git` binary (`tests/sequencer.rs`). The sequencer only
//! knows `pick` and `revert` so far; rebase (#154) will add its commands.
//!
//! rerere runs after a conflict (`--[no-]rerere-autoupdate` is kept in
//! `opts` as `allow-rerere-auto`); `--continue` commits through
//! `git commit`, which records the resolution.
//!
//! Not yet: the merge strategies `resolve`, `octopus` and `subtree`
//! (#153), `-S` (#51).

use crate::argv::CommandArgs as _;
use std::io::Write as _;
use std::path::PathBuf;

use rgit_commit::message as cmsg;
use rgit_config::SystemEnv;
use rgit_fs::LockFile;
use rgit_hash::ObjectId;
use rgit_hook::RunOptions;
use rgit_ident::ident::{IdentConfig, Resolver as IdentResolver, Role, Strictness};
use rgit_merge::MergeResult;
use rgit_object::{Commit, Object, ObjectKind, Signature};
use rgit_porcelain::sequencer::{config_quote, engine, options_file_entries, pick};
use rgit_refs::{RefUpdate, Transaction};
use rgit_unpack::{Merge, Porcelain, Worktree};
use rgit_worktree::stat::smudge_racy_entries;

use crate::commands::read_tree::{path_options, unpack_failed};
use crate::messages::sequencer as msg;
use crate::prelude::*;
use crate::refs_support::{self, Objects, UpdateHooks};
use crate::repo::Mode;
use crate::repository::Repo;

/// What a command of the sequence does with its commit, and one line of
/// the todo list (shared with the library).
pub use rgit_porcelain::sequencer::engine::{Action, Pick as Item};

/// The options of a sequence (stored in `.git/sequencer/opts`).
#[derive(Debug, Clone)]
pub struct Opts {
    pub action: Action,
    pub no_commit: bool,
    /// `-e`/`--no-edit`; `None` when neither was given.
    pub edit: Option<bool>,
    pub allow_empty: bool,
    pub allow_empty_message: bool,
    /// `--empty=keep`, `--keep-redundant-commits`.
    pub keep_redundant: bool,
    /// `--empty=drop`.
    pub drop_redundant: bool,
    pub signoff: bool,
    /// `-x`.
    pub record_origin: bool,
    pub allow_ff: bool,
    /// `-m`: the parent number, 0 when not given.
    pub mainline: usize,
    pub strategy: Option<String>,
    pub xopts: Vec<String>,
    /// `--cleanup`.
    pub cleanup: Option<String>,
    /// `revert --reference`, `revert.reference`.
    pub reference: bool,
    /// `-S[<key>]` or `commit.gpgSign` (resolved when the operation
    /// starts).
    pub gpg_sign: Option<crate::signing::Sign>,
    /// `--[no-]rerere-autoupdate`; `None` follows `rerere.autoUpdate`.
    pub allow_rerere_auto: Option<bool>,
}

impl Opts {
    pub fn new(action: Action) -> Opts {
        Opts {
            action,
            no_commit: false,
            edit: None,
            allow_empty: false,
            allow_empty_message: false,
            keep_redundant: false,
            drop_redundant: false,
            signoff: false,
            record_origin: false,
            allow_ff: false,
            mainline: 0,
            strategy: None,
            xopts: Vec::new(),
            cleanup: None,
            reference: false,
            gpg_sign: None,
            allow_rerere_auto: None,
        }
    }

    /// The `opts` file (a configuration file with an `[options]` section).
    fn to_file(&self) -> String {
        let mut out = String::from("[options]\n");
        let mut kv = |k: &str, v: &str| {
            out.push('\t');
            out.push_str(k);
            out.push_str(" = ");
            out.push_str(&config_quote(v));
            out.push('\n');
        };
        if self.no_commit {
            kv("no-commit", "true");
        }
        if let Some(e) = self.edit {
            kv("edit", if e { "true" } else { "false" });
        }
        if self.allow_empty {
            kv("allow-empty", "true");
        }
        if self.allow_empty_message {
            kv("allow-empty-message", "true");
        }
        if self.keep_redundant {
            kv("keep-redundant-commits", "true");
        }
        if self.drop_redundant {
            kv("drop-redundant-commits", "true");
        }
        if self.signoff {
            kv("signoff", "true");
        }
        if self.record_origin {
            kv("record-origin", "true");
        }
        if self.allow_ff {
            kv("allow-ff", "true");
        }
        if self.mainline > 0 {
            kv("mainline", &self.mainline.to_string());
        }
        if let Some(s) = &self.strategy {
            kv("strategy", s);
        }
        for x in &self.xopts {
            kv("strategy-option", x);
        }
        if let Some(c) = &self.cleanup {
            kv("default-msg-cleanup", c);
        }
        if let Some(r) = self.allow_rerere_auto {
            kv("allow-rerere-auto", if r { "true" } else { "false" });
        }
        match &self.gpg_sign {
            Some(crate::signing::Sign::Key(k)) => kv("gpg-sign", k),
            Some(crate::signing::Sign::Default) => kv("gpg-sign", ""),
            None => {}
        }
        out
    }

    /// Reads the `opts` file into `self` (missing keys keep their value).
    fn read_file(&mut self, data: &[u8]) {
        for (key, value) in options_file_entries(data) {
            let truth = || rgit_config::value::parse_bool(Some(value.as_bytes())).unwrap_or(false);
            match key.as_str() {
                "no-commit" => self.no_commit = truth(),
                "edit" => self.edit = Some(truth()),
                "allow-empty" => self.allow_empty = truth(),
                "allow-empty-message" => self.allow_empty_message = truth(),
                "keep-redundant-commits" => self.keep_redundant = truth(),
                "drop-redundant-commits" => self.drop_redundant = truth(),
                "signoff" => self.signoff = truth(),
                "record-origin" => self.record_origin = truth(),
                "allow-ff" => self.allow_ff = truth(),
                "mainline" => self.mainline = value.parse().unwrap_or(0),
                "strategy" => self.strategy = Some(value),
                "strategy-option" => self.xopts.push(value),
                "default-msg-cleanup" => self.cleanup = Some(value),
                "allow-rerere-auto" => self.allow_rerere_auto = Some(truth()),
                "gpg-sign" => self.gpg_sign = Some(crate::signing::Sign::from_arg(Some(&value))),
                _ => {}
            }
        }
    }
}

/// Why a step failed. The caller adds "fatal: <action> failed".
#[derive(Debug)]
pub enum Fail {
    /// Print "error: <message>".
    Error(String),
    /// The messages were printed already.
    Printed,
    /// Pass this on unchanged.
    Die(Die),
}

impl From<Die> for Fail {
    fn from(d: Die) -> Fail {
        Fail::Die(d)
    }
}

/// How a step ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Step {
    /// Applied (and committed unless `--no-commit`).
    Done,
    /// Stopped for the user (a conflict, or a commit that failed); exit 1.
    Stopped,
}

pub(crate) fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// The first line of a commit message.
pub(crate) use rgit_porcelain::sequencer::subject_line;

/// The sequencer working on one repository.
pub struct Sequencer<'c> {
    pub ctx: &'c mut Context,
    pub opts: Opts,
    pub git_dir: PathBuf,
    /// `GIT_REFLOG_ACTION` or the action name.
    pub reflog_action: String,
    /// The picks this run has made.
    picked: usize,
    /// The repository the last step used, with what its configuration was
    /// read from: the next step takes it over while that is unchanged
    /// (see [`ConfigStamp`]).
    held: Option<(Repo, ConfigStamp)>,
    /// `core.sharedRepository` of the repository.
    pub shared: rgit_fs::SharedRepository,
}

/// The identity of the configuration files a repository was opened with
/// (inode, size, modification and change times), or `None` when its
/// configuration includes other files (then every step opens it anew).
type ConfigStamp = Option<Vec<Option<(u64, u64, i64, i64)>>>;

#[cfg(unix)]
fn file_identity(m: &std::fs::Metadata) -> (u64, u64, i64, i64) {
    use std::os::unix::fs::MetadataExt;
    (
        m.ino(),
        m.size(),
        m.mtime_nsec() ^ (m.mtime() << 20),
        m.ctime_nsec() ^ (m.ctime() << 20),
    )
}

#[cfg(not(unix))]
fn file_identity(m: &std::fs::Metadata) -> (u64, u64, i64, i64) {
    let t = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_nanos() as i64);
    (0, m.len(), t, 0)
}

fn config_stamp(repo: &Repo) -> ConfigStamp {
    let includes = repo.config.entries().iter().any(|e| {
        e.include_depth > 0 || e.name.starts_with(b"include.") || e.name.starts_with(b"includeif.")
    });
    if includes {
        return None;
    }
    let home = crate::argv::env_string("HOME").unwrap_or_default();
    let mut files = vec![
        repo.setup.common_dir.join("config"),
        repo.setup.git_dir.join("config"),
        repo.setup.git_dir.join("config.worktree"),
        PathBuf::from(format!("{home}/.gitconfig")),
        PathBuf::from(format!("{home}/.config/git/config")),
        PathBuf::from("/etc/gitconfig"),
    ];
    for var in ["XDG_CONFIG_HOME", "GIT_CONFIG_GLOBAL", "GIT_CONFIG_SYSTEM"] {
        if let Some(v) = crate::argv::env_string(var) {
            files.push(PathBuf::from(&v).join("git/config"));
            files.push(PathBuf::from(v));
        }
    }
    Some(
        files
            .iter()
            .map(|f| {
                std::fs::metadata(repo.setup.cwd.join(f))
                    .ok()
                    .map(|m| file_identity(&m))
            })
            .collect(),
    )
}

impl<'c> Sequencer<'c> {
    pub fn new(ctx: &'c mut Context, opts: Opts) -> Result<Sequencer<'c>, Die> {
        // Every pick opens the repository again: keep the object
        // database (its packs and listings) from one open to the next.
        ctx.shared_objects
            .get_or_insert_with(|| std::sync::Arc::new(rgit_porcelain::SharedObjects::new()));
        let repo = Repo::open(ctx, Mode::Required)?;
        repo.work_tree()?;
        let git_dir = repo.setup.cwd.join(&repo.setup.git_dir);
        let reflog_action = crate::argv::env_string("GIT_REFLOG_ACTION")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| opts.action.name().to_owned());
        let stamp = config_stamp(&repo);
        Ok(Sequencer {
            ctx,
            opts,
            git_dir,
            reflog_action,
            picked: 0,
            shared: repo.shared(),
            held: Some((repo, stamp)),
        })
    }

    fn repo(&self) -> Result<Repo, Die> {
        Repo::open(self.ctx, Mode::Required)
    }

    /// The repository for a step: the one the last step left, when its
    /// configuration files are as they were, else a new opening.
    fn step_repo(&mut self) -> Result<Repo, Die> {
        if let Some((repo, stamp)) = self.held.take()
            && stamp.is_some()
            && config_stamp(&repo) == stamp
        {
            return Ok(repo);
        }
        self.repo()
    }

    /// Keeps `repo` for the next step.
    fn hold(&mut self, repo: Repo) {
        let stamp = config_stamp(&repo);
        self.held = Some((repo, stamp));
    }

    fn dir(&self) -> PathBuf {
        self.git_dir.join("sequencer")
    }

    fn path(&self, name: &str) -> PathBuf {
        self.git_dir.join(name)
    }

    /// The todo file as git names it in messages.
    fn todo_display(&self, repo: &Repo) -> String {
        rgit_fs::path::to_slash(repo.setup.git_dir.join("sequencer/todo"))
            .to_string_lossy()
            .into_owned()
    }

    pub fn in_progress(&self) -> bool {
        self.dir().is_dir()
    }

    /// Whether `CHERRY_PICK_HEAD` or `REVERT_HEAD` names a commit.
    fn pseudo_head(&self, action: Action) -> Option<ObjectId> {
        let data = rgit_refs::read_root_ref_text(&self.git_dir, action.head_file()).ok()?;
        let hex = data.trim_end();
        ObjectId::from_hex(
            if hex.len() == 64 {
                rgit_hash::HashKind::Sha256
            } else {
                rgit_hash::HashKind::Sha1
            },
            hex.as_bytes(),
        )
        .ok()
    }

    fn remove(&self, name: &str) {
        let _ = rgit_refs::remove_root_ref_file(&self.git_dir, name);
    }

    // ------------------------------------------------------------------
    // Starting a sequence.

    /// Applies `commits`. With `single`, no sequencer state is written (a
    /// single commit named on the command line).
    pub fn pick_revisions(&mut self, commits: &[ObjectId], single: bool) -> CmdResult {
        if single {
            let r = self.do_pick(&commits[0]);
            return self.finish_step(r);
        }
        if self.in_progress() {
            let action = self.opts.action.name();
            eprintln!("error: {}", msg::already_in_progress(action));
            let skip = self.pseudo_head(Action::Pick).is_some()
                || self.pseudo_head(Action::Revert).is_some();
            let repo = self.repo()?;
            self.ctx
                .advisor(&repo.config)?
                .advise_without_footer(
                    Advice::SequencerInUse,
                    &msg::already_in_progress_hint(action, skip),
                )
                .map_err(Die::Fatal)?;
            return Err(Die::Fatal(msg::failed(action)));
        }
        let mut repo = self.repo()?;
        let items: Vec<Item> = commits
            .iter()
            .map(|c| Item {
                action: self.opts.action,
                commit: *c,
                line: todo_rest(&repo, c),
            })
            .collect();
        let head = head_commit(&mut repo);
        // The directory keeps what the umask gives; `head` and `todo` in it
        // get the shared permissions (as in git).
        std::fs::create_dir_all(self.dir()).map_err(|e| Die::from_error(&e))?;
        if let Some(h) = head {
            let hex = format!("{}\n", h.to_hex());
            let path = self.dir().join("head");
            std::fs::write(&path, &hex).map_err(|e| Die::from_error(&e))?;
            self.shared.apply(&path).map_err(|e| Die::from_error(&e))?;
        }
        self.write_todo(&items)?;
        let opts_file = self.opts.to_file();
        if opts_file.lines().count() > 1 {
            std::fs::write(self.dir().join("opts"), opts_file).map_err(|e| Die::from_error(&e))?;
        }
        self.write_abort_safety(head)?;
        self.run_todo(items)
    }

    /// Prints the failure of a step and turns it into the exit code.
    fn finish_step(&self, r: Result<Step, Fail>) -> CmdResult {
        match r {
            Ok(Step::Done) => Ok(0),
            Ok(Step::Stopped) => Ok(1),
            Err(f) => Err(self.fail(f)),
        }
    }

    fn fail(&self, f: Fail) -> Die {
        match f {
            Fail::Error(m) => {
                eprintln!("error: {m}");
                Die::Fatal(msg::failed(self.opts.action.name()))
            }
            Fail::Printed => Die::Fatal(msg::failed(self.opts.action.name())),
            Fail::Die(d) => d,
        }
    }

    fn write_todo(&self, items: &[Item]) -> Result<(), Die> {
        engine::write_pick_todo(&self.dir(), items, self.shared).map_err(|e| Die::from_error(&e))
    }

    fn write_abort_safety(&self, head: Option<ObjectId>) -> Result<(), Die> {
        engine::write_abort_safety(&self.dir(), head).map_err(|e| Die::from_error(&e))
    }

    /// Applies the items one after the other through the shared loop
    /// ([`engine::run_picks`]): the todo list (with the current item
    /// first) and `abort-safety` kept up to date, the state removed at the
    /// end.
    fn run_todo(&mut self, items: Vec<Item>) -> CmdResult {
        let mut steps = Steps {
            dir: self.dir(),
            seq: self,
        };
        engine::run_picks(&mut steps, &items)
    }

    // ------------------------------------------------------------------
    // One step.

    /// Picks or reverts `id` onto `HEAD` (the shared step,
    /// [`pick::pick`], with the command line's host).
    fn do_pick(&mut self, id: &ObjectId) -> Result<Step, Fail> {
        let repo = self.step_repo()?;
        let action = self.opts.action;
        let help = match action {
            Action::Pick => crate::argv::env_string("GIT_CHERRY_PICK_HELP"),
            Action::Revert => None,
        };
        let cleanup = self.opts.cleanup.clone();
        let o = &self.opts;
        let flags = pick::PickFlags {
            no_commit: o.no_commit,
            edit: o.edit.unwrap_or(false),
            allow_empty: o.allow_empty,
            allow_empty_message: o.allow_empty_message,
            keep_redundant: o.keep_redundant,
            drop_redundant: o.drop_redundant,
            signoff: o.signoff,
            record_origin: o.record_origin,
            allow_ff: o.allow_ff,
            mainline: o.mainline,
            reference: o.reference,
            cleanup: cleanup.as_deref(),
            resolve: o.strategy.as_deref() == Some("resolve"),
            help: help.as_deref(),
            later_pick: self.picked > 0,
        };
        let mut host = PickCli { seq: self, repo };
        let picked = pick::pick(&mut host, &flags, action, id)?;
        let repo = host.repo;
        Ok(match picked {
            pick::Picked::Done => {
                self.picked += 1;
                self.hold(repo);
                Step::Done
            }
            pick::Picked::Stopped(_) => Step::Stopped,
        })
    }

    /// Runs `git commit` with `args`.
    fn run_commit(&self, args: &[String], env: &[(String, String)]) -> Result<i32, Fail> {
        let _ = rgit_fs::stdio::stdout().flush();
        let exe = rgit_fs::spawn::self_exe().map_err(|e| Fail::Die(Die::from_error(&e)))?;
        let status = std::process::Command::new(exe)
            .raw_arg("commit")
            .raw_args(args)
            .envs(self.ctx.child_env())
            .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_str())))
            .status()
            .map_err(|e| Fail::Die(Die::from_error(&e)))?;
        Ok(status.code().unwrap_or(128))
    }

    // ------------------------------------------------------------------
    // --continue, --skip, --abort, --quit.

    /// `--quit`: forget the sequence, keep everything else.
    pub fn quit(&mut self) -> CmdResult {
        let _ = std::fs::remove_dir_all(self.dir());
        let mut stopped = false;
        for action in [Action::Pick, Action::Revert] {
            if self.pseudo_head(action).is_some() {
                self.remove(action.head_file());
                stopped = true;
            }
        }
        if stopped {
            self.remove("MERGE_MSG");
            self.remove("AUTO_MERGE");
        }
        Ok(0)
    }

    /// Reads the todo list and the options of the sequence in progress.
    fn read_state(&mut self) -> Result<Vec<Item>, Die> {
        let opts_path = self.dir().join("opts");
        if let Ok(data) = std::fs::read(&opts_path) {
            let action = self.opts.action;
            let mut o = Opts::new(action);
            o.read_file(&data);
            o.reference = self.opts.reference;
            self.opts = o;
        }
        let mut repo = self.repo()?;
        let display = self.todo_display(&repo);
        let data = std::fs::read(self.dir().join("todo")).map_err(|_| {
            eprintln!("error: {}", msg::could_not_read(&display));
            Die::Fatal(msg::failed(self.opts.action.name()))
        })?;
        let items = match parse_todo(&mut repo, &data) {
            Ok(items) => items,
            Err(()) => {
                eprintln!("error: {}", msg::unusable_todo(&display));
                return Err(Die::Fatal(msg::failed(self.opts.action.name())));
            }
        };
        let action = self.opts.action;
        if items
            .iter()
            .any(|i| i.as_ref().is_none_or(|i| i.action != action))
        {
            eprintln!(
                "error: {}",
                match self.opts.action {
                    Action::Pick => msg::PICK_DURING_REVERT,
                    Action::Revert => msg::REVERT_DURING_PICK,
                }
            );
            return Err(Die::Fatal(msg::failed(self.opts.action.name())));
        }
        Ok(items.into_iter().flatten().collect())
    }

    /// `--continue`: commit the resolved commit, then go on with the rest.
    pub fn continue_(&mut self) -> CmdResult {
        let action = self.opts.action;
        if !self.in_progress() {
            for a in [Action::Pick, Action::Revert] {
                if self.pseudo_head(a).is_some() {
                    // A single pick: just commit it.
                    let code = self.commit_resolved(a)?;
                    return Ok(code);
                }
            }
            eprintln!("error: {}", msg::NOTHING_IN_PROGRESS);
            return Err(Die::Fatal(msg::failed(action.name())));
        }
        let mut items = self.read_state()?;
        for a in [Action::Pick, Action::Revert] {
            if self.pseudo_head(a).is_some() {
                let code = self.commit_resolved(a)?;
                if code != 0 {
                    return Ok(code);
                }
            }
        }
        if !items.is_empty() {
            items.remove(0);
        }
        self.run_todo(items)
    }

    /// Commits the resolution of a stopped pick through `git commit`.
    fn commit_resolved(&mut self, action: Action) -> Result<i32, Die> {
        let _ = action;
        let mut args: Vec<String> = Vec::new();
        args.push(
            if self.opts.edit == Some(true) {
                "-e"
            } else {
                "--no-edit"
            }
            .into(),
        );
        let cleanup = self
            .opts
            .cleanup
            .clone()
            .unwrap_or_else(|| "strip".to_owned());
        args.push(format!("--cleanup={cleanup}"));
        if self.opts.allow_empty {
            args.push("--allow-empty".into());
        }
        if self.opts.allow_empty_message {
            args.push("--allow-empty-message".into());
        }
        args.push(self.sign_arg());
        self.run_commit(&args, &[]).map_err(|f| self.fail(f))
    }

    /// The signing option for `git commit`: `-S[<key>]`, else
    /// `--no-gpg-sign` (the request was resolved when the operation
    /// started).
    fn sign_arg(&self) -> String {
        match &self.opts.gpg_sign {
            Some(s) => s.to_opt(),
            None => "--no-gpg-sign".to_owned(),
        }
    }

    /// `--skip`: drop the commit that stopped and go on.
    pub fn skip(&mut self) -> CmdResult {
        let action = self.opts.action;
        let has_head = self.pseudo_head(action).is_some();
        let other = match action {
            Action::Pick => Action::Revert,
            Action::Revert => Action::Pick,
        };
        if !has_head && (self.pseudo_head(other).is_some() || !self.in_progress()) {
            eprintln!(
                "error: {}",
                match action {
                    Action::Pick => msg::NO_CHERRY_PICK,
                    Action::Revert => msg::NO_REVERT,
                }
            );
            return Err(Die::Fatal(msg::failed(action.name())));
        }
        if self.in_progress() {
            let items = self.read_state()?;
            if !has_head && self.head_moved()? {
                eprintln!("error: {}", msg::NOTHING_TO_SKIP);
                let repo = self.repo()?;
                let advisor = self.ctx.advisor(&repo.config)?;
                eprint!(
                    "{}",
                    advisor.hint(&msg::nothing_to_skip_hint(action.name()))
                );
                return Err(Die::Fatal(msg::failed(action.name())));
            }
            self.rollback_to_head()?;
            let mut items = items;
            if !items.is_empty() {
                items.remove(0);
            }
            return self.run_todo(items);
        }
        self.rollback_to_head()?;
        Ok(0)
    }

    /// Whether `HEAD` moved since the sequencer last touched it.
    fn head_moved(&self) -> Result<bool, Die> {
        let mut repo = self.repo()?;
        Ok(engine::head_moved(&self.dir(), head_commit(&mut repo)))
    }

    /// Throws away the stopped pick: `reset --merge HEAD`, without the
    /// pseudo-refs.
    fn rollback_to_head(&mut self) -> Result<(), Die> {
        let mut repo = self.repo()?;
        let head = head_commit(&mut repo);
        for a in [Action::Pick, Action::Revert] {
            self.remove(a.head_file());
        }
        self.remove("MERGE_MSG");
        if let Some(h) = head {
            reset_merge(self.ctx, &h.to_hex())?;
        }
        Ok(())
    }

    /// `--abort`: back to the commit the sequence started on.
    pub fn abort(&mut self) -> CmdResult {
        let action = self.opts.action;
        if !self.in_progress() {
            // A single pick in progress.
            for a in [Action::Pick, Action::Revert] {
                if self.pseudo_head(a).is_some() {
                    let mut repo = self.repo()?;
                    if head_commit(&mut repo).is_none() {
                        eprintln!("error: {}", msg::ABORT_UNBORN);
                        return Err(Die::Fatal(msg::failed(action.name())));
                    }
                    self.rollback_to_head()?;
                    return Ok(0);
                }
            }
            eprintln!("error: {}", msg::NOTHING_IN_PROGRESS);
            return Err(Die::Fatal(msg::failed(action.name())));
        }
        let head_file = std::fs::read_to_string(self.dir().join("head")).unwrap_or_default();
        let start = head_file.trim().to_owned();
        if start.is_empty() {
            let mut repo = self.repo()?;
            if head_commit(&mut repo).is_none() {
                eprintln!("error: {}", msg::ABORT_UNBORN);
                return Err(Die::Fatal(msg::failed(action.name())));
            }
        }
        if self.head_moved()? {
            eprintln!("warning: {}", msg::MOVED_HEAD);
            let _ = std::fs::remove_dir_all(self.dir());
            for a in [Action::Pick, Action::Revert] {
                self.remove(a.head_file());
            }
            return Ok(0);
        }
        let mut repo = self.repo()?;
        if head_commit(&mut repo).is_none() {
            eprintln!("error: {}", msg::ABORT_UNBORN);
            return Err(Die::Fatal(msg::failed(action.name())));
        }
        drop(repo);
        let code = match reset_merge(self.ctx, &start) {
            Ok(c) => c,
            Err(e) => {
                print_die(e);
                return Err(Die::Fatal(msg::failed(action.name())));
            }
        };
        if code != 0 {
            return Ok(code);
        }
        let _ = std::fs::remove_dir_all(self.dir());
        for a in [Action::Pick, Action::Revert] {
            self.remove(a.head_file());
        }
        Ok(0)
    }
}

/// The commands of a sequence for the shared loop.
struct Steps<'s, 'c> {
    seq: &'s mut Sequencer<'c>,
    dir: PathBuf,
}

impl engine::PickSteps for Steps<'_, '_> {
    type Stop = i32;
    type Error = Die;

    fn shared(&self) -> rgit_fs::SharedRepository {
        self.seq.shared
    }

    fn dir(&self) -> &std::path::Path {
        &self.dir
    }

    fn io_error(&self, _path: &std::path::Path, error: std::io::Error) -> Die {
        Die::Fatal(error.to_string())
    }

    fn pick(&mut self, item: &Item) -> Result<Option<i32>, Die> {
        if item.action != self.seq.opts.action {
            // The todo list was edited: every item uses the action of its
            // own line.
            self.seq.opts.action = item.action;
        }
        match self.seq.do_pick(&item.commit) {
            Ok(Step::Done) => Ok(None),
            Ok(Step::Stopped) => Ok(Some(1)),
            Err(f) => Err(self.seq.fail(f)),
        }
    }

    fn head(&mut self) -> Result<Option<ObjectId>, Die> {
        let mut repo = self.seq.step_repo()?;
        let head = head_commit(&mut repo);
        self.seq.hold(repo);
        Ok(head)
    }

    fn completed(&mut self) -> Result<i32, Die> {
        Ok(0)
    }
}

/// The command line's side of a pick ([`pick::PickHost`]): its merge
/// strategies, the index and work tree, hooks, signing, `git commit` for
/// an edited or empty result, git's messages and the summary.
struct PickCli<'s, 'c> {
    seq: &'s mut Sequencer<'c>,
    repo: Repo,
}

impl pick::PickHost for PickCli<'_, '_> {
    type Error = Fail;

    fn shared(&self) -> rgit_fs::SharedRepository {
        self.repo.shared()
    }

    fn git_dir(&self) -> &std::path::Path {
        &self.seq.git_dir
    }

    fn hash(&self) -> rgit_hash::HashKind {
        self.repo.hash
    }

    fn reflog_action(&self) -> &str {
        &self.seq.reflog_action
    }

    fn io_error(&self, _path: &std::path::Path, error: std::io::Error) -> Fail {
        Fail::Die(Die::Fatal(error.to_string()))
    }

    fn error(&self, message: String) -> Fail {
        Fail::Error(message)
    }

    fn fatal(&self, message: String) -> Fail {
        Fail::Die(Die::Fatal(message))
    }

    fn refuse(&mut self, refusal: pick::Refusal<'_>) -> Fail {
        let r = match refusal {
            pick::Refusal::Unmerged { action } => {
                eprintln!(
                    "error: {}",
                    match action {
                        Action::Pick => msg::CHERRY_PICK_UNMERGED,
                        Action::Revert => msg::REVERT_UNMERGED,
                    }
                );
                self.seq.ctx.advisor(&self.repo.config).and_then(|a| {
                    a.advise_without_footer(
                        Advice::ResolveConflict,
                        crate::messages::commit::UNMERGED_HINT,
                    )
                    .map_err(Die::Fatal)
                })
            }
            pick::Refusal::LocalChanges { action, .. } => {
                eprintln!("error: {}", msg::local_changes(action.name()));
                self.seq
                    .ctx
                    .advisor(&self.repo.config)
                    .map(|a| eprint!("{}", a.hint(msg::LOCAL_CHANGES_HINT)))
            }
            pick::Refusal::EmptyMessage => {
                eprintln!("{}", msg::EMPTY_MESSAGE);
                Ok(())
            }
            pick::Refusal::InvalidCleanup { mode } => {
                Err(Die::Fatal(crate::messages::commit::invalid_cleanup(mode)))
            }
            _ => Ok(()),
        };
        match r {
            Ok(()) => Fail::Printed,
            Err(d) => Fail::Die(d),
        }
    }

    fn repo(&mut self) -> Result<&rgit_porcelain::Repo, Fail> {
        Ok(&self.repo)
    }

    fn head(&mut self) -> Result<Option<ObjectId>, Fail> {
        Ok(head_commit(&mut self.repo))
    }

    fn read_commit(&mut self, id: &ObjectId) -> Result<Commit, Fail> {
        read_commit(&self.repo, id)
    }

    fn tree_of(&mut self, id: &ObjectId) -> Result<ObjectId, Fail> {
        tree_of(&self.repo, id)
    }

    fn abbrev(&mut self, id: &ObjectId) -> Result<String, Fail> {
        Ok(self.repo.abbrev(id, self.repo.default_abbrev()))
    }

    fn comment(&mut self) -> Result<String, Fail> {
        Ok(crate::commands::commit::comment_string(&self.repo, b"")?)
    }

    fn ident(&mut self, role: Role) -> Result<Signature, Fail> {
        Ok(ident(&self.repo, role)?)
    }

    fn trailer_config(&mut self) -> Result<rgit_trailer::Config, Fail> {
        Ok(trailer_config(&self.repo)?)
    }

    fn date_context(&self) -> rgit_date::DateContext {
        rgit_date::DateContext::from_env()
    }

    fn index(&mut self) -> Result<rgit_index::Index, Fail> {
        Ok(self.repo.read_index_sparse()?.0)
    }

    fn index_before(&mut self, later_pick: bool) -> Result<rgit_index::Index, Fail> {
        crate::repository::keep_large_indexes();
        if later_pick && let Some(index) = crate::repository::last_known_index() {
            return Ok(index);
        }
        self.index()
    }

    fn index_tree(&mut self, result: ObjectId) -> Result<ObjectId, Fail> {
        let index = self.repo.read_index_sparse()?.0;
        if index_matches_tree(&self.repo, &index, &result)? {
            return Ok(result);
        }
        self.write_tree(&index)
    }

    fn write_tree(&mut self, index: &rgit_index::Index) -> Result<ObjectId, Fail> {
        Ok(crate::commands::write_tree::write_tree(
            &self.repo, index, true, None,
        )?)
    }

    fn index_matches(&mut self, index: &rgit_index::Index, tree: &ObjectId) -> Result<bool, Fail> {
        Ok(index_matches_tree(&self.repo, index, tree)?)
    }

    fn merge_trees(
        &mut self,
        action: Action,
        base: &ObjectId,
        ours: &ObjectId,
        theirs: &ObjectId,
        labels: [&str; 3],
    ) -> Result<Option<MergeResult>, Fail> {
        // revert merges with the built-in strategy even when told to use
        // resolve (observed).
        let opts = &self.seq.opts;
        let strategy = opts
            .strategy
            .as_deref()
            .filter(|s| !(*s == "resolve" && action == Action::Revert));
        let labels = (labels[0], labels[1], labels[2]);
        match merge_with(
            &self.repo,
            strategy,
            &opts.xopts,
            base,
            ours,
            theirs,
            labels,
        ) {
            // The merge strategy failed to run.
            Err(Fail::Printed) => Ok(None),
            r => r.map(Some),
        }
    }

    fn checkout(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        result: Option<&MergeResult>,
    ) -> Result<(), Fail> {
        two_way(&self.repo, old, new, result, true)
    }

    fn merge_messages(&mut self, result: &MergeResult) -> Result<(), Fail> {
        let mut out = Vec::new();
        for m in &result.messages {
            out.extend_from_slice(&m.text);
            out.push(b'\n');
        }
        {
            let mut o = rgit_fs::stdio::stdout().lock();
            let _ = o.write_all(&out);
            let _ = o.flush();
        }
        Ok(crate::commands::merge_tree::advise_submodules(
            self.seq.ctx,
            &self.repo,
            result,
        )?)
    }

    fn note(&mut self, note: pick::PickNote<'_>) -> Result<(), Fail> {
        match note {
            pick::PickNote::Conflict {
                action,
                abbrev,
                subject,
                no_commit,
                help,
            } => {
                let text = match action {
                    Action::Pick => msg::could_not_apply(abbrev, subject),
                    Action::Revert => msg::could_not_revert(abbrev, subject),
                };
                eprintln!("error: {text}");
                let advice = match (help, no_commit) {
                    (Some(h), _) => h.to_owned(),
                    (None, true) => msg::CONFLICT_ADVICE_NO_COMMIT.to_owned(),
                    (None, false) => msg::conflict_advice(action.name()),
                };
                self.seq
                    .ctx
                    .advisor(&self.repo.config)?
                    .advise(Advice::MergeConflict, &advice)
                    .map_err(Die::Fatal)?;
            }
            pick::PickNote::Dropping { id, subject } => {
                eprintln!("{}", msg::dropping(&id.to_hex(), subject));
            }
            pick::PickNote::HookFailed { hook } => {
                eprintln!("error: {}", msg::hook_failed(hook));
            }
            _ => {}
        }
        Ok(())
    }

    fn rerere(&mut self) -> Result<(), Fail> {
        crate::rerere::auto(self.seq.ctx, self.seq.opts.allow_rerere_auto)?;
        Ok(())
    }

    fn finish_commit(&mut self, edit: bool, allow_empty: bool) -> Result<bool, Fail> {
        let opts = &self.seq.opts;
        let mut args: Vec<String> = vec!["-n".into()];
        args.push(if edit { "-e" } else { "--no-edit" }.into());
        if let Some(c) = &opts.cleanup {
            args.push(format!("--cleanup={c}"));
        }
        if allow_empty {
            args.push("--allow-empty".into());
        }
        if opts.allow_empty_message {
            args.push("--allow-empty-message".into());
        }
        args.push(self.seq.sign_arg());
        let env = vec![(
            "GIT_REFLOG_ACTION".to_owned(),
            self.seq.reflog_action.clone(),
        )];
        Ok(self.seq.run_commit(&args, &env)? == 0)
    }

    fn prepare_message(&mut self, message: Vec<u8>) -> Result<Option<Vec<u8>>, Fail> {
        let repo = &self.repo;
        let hooks = crate::hooks::for_repo(self.seq.ctx, &repo.setup, &repo.config)?;
        // The message goes through COMMIT_EDITMSG only for the
        // prepare-commit-msg hook (git leaves the file alone otherwise).
        if !hooks.exists("prepare-commit-msg") {
            return Ok(Some(message));
        }
        let editmsg = self.seq.path("COMMIT_EDITMSG");
        std::fs::write(&editmsg, &message).map_err(|e| Fail::Die(Die::from_error(&e)))?;
        let shown = rgit_fs::path::join(&repo.setup.git_dir, "COMMIT_EDITMSG");
        let shown = shown.to_string_lossy().into_owned();
        let mut o = RunOptions::with_args([shown.as_str(), "message"]);
        o.env.push(("GIT_EDITOR".into(), ":".into()));
        let _ = rgit_fs::stdio::stdout().flush();
        let outcome = crate::hooks::run(&hooks, "prepare-commit-msg", &o)?;
        if !outcome.ok() {
            return Ok(None);
        }
        Ok(Some(
            std::fs::read(&editmsg).map_err(|e| Fail::Die(Die::from_error(&e)))?,
        ))
    }

    fn encoding(&mut self) -> Result<Option<Vec<u8>>, Fail> {
        // Messages are reused in the commit encoding (see `read_commit`).
        Ok(
            Some(crate::history::recode::commit_encoding(&self.repo.config))
                .filter(|e| !rgit_convert::encoding::same_encoding(e, "UTF-8"))
                .map(String::into_bytes),
        )
    }

    fn record(
        &mut self,
        new: &rgit_commit::NewCommit<'_>,
        head: Option<ObjectId>,
        reflog: &str,
    ) -> Result<ObjectId, Fail> {
        let oid = crate::signing::create_commit(&self.repo, new, self.seq.opts.gpg_sign.as_ref())
            .map_err(Fail::Die)?;
        update_head(self.seq.ctx, &self.repo, oid, head, reflog)?;
        Ok(oid)
    }

    fn move_head(
        &mut self,
        new: ObjectId,
        old: Option<ObjectId>,
        reflog: &str,
    ) -> Result<(), Fail> {
        Ok(update_head(self.seq.ctx, &self.repo, new, old, reflog)?)
    }

    fn post_commit(&mut self) -> Result<(), Fail> {
        let repo = &self.repo;
        let hooks = crate::hooks::for_repo(self.seq.ctx, &repo.setup, &repo.config)?;
        let o = RunOptions::with_args(std::iter::empty::<&str>());
        crate::hooks::run(&hooks, "post-commit", &o)?;
        Ok(())
    }

    fn summary(
        &mut self,
        head: Option<ObjectId>,
        new: ObjectId,
        tree: ObjectId,
        author: &Signature,
        committer: &Signature,
        message: &[u8],
    ) -> Result<(), Fail> {
        Ok(print_summary(
            &self.repo, head, new, tree, author, committer, message,
        )?)
    }
}

/// The summary of a new commit: `[<branch> <abbrev>] <subject>`, the
/// author when it is not the committer, the date and the diffstat.
#[allow(clippy::too_many_arguments)]
fn print_summary(
    repo: &Repo,
    head: Option<ObjectId>,
    oid: ObjectId,
    tree: ObjectId,
    author: &Signature,
    committer: &Signature,
    message: &[u8],
) -> Result<(), Die> {
    use crate::messages::commit as cmsgs;
    let mut out = Vec::new();
    out.push(b'[');
    match repo.refs.head_target() {
        Some(b) => out.extend_from_slice(b.strip_prefix("refs/heads/").unwrap_or(&b).as_bytes()),
        None => out.extend_from_slice(cmsgs::DETACHED_HEAD.as_bytes()),
    }
    out.push(b' ');
    out.extend_from_slice(repo.abbrev(&oid, repo.default_abbrev()).as_bytes());
    out.extend_from_slice(b"] ");
    out.extend_from_slice(&cmsg::subject(message));
    out.push(b'\n');
    if author.name != committer.name || author.email != committer.email {
        out.extend_from_slice(
            cmsgs::summary_author(&crate::commands::commit::stored_name_email(author)).as_bytes(),
        );
        out.push(b'\n');
    }
    out.extend_from_slice(
        cmsgs::summary_date(&crate::commands::commit::show_date(author)).as_bytes(),
    );
    out.push(b'\n');
    // Only the parts of the trees that differ are read.
    let (old, new) = match head {
        Some(h) => {
            let t = tree_of(repo, &h).map_err(|f| match f {
                Fail::Die(d) => d,
                _ => Die::Exit(128),
            })?;
            crate::tree_changes::changed_flats(repo, &t, &tree)?
        }
        None => {
            let mut new = crate::tree_changes::Flat::new();
            crate::tree_changes::flatten_tree(repo, &tree, &mut new)?;
            (crate::tree_changes::Flat::new(), new)
        }
    };
    let pairs = crate::tree_changes::diff(repo, &old, &new, true);
    out.extend_from_slice(&crate::commands::commit::diff_summary(
        repo,
        &pairs,
        repo.quote_path(),
    ));
    let mut o = rgit_fs::stdio::stdout().lock();
    let _ = o.write_all(&out);
    let _ = o.flush();
    Ok(())
}

/// Merges `theirs` into `ours` with `base` as the merge base (strategy
/// `ort`/`recursive` and the `-X` options); `labels` are the labels of
/// the base, of `ours` and of `theirs` in conflict markers and messages.
pub(crate) fn merge_with(
    repo: &Repo,
    strategy: Option<&str>,
    xopts: &[String],
    base: &ObjectId,
    ours: &ObjectId,
    theirs: &ObjectId,
    labels: (&str, &str, &str),
) -> Result<MergeResult, Fail> {
    let (base_label, our_label, their_label) = labels;
    let subtree = match strategy {
        None | Some("ort" | "recursive") => rgit_merge::Subtree::None,
        Some("subtree") => rgit_merge::Subtree::Guess,
        Some("resolve") => {
            use crate::commands::merge::resolve;
            if let Some(x) = xopts.first() {
                // The resolve strategy hands its options to `read-tree`,
                // which rejects them with its usage; the step fails.
                let _ = rgit_fs::stdio::stdout().flush();
                let mut ctx = crate::Context::default();
                let args = ["read-tree".to_owned(), format!("--{x}")];
                if let Err(e) = crate::commands::read_tree::run(&mut ctx, &args) {
                    e.emit();
                }
                return Err(Fail::Printed);
            }
            let style = crate::commands::merge_file::config_style(&repo.config)?;
            let (result, lines, _) =
                resolve::resolve(repo, &[*base], ours, theirs, style).map_err(Fail::Die)?;
            resolve::print(&lines);
            return Ok(result);
        }
        Some(s) => return Err(Fail::Die(Die::Fatal(msg::strategy_not_supported(s)))),
    };
    let mut opts = rgit_merge::Options {
        branch1: our_label.as_bytes().to_vec(),
        branch2: their_label.as_bytes().to_vec(),
        ancestor: base_label.as_bytes().to_vec(),
        style: crate::commands::merge_file::config_style(&repo.config)?,
        subtree,
        renormalize: crate::commands::merge::renormalize_config(&repo.config),
        ..rgit_merge::Options::default()
    };
    crate::commands::merge_tree::apply_rename_config(&repo.config, &mut opts);
    for x in xopts {
        use crate::commands::merge_tree::StrategyOptionError as E;
        match crate::commands::merge_tree::apply_strategy_option(&mut opts, x) {
            Ok(()) => {}
            Err(E::Unknown) => {
                return Err(Fail::Die(Die::Fatal(
                    crate::messages::merge_tree::unknown_strategy_option(x),
                )));
            }
            Err(E::Unsupported) => {
                return Err(Fail::Die(Die::Fatal(msg::option_not_supported(&format!(
                    "-X{x}"
                )))));
            }
        }
    }
    if let Ok(pm) = crate::commands::merge::attrs::RepoPathMerge::open(
        &crate::Context::default(),
        repo,
        opts.renormalize,
        Some(theirs),
        None,
    ) {
        opts.path_merge = Some(pm);
    }
    rgit_merge::merge_trees(repo.odb(), base, ours, theirs, &opts).map_err(|e| {
        for line in e.collect_errors().into_iter().flatten() {
            eprintln!("error: {line}");
        }
        Fail::Die(Die::from_error(&e))
    })
}

/// `message` with the committer's `Signed-off-by` trailer (`--signoff`).
pub(crate) fn signoff_message(repo: &Repo, message: &[u8], comment: &str) -> Result<Vec<u8>, Fail> {
    let committer = ident(repo, Role::Committer)?;
    let line = rgit_porcelain::commit::signoff_line(&committer);
    let conf = trailer_config(repo)?;
    Ok(rgit_trailer::append_signoff(
        message,
        &line,
        &conf,
        comment.as_bytes(),
    ))
}

/// `git reset --merge <commit>` in-process; the exit code.
pub(crate) fn reset_merge(ctx: &mut Context, commit: &str) -> Result<i32, Die> {
    let argv = vec![
        "reset".to_owned(),
        "--merge".to_owned(),
        "-q".to_owned(),
        commit.to_owned(),
    ];
    crate::commands::reset::run(ctx, &argv)
}

/// Prints what a [`Die`] would print at the end of the command.
pub(crate) fn print_die(e: Die) {
    match e {
        Die::Fatal(m) => eprintln!("fatal: {m}"),
        Die::Error(m, _) => eprintln!("error: {m}"),
        Die::Output(o) => {
            o.emit();
        }
        Die::Exit(_) => {}
        Die::Noted { notes, inner } => match *inner {
            Die::Fatal(m) => print_die(Die::Fatal(crate::argv::permission_notes(&notes, m))),
            Die::Error(m, c) => print_die(Die::Error(crate::argv::permission_notes(&notes, m), c)),
            other => {
                crate::argv::permission_notes(&notes, String::new());
                print_die(other);
            }
        },
    }
}

/// Whether the stage-0 entries of `index` are exactly the tree `tree`
/// (without writing any object).
pub(crate) fn index_matches_tree(
    repo: &Repo,
    index: &rgit_index::Index,
    tree: &ObjectId,
) -> Result<bool, Die> {
    rgit_porcelain::merge::index_matches_tree(repo.odb(), index, tree).map_err(unpack_failed)
}

/// The commit `HEAD` points to; `None` on an unborn branch.
pub(crate) fn head_commit(repo: &mut Repo) -> Option<ObjectId> {
    repo.refs.resolve("HEAD")?;
    let id = repo.resolve("HEAD")?;
    repo.peel_to(id, ObjectKind::Commit)
}

pub(crate) fn read_commit(repo: &Repo, id: &ObjectId) -> Result<Commit, Fail> {
    match repo.read_object(id) {
        // The message is reused in the commit encoding.
        Some(Object::Commit(c)) => Ok(crate::history::recode::for_new_commit(
            &repo.config,
            repo.hash,
            c,
        )),
        _ => Err(Fail::Error(rgit_merge::messages::not_a_commit(
            &id.to_hex(),
        ))),
    }
}

pub(crate) fn tree_of(repo: &Repo, id: &ObjectId) -> Result<ObjectId, Fail> {
    crate::switch_branch::commit_tree(repo, id)
        .ok_or_else(|| Fail::Error(rgit_merge::messages::not_a_commit(&id.to_hex())))
}

/// "<abbrev> <subject>" for the todo list.
fn todo_rest(repo: &Repo, id: &ObjectId) -> String {
    let abbrev = repo.abbrev(id, repo.default_abbrev());
    let subject = match repo.read_object(id) {
        Some(Object::Commit(c)) => lossy(subject_line(c.message())),
        _ => String::new(),
    };
    format!("{abbrev} {subject}")
}

/// Parses the todo list; errors are printed.
/// Comment and empty lines come back as `None` (they are not commands a
/// cherry-pick or revert accepts).
fn parse_todo(repo: &mut Repo, data: &[u8]) -> Result<Vec<Option<Item>>, ()> {
    engine::parse_pick_todo(data, |name| {
        repo.resolve(name)
            .and_then(|id| repo.peel_to(id, ObjectKind::Commit))
    })
    .map_err(|bad| {
        for b in &bad {
            for e in &b.errors {
                eprintln!("error: {e}");
            }
        }
    })
}

pub(crate) fn trailer_config(repo: &Repo) -> Result<rgit_trailer::Config, Die> {
    let (conf, warnings) = rgit_trailer::Config::from_config(&repo.config).map_err(|entry| {
        let name = String::from_utf8_lossy(&entry.name).into_owned();
        crate::comment::bad_entry(&entry, &crate::messages::comment::missing_value(&name))
    })?;
    for w in warnings {
        eprintln!("warning: {w}");
    }
    Ok(conf)
}

/// The user's identity.
pub(crate) fn ident(repo: &Repo, role: Role) -> Result<Signature, Die> {
    let env = SystemEnv::default();
    let icfg = IdentConfig::from_config(&repo.config).map_err(|p| {
        eprint!("{}", p.stderr_text());
        Die::Exit(rgit_options::EXIT_FATAL)
    })?;
    let resolver = IdentResolver::new(&icfg, &env);
    let ident = resolver.ident(role, Strictness::Strict).map_err(|e| {
        eprint!("{}", e.stderr_text());
        Die::Exit(rgit_options::EXIT_FATAL)
    })?;
    let raw = ident.to_bstring();
    rgit_object::SignatureRef::parse(&raw)
        .and_then(|s| s.to_owned())
        .ok_or_else(|| Die::Fatal(lossy(&raw)))
}

/// Moves `HEAD` (its branch) to `new` with the reflog message `message`.
pub(crate) fn update_head(
    ctx: &Context,
    repo: &Repo,
    new: ObjectId,
    old: Option<ObjectId>,
    message: &str,
) -> Result<(), Die> {
    let setup = &repo.setup;
    // The configuration the repository was opened with.
    let _ = ctx;
    let config = &repo.config;
    let store = refs_support::ref_store(setup, config);
    thread_local! {
        /// The objects of the last repository a head was moved in: the pack
        /// directory is not scanned again for every pick.
        static OBJECTS: std::cell::RefCell<Option<(std::path::PathBuf, std::rc::Rc<Objects>)>> =
            const { std::cell::RefCell::new(None) };
    }
    let dir = crate::odb_env::objects_dir(&setup.common_dir);
    let objects = OBJECTS.with(|o| {
        let mut o = o.borrow_mut();
        match &*o {
            Some((d, objects)) if *d == dir => objects.clone(),
            _ => {
                let objects = std::rc::Rc::new(Objects::open(setup));
                *o = Some((dir.clone(), objects.clone()));
                objects
            }
        }
    });
    let mut hooks = UpdateHooks::new(setup, config, &objects);
    let update = match old {
        Some(o) => RefUpdate::update("HEAD", new, Some(o)),
        None => RefUpdate::create("HEAD", new),
    };
    let mut tx = Transaction::new(&store);
    tx.push(update.message(message.to_owned()))
        .and_then(|()| tx.commit(&mut hooks))
        .map_err(|e| Die::from_error(&e))
}

/// Moves the index and work tree from the tree `old` to `new` (a two-way
/// merge that keeps local changes or refuses), then records the
/// conflicted paths of `result`.
pub(crate) fn two_way(
    repo: &Repo,
    old: ObjectId,
    new: ObjectId,
    result: Option<&MergeResult>,
    overwrite_ignore: bool,
) -> Result<(), Fail> {
    let work_tree = repo.work_tree()?;
    let index_path = repo.setup.cwd.join(repo.index_path());
    let lock = LockFile::acquire(&index_path, &repo.index_lock_options()).map_err(|e| {
        // git first looks at the index without reporting a failure (its
        // note comes out), then takes the lock and reports the failure.
        crate::argv::noted(&e, String::new());
        if let Some(w) = e.warning() {
            eprintln!("warning: {w}");
        }
        Fail::Error(crate::argv::noted(&e, e.to_string()))
    })?;
    // Unpacking keeps sparse directory entries the trees agree with.
    let (mut index, mtime) = repo.read_index_sparse()?;
    let checker = repo.checker(mtime)?;
    // Only the files the move changes need fresh stat data (so that they
    // are not taken for local changes); the others are left as they are.
    let touched: std::collections::HashSet<Vec<u8>> =
        match crate::tree_changes::changed_flats(repo, &old, &new) {
            Ok((a, b)) => a.into_keys().chain(b.into_keys()).collect(),
            Err(_) => {
                crate::switch_branch::refresh_stat(&mut index, &checker);
                std::collections::HashSet::new()
            }
        };
    rgit_porcelain::switch::refresh_stat_paths(&mut index, &checker, &touched);
    let mut excludes = crate::commands::add::build_excludes(repo, &work_tree);
    let wt = Worktree {
        root: &work_tree,
        checker: &checker,
        sink: &crate::callbacks::stderr_sink(),
    };
    let sparse_patterns = crate::sparse::load(repo);
    // Conflicted paths are written even outside the sparse checkout.
    let mut visible: Vec<Vec<u8>> = result
        .map(|r| r.conflicts.iter().map(|c| c.path.clone()).collect())
        .unwrap_or_default();
    visible.sort();
    let sparse_dirs = crate::sparse_index::sparse_dirs();
    let mut opts = rgit_unpack::Options {
        sparse: sparse_patterns.as_ref(),
        sparse_dirs: &sparse_dirs,
        visible: &visible,
        update: true,
        show_all_errors: true,
        keep_folded_directory_entries: true,
        paths: path_options(repo),
        excludes: overwrite_ignore.then_some(&mut excludes),
        ..rgit_unpack::Options::default()
    };
    let merge = Merge::TwoWay { old, new };
    let plan = match rgit_unpack::plan(repo.odb(), &index, &merge, Some(&wt), &mut opts) {
        Ok(p) => p,
        Err(rgit_unpack::Error::Rejected(r)) => {
            for m in r.porcelain_messages(Porcelain::Merge) {
                eprintln!("error: {m}");
            }
            if r.aborts() {
                eprintln!("{}", rgit_unpack::messages::ABORTING);
            }
            return Err(Fail::Printed);
        }
        Err(e) => return Err(Fail::Die(unpack_failed(e))),
    };
    crate::sparse_index::unpacked();
    // Attributes (filters, eol) come from the new index, so that a
    // `.gitattributes` the commit brings applies to its own files.
    let conv = crate::convert::Converter::checkout(repo, plan.index())?;
    let applied = plan.apply(repo.odb(), &wt, &conv);
    crate::sparse::print_warnings(&applied.sparse_warnings, true);
    let mut index = applied.index;
    repo.converter()?.use_index(&index);
    if let Some(result) = result {
        crate::commands::merge::add_conflicts(&mut index, result)?;
    }
    if let Some(reference) = mtime {
        let _ = smudge_racy_entries(&mut index, reference, &checker);
    }
    // Without conflicts the index is what the next pick reads.
    if result.is_none_or(|r| r.conflicts.is_empty()) && applied.errors.is_empty() {
        crate::switch_branch::write_index_kept(repo, &index, lock)?;
    } else {
        crate::switch_branch::write_index(repo, &index, lock)?;
    }
    if !applied.errors.is_empty() {
        for e in &applied.errors {
            eprintln!("error: {e}");
        }
        return Err(Fail::Die(Die::Exit(128)));
    }
    Ok(())
}

pub use rgit_porcelain::sequencer::at_last_pick;
