// SPDX-License-Identifier: MIT
//! `git am` (Documentation/git-am.adoc, config/am.adoc): apply a series
//! of patches from mailboxes, one commit per mail.
//!
//! The session is [`rgit_porcelain::am`], shared with the library; this
//! is its host: the mails are applied with `rgit apply --index`, `-3`
//! falls back to a three-way merge ([`rgit_merge`]) of a base tree
//! rebuilt from the blob ids in the patch (`apply --build-fake-ancestor`),
//! and the hooks, the editor and signing are the command line's.
//!
//! The session lives in `.git/rebase-apply` in git's layout (determined
//! by running `git am`): the mails `0001`..., `next` and `last`, the
//! options (`threeway`, `quiet`, `sign`, `utf8`, `keep`, `messageid`,
//! `scissors`, `quoted-cr`, `apply-opt`), `abort-safety`, and for the
//! current mail `info`, `msg`, `patch`, `final-commit` and
//! `author-script`. Options given with `--continue`, `--skip` or
//! `--retry` apply to the current mail only.
//!
//! `--rebasing` (the `rebase --apply` back end, #154): the session is
//! marked by `rebasing`, each mail's `From <commit>` line names the
//! original commit whose message and author are used as they are
//! (`original-commit`), the rewritten commits are listed in `rewritten`
//! for the `post-rewrite` hook, and `ORIG_HEAD` stays rebase's.
//!
//! `--interactive` asks before each patch (not kept in the state, like
//! git).
//!
//! rerere runs after a three-way merge with conflicts, before the commit
//! of `--continue` and is cleared by `--skip` and `--abort`.

use crate::argv::CommandArgs as _;
use std::ffi::OsString;
use std::io::{IsTerminal as _, Read, Write};
use std::path::{Path, PathBuf};

use rgit_config::{ConfigSet, Environment, SystemEnv};
use rgit_hash::ObjectId;
use rgit_hook::RunOptions;
use rgit_ident::ident::{IdentConfig, Resolver as IdentResolver, Role, Strictness};
use rgit_mailinfo::QuotedCr;
use rgit_merge::MergeResult;
use rgit_object::{ObjectKind, Signature};
use rgit_porcelain::am::mailbox::{self, Format};
use rgit_porcelain::am::{Answer, Author, Empty, Given, Host, Keep, Session, Settings, state};

use crate::messages::am as msg;
use crate::prelude::*;
use crate::repo::Mode;
use crate::repository::Repo;
use crate::sequencer::{self as seq, Fail};

const CONTINUE: i32 = 1;
const SKIP: i32 = 2;
const ABORT: i32 = 3;
const QUIT: i32 = 4;
const SHOW: i32 = 5;
const RETRY: i32 = 6;
const ALLOW_EMPTY: i32 = 7;

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn first_line(m: &[u8]) -> &[u8] {
    state::first_line(m)
}

fn io_die(e: std::io::Error) -> Die {
    Die::Fatal(crate::global::strerror(&e))
}

/// The process environment with some variables replaced.
struct Overlay {
    base: SystemEnv,
    vars: Vec<(&'static str, OsString)>,
}

impl Environment for Overlay {
    fn var(&self, name: &str) -> Option<OsString> {
        match self.vars.iter().find(|(k, _)| *k == name) {
            Some((_, v)) => Some(v.clone()),
            None => self.base.var(name),
        }
    }

    fn user_home(&self, user: &str) -> Option<PathBuf> {
        self.base.user_home(user)
    }
}

/// Bytes as an environment value.
fn os_bytes(v: &[u8]) -> OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        OsString::from_vec(v.to_vec())
    }
    #[cfg(not(unix))]
    {
        OsString::from(lossy(v))
    }
}

/// The command line's side of an `am` session.
struct Cli<'c> {
    ctx: &'c mut Context,
    /// The state directory.
    dir: PathBuf,
    git_dir: PathBuf,
    work_tree: PathBuf,
    config: ConfigSet,
    committer_date_is_author_date: bool,
    ignore_date: bool,
    /// `-S[<key>]` / `--no-gpg-sign`, else `commit.gpgSign`.
    sign: Option<crate::signing::Sign>,
}

fn out(line: &str) {
    let mut o = rgit_fs::stdio::stdout().lock();
    let _ = writeln!(o, "{line}");
    let _ = o.flush();
}

/// A failure of a step: printed, `None`; or passed on.
fn failed<T>(f: Fail) -> Result<Option<T>, Die> {
    match f {
        Fail::Error(m) => {
            eprintln!("error: {m}");
            Ok(None)
        }
        Fail::Printed => Ok(None),
        Fail::Die(d) => Err(d),
    }
}

impl Cli<'_> {
    fn repo(&self) -> Result<Repo, Die> {
        Repo::open(self.ctx, Mode::Required)
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path(name)).ok()
    }

    fn head_commit(&self) -> Result<Option<ObjectId>, Die> {
        let mut repo = self.repo()?;
        Ok(seq::head_commit(&mut repo))
    }

    fn head_tree(&self, repo: &Repo, head: Option<ObjectId>) -> Result<ObjectId, Die> {
        match head {
            Some(h) => seq::tree_of(repo, &h).map_err(|_| Die::Fatal(h.to_hex())),
            None => Ok(ObjectId::empty_tree(repo.hash)),
        }
    }

    /// Runs `rgit <args>` in the work tree.
    fn run_self(
        &self,
        args: &[String],
        env: &[(&str, OsString)],
        quiet: bool,
        capture: bool,
    ) -> Result<(i32, Vec<u8>), Die> {
        let _ = rgit_fs::stdio::stdout().flush();
        let exe = rgit_fs::spawn::self_exe().map_err(io_die)?;
        let mut cmd = std::process::Command::new(exe);
        cmd.raw_args(args)
            .current_dir(&self.work_tree)
            .envs(self.ctx.child_env())
            .envs(env.iter().map(|(k, v)| (*k, v)));
        use std::process::Stdio;
        cmd.stdin(Stdio::null());
        cmd.stderr(if quiet { Stdio::null() } else { Stdio::inherit() });
        cmd.stdout(if capture {
            Stdio::piped()
        } else if quiet {
            Stdio::null()
        } else {
            Stdio::inherit()
        });
        let output = cmd.output().map_err(io_die)?;
        Ok((output.status.code().unwrap_or(128), output.stdout))
    }

    /// Paths where the index differs from `HEAD`.
    fn dirty(&self) -> Result<Vec<String>, Die> {
        let repo = self.repo()?;
        let head = self.head_commit()?;
        let (index, _) = repo.read_index()?;
        let mut tree = crate::tree_changes::Flat::new();
        if let Some(h) = head {
            let t = self.head_tree(&repo, Some(h))?;
            crate::tree_changes::flatten_tree(&repo, &t, &mut tree)?;
        }
        let mut dirty = Vec::new();
        let mut seen = std::collections::BTreeSet::new();
        for e in index.entries() {
            let p = e.path().to_vec();
            if !seen.insert(p.clone()) {
                continue;
            }
            match tree.get(&p) {
                Some(s) if s.oid == e.id && s.mode == e.mode.0 && e.stage() == rgit_index::Stage::MERGED => {}
                _ => dirty.push(lossy(&p)),
            }
        }
        for p in tree.keys() {
            if !seen.contains(p) {
                dirty.push(lossy(p));
            }
        }
        dirty.sort();
        Ok(dirty)
    }

    fn ask_user(&mut self, dir: &Path, resolved: bool) -> Result<Answer, Die> {
        loop {
            let mut message = std::fs::read(dir.join("final-commit")).unwrap_or_default();
            if !message.is_empty() && !message.ends_with(b"\n") {
                message.push(b'\n');
            }
            let mut text = format!("{}\n{}\n", msg::COMMIT_BODY_IS, msg::BODY_RULE).into_bytes();
            text.extend_from_slice(&message);
            text.extend_from_slice(format!("{}\n{}", msg::BODY_RULE, msg::APPLY_PROMPT).as_bytes());
            {
                let mut o = rgit_fs::stdio::stdout().lock();
                let _ = o.write_all(&text);
                let _ = o.flush();
            }
            let mut line = String::new();
            let read = std::io::stdin().read_line(&mut line).map_err(io_die)?;
            if read == 0 {
                return Err(Die::Fatal(msg::CANNOT_READ_STDIN.to_owned()));
            }
            match line.trim_start().chars().next().map(|c| c.to_ascii_lowercase()) {
                Some('y') => return Ok(Answer::Yes),
                Some('n') => return Ok(Answer::No),
                Some('a') => return Ok(Answer::All),
                Some('e') => self.edit_message(&dir.join("final-commit"))?,
                Some('v') if resolved => {
                    self.run_self(&["diff".into(), "--cached".into()], &[], false, false)?;
                }
                Some('v') => {
                    let patch = std::fs::read(dir.join("patch")).unwrap_or_default();
                    let mut o = rgit_fs::stdio::stdout().lock();
                    let _ = o.write_all(&patch);
                    let _ = o.flush();
                }
                _ => {}
            }
        }
    }

    /// `e`: the message of the current patch in the editor.
    fn edit_message(&self, path: &Path) -> Result<(), Die> {
        let env = SystemEnv::default();
        let editor = rgit_ident::editor::editor(&self.config, &env).map_err(|p| {
            eprint!("{}", p.stderr_text());
            Die::Exit(rgit_options::EXIT_FATAL)
        })?;
        let opts = rgit_ident::editor::LaunchOptions {
            hint: rgit_ident::editor::waiting_hint_enabled(&self.config, &env),
            env: self.ctx.child_env(),
            cwd: None,
        };
        if let Err(e) = crate::callbacks::launch_editor(editor.as_deref(), path, &opts) {
            eprint!("{}", e.stderr_text());
            return Err(Die::Exit(rgit_options::EXIT_FATAL));
        }
        Ok(())
    }

    /// The patch file as `apply` (run in the work tree) is given it: relative
    /// to the work tree when the state directory is inside it.
    fn patch_arg(&self, p: &Path) -> String {
        p.strip_prefix(&self.work_tree)
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned()
    }

    /// `apply <opts> <patch>` with `args` before the options.
    fn apply_args(&self, extra: &[String], opts: &[String], patch: &Path) -> Vec<String> {
        let mut args: Vec<String> = vec!["apply".into()];
        args.extend(extra.iter().cloned());
        args.extend(opts.iter().cloned());
        args.push(self.patch_arg(patch));
        args
    }

    fn commit_mail(&self, message: &[u8], a: &Author) -> Result<ObjectId, Die> {
        let mut repo = self.repo()?;
        let (index, _) = repo.read_index()?;
        let tree = crate::commands::write_tree::write_tree(&repo, &index, false, None)?;
        drop(index);
        let head = seq::head_commit(&mut repo);
        let icfg = IdentConfig::from_config(&repo.config).map_err(|p| {
            eprint!("{}", p.stderr_text());
            Die::Exit(rgit_options::EXIT_FATAL)
        })?;
        let author_env = Overlay {
            base: SystemEnv::default(),
            vars: vec![
                ("GIT_AUTHOR_NAME", os_bytes(&a.name)),
                ("GIT_AUTHOR_EMAIL", os_bytes(&a.email)),
                (
                    "GIT_AUTHOR_DATE",
                    if self.ignore_date {
                        OsString::new()
                    } else {
                        os_bytes(&a.date)
                    },
                ),
            ],
        };
        let author = IdentResolver::new(&icfg, &author_env)
            .ident(Role::Author, Strictness::Strict)
            .map_err(|e| {
                eprint!("{}", e.stderr_text());
                Die::Exit(rgit_options::EXIT_FATAL)
            })?;
        let mut committer_vars = Vec::new();
        if self.committer_date_is_author_date {
            committer_vars.push((
                "GIT_COMMITTER_DATE",
                OsString::from(format!("@{} {:+05}", author.time, author.tz)),
            ));
        }
        let committer_env = Overlay {
            base: SystemEnv::default(),
            vars: committer_vars,
        };
        let committer = IdentResolver::new(&icfg, &committer_env)
            .ident(Role::Committer, Strictness::Strict)
            .map_err(|e| {
                eprint!("{}", e.stderr_text());
                Die::Exit(rgit_options::EXIT_FATAL)
            })?;
        let to_sig = |raw: rgit_ident::ident::Ident| -> Result<Signature, Die> {
            let raw = raw.to_bstring();
            rgit_object::SignatureRef::parse(&raw)
                .and_then(|s| s.to_owned())
                .ok_or_else(|| Die::Fatal(lossy(&raw)))
        };
        let author = to_sig(author)?;
        let committer = to_sig(committer)?;
        let encoding = crate::commands::mailinfo::commit_encoding(&repo.config);
        let encoding = (!rgit_mailinfo::charset::same(&encoding, "UTF-8"))
            .then(|| encoding.into_bytes());
        let parents: Vec<ObjectId> = head.into_iter().collect();
        let new = rgit_commit::NewCommit {
            tree,
            parents: &parents,
            author: &author,
            committer: &committer,
            encoding: encoding.as_deref(),
            message,
        };
        // `--no-utf8` keeps the mail's bytes, which need not be UTF-8.
        if !new.conforms() {
            eprintln!("{}", rgit_commit::messages::NOT_UTF8_WARNING);
        }
        let oid = crate::signing::create_commit(&repo, &new, self.sign.as_ref())?;
        let action = crate::argv::env_string("GIT_REFLOG_ACTION")
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "am".to_owned());
        let what = format!("{action}: {}", lossy(first_line(message)));
        seq::update_head(self.ctx, &repo, oid, head, &what)?;
        Ok(oid)
    }

    fn run_hook(&self, name: &str, args: &[String]) -> Result<bool, Die> {
        let repo = self.repo()?;
        let hooks = crate::hooks::for_repo(self.ctx, &repo.setup, &repo.config)?;
        if !hooks.exists(name) {
            return Ok(true);
        }
        let _ = rgit_fs::stdio::stdout().flush();
        let o = RunOptions::with_args(args.iter().map(String::as_str));
        Ok(crate::hooks::run(&hooks, name, &o)?.ok())
    }

    /// Resets index and work tree to `HEAD` (to the empty tree on an
    /// unborn branch).
    /// Refuses to reset when a path of the index is now a directory with
    /// files in it (they would be lost). Prints the error; false then.
    fn safe(&self) -> Result<bool, Die> {
        let repo = self.repo()?;
        let (index, _) = repo.read_index()?;
        let mut ok = true;
        let mut last: Option<&[u8]> = None;
        for e in index.entries() {
            if last == Some(e.path()) {
                continue;
            }
            last = Some(e.path());
            let p = self.work_tree.join(lossy(e.path()));
            let is_dir = std::fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir());
            if is_dir && std::fs::read_dir(&p).is_ok_and(|mut d| d.next().is_some()) {
                eprintln!(
                    "error: {}",
                    rgit_unpack::messages::not_uptodate_dir(&lossy(e.path()))
                );
                ok = false;
            }
        }
        Ok(ok)
    }

    fn reset_head(&mut self) -> Result<i32, Die> {
        if !self.safe()? {
            return Ok(128);
        }
        match self.head_commit()? {
            Some(h) => {
                // `reset` records ORIG_HEAD, which `--abort` still needs.
                let orig = rgit_refs::read_root_ref_file(&self.git_dir, "ORIG_HEAD").ok();
                let code = seq::reset_merge(self.ctx, &h.to_hex());
                match orig {
                    Some(o) => {
                        let _ = rgit_refs::write_root_ref_file(
                            &self.git_dir,
                            "ORIG_HEAD",
                            &o,
                            self.config.shared_repository(),
                        );
                    }
                    None => {
                        let _ = rgit_refs::remove_root_ref_file(&self.git_dir, "ORIG_HEAD");
                    }
                }
                code
            }
            None => {
                self.clear_index()?;
                Ok(0)
            }
        }
    }

    /// Refreshes the stat data of the index entries, so that `apply`
    /// does not take unchanged files for modified ones.
    fn refresh_stat(&self) -> Result<(), Die> {
        let repo = self.repo()?;
        let path = repo.setup.cwd.join(repo.index_path());
        let Ok(lock) = rgit_fs::LockFile::acquire(&path, &repo.index_lock_options()) else {
            return Ok(());
        };
        let (mut index, mtime) = repo.read_index()?;
        let checker = repo.checker(mtime)?;
        crate::switch_branch::refresh_stat(&mut index, &checker);
        if let Some(reference) = mtime {
            let _ = rgit_worktree::stat::smudge_racy_entries(&mut index, reference, &checker);
        }
        crate::switch_branch::write_index(&repo, &index, lock)
    }

    /// Removes every path of the index from the work tree and empties the
    /// index.
    fn clear_index(&self) -> Result<(), Die> {
        let repo = self.repo()?;
        let (index, _) = repo.read_index()?;
        for e in index.entries() {
            let p = self.work_tree.join(lossy(e.path()));
            let _ = std::fs::remove_file(&p);
            let mut parent = p.parent();
            while let Some(d) = parent {
                if d == self.work_tree || std::fs::remove_dir(d).is_err() {
                    break;
                }
                parent = d.parent();
            }
        }
        let empty = rgit_index::Index::new(repo.hash);
        let path = repo.setup.cwd.join(repo.index_path());
        let lock = rgit_fs::LockFile::acquire(&path, &repo.index_lock_options())
            .map_err(crate::commands::read_tree::lock_failed)?;
        crate::switch_branch::write_index(&repo, &empty, lock)?;
        Ok(())
    }

    fn show_current_patch(&self, diff: bool) -> CmdResult {
        // `rebase --apply`: the original commit.
        if !diff
            && self.dir.join("rebasing").exists()
            && let Some(orig) = self.read("original-commit")
        {
            let argv = ["show".to_owned(), orig.trim().to_owned(), "--".to_owned()];
            return crate::alias::run_git_child(self.ctx, &argv, "git");
        }
        let name = if diff {
            "patch".to_owned()
        } else {
            state::msgnum(&self.dir, state::number(&self.dir, "next"))
        };
        let data = std::fs::read(self.path(&name)).map_err(|e| {
            Die::Error(
                msg::could_not_open(
                    &self.path(&name).to_string_lossy(),
                    &crate::global::strerror(&e),
                ),
                128,
            )
        })?;
        crate::pager::setup(self.ctx, "am", false)?;
        let mut o = rgit_fs::stdio::stdout().lock();
        let _ = o.write_all(&data);
        let _ = o.flush();
        Ok(0)
    }
}

impl Host for Cli<'_> {
    type Error = Die;

    fn shared(&self) -> rgit_fs::SharedRepository {
        self.config.shared_repository()
    }

    fn fatal(&mut self, message: String) -> Die {
        Die::Fatal(message)
    }

    fn exit(&mut self, code: i32) -> Die {
        Die::Exit(code)
    }

    fn error(&mut self, message: String, code: i32) -> Die {
        Die::Error(message, code)
    }

    fn io_error(&mut self, error: std::io::Error) -> Die {
        io_die(error)
    }

    fn out(&mut self, line: &str) {
        out(line);
    }

    fn out_raw(&mut self, text: &[u8]) {
        let mut o = rgit_fs::stdio::stdout().lock();
        let _ = o.write_all(text);
        let _ = o.flush();
    }

    fn err(&mut self, line: &str) {
        eprintln!("{line}");
    }

    fn advise(&mut self, text: &str) -> Result<(), Die> {
        let repo = self.repo()?;
        self.ctx
            .advisor(&repo.config)?
            .advise(Advice::MergeConflict, text)
            .map_err(Die::Fatal)
    }

    fn head(&mut self) -> Result<Option<ObjectId>, Die> {
        self.head_commit()
    }

    fn tree_of(&mut self, commit: &ObjectId) -> Result<ObjectId, Die> {
        let repo = self.repo()?;
        self.head_tree(&repo, Some(*commit))
    }

    fn original(&mut self, commit: &ObjectId) -> Option<(Vec<u8>, Signature)> {
        let repo = self.repo().ok()?;
        let Some(rgit_object::Object::Commit(c)) = repo.read_object(commit) else {
            return None;
        };
        let a = c.author().and_then(|a| a.to_owned())?;
        Some((c.message().to_vec(), a))
    }

    fn signoff(&mut self, message: &[u8]) -> Result<Vec<u8>, Die> {
        let repo = self.repo()?;
        let committer = seq::ident(&repo, Role::Committer)?;
        let line = rgit_porcelain::commit::signoff_line(&committer);
        let conf = seq::trailer_config(&repo)?;
        Ok(rgit_trailer::append_signoff(message, &line, &conf, b"#"))
    }

    fn ask(&mut self, dir: &Path, resolved: bool) -> Result<Answer, Die> {
        self.ask_user(dir, resolved)
    }

    fn apply_index(&mut self, patch: &Path, opts: &[String], quiet: bool) -> Result<bool, Die> {
        let args = self.apply_args(&["--index".to_owned()], opts, patch);
        let (code, _) = self.run_self(&args, &[], quiet, false)?;
        Ok(code == 0)
    }

    fn build_fake_ancestor(
        &mut self,
        patch: &Path,
        opts: &[String],
        index: &Path,
    ) -> Result<bool, Die> {
        let fake = format!("--build-fake-ancestor={}", index.to_string_lossy());
        let args = self.apply_args(&[fake], opts, patch);
        let (code, _) = self.run_self(&args, &[], false, false)?;
        Ok(code == 0)
    }

    fn apply_cached(&mut self, patch: &Path, opts: &[String], index: &Path) -> Result<bool, Die> {
        let args = self.apply_args(&["--cached".to_owned()], opts, patch);
        let env = [("GIT_INDEX_FILE", index.as_os_str().to_owned())];
        let (code, _) = self.run_self(&args, &env, false, false)?;
        Ok(code == 0)
    }

    fn write_tree(&mut self, index: &Path) -> Result<Option<ObjectId>, Die> {
        let env = [("GIT_INDEX_FILE", index.as_os_str().to_owned())];
        let (code, stdout) = self.run_self(&["write-tree".into()], &env, false, true)?;
        if code != 0 {
            return Ok(None);
        }
        let repo = self.repo()?;
        let hex = lossy(&stdout);
        Ok(ObjectId::from_hex(repo.hash, hex.trim().as_bytes()).ok())
    }

    fn index_info(&mut self, base: &ObjectId, head_tree: &ObjectId) -> Result<String, Die> {
        let repo = self.repo()?;
        let mut base_flat = crate::tree_changes::Flat::new();
        crate::tree_changes::flatten_tree(&repo, base, &mut base_flat)?;
        let mut head_flat = crate::tree_changes::Flat::new();
        crate::tree_changes::flatten_tree(&repo, head_tree, &mut head_flat)?;
        let mut text = String::new();
        for (p, side) in &base_flat {
            let status = match head_flat.get(p) {
                None => "D",
                Some(h) if h == side => continue,
                Some(_) => "M",
            };
            text.push_str(status);
            text.push('\t');
            let mut q = Vec::new();
            crate::quote::write_quoted(&mut q, p, repo.quote_path());
            text.push_str(&lossy(&q));
            text.push('\n');
        }
        Ok(text)
    }

    fn three_way_merge(
        &mut self,
        base: &ObjectId,
        head_tree: &ObjectId,
        theirs: &ObjectId,
        subject: &str,
    ) -> Result<Option<MergeResult>, Die> {
        let repo = self.repo()?;
        let mut opts = rgit_merge::Options {
            branch1: b"HEAD".to_vec(),
            branch2: subject.as_bytes().to_vec(),
            ancestor: msg::FAKE_ANCESTOR_LABEL.as_bytes().to_vec(),
            style: crate::commands::merge_file::config_style(&repo.config)?,
            ..rgit_merge::Options::default()
        };
        crate::commands::merge_tree::apply_rename_config(&repo.config, &mut opts);
        // The constructed base holds only the patched files, so git's
        // am does not look for directory renames.
        opts.directory_renames = rgit_merge::DirectoryRenames::False;
        // The `merge` and `conflict-marker-size` attributes of the paths.
        opts.path_merge = Some(crate::commands::merge::attrs::RepoPathMerge::open(
            self.ctx,
            &repo,
            opts.renormalize,
            Some(theirs),
            None,
        )?);
        let result = rgit_merge::merge_trees(repo.odb(), base, head_tree, theirs, &opts)
            .map_err(|e| Die::Fatal(e.to_string()))?;
        if result.tree == ObjectId::empty_tree(repo.hash) {
            repo.odb()
                .write(ObjectKind::Tree, b"")
                .map_err(|e| Die::Fatal(e.to_string()))?;
        }
        if let Err(f) = seq::two_way(&repo, *head_tree, result.tree, Some(&result), true) {
            return failed(f);
        }
        Ok(Some(result))
    }

    fn rerere(&mut self, autoupdate: Option<bool>) -> Result<(), Die> {
        crate::rerere::auto(self.ctx, autoupdate)
    }

    fn rerere_clear(&mut self) -> Result<(), Die> {
        crate::rerere::clear(self.ctx)
    }

    fn commit(&mut self, message: &[u8], author: &Author) -> Result<ObjectId, Die> {
        self.commit_mail(message, author)
    }

    fn hook(&mut self, name: &str, args: &[String]) -> Result<bool, Die> {
        self.run_hook(name, args)
    }

    fn rewritten(&mut self, list: &[u8]) -> Result<(), Die> {
        crate::notes::rewrite_list(
            self.ctx,
            "rebase",
            list,
            &crate::messages::notes::added_by("rebase"),
        )?;
        let repo = self.repo()?;
        let hooks = crate::hooks::for_repo(self.ctx, &repo.setup, &repo.config)?;
        if hooks.exists("post-rewrite") {
            let mut o = RunOptions::with_args(["rebase"]);
            o.stdin = rgit_hook::Input::Data(list);
            crate::hooks::run(&hooks, "post-rewrite", &o)?;
        }
        Ok(())
    }

    fn auto_maintenance(&mut self) {
        crate::maintenance::run_auto(self.ctx);
    }

    fn refresh_index(&mut self) -> Result<(), Die> {
        self.refresh_stat()
    }

    fn dirty_paths(&mut self) -> Result<Vec<String>, Die> {
        self.dirty()
    }

    fn index_state(&mut self, head_tree: &ObjectId) -> Result<(bool, bool), Die> {
        let repo = self.repo()?;
        let (index, _) = repo.read_index()?;
        if index.has_conflicts() {
            return Ok((true, false));
        }
        Ok((false, seq::index_matches_tree(&repo, &index, head_tree)?))
    }

    fn reset_to_head(&mut self) -> Result<i32, Die> {
        self.reset_head()
    }

    fn safe_to_reset(&mut self) -> Result<bool, Die> {
        self.safe()
    }

    fn reset_to_orig(&mut self, orig: Option<&str>) -> Result<i32, Die> {
        match orig {
            Some(o) => {
                let argv: Vec<String> = ["reset", "--merge", "-q", o]
                    .map(str::to_owned)
                    .to_vec();
                crate::commands::reset::run_as(self.ctx, &argv, Some("am --abort"))
            }
            None => {
                // The session started on an unborn branch.
                self.clear_index()?;
                let repo = self.repo()?;
                if let Some(target) = repo.refs.head_target() {
                    let setup = &repo.setup;
                    let config = crate::refs_support::load_config(self.ctx, setup)?;
                    let store = crate::refs_support::ref_store(setup, &config);
                    let objects = crate::refs_support::Objects::open(setup);
                    let mut hooks =
                        crate::refs_support::UpdateHooks::new(setup, &config, &objects);
                    let mut tx = rgit_refs::Transaction::new(&store);
                    let _ = tx
                        .push(rgit_refs::RefUpdate::delete(target.clone(), repo.hash, None))
                        .and_then(|()| tx.commit(&mut hooks));
                }
                Ok(0)
            }
        }
    }
}

// ----------------------------------------------------------------------
// Reading the mailboxes.

/// The mails of all inputs (`None`: standard input); `None` when the
/// format cannot be told.
fn read_mails(
    inputs: &[PathBuf],
    start: &Path,
    format: Option<Format>,
    keep_cr: bool,
) -> Result<Option<Vec<Vec<u8>>>, Die> {
    let mut datas: Vec<(Option<PathBuf>, Vec<u8>)> = Vec::new();
    if inputs.is_empty() {
        let mut data = Vec::new();
        std::io::stdin()
            .lock()
            .read_to_end(&mut data)
            .map_err(io_die)?;
        datas.push((None, data));
    } else {
        for p in inputs {
            if p.is_dir() {
                for f in crate::commands::mailsplit::maildir_files(p) {
                    let d = std::fs::read(&f).map_err(io_die)?;
                    datas.push((Some(f), d));
                }
                continue;
            }
            let d = std::fs::read(p).map_err(|e| {
                Die::Fatal(msg::could_not_open(
                    &rgit_bstr::from_os(p.strip_prefix(start).unwrap_or(p).as_os_str()),
                    &crate::global::strerror(&e),
                ))
            })?;
            datas.push((Some(p.clone()), d));
        }
    }
    mailbox::split(
        datas,
        format,
        keep_cr,
        &rgit_date::DateContext::from_env(),
        |p| std::fs::read(p),
    )
    .map_err(io_die)
}

// ----------------------------------------------------------------------

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let interactive = Cell::new(-1);
    let no_verify = Cell::new(0);
    let binary = Cell::new(-1);
    let threeway = Cell::new(-1);
    let quiet = Cell::new(-1);
    let signoff = Cell::new(-1);
    let utf8 = Cell::new(-1);
    let keep = Cell::new(-1);
    let keep_non_patch = Cell::new(-1);
    let message_id = Cell::new(-1);
    let keep_cr = Cell::new(-1);
    let scissors = Cell::new(-1);
    let quoted_cr: Cell<Option<QuotedCr>> = Cell::new(None);
    let apply_opts: RefCell<Vec<String>> = RefCell::new(Vec::new());
    let apply_given = Cell::new(false);
    let patch_format: RefCell<Option<String>> = RefCell::new(None);
    let resolvemsg: RefCell<Option<String>> = RefCell::new(None);
    let cmd = Cell::new(0);
    let show: RefCell<Option<String>> = RefCell::new(None);
    let show_conflict: RefCell<Option<String>> = RefCell::new(None);
    let committer_date = Cell::new(-1);
    let ignore_date = Cell::new(-1);
    let rerere = Cell::new(-1);
    let gpg_sign: RefCell<Option<Option<crate::signing::Sign>>> = RefCell::new(None);
    let empty: Cell<Empty> = Cell::new(Empty::Stop);
    let empty_error: RefCell<Option<String>> = RefCell::new(None);
    let rebasing = Cell::new(0);
    let push_apply = |name: &str, v: Option<&str>, unset: bool, with_value: bool| {
        apply_given.set(true);
        if unset {
            return Ok(());
        }
        let arg = match (with_value, v) {
            (true, Some(v)) if name.len() == 2 => format!("{name}{v}"),
            (true, Some(v)) => format!("{name}={v}"),
            _ => name.to_owned(),
        };
        apply_opts.borrow_mut().push(arg);
        Ok(())
    };
    let opts = vec![
        Opt::bool('i', "interactive", &interactive, msg::HELP_INTERACTIVE),
        Opt::set_int('n', "no-verify", &no_verify, msg::HELP_NO_VERIFY, 1).noneg(),
        Opt::set_int(None, "verify", &no_verify, msg::HELP_VERIFY, 0).noneg(),
        Opt::bool('b', "binary", &binary, msg::HELP_BINARY).hidden(),
        Opt::bool('3', "3way", &threeway, msg::HELP_3WAY),
        Opt::bool('q', "quiet", &quiet, msg::HELP_QUIET),
        Opt::bool('s', "signoff", &signoff, msg::HELP_SIGNOFF),
        Opt::bool('u', "utf8", &utf8, msg::HELP_UTF8),
        Opt::bool('k', "keep", &keep, msg::HELP_KEEP),
        Opt::bool(None, "keep-non-patch", &keep_non_patch, msg::HELP_KEEP_NON_PATCH),
        Opt::bool('m', "message-id", &message_id, msg::HELP_MESSAGE_ID),
        Opt::bool(None, "keep-cr", &keep_cr, msg::HELP_KEEP_CR),
        Opt::bool('c', "scissors", &scissors, msg::HELP_SCISSORS),
        Opt::callback(None, "quoted-cr", Some("action"), msg::HELP_QUOTED_CR, |v, _| {
            let v = v.unwrap_or_default();
            match QuotedCr::parse(v) {
                Some(q) => {
                    quoted_cr.set(Some(q));
                    Ok(())
                }
                None => Err(CallbackError::Error(
                    crate::messages::mailinfo::bad_quoted_cr(v, "--quoted-cr"),
                )),
            }
        })
        .noneg(),
        Opt::callback(None, "whitespace", Some("action"), msg::HELP_APPLY, |v, u| {
            push_apply("--whitespace", v, u, true)
        }),
        Opt::callback(None, "ignore-space-change", None, msg::HELP_APPLY, |v, u| {
            push_apply("--ignore-space-change", v, u, false)
        })
        .noarg(),
        Opt::callback(None, "ignore-whitespace", None, msg::HELP_APPLY, |v, u| {
            push_apply("--ignore-whitespace", v, u, false)
        })
        .noarg(),
        Opt::callback(None, "directory", Some("root"), msg::HELP_APPLY, |v, u| {
            push_apply("--directory", v, u, true)
        }),
        Opt::callback(None, "exclude", Some("path"), msg::HELP_APPLY, |v, u| {
            push_apply("--exclude", v, u, true)
        }),
        Opt::callback(None, "include", Some("path"), msg::HELP_APPLY, |v, u| {
            push_apply("--include", v, u, true)
        }),
        Opt::callback('C', None, Some("n"), msg::HELP_APPLY, |v, u| push_apply("-C", v, u, true)),
        Opt::callback('p', None, Some("num"), msg::HELP_APPLY, |v, u| push_apply("-p", v, u, true)),
        Opt::string(None, "patch-format", &patch_format, "format", msg::HELP_PATCH_FORMAT),
        Opt::callback(None, "reject", None, msg::HELP_APPLY, |v, u| {
            push_apply("--reject", v, u, false)
        })
        .noarg(),
        Opt::string(None, "resolvemsg", &resolvemsg, "...", msg::HELP_RESOLVEMSG).literal_argh(),
        Opt::cmdmode(None, "continue", &cmd, msg::HELP_CONTINUE, CONTINUE),
        Opt::cmdmode('r', "resolved", &cmd, msg::HELP_RESOLVED, CONTINUE),
        Opt::cmdmode(None, "skip", &cmd, msg::HELP_SKIP, SKIP),
        Opt::cmdmode(None, "abort", &cmd, msg::HELP_ABORT, ABORT),
        Opt::cmdmode(None, "quit", &cmd, msg::HELP_QUIT, QUIT),
        Opt::callback(
            None,
            "show-current-patch",
            Some("(diff|raw)"),
            msg::HELP_SHOW_CURRENT_PATCH,
            |v, _| {
                let spelled = match v {
                    Some(v) => format!("--show-current-patch={v}"),
                    None => "--show-current-patch".to_owned(),
                };
                let v = v.unwrap_or("raw");
                if v != "diff" && v != "raw" {
                    return Err(CallbackError::Error(msg::invalid_value(
                        "--show-current-patch",
                        v,
                    )));
                }
                let prev = show.borrow().clone();
                if let Some(p) = prev {
                    if p != v {
                        let shown_prev = show_conflict.borrow().clone().unwrap_or_default();
                        return Err(CallbackError::Error(msg::cannot_be_used_together(
                            &spelled,
                            &shown_prev,
                        )));
                    }
                }
                *show_conflict.borrow_mut() = Some(spelled);
                *show.borrow_mut() = Some(v.to_owned());
                cmd.set(SHOW);
                Ok(())
            },
        )
        .optional(None)
        .literal_argh()
        .noneg(),
        Opt::cmdmode(None, "retry", &cmd, msg::HELP_RETRY, RETRY),
        Opt::cmdmode(None, "allow-empty", &cmd, msg::HELP_ALLOW_EMPTY, ALLOW_EMPTY),
        Opt::bool(
            None,
            "committer-date-is-author-date",
            &committer_date,
            msg::HELP_COMMITTER_DATE,
        ),
        Opt::bool(None, "ignore-date", &ignore_date, msg::HELP_IGNORE_DATE),
        Opt::bool(None, "rerere-autoupdate", &rerere, msg::HELP_RERERE),
        Opt::callback('S', "gpg-sign", Some("key-id"), msg::HELP_GPG_SIGN, |v, unset| {
            *gpg_sign.borrow_mut() = Some((!unset).then(|| crate::signing::Sign::from_arg(v)));
            Ok(())
        })
        .optional(None),
        Opt::callback(None, "empty", Some("(stop|drop|keep)"), msg::HELP_EMPTY, |v, _| {
            let v = v.unwrap_or_default();
            match v {
                "stop" => empty.set(Empty::Stop),
                "drop" => empty.set(Empty::Drop),
                "keep" => empty.set(Empty::Keep),
                _ => *empty_error.borrow_mut() = Some(v.to_owned()),
            }
            Ok(())
        })
        .literal_argh()
        .noneg(),
        Opt::set_int(None, "rebasing", &rebasing, msg::HELP_REBASING, 1).hidden(),
    ];
    let mut parser = Parser::new(msg::USAGE, opts);
    let args = parser.parse(argv)?.args;
    drop(parser);
    if let Some(v) = empty_error.borrow().as_deref() {
        return Err(Die::Error(msg::invalid_value("--empty", v), 129));
    }
    if binary.get() == 1 {
        eprintln!("{}", msg::BINARY_NOOP);
    }
    let format = match patch_format.borrow().as_deref() {
        None => None,
        Some(name) => match Format::parse(name) {
            Some(f) => Some(f),
            None => return Err(Die::Fatal(msg::invalid_patch_format(name))),
        },
    };

    // Mailbox names are relative to where the command started (setting up
    // the repository changes to the top of the work tree).
    let start = rgit_fs::path::current_dir().map_err(io_die)?;
    let repo = Repo::open(ctx, Mode::Required)?;
    let work_tree = repo.work_tree()?;
    let git_dir = repo.setup.cwd.join(&repo.setup.git_dir);
    let shown_dir = repo
        .setup
        .git_dir
        .join("rebase-apply")
        .to_string_lossy()
        .into_owned();
    let config = repo.config.clone();
    drop(repo);
    let dir = git_dir.join("rebase-apply");

    let threeway_default = config.bool("am.threeway").ok().flatten().unwrap_or(false);
    let keep_cr_default = config.bool("am.keepcr").ok().flatten().unwrap_or(false);
    let message_id_default = config.bool("am.messageid").ok().flatten().unwrap_or(false);
    let given = Given {
        threeway: (threeway.get() != -1).then(|| threeway.get() == 1),
        quiet: (quiet.get() != -1).then(|| quiet.get() == 1),
        sign: (signoff.get() != -1).then(|| signoff.get() == 1),
        utf8: (utf8.get() != -1).then(|| utf8.get() == 1),
        keep: if keep.get() == 1 {
            Some(Keep::Yes)
        } else if keep_non_patch.get() == 1 {
            Some(Keep::NonPatch)
        } else if keep.get() == 0 || keep_non_patch.get() == 0 {
            Some(Keep::No)
        } else {
            None
        },
        message_id: (message_id.get() != -1).then(|| message_id.get() == 1),
        scissors: (scissors.get() != -1).then(|| scissors.get() == 1),
        quoted_cr: quoted_cr.get(),
        apply_opts: apply_given.get().then(|| apply_opts.borrow().clone()),
        rerere: crate::rerere::flag(rerere.get()),
    };
    let defaults = Settings {
        threeway: threeway_default || rebasing.get() == 1,
        quiet: false,
        sign: false,
        utf8: true,
        keep: Keep::No,
        message_id: message_id_default,
        scissors: None,
        quoted_cr: None,
        apply_opts: Vec::new(),
        rerere: None,
    };
    let hash = Repo::open(ctx, Mode::Required)?.hash;
    let sign = crate::signing::resolve(&config, gpg_sign.into_inner());
    let rebasing = rebasing.get() == 1 || dir.join("rebasing").exists();
    let mut host = Cli {
        ctx,
        dir: dir.clone(),
        git_dir: git_dir.clone(),
        work_tree,
        config: config.clone(),
        committer_date_is_author_date: committer_date.get() == 1,
        ignore_date: ignore_date.get() == 1,
        sign,
    };
    let mut am = Session::new(&mut host, dir.clone(), git_dir, config, hash, defaults);
    am.resolvemsg = resolvemsg.borrow().clone();
    am.no_verify = no_verify.get() == 1;
    am.empty = empty.get();
    am.rebasing = rebasing;
    am.interactive = interactive.get() == 1;

    let in_progress = state::in_progress(&dir);
    let mut mode = cmd.get();
    if in_progress {
        am.load_settings();
        am.cur.apply(&given);
        if mode == 0 {
            if !args.is_empty() || !std::io::stdin().is_terminal() {
                return Err(Die::Fatal(msg::previous_dir_exists(&shown_dir)));
            }
            mode = RETRY;
        }
    } else if mode != 0 {
        if mode == ABORT && dir.is_dir() {
            let _ = std::fs::remove_dir_all(&dir);
            return Ok(0);
        }
        return Err(Die::Fatal(msg::NOT_RESUMING.to_owned()));
    }
    match mode {
        CONTINUE => return am.resolved(false),
        ALLOW_EMPTY => return am.resolved(true),
        SKIP => return am.skip(),
        ABORT => return am.abort(),
        QUIT => {
            let _ = std::fs::remove_dir_all(&dir);
            return Ok(0);
        }
        SHOW => {
            return am
                .host()
                .show_current_patch(show.borrow().as_deref() == Some("diff"));
        }
        RETRY => return am.run(true),
        _ => {}
    }

    // A new session.
    if dir.exists() {
        let _ = std::fs::remove_dir_all(&dir);
    }
    am.saved.apply(&given);
    am.cur = am.saved.clone();
    let keep_cr = match keep_cr.get() {
        -1 => keep_cr_default,
        v => v == 1,
    };
    let inputs: Vec<PathBuf> = args.iter().map(|a| start.join(&*crate::argv::path(a))).collect();
    let mails = match read_mails(&inputs, &start, format, keep_cr)? {
        Some(m) => m,
        None => {
            eprintln!("{}", msg::FORMAT_DETECTION_FAILED);
            return Ok(128);
        }
    };
    am.start(&mails)
}

