// SPDX-License-Identifier: MIT
//! `git merge` without an editor and hooks: one head or several, the
//! strategies `ort`, `recursive`, `subtree`, `resolve`, `octopus` and
//! `ours`, the default message with tag messages and the `merge.log`
//! shortlog (#731). The strategies, the message parts and the merge
//! drivers are those of `rgit_porcelain::merge`, shared with the command
//! line.

use std::rc::Rc;
use std::sync::Arc;

use rgit_hash::ObjectId;
use rgit_merge::MergeResult;
use rgit_porcelain::merge::message::{self as pmsg, Head};
use rgit_porcelain::merge::strategy::{self, Strategy};
use rgit_porcelain::messages::merge as msg;

use super::work::{Move, conflict};
use super::{FastForward, LOCAL_CHANGES, MERGING_UNMERGED, MergeOptions, MergeOutcome};
use super::{commit_cleanup, conflicts_of, merge_error};
use crate::{Error, Repository, Result};

impl Repository {
    /// Merges the commits `revs` name into `HEAD`, as `git merge <rev>...`
    /// does without an editor and hooks. Heads already contained in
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
        self.require_work_dir()?;
        self.refuse_in_progress()?;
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
        let index = self.require_merged_index(MERGING_UNMERGED)?;
        let (head, branch) = self.head_state()?;
        let mut action = String::from("merge");
        let mut seen = Vec::new();
        for h in &heads {
            if !seen.contains(&h.commit) {
                seen.push(h.commit);
                action.push(' ');
                action.push_str(&h.arg);
            }
        }

        let Some(head) = head else {
            return self.merge_into_unborn(&heads, options);
        };
        self.write_orig_head(head)?;

        // Only the heads not contained in HEAD or in another head count.
        let mut tips: Vec<ObjectId> = vec![head];
        for h in &heads {
            if !tips.contains(&h.commit) {
                tips.push(h.commit);
            }
        }
        let independent =
            strategy::independent(&self.engine_commits(), &tips).map_err(merge_error)?;
        let mut kept: Vec<Head> = Vec::new();
        for h in heads {
            if h.commit != head
                && independent.contains(&h.commit)
                && !kept.iter().any(|k| k.commit == h.commit)
            {
                kept.push(h);
            }
        }
        if kept.is_empty() {
            return Ok(MergeOutcome::UpToDate);
        }
        let several = kept.len() > 1;
        let chosen = self.choose_strategy(options, several);
        let head_tree = self.merge_commit_tree(&head)?;
        let ctx = Finish {
            head,
            head_tree,
            branch: branch.as_deref(),
            action: &action,
            options,
        };

        if several {
            if options.fast_forward == FastForward::Only {
                return Err(conflict(NOT_POSSIBLE_FF));
            }
            if matches!(chosen, Strategy::Ort | Strategy::Recursive) {
                return Err(conflict(strategy_failed(chosen)));
            }
            self.require_index_at(&index, &head_tree, LOCAL_CHANGES)?;
            drop(index);
            if chosen == Strategy::Ours {
                let mut parents = vec![head];
                parents.extend(kept.iter().map(|h| h.commit));
                return self.finish_merge(&ctx, chosen, parents, &kept, ours(head_tree), None);
            }
            return self.octopus(&ctx, chosen, kept);
        }

        let theirs = kept.pop().expect("one head");
        let bases = self.merge_bases(&head, std::slice::from_ref(&theirs.commit))?;
        let ff_possible = bases == [head];
        // git-merge(1): an annotated tag that is not in its natural place
        // gets a merge commit, also with --ff.
        let no_ff_tag = options.fast_forward == FastForward::Allow && theirs.misplaced_tag;
        if ff_possible
            && options.fast_forward != FastForward::Never
            && !no_ff_tag
            && chosen != Strategy::Ours
        {
            return self.fast_forward_to(
                head,
                head_tree,
                &[theirs.commit],
                theirs.commit,
                &action,
                options,
            );
        }
        if options.fast_forward == FastForward::Only {
            return Err(conflict(NOT_POSSIBLE_FF));
        }
        if bases.is_empty() && !options.allow_unrelated_histories {
            return Err(conflict(UNRELATED_HISTORIES));
        }
        self.require_index_at(&index, &head_tree, LOCAL_CHANGES)?;
        drop(index);
        let parents = vec![head, theirs.commit];
        let theirs = vec![theirs];
        match chosen {
            Strategy::Ours => {
                self.finish_merge(&ctx, chosen, parents, &theirs, ours(head_tree), None)
            }
            Strategy::Octopus => Err(conflict(strategy_failed(chosen))),
            Strategy::Resolve => {
                if let Some(x) = options.strategy_options.first() {
                    return Err(Error::Unsupported {
                        feature: "strategy option with the resolve strategy",
                        detail: format!("-X{x}"),
                    });
                }
                let paths = rgit_index::PathOptions::DEFAULT;
                let their_tree = self.merge_commit_tree(&theirs[0].commit)?;
                if bases.len() == 1 && !options.squash && !options.no_commit {
                    let base_tree = self.merge_commit_tree(&bases[0])?;
                    let mut changed = Vec::new();
                    let tree = rgit_porcelain::merge::resolve::trivial(
                        &self.odb,
                        paths,
                        &base_tree,
                        &head_tree,
                        &their_tree,
                        &mut changed,
                    )
                    .map_err(Error::corrupt)?;
                    if let Some(tree) = tree {
                        return self.finish_merge(
                            &ctx,
                            chosen,
                            parents,
                            &theirs,
                            ours(tree),
                            Some(msg::IN_INDEX_MERGE),
                        );
                    }
                }
                let base_trees = bases
                    .iter()
                    .map(|b| self.merge_commit_tree(b))
                    .collect::<Result<Vec<_>>>()?;
                let style = self.engine_options(&[], [b"", b"", b""], false)?.style;
                let (result, _, _) = rgit_porcelain::merge::resolve::resolve(
                    &self.odb,
                    paths,
                    &base_trees,
                    &head_tree,
                    &their_tree,
                    style,
                )
                .map_err(Error::corrupt)?;
                self.finish_merge(&ctx, chosen, parents, &theirs, result, None)
            }
            Strategy::Ort | Strategy::Recursive | Strategy::Subtree => {
                let mut opts = self.engine_options(
                    &options.strategy_options,
                    [b"", b"HEAD", theirs[0].arg.as_bytes()],
                    options.allow_unrelated_histories,
                )?;
                // The engine names the merge base(s) itself.
                opts.ancestor = rgit_merge::Options::default().ancestor;
                if chosen == Strategy::Subtree && opts.subtree == rgit_merge::Subtree::None {
                    opts.subtree = rgit_merge::Subtree::Guess;
                }
                let their_tree = self.merge_commit_tree(&theirs[0].commit)?;
                opts.path_merge = Some(self.merge_drivers(opts.renormalize, &their_tree)?);
                let result = rgit_merge::merge_commits_with_bases(
                    &*self.odb,
                    &self.engine_commits(),
                    &head,
                    &theirs[0].commit,
                    &bases,
                    &opts,
                )
                .map_err(merge_error)?;
                self.finish_merge(&ctx, chosen, parents, &theirs, result, None)
            }
        }
    }

    /// The strategy: the one given, else the first built-in one of
    /// `pull.twohead` / `pull.octopus` (several heads: the first that
    /// handles several), else `ort` / `octopus`.
    fn choose_strategy(&self, options: &MergeOptions, several: bool) -> Strategy {
        if let Some(s) = options.strategy {
            return s.porcelain();
        }
        let key = if several {
            "pull.octopus"
        } else {
            "pull.twohead"
        };
        let configured: Vec<String> = self
            .config
            .get(key)
            .and_then(|e| e.value.as_ref())
            .map(|v| {
                String::from_utf8_lossy(v)
                    .split_whitespace()
                    .map(str::to_owned)
                    .collect()
            })
            .unwrap_or_default();
        let builtin: Vec<Strategy> = configured
            .iter()
            .filter_map(|n| Strategy::from_name(n))
            .collect();
        if several {
            if let Some(s) = builtin
                .iter()
                .find(|s| matches!(s, Strategy::Octopus | Strategy::Ours))
            {
                return *s;
            }
        }
        match builtin.first() {
            Some(s) => *s,
            None if several => Strategy::Octopus,
            None => Strategy::Ort,
        }
    }

    /// `git merge <commit>` on an unborn branch: check the commit out and
    /// point the branch at it.
    fn merge_into_unborn(&self, heads: &[Head], options: &MergeOptions) -> Result<MergeOutcome> {
        if options.squash {
            return Err(conflict("Squash commit into empty head not supported yet"));
        }
        if heads.len() != 1 {
            return Err(conflict(
                "Can merge only exactly one commit into empty head",
            ));
        }
        if options.fast_forward == FastForward::Never {
            return Err(conflict(
                "Non-fast-forward commit does not make sense into an empty head",
            ));
        }
        let theirs = heads[0].commit;
        let tree = self.merge_commit_tree(&theirs)?;
        self.move_to(
            ObjectId::empty_tree(self.object_format()),
            tree,
            None,
            Move::Keep,
        )?;
        self.move_head(theirs, None, "initial pull")?;
        Ok(MergeOutcome::FastForward {
            from: None,
            to: theirs,
        })
    }

    /// Moves `HEAD` (and the index and the work tree) forward from `head`
    /// to `to`; with squashing only the index and the work tree.
    fn fast_forward_to(
        &self,
        head: ObjectId,
        head_tree: ObjectId,
        theirs: &[ObjectId],
        to: ObjectId,
        action: &str,
        options: &MergeOptions,
    ) -> Result<MergeOutcome> {
        let tree = self.merge_commit_tree(&to)?;
        self.move_to(head_tree, tree, None, Move::Keep)?;
        if options.squash {
            self.write_state("SQUASH_MSG", &self.squash_message(head, theirs)?)?;
            return Ok(MergeOutcome::Staged { tree });
        }
        self.move_head(to, Some(head), &format!("{action}: Fast-forward"))?;
        Ok(MergeOutcome::FastForward {
            from: Some(head),
            to,
        })
    }

    /// The `octopus` strategy for the heads `kept`.
    fn octopus(&self, ctx: &Finish<'_>, chosen: Strategy, kept: Vec<Head>) -> Result<MergeOutcome> {
        let named: Vec<(ObjectId, &str)> =
            kept.iter().map(|h| (h.commit, h.arg.as_str())).collect();
        let fast_forward = ctx.options.fast_forward != FastForward::Never;
        let run = strategy::octopus(
            &*self.odb,
            &self.engine_commits(),
            ctx.head,
            ctx.head_tree,
            &named,
            fast_forward,
            |i| {
                let mut opts = self.engine_options(
                    &ctx.options.strategy_options,
                    [b"", b"HEAD", kept[i].arg.as_bytes()],
                    ctx.options.allow_unrelated_histories,
                )?;
                let their_tree = self.merge_commit_tree(&kept[i].commit)?;
                opts.path_merge = Some(self.merge_drivers(opts.renormalize, &their_tree)?);
                Ok(opts)
            },
            |c| self.merge_commit_tree(c),
            merge_error,
        )?;
        if run.failed {
            return Err(conflict(format!(
                "{}\n{}",
                msg::MERGE_PROGRAM_FAILED,
                strategy_failed(chosen)
            )));
        }
        if run.merged.len() == 1 {
            // Every head was a fast-forward.
            return self.fast_forward_to(
                ctx.head,
                ctx.head_tree,
                &run.merged,
                run.merged[0],
                ctx.action,
                ctx.options,
            );
        }
        let theirs: Vec<Head> = kept
            .into_iter()
            .filter(|h| run.merged.contains(&h.commit))
            .collect();
        let result = run.conflicted.unwrap_or_else(|| ours(run.tree));
        self.finish_merge(ctx, chosen, run.merged, &theirs, result, None)
    }

    /// The merge attributes and drivers for a merge with the tree
    /// `theirs`: `merge` attributes from the work tree (or `attr.tree`),
    /// configured drivers run by the shell in the work tree.
    fn merge_drivers(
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
            .map_err(Error::config)?;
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

    /// The common end of a merge that is not a fast-forward: the index
    /// and the work tree move from `HEAD` to `result`, then the state
    /// files and the commit with `parents` (or the stop before it).
    fn finish_merge(
        &self,
        ctx: &Finish<'_>,
        chosen: Strategy,
        parents: Vec<ObjectId>,
        theirs: &[Head],
        result: MergeResult,
        made_by: Option<&str>,
    ) -> Result<MergeOutcome> {
        let options = ctx.options;
        let head = ctx.head;
        self.move_to(ctx.head_tree, result.tree, Some(&result), Move::Keep)?;
        if chosen.is_ort() {
            self.write_state(
                "AUTO_MERGE",
                format!("{}\n", result.tree.to_hex()).as_bytes(),
            )?;
        }
        let their_ids: Vec<ObjectId> = theirs.iter().map(|h| h.commit).collect();
        let message = match &options.message {
            Some(m) => {
                let mut m = m.to_vec();
                if !m.ends_with(b"\n") {
                    m.push(b'\n');
                }
                m.extend_from_slice(&self.log_part(theirs, head, options)?);
                m
            }
            None => self.default_message(theirs, head, ctx.branch, options)?,
        };
        let merge_state = |message: &[u8]| -> Result<()> {
            let ids: String = parents[1..]
                .iter()
                .map(|t| format!("{}\n", t.to_hex()))
                .collect();
            self.write_state("MERGE_HEAD", ids.as_bytes())?;
            self.write_state("MERGE_MSG", message)?;
            let mode: &[u8] = if options.fast_forward == FastForward::Never {
                b"no-ff"
            } else {
                b""
            };
            self.write_state("MERGE_MODE", mode)
        };
        if !result.clean {
            if parents[0] != head {
                // An octopus fast-forwarded to its first head before the
                // conflict.
                self.move_head(
                    parents[0],
                    Some(head),
                    &format!("{}: Fast-forward", ctx.action),
                )?;
            }
            let comment = self.comment_string();
            let block = rgit_porcelain::merge::conflicts_block(
                &comment,
                result.conflicts.iter().map(|c| c.path.as_slice()),
                self.quote_path(),
            );
            if options.squash {
                self.write_state("SQUASH_MSG", &self.squash_message(head, &their_ids)?)?;
                self.write_state("MERGE_MSG", &block)?;
            } else {
                merge_state(&[message.as_slice(), &block].concat())?;
            }
            return Ok(MergeOutcome::Conflicts {
                conflicts: conflicts_of(&result),
            });
        }
        if options.squash {
            self.write_state("SQUASH_MSG", &self.squash_message(head, &their_ids)?)?;
            return Ok(MergeOutcome::Staged { tree: result.tree });
        }
        if options.no_commit {
            merge_state(&message)?;
            return Ok(MergeOutcome::Staged { tree: result.tree });
        }
        let made_by = match made_by {
            Some(m) => m.to_owned(),
            None => msg::made_by(chosen.name()),
        };
        let commit = self.commit_merge(
            head,
            &parents,
            result.tree,
            &message,
            pmsg::mergetags(theirs, &parents),
            &format!("{}: {made_by}", ctx.action),
        )?;
        Ok(MergeOutcome::Merged { commit })
    }

    /// Creates the merge commit of `tree` with `parents` (and the
    /// `mergetag` headers `extra`) and moves `HEAD` from `head` to it;
    /// removes the merge state.
    fn commit_merge(
        &self,
        head: ObjectId,
        parents: &[ObjectId],
        tree: ObjectId,
        message: &[u8],
        extra: Vec<rgit_object::Header>,
        reflog: &str,
    ) -> Result<ObjectId> {
        use rgit_commit::message::cleanup;
        use rgit_ident::ident::Role;
        let comment = self.comment_string();
        let cleaned = cleanup(message, commit_cleanup(self, false)?, &comment);
        let author = self.identity(Role::Author)?;
        let committer = self.identity(Role::Committer)?;
        let commit = if extra.is_empty() {
            self.write_commit(tree, parents, &author, &committer, &cleaned)?
        } else {
            let new =
                rgit_object::Commit::new(tree, parents, &author, &committer, None, extra, cleaned);
            self.odb
                .write(rgit_object::ObjectKind::Commit, &new.serialize())
                .map_err(super::work::odb_error)?
        };
        self.move_head(commit, Some(head), reflog)?;
        for f in ["MERGE_HEAD", "MERGE_MSG", "MERGE_MODE", "AUTO_MERGE"] {
            self.remove_state(f);
        }
        Ok(commit)
    }

    /// The shortlog part of the message (`merge.log` or
    /// [`MergeOptions::log`]).
    fn log_part(&self, theirs: &[Head], head: ObjectId, options: &MergeOptions) -> Result<Vec<u8>> {
        let log = options
            .log
            .unwrap_or_else(|| pmsg::log_limit(&self.config, &["merge.log"]));
        if log == 0 {
            return Ok(Vec::new());
        }
        use rgit_ident::ident::Role;
        let me = [Role::Author, Role::Committer].map(|role| {
            self.identity(role)
                .ok()
                .map(|s| (s.name.to_vec(), s.email.to_vec()))
        });
        Ok(pmsg::log_part(
            &self.repo,
            theirs,
            Some(&head),
            log,
            &me,
            &self.comment_string(),
        ))
    }

    /// git's default message for merging `theirs` into the branch
    /// `branch`: the title, the messages of annotated tags (signatures
    /// shown, not checked) and the shortlog.
    fn default_message(
        &self,
        theirs: &[Head],
        head: ObjectId,
        branch: Option<&str>,
        options: &MergeOptions,
    ) -> Result<Vec<u8>> {
        let into = match branch {
            Some(b) => b.strip_prefix("refs/heads/").unwrap_or(b),
            None => "HEAD",
        };
        let title = pmsg::title(&self.config, theirs, into);
        let mut out = rgit_bstr::to_bytes(&title).into_owned();
        out.push(b'\n');
        let comment = self.comment_string();
        out.extend_from_slice(&pmsg::tag_part(theirs, comment.as_bytes(), |_| None));
        out.extend_from_slice(&self.log_part(theirs, head, options)?);
        Ok(out)
    }

    /// `SQUASH_MSG`: the commits of `theirs` not in `head`, in the format
    /// of `git log --no-merges` (medium).
    fn squash_message(&self, head: ObjectId, theirs: &[ObjectId]) -> Result<Vec<u8>> {
        let mut out = b"Squashed commit of the following:\n".to_vec();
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

/// What the end of a merge needs to know.
struct Finish<'a> {
    head: ObjectId,
    head_tree: ObjectId,
    branch: Option<&'a str>,
    action: &'a str,
    options: &'a MergeOptions,
}

/// A clean result with the tree `tree`.
fn ours(tree: ObjectId) -> MergeResult {
    MergeResult {
        tree,
        clean: true,
        conflicts: Vec::new(),
        messages: Vec::new(),
        rename_limit_needed: None,
    }
}

const NOT_POSSIBLE_FF: &str = "Not possible to fast-forward, aborting.";

const UNRELATED_HISTORIES: &str = "refusing to merge unrelated histories";

fn strategy_failed(s: Strategy) -> String {
    msg::strategy_failed(s.name())
}
