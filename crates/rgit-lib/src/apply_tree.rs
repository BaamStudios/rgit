// SPDX-License-Identifier: MIT
//! Applying a patch to a tree in memory ([`Repository::apply_to_tree`],
//! rgit-cove #72): `git apply --cached` followed by `git write-tree`,
//! without an index file, a work tree or a lock.
//!
//! It is the engine of [`Repository::apply`] (`rgit_porcelain::apply::
//! session`) run on an index that lives in memory only: the preimages
//! come from the base tree, the result blobs go to the object database,
//! the new tree is written from the resulting entries. Parsing, hunk
//! matching, whitespace handling, the three-way fallback and the error
//! messages are the same as for [`Repository::apply`].

use std::path::PathBuf;
use std::sync::Arc;

use bstr::BString;
use rgit_attr::Order;
use rgit_hash::ObjectId;
use rgit_index::{AddOptions, Index, Stage};
use rgit_porcelain::apply::session::{self, Session};
use rgit_porcelain::messages::apply as msg;

use super::{
    AppliedFile, ApplyOptions, ApplyTarget, Conv, FileResult, Host, RejectedHunk, refused,
};
use crate::{Diagnostic, EntryMode, Error, Repository, Result};

/// The rejected hunks of one file ([`TreeApplyOutcome::Rejected`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FileRejects {
    /// The path the patch names for the file (the new one; the old one
    /// for a deleted file).
    pub path: BString,
    /// The hunks that did not apply, in patch order.
    pub hunks: Vec<RejectedHunk>,
}

/// One stage of a file a three-way merge left conflicted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConflictStage {
    /// The mode of the entry.
    pub mode: EntryMode,
    /// The blob.
    pub id: ObjectId,
}

/// A file [`ApplyOptions::three_way`] merged with conflicts: the stages
/// the index would hold (`git apply --3way --cached` leaves them there).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ApplyConflict {
    /// The path.
    pub path: BString,
    /// The preimage the patch was made against (stage 1); `None` when
    /// the merge had no common base (both sides created the file).
    pub base: Option<ConflictStage>,
    /// The file as it is in the base tree (stage 2).
    pub ours: Option<ConflictStage>,
    /// The file as the patch makes it (stage 3).
    pub theirs: Option<ConflictStage>,
}

/// The outcome of [`Repository::apply_to_tree`].
///
/// `git apply --cached` stops at the first problem and writes nothing; so
/// does this: a patch that does not apply, without
/// [`ApplyOptions::reject`], is an [`Error::Conflict`] and no tree.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TreeApplyOutcome {
    /// Every file applied (a three-way merge without conflicts counts).
    #[non_exhaustive]
    Applied {
        /// The tree with the patch applied (the base tree itself when
        /// the patch changes nothing).
        tree: ObjectId,
        /// The files of the patch, in patch order.
        files: Vec<AppliedFile>,
        /// Added lines with whitespace errors.
        whitespace_errors: usize,
        /// Added lines fixed by [`WhitespaceAction::Fix`](crate::WhitespaceAction::Fix).
        whitespace_fixed: usize,
        /// The warnings and notes `git apply` prints (whitespace with
        /// `warn`, `--3way` fallbacks, offsets).
        warnings: Vec<Diagnostic>,
    },
    /// With [`ApplyOptions::reject`]: the hunks that applied are in
    /// `tree`, the others are listed (git exits with 1 and leaves the
    /// index like that; the rest of the patch is applied).
    #[non_exhaustive]
    Rejected {
        /// The tree with the hunks that applied.
        tree: ObjectId,
        /// The rejected hunks per file, in patch order.
        rejects: Vec<FileRejects>,
        /// All files of the patch, in patch order.
        files: Vec<AppliedFile>,
        /// Added lines with whitespace errors.
        whitespace_errors: usize,
        /// Added lines fixed by whitespace handling.
        whitespace_fixed: usize,
        /// The warnings and notes `git apply` prints.
        warnings: Vec<Diagnostic>,
    },
    /// With [`ApplyOptions::three_way`]: some file merged with conflicts.
    /// `git apply --3way --cached` leaves the stages in the index (and
    /// exits with 1), so no tree can be written from it; the stages are
    /// given instead. The blobs with the conflict markers are not
    /// written (git does not write them either with `--cached`); the
    /// merged files without conflicts and the stages are in the
    /// object database.
    #[non_exhaustive]
    Conflicted {
        /// The conflicted files, in index order.
        conflicts: Vec<ApplyConflict>,
        /// All files of the patch, in patch order.
        files: Vec<AppliedFile>,
        /// The warnings and notes `git apply` prints.
        warnings: Vec<Diagnostic>,
    },
}

impl TreeApplyOutcome {
    /// The new tree, unless the patch was rejected in part or left
    /// conflicts.
    #[must_use]
    pub fn tree(&self) -> Option<&ObjectId> {
        match self {
            TreeApplyOutcome::Applied { tree, .. } => Some(tree),
            _ => None,
        }
    }
}

impl Repository {
    /// Applies `patch` (the output of `git diff`, `git format-patch` or
    /// `diff -u`) to the tree `base` (`None`: the empty tree) as `git
    /// apply --cached` would apply it to an index that holds exactly that
    /// tree, and writes the result: the new blobs and trees go to the
    /// object database, no index, work tree, reference or lock is touched
    /// (a bare repository works). The result is the tree `git write-tree`
    /// would write afterwards.
    ///
    /// All of [`ApplyOptions`] that govern *what* is applied are honoured:
    /// [`reverse`](ApplyOptions::reverse),
    /// [`three_way`](ApplyOptions::three_way) (the preimage blobs named
    /// on the `index` lines must be in the object database, else the
    /// patch is applied directly, as git does), [`reject`](ApplyOptions::reject),
    /// [`whitespace`](ApplyOptions::whitespace),
    /// [`ignore_space_change`](ApplyOptions::ignore_space_change),
    /// [`context`](ApplyOptions::context),
    /// [`unidiff_zero`](ApplyOptions::unidiff_zero),
    /// [`recount`](ApplyOptions::recount), [`strip`](ApplyOptions::strip),
    /// [`directory`](ApplyOptions::directory),
    /// [`include`](ApplyOptions::include) / [`exclude`](ApplyOptions::exclude),
    /// [`inaccurate_eof`](ApplyOptions::inaccurate_eof),
    /// [`allow_overlap`](ApplyOptions::allow_overlap),
    /// [`no_add`](ApplyOptions::no_add), [`favor`](ApplyOptions::favor),
    /// [`allow_empty`](ApplyOptions::allow_empty) and
    /// [`cancel`](ApplyOptions::cancel). The target is always the tree;
    /// [`target`](ApplyOptions::target), [`intent_to_add`](ApplyOptions::intent_to_add)
    /// and [`reject_files`](ApplyOptions::reject_files) are ignored. The
    /// reports ([`check`](ApplyOptions::check), [`stat`](ApplyOptions::stat),
    /// [`numstat`](ApplyOptions::numstat), [`summary`](ApplyOptions::summary),
    /// [`build_fake_ancestor`](ApplyOptions::build_fake_ancestor)) are for
    /// [`Repository::apply`] and are refused here.
    ///
    /// The whitespace rules come from `core.whitespace` and the
    /// `whitespace` attribute read from the `.gitattributes` files of the
    /// base tree.
    ///
    /// The whole base tree is read (as `git read-tree` does for the
    /// index), so the cost is that of the tree, not of the patch.
    ///
    /// The type is `Send`; run it with `spawn_blocking` and stop it with
    /// [`ApplyOptions::cancel`] (checked before the work and before the
    /// result is written).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let base = repo.rev_parse("HEAD^{tree}")?;
    /// let patch = std::fs::read("fix.patch").unwrap();
    /// match repo.apply_to_tree(Some(&base), &patch, &rgit::ApplyOptions::new())? {
    ///     rgit::TreeApplyOutcome::Applied { tree, .. } => println!("{tree}"),
    ///     other => println!("{other:?}"),
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] for a patch that cannot be parsed (or
    /// has no files, without [`ApplyOptions::allow_empty`]), names an
    /// invalid path, or for options that do not fit (`reject` with
    /// `three_way`, the reports); [`Error::Conflict`] when a file does not
    /// apply and [`ApplyOptions::reject`] is off (the failing paths, git's
    /// messages as diagnostics); [`Error::Refused`] for whitespace errors
    /// with [`WhitespaceAction::Error`](crate::WhitespaceAction::Error);
    /// [`Error::Corrupt`] when `base` is not a readable tree;
    /// [`Error::Cancelled`].
    #[allow(clippy::too_many_lines)]
    pub fn apply_to_tree(
        &self,
        base: Option<&ObjectId>,
        patch: &[u8],
        options: &ApplyOptions,
    ) -> Result<TreeApplyOutcome> {
        crate::cancel::check(options.cancel.as_ref())?;
        if options.three_way && options.reject {
            return Err(Error::InvalidArgument {
                argument: "reject".into(),
                message: msg::REJECT_AND_3WAY.into(),
            });
        }
        if options.check
            || options.stat
            || options.numstat
            || options.summary
            || options.fake_ancestor.is_some()
        {
            return Err(Error::InvalidArgument {
                argument: "options".into(),
                message: "check, stat, numstat, summary and build_fake_ancestor are not \
                          available when applying to a tree"
                    .into(),
            });
        }
        let mut index = Index::new(self.object_format());
        if let Some(base) = base {
            let entries = rgit_unpack::tree_entries(&*self.odb, base)
                .map_err(|e| Error::corrupt_message(e.to_string()))?;
            for e in entries {
                index
                    .add(e, AddOptions::default())
                    .map_err(Error::corrupt)?;
            }
        }
        let parse = options.parse_options();
        let settings = self.apply_settings(options, ApplyTarget::Index, false, true);
        let conv = Conv::new(
            &self.config,
            &self.attribute_options(),
            None,
            self.git_dir(),
            Arc::clone(&self.odb),
            None,
            Order::IndexFirst,
        )
        .map_err(Error::config)?
        .attributes_from_index(&index);
        let host = Host {
            repo: self,
            conv,
            sink: self.credential_sink(),
            notes: std::cell::RefCell::new(Vec::new()),
            report: std::cell::RefCell::new(Vec::new()),
            conversion: std::cell::RefCell::new(None),
        };
        let mut s = Session::new(&settings, &host, PathBuf::from("."), Vec::new(), parse);
        s.index = Some(index);
        crate::cancel::check(options.cancel.as_ref())?;
        let result = s.input(patch, "<stdin>");
        let failures = std::mem::take(&mut s.failures);
        let fatal_ws = result.is_ok() && s.ws_summary() == 128;
        host.conv.finish();
        let mut notes = host.notes.take();
        notes.extend(
            host.conv
                .take_diagnostics()
                .into_iter()
                .map(crate::worktree_content::diagnostic),
        );
        if let Some(e) = host.conversion.take() {
            return Err(e);
        }
        match result {
            Ok(_) => {}
            Err(session::Error::Input(message)) => {
                return Err(Error::InvalidArgument {
                    argument: "patch".into(),
                    message,
                });
            }
            Err(session::Error::Error(message) | session::Error::Fatal(message)) => {
                notes.retain(|d| d.text != message);
                return Err(refused(message, notes));
            }
            Err(session::Error::Exit(_)) => {
                let message = failures.last().map(|f| f.1.clone()).unwrap_or_default();
                if notes.last().is_some_and(|d| d.text == message) {
                    notes.pop();
                }
                return Err(Error::Conflict {
                    message,
                    paths: failures.into_iter().map(|f| f.0.into()).collect(),
                    diagnostics: notes,
                });
            }
        }
        if fatal_ws {
            let message = msg::ws_lines_add(s.whitespace_errors());
            notes.retain(|d| d.text != message);
            return Err(refused(message, notes));
        }
        let index = s
            .index
            .take()
            .unwrap_or_else(|| Index::new(self.object_format()));
        let whitespace_errors = s.whitespace_errors();
        let whitespace_fixed = s.whitespace_fixed();
        let files: Vec<AppliedFile> = std::mem::take(&mut s.files)
            .into_iter()
            .map(|f| AppliedFile {
                old_path: f.old_path.map(Into::into),
                path: f.path.map(Into::into),
                result: f.result.into(),
            })
            .collect();
        if s.conflicted {
            let mut conflicts: Vec<ApplyConflict> = Vec::new();
            for e in index.entries() {
                let stage = e.stage();
                if stage == Stage::MERGED {
                    continue;
                }
                let at = ConflictStage {
                    mode: EntryMode::from_bits(e.mode.0),
                    id: e.id,
                };
                if conflicts
                    .last()
                    .is_none_or(|c| c.path.as_slice() != e.path())
                {
                    conflicts.push(ApplyConflict {
                        path: e.path().into(),
                        base: None,
                        ours: None,
                        theirs: None,
                    });
                }
                if let Some(c) = conflicts.last_mut() {
                    if stage == Stage::BASE {
                        c.base = Some(at);
                    } else if stage == Stage::OURS {
                        c.ours = Some(at);
                    } else {
                        c.theirs = Some(at);
                    }
                }
            }
            return Ok(TreeApplyOutcome::Conflicted {
                conflicts,
                files,
                warnings: notes,
            });
        }
        crate::cancel::check(options.cancel.as_ref())?;
        let tree = rgit_commit::write_tree(&self.odb, &index, &Default::default())
            .map_err(|e| Error::corrupt_message(e.to_string()))?;
        let rejects: Vec<FileRejects> = files
            .iter()
            .filter_map(|f| match &f.result {
                FileResult::Rejected { hunks } => Some(FileRejects {
                    path: f.path.clone().or_else(|| f.old_path.clone())?,
                    hunks: hunks.clone(),
                }),
                _ => None,
            })
            .collect();
        if rejects.is_empty() {
            Ok(TreeApplyOutcome::Applied {
                tree,
                files,
                whitespace_errors,
                whitespace_fixed,
                warnings: notes,
            })
        } else {
            Ok(TreeApplyOutcome::Rejected {
                tree,
                rejects,
                files,
                whitespace_errors,
                whitespace_fixed,
                warnings: notes,
            })
        }
    }
}
