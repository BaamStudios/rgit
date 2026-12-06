// SPDX-License-Identifier: MIT
//! The parts of a cherry-pick or revert the command line hands to `git
//! commit` or to a merge strategy, done by the library: the commit of an
//! edited pick (`-e` through the message callback, `--cleanup`,
//! `--allow-empty-message`), signing (`-S` through a callback) and the
//! strategies `resolve` and `subtree`.

use std::sync::Arc;

use rgit_commit::message::{self as cmsg, Cleanup};
use rgit_hash::ObjectId;
use rgit_ident::ident::Role;
use rgit_porcelain::messages::sequencer as smsg;
use rgit_porcelain::sequencer::engine::Action;

use super::rebase_steps::RebaseCallbacks;
use super::work::{conflict, odb_error};
use super::{MergeStrategy, MessageKind};
use crate::{Diagnostic, Error, Level, MessageCleanup, Repository, Result};

/// A signing function: the signature of a payload, or an error text.
type SignFn = dyn Fn(&[u8]) -> std::result::Result<Vec<u8>, String> + Send + Sync;

/// The signing callback of [`PickOptions::sign`](crate::PickOptions::sign).
#[derive(Clone)]
pub(crate) struct Signer(pub(crate) Arc<SignFn>);

impl std::fmt::Debug for Signer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Signer")
    }
}

/// The name of a cleanup mode in `--cleanup` and the `opts` file.
pub(super) fn cleanup_name(cleanup: MessageCleanup) -> &'static str {
    match cleanup {
        MessageCleanup::Strip => "strip",
        MessageCleanup::Verbatim => "verbatim",
        _ => "whitespace",
    }
}

/// The cleanup mode `name` of an `opts` file.
pub(super) fn cleanup_named(name: &str) -> Option<MessageCleanup> {
    match name {
        "strip" => Some(MessageCleanup::Strip),
        "verbatim" => Some(MessageCleanup::Verbatim),
        "whitespace" => Some(MessageCleanup::Whitespace),
        _ => None,
    }
}

/// The strategy `name` of an `opts` file.
pub(super) fn strategy_named(name: &str) -> Option<MergeStrategy> {
    Some(match name {
        "ort" => MergeStrategy::Ort,
        "recursive" => MergeStrategy::Recursive,
        "resolve" => MergeStrategy::Resolve,
        "subtree" => MergeStrategy::Subtree,
        "ours" => MergeStrategy::Ours,
        "octopus" => MergeStrategy::Octopus,
        _ => return None,
    })
}

/// How the commit of an edited pick is made.
pub(super) struct Finish<'a> {
    pub(super) allow_empty: bool,
    pub(super) cleanup: Option<MessageCleanup>,
    pub(super) signer: Option<&'a Signer>,
    /// The first words of the reflog message (`None`: the pick's own).
    pub(super) reflog: Option<&'static str>,
}

impl Repository {
    /// The three-way merge of a pick with `strategy` (`None`: `ort`).
    pub(super) fn pick_merge(
        &self,
        strategy: Option<MergeStrategy>,
        strategy_options: &[String],
        action: Action,
        trees: [&ObjectId; 3],
        labels: [&str; 3],
    ) -> Result<Option<rgit_merge::MergeResult>> {
        match strategy {
            None | Some(MergeStrategy::Ort | MergeStrategy::Recursive) => {
                self.pick_ort(strategy_options, false, trees, labels)
            }
            Some(MergeStrategy::Subtree) => self.pick_ort(strategy_options, true, trees, labels),
            // A revert merges with the built-in strategy even when told to
            // use resolve (as git does).
            Some(MergeStrategy::Resolve) if action == Action::Revert => {
                self.pick_ort(strategy_options, false, trees, labels)
            }
            Some(MergeStrategy::Resolve) => {
                if let Some(x) = strategy_options.first() {
                    return Err(Error::Unsupported {
                        feature: "strategy option with the resolve strategy",
                        detail: format!("-X{x}"),
                    });
                }
                let [base, ours, theirs] = trees;
                let style = self.engine_options(&[], [b"", b"", b""], false)?.style;
                let (result, _lines, _changed) = rgit_porcelain::merge::resolve::resolve(
                    &self.odb,
                    rgit_index::PathOptions::DEFAULT,
                    std::slice::from_ref(base),
                    ours,
                    theirs,
                    style,
                )
                .map_err(|e| Error::corrupt_message(e.to_string()))?;
                Ok(Some(result))
            }
            Some(other) => Err(Error::Unsupported {
                feature: "merge strategy of a cherry-pick or revert",
                detail: other.porcelain().name().to_owned(),
            }),
        }
    }

    /// `git commit` of a pick that is edited (`-e`): the message callback
    /// edits `MERGE_MSG`, the result is cleaned up and committed with the
    /// picked commit's author (a revert: the user) and the reflog entry
    /// of the pick. `false` when the result is empty and not allowed (the
    /// pick stops).
    pub(super) fn finish_pick_commit(
        &self,
        action: Action,
        edit: Option<&RebaseCallbacks>,
        finish: Finish<'_>,
    ) -> Result<bool> {
        let Some(edit) = edit else {
            // `git commit` refuses the empty result: the pick stops.
            return Ok(false);
        };
        let tree = self.resolved_tree()?;
        let head = self.head_state()?.0;
        let head_tree = match head {
            Some(h) => self.merge_commit_tree(&h)?,
            None => ObjectId::empty_tree(self.object_format()),
        };
        if tree == head_tree && !finish.allow_empty {
            return Ok(false);
        }
        let picked = self
            .state_id(action.head_file())
            .ok_or_else(|| conflict(format!("could not read '{}'", action.head_file())))?;
        let path = self.state_path("MERGE_MSG");
        let shown = std::fs::read(&path).map_err(|e| Error::io(&path, e))?;
        let text = edit
            .edit_message(MessageKind::Pick, picked, &shown)
            .unwrap_or(shown);
        let comment = self.comment_string();
        let mode = match finish.cleanup {
            Some(c) => Cleanup::parse(cleanup_name(c)).unwrap_or(Cleanup::Default),
            None => match self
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
            },
        };
        let message = cmsg::cleanup(&text, mode.resolve(true), &comment);
        // An edited message that ends up empty is refused even with
        // `--allow-empty-message` (as git's commit does).
        if cmsg::is_empty(&message, None) {
            return Err(Error::Refused {
                message: crate::messages::EMPTY_MESSAGE.to_owned(),
                diagnostics: Vec::new(),
            });
        }
        let author = match action {
            Action::Pick => self
                .commit_object(&picked)?
                .author()
                .and_then(|a| a.to_owned())
                .ok_or_else(|| {
                    Error::corrupt_message(smsg::cannot_get_message(&picked.to_hex()))
                })?,
            Action::Revert => self.identity(Role::Author)?,
        };
        let committer = self.identity(Role::Committer)?;
        let parents: Vec<ObjectId> = head.into_iter().collect();
        let new = rgit_commit::NewCommit {
            tree,
            parents: &parents,
            author: &author,
            committer: &committer,
            encoding: None,
            message: &message,
        };
        let subject = String::from_utf8_lossy(cmsg::first_line(&message));
        let reflog = match finish.reflog {
            Some(what) => format!("{what}: {subject}"),
            None => smsg::reflog(action.name(), &subject),
        };
        self.record_signed_commit(new.to_commit(), head, reflog, finish.signer)?;
        for f in ["MERGE_MSG", "CHERRY_PICK_HEAD", "REVERT_HEAD", "AUTO_MERGE"] {
            self.remove_state(f);
        }
        Ok(true)
    }

    /// [`Repository::record_commit`], signed by `signer` if given.
    pub(super) fn record_signed_commit(
        &self,
        commit: rgit_object::Commit,
        head: Option<ObjectId>,
        reflog: String,
        signer: Option<&Signer>,
    ) -> Result<ObjectId> {
        let Some(signer) = signer else {
            return self.record_commit(commit, head, reflog);
        };
        use rgit_porcelain::commit::{RecordError, record_head};
        let mut sign = |payload: &[u8]| (signer.0)(payload);
        self.with_merge_refs(|store, hooks| {
            record_head(
                &self.odb,
                store,
                hooks,
                commit,
                head,
                reflog,
                Some(&mut sign),
            )
        })
        .map_err(|e| match e {
            RecordError::Write(e) => odb_error(e),
            RecordError::Ref(e) => Error::corrupt(e),
            RecordError::Sign(text) => Error::Refused {
                message: rgit_porcelain::messages::FAILED_TO_WRITE_COMMIT.to_owned(),
                diagnostics: vec![Diagnostic {
                    level: Level::Error,
                    text,
                }],
            },
        })
    }
}
