// SPDX-License-Identifier: MIT
//! `git merge` without an editor: one head or several, the strategies
//! `ort`, `recursive`, `subtree`, `resolve`, `octopus` and `ours` (or a
//! custom one through a callback), the hooks and `--autostash` when asked
//! for, the default message with tag messages (signatures checked)
//! and the `merge.log` shortlog (#731). The merge itself is the session
//! of `rgit_porcelain::merge::session`, shared with the command line;
//! this file is its quiet host.

use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use rgit_commit::message::Cleanup;
use rgit_hash::ObjectId;
use rgit_merge::MergeResult;
use rgit_porcelain::merge::message::{self as pmsg, Head};
use rgit_porcelain::merge::session;
use rgit_porcelain::messages::merge as msg;

use super::conflicts_of;
use super::work::{Move, conflict};
use super::{FastForward, LOCAL_CHANGES, MERGING_UNMERGED, MergeOptions, MergeOutcome};
use crate::{Error, Repository, Result};

impl Repository {
    /// Merges the commits `revs` name into `HEAD`, as `git merge <rev>...`
    /// does without an editor (hooks only with
    /// [`MergeOptions::run_hooks`]). Heads already contained in
    /// `HEAD` or in another head are left out; one head left is merged as
    /// by [`Repository::merge`], several with the `octopus` strategy (or
    /// `ours`): they are merged one after the other, fast-forwarding while
    /// nothing was merged yet, and only the last one may leave conflicts.
    /// The merge commit has `HEAD` and the merged heads as its parents.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let outcome = repo.merge_heads(&["topic-a", "topic-b"], &rgit::MergeOptions::new())?;
    /// println!("{outcome:?}");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::merge`]; [`Error::InvalidArgument`] without a
    /// head, [`Error::Conflict`] when the strategy cannot merge the heads
    /// (`ort` with several heads, `octopus` with one, a conflict before
    /// the last head of an octopus), [`Error::Unsupported`] for strategy
    /// options with `resolve`.
    pub fn merge_heads<R: AsRef<[u8]>>(
        &self,
        revs: &[R],
        options: &MergeOptions,
    ) -> Result<MergeOutcome> {
        crate::cancel::check(options.cancel.as_ref())?;
        self.require_work_dir()?;
        self.refuse_in_progress()?;
        self.merge_heads_as(revs, options, None)
    }

    /// [`Repository::merge_heads`] without the check for an operation in
    /// progress, with the merge commit's author `author` (`None`: the
    /// user): the `merge` command of a rebase todo list.
    pub(super) fn merge_heads_as<R: AsRef<[u8]>>(
        &self,
        revs: &[R],
        options: &MergeOptions,
        author: Option<rgit_object::Signature>,
    ) -> Result<MergeOutcome> {
        if revs.is_empty() {
            return Err(Error::InvalidArgument {
                argument: String::new(),
                message: "No commit specified".into(),
            });
        }
        let mut heads = Vec::with_capacity(revs.len());
        for rev in revs {
            let arg = rev.as_ref();
            // Bytes that are not UTF-8 escaped, as the reflog and the
            // message helpers take them.
            let name = crate::refs::backend_name(arg).into_owned();
            let object = self.rev_parse(arg)?;
            let commit = self.rev_parse([arg, b"^{commit}".as_slice()].concat())?;
            heads.push(pmsg::name_head(&self.repo, &name, object, commit));
        }
        drop(self.require_merged_index(MERGING_UNMERGED)?);
        // Unknown strategy options are refused before anything changes.
        self.engine_options(&options.strategy_options, [b"", b"", b""], false)?;
        let (head, branch) = self.head_state()?;
        if head.is_none() && options.fast_forward == FastForward::Never {
            return Err(conflict(crate::messages::NO_FF_INTO_EMPTY_HEAD));
        }
        let cleanup = match self
            .config
            .get("commit.cleanup")
            .and_then(|e| e.value.as_ref())
        {
            Some(m) => {
                let m = String::from_utf8_lossy(m);
                Cleanup::parse(&m)
                    .ok_or_else(|| Error::config(format!("Invalid cleanup mode {m}")))?
            }
            None => Cleanup::Default,
        };
        let opts = session::Options {
            head,
            branch,
            action: session::action(&heads),
            fast_forward: match options.fast_forward {
                FastForward::Allow => session::FastForward::Allow,
                FastForward::Never => session::FastForward::Never,
                FastForward::Only => session::FastForward::Only,
            },
            squash: options.squash,
            commit: !options.no_commit,
            allow_unrelated: options.allow_unrelated_histories,
            strategies: match &options.custom {
                Some(custom) => vec![custom.name.clone()],
                None => options
                    .strategy
                    .map(|s| vec![s.porcelain().name().to_owned()])
                    .unwrap_or_default(),
            },
            strategy_options: options.strategy_options.clone(),
            quiet: true,
            cleanup,
            log: options
                .log
                .unwrap_or_else(|| pmsg::log_limit(&self.config, &["merge.log"])),
            verify: options.run_hooks,
            autostash: match options.autostash {
                Some(a) => a,
                None => self
                    .config
                    .bool("merge.autostash")
                    .ok()
                    .flatten()
                    .unwrap_or(false),
            },
            ..session::Options::default()
        };
        let mut host = Host {
            repo: self,
            options,
            hooks: self.merge_hooks(options.run_hooks)?,
            author,
        };
        let outcome = session::run(&mut host, opts, heads)?;
        if let Some(failed) = host.hooks.as_mut().and_then(|h| h.failed.take()) {
            return Err(failed);
        }
        match outcome {
            session::Outcome::UpToDate => Ok(MergeOutcome::UpToDate),
            session::Outcome::FastForward { from, to } => {
                Ok(MergeOutcome::FastForward { from, to })
            }
            session::Outcome::Merged { commit } => Ok(MergeOutcome::Merged { commit }),
            session::Outcome::Staged { tree } => Ok(MergeOutcome::Staged { tree }),
            session::Outcome::Conflicts { result } => Ok(MergeOutcome::Conflicts {
                conflicts: conflicts_of(&result),
            }),
            session::Outcome::Failed { message, paths } => Err(Error::Conflict {
                message,
                paths: paths.into_iter().map(Into::into).collect(),
                diagnostics: Vec::new(),
            }),
            session::Outcome::Refused => Err(conflict(LOCAL_CHANGES)),
            _ => Err(conflict(msg::NOT_COMMITTING)),
        }
    }

    /// The merge attributes and drivers for a merge with the tree
    /// `theirs`: `merge` attributes from the work tree (or `attr.tree`),
    /// configured drivers run by the shell in the work tree.
    pub(crate) fn merge_drivers(
        &self,
        renormalize: bool,
        theirs: &ObjectId,
    ) -> Result<Rc<dyn rgit_merge::PathMerge>> {
        use rgit_porcelain::merge::drivers;
        let paths = rgit_index::PathOptions::DEFAULT;
        let mut index = self.index_now()?;
        if renormalize {
            drivers::add_attribute_files(&self.odb, paths, &mut index, theirs);
        }
        let top = self.require_work_dir()?.to_path_buf();
        let attrs = drivers::merge_attributes(
            &self.odb,
            &self.attribute_options(),
            paths,
            Some(top.clone()),
            &index,
            self.attr_tree(),
        );
        let renormalize: Option<drivers::Renormalize> = if renormalize {
            let c = rgit_porcelain::worktree_content::Converter::new(
                &self.config,
                &self.attribute_options(),
                Some(top.clone()),
                self.git_dir(),
                Arc::clone(&self.odb),
                Some(Rc::new(index)),
                rgit_attr::Order::IndexFirst,
            )
            .map_err(Error::config)?
            .child_env(self.repo.child_env.clone());
            c.set_renormalize(true);
            let hash = self.object_format();
            Some(Box::new(move |path: &[u8], data: Vec<u8>| {
                let id = ObjectId::null(hash);
                let wt = c.to_worktree(path, data.clone(), Some(&id)).unwrap_or(data);
                c.to_git(path, wt.clone(), rgit_convert::Options::QUIET)
                    .unwrap_or(wt)
            }))
        } else {
            None
        };
        let host = drivers::Host {
            renormalize,
            child_env: self.repo.child_env.clone(),
            ..drivers::Host::quiet()
        };
        Ok(Rc::new(drivers::RepoPathMerge::new(
            self.config.clone(),
            top,
            self.object_format(),
            attrs,
            host,
        )))
    }

    /// `SQUASH_MSG`: the commits of `theirs` not in `head`, in the format
    /// of `git log --no-merges` (medium).
    fn squash_message(&self, head: ObjectId, theirs: &[ObjectId]) -> Result<Vec<u8>> {
        let mut out = crate::messages::SQUASHED_COMMITS.as_bytes().to_vec();
        let mut log = crate::LogOptions::new().rev(format!("^{}", head.to_hex()));
        for t in theirs {
            log = log.rev(t.to_hex());
        }
        let ctx = rgit_date::DateContext::from_vars(|name| self.env.var(name));
        let mode = rgit_date::DateMode::default();
        for commit in self.log(log)? {
            let commit = commit?;
            if commit.parents.len() > 1 {
                continue;
            }
            out.extend_from_slice(format!("\ncommit {}\n", commit.id).as_bytes());
            out.extend_from_slice(b"Author: ");
            out.extend_from_slice(&commit.author.name);
            out.extend_from_slice(b" <");
            out.extend_from_slice(&commit.author.email);
            out.extend_from_slice(b">\n");
            if let Some(t) = commit.author.time {
                let tz = rgit_date::secs_to_tz(i64::from(t.offset_minutes) * 60);
                if let Ok(date) =
                    rgit_date::show_date(u64::try_from(t.seconds).unwrap_or(0), tz, &mode, &ctx)
                {
                    out.extend_from_slice(format!("Date:   {date}\n").as_bytes());
                }
            }
            out.push(b'\n');
            let message = commit
                .message
                .strip_suffix(b"\n")
                .unwrap_or(&commit.message);
            for line in message.split(|&b| b == b'\n') {
                if !line.is_empty() {
                    out.extend_from_slice(b"    ");
                    out.extend_from_slice(line);
                }
                out.push(b'\n');
            }
        }
        Ok(out)
    }
}

/// The library's [`session::Host`]: no output, editor or signing; hooks,
/// the autostash and a custom strategy when the options ask for them.
struct Host<'r> {
    repo: &'r Repository,
    options: &'r MergeOptions,
    hooks: Option<super::custom::MergeHooks>,
    /// The author of the merge commit instead of the user.
    author: Option<rgit_object::Signature>,
}

impl session::Host for Host<'_> {
    type Error = Error;

    fn repo(&self) -> &rgit_porcelain::Repo {
        &self.repo.repo
    }

    fn git_dir(&self) -> &Path {
        self.repo.git_dir()
    }

    fn fatal(&mut self, message: String) -> Error {
        conflict(message)
    }

    fn unpack_error(&mut self, error: rgit_unpack::Error) -> Error {
        Error::corrupt(error)
    }

    fn out(&mut self, _line: &str) {}

    fn out_raw(&mut self, _text: &[u8]) {}

    fn err(&mut self, _line: &str) {}

    fn abbrev(&self, id: &ObjectId) -> String {
        self.repo.abbrev(id)
    }

    fn path_options(&self) -> rgit_index::PathOptions {
        rgit_index::PathOptions::DEFAULT
    }

    fn advise_diverging(&mut self) -> Result<()> {
        Ok(())
    }

    fn check_strategies(&mut self, _names: &[String]) -> Result<()> {
        Ok(())
    }

    fn verify_signatures(&mut self, _heads: &[Head]) -> Result<()> {
        Ok(())
    }

    fn with_refs<R>(
        &mut self,
        f: impl FnOnce(&dyn rgit_refs::RefStore, &mut dyn rgit_refs::RefHooks) -> R,
    ) -> Result<R> {
        Ok(self.repo.with_merge_refs(f))
    }

    fn index(&mut self) -> Result<rgit_index::Index> {
        self.repo.index_now()
    }

    fn checkout(
        &mut self,
        old: ObjectId,
        new: ObjectId,
        result: Option<&MergeResult>,
        _commit: Option<&ObjectId>,
    ) -> Result<bool> {
        crate::cancel::check(self.options.cancel.as_ref())?;
        self.repo.move_to(old, new, result, Move::Keep)?;
        Ok(true)
    }

    fn checkout_unborn(&mut self, tree: ObjectId) -> Result<()> {
        crate::cancel::check(self.options.cancel.as_ref())?;
        let empty = ObjectId::empty_tree(self.repo.object_format());
        self.repo.move_to(empty, tree, None, Move::Keep)
    }

    fn rewind(&mut self) -> Result<()> {
        Ok(())
    }

    fn first_changed(&mut self, paths: Option<&[Vec<u8>]>) -> Result<Option<Vec<u8>>> {
        self.repo.first_changed(paths)
    }

    fn keep_local_state(&mut self, _head_tree: ObjectId) -> Result<()> {
        Ok(())
    }

    fn conflict_style(&mut self) -> Result<rgit_diff::merge::ConflictStyle> {
        Ok(self.repo.engine_options(&[], [b"", b"", b""], false)?.style)
    }

    fn path_merge(
        &mut self,
        renormalize: bool,
        theirs: &ObjectId,
    ) -> Result<Rc<dyn rgit_merge::PathMerge>> {
        self.repo.merge_drivers(renormalize, theirs)
    }

    fn reject_resolve_option(&mut self, option: &str) -> Result<()> {
        Err(Error::Unsupported {
            feature: "strategy option with the resolve strategy",
            detail: format!("-X{option}"),
        })
    }

    fn run_strategy(
        &mut self,
        name: &str,
        options: &[String],
        bases: &[ObjectId],
        heads: &[Head],
        action: &str,
    ) -> Result<i32> {
        let Some(custom) = self.options.custom.as_ref().filter(|c| c.name == name) else {
            return Err(Error::Unsupported {
                feature: "custom merge strategy",
                detail: name.to_owned(),
            });
        };
        let request = super::StrategyRequest {
            name,
            options,
            bases,
            heads: heads.iter().map(|h| h.commit).collect(),
            head_names: heads.iter().map(|h| h.arg.as_str()).collect(),
            reflog_action: action,
            work_dir: self.repo.require_work_dir()?,
            git_dir: self.repo.git_dir(),
            child_env: &self.repo.repo.child_env,
        };
        Ok((custom.run)(&request).exit_code())
    }

    fn advise_result(&mut self, _result: &MergeResult) -> Result<()> {
        Ok(())
    }

    fn comment(&mut self) -> Result<String> {
        Ok(self.repo.comment_string())
    }

    fn tag_comment(&mut self) -> Vec<u8> {
        self.repo.comment_string().into_bytes()
    }

    fn given_message_added_newline(&mut self) -> bool {
        self.options
            .message
            .as_ref()
            .is_some_and(|m| !m.ends_with(b"\n"))
    }

    fn given_message(&mut self) -> Result<Option<Vec<u8>>> {
        Ok(self.options.message.as_ref().map(|m| {
            let mut m = m.to_vec();
            if !m.ends_with(b"\n") {
                m.push(b'\n');
            }
            m
        }))
    }

    fn current_idents(&mut self) -> [Option<pmsg::Ident>; 2] {
        use rgit_ident::ident::Role;
        [Role::Author, Role::Committer].map(|role| {
            self.repo
                .identity(role)
                .ok()
                .map(|s| (s.name.to_vec(), s.email.to_vec()))
        })
    }

    fn check_tag_signature(&mut self, payload: &[u8], signature: &[u8]) -> Option<Vec<u8>> {
        let env = &*self.repo.env;
        let settings =
            rgit_porcelain::signature::Settings::from_config(&self.repo.config, env).ok()?;
        let dates = rgit_date::DateContext::from_vars(|name| env.var(name));
        let mut check = rgit_porcelain::signature::check(&settings, &dates, payload, signature);
        self.repo.push_diagnostics(
            std::mem::take(&mut check.diagnostics)
                .into_iter()
                .map(crate::branch::diagnostic),
        );
        Some(check.output)
    }

    fn squash_message(&mut self, theirs: &[ObjectId], head: ObjectId) -> Result<Vec<u8>> {
        self.repo.squash_message(head, theirs)
    }

    fn ident(&mut self, role: rgit_ident::ident::Role) -> Result<rgit_object::Signature> {
        match (&self.author, role) {
            (Some(a), rgit_ident::ident::Role::Author) => Ok(a.clone()),
            _ => self.repo.identity(role),
        }
    }

    fn trailer_config(&mut self) -> Result<rgit_trailer::Config> {
        rgit_trailer::Config::from_config(&self.repo.config)
            .map(|(c, _)| c)
            .map_err(|e| Error::config(String::from_utf8_lossy(&e.name)))
    }

    fn sign(
        &mut self,
        _payload: &[u8],
        _committer: &rgit_object::Signature,
    ) -> Result<Option<Vec<u8>>> {
        Ok(None)
    }

    fn rerere(&mut self) -> Result<()> {
        self.repo.rerere_auto()
    }

    fn hook(
        &mut self,
        name: &str,
        args: &[&str],
        editor: Option<bool>,
        index: bool,
        action: &str,
    ) -> Result<bool> {
        match self.hooks.as_mut() {
            Some(hooks) => hooks.run(self.repo, name, args, editor, index, action),
            None => Ok(true),
        }
    }

    fn edit(&mut self, _path: &Path) -> Result<bool> {
        Ok(true)
    }

    fn print_stat(&mut self, _old: ObjectId, _new: ObjectId, _compact: bool) -> Result<()> {
        Ok(())
    }

    fn auto_maintenance(&mut self, _quiet: bool) {}

    fn stash(&mut self) -> Result<Option<String>> {
        self.repo.create_autostash()
    }

    fn apply_stash(&mut self, stash: &str) -> Result<()> {
        self.repo.apply_autostash(stash)
    }
}
