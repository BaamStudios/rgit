// SPDX-License-Identifier: MIT
//! Switching branches (`git switch`, `git checkout <branch>`): the safe
//! two-way merge of index and work tree from the old commit to the new
//! one, then `HEAD` and its reflog.

use std::path::Path;
use std::rc::Rc;

use bstr::{BString, ByteSlice};
use rgit_fs::{LockError, LockFile, LockOptions};
use rgit_hash::ObjectId;
use rgit_refs::{RefStore, RefUpdate};
use rgit_unpack::{Merge, Options, PathOptions, Porcelain, Worktree};
use rgit_worktree::ignore::{Excludes, default_excludes_file};
use rgit_worktree::stat::{Checker, index_mtime, smudge_racy_entries};

use super::{conflict, diagnostic};
use crate::convert::Filter;
use crate::refs::backend_name;
use crate::status::stat_options;
use crate::{Diagnostic, Environment, Error, Head, Level, Repository, Result};

/// Where [`Repository::switch`] goes.
#[derive(Debug, Clone)]
enum Target {
    Branch(BString),
    Detach(BString),
    Create {
        name: BString,
        start: Option<BString>,
        reset: bool,
    },
}

/// What [`Repository::switch`] does: the branch or commit to go to and
/// how to treat local changes.
#[derive(Debug, Clone)]
#[must_use]
pub struct SwitchOptions {
    target: Target,
    force: bool,
    ignore_other_worktrees: bool,
    run_hooks: bool,
    cancel: Option<crate::Cancel>,
}

impl SwitchOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::SwitchOptions::branch("main").cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    pub fn cancel(mut self, cancel: crate::Cancel) -> SwitchOptions {
        self.cancel = Some(cancel);
        self
    }

    fn new(target: Target) -> SwitchOptions {
        SwitchOptions {
            target,
            force: false,
            ignore_other_worktrees: false,
            run_hooks: false,
            cancel: None,
        }
    }

    /// Runs the hooks `git switch` runs: `reference-transaction` for each
    /// reference update and `post-checkout` at the end (default: no
    /// hooks). What they write goes to [`Repository::take_diagnostics`];
    /// a failing `post-checkout` is a warning there (the switch is done).
    pub fn run_hooks(mut self, yes: bool) -> SwitchOptions {
        self.run_hooks = yes;
        self
    }

    /// Switch to the existing local branch `name` (short, `main`):
    /// `git switch <name>`.
    pub fn branch(name: impl AsRef<[u8]>) -> SwitchOptions {
        SwitchOptions::new(Target::Branch(name.as_ref().into()))
    }

    /// Detach `HEAD` at the commit `rev` names (any revision expression):
    /// `git switch --detach <rev>`.
    pub fn detach(rev: impl AsRef<[u8]>) -> SwitchOptions {
        SwitchOptions::new(Target::Detach(rev.as_ref().into()))
    }

    /// Create branch `name` at `start` (a revision; `None` for `HEAD`) and
    /// switch to it: `git switch -c <name> [<start>]`. Without a start
    /// point the index and work tree stay as they are.
    pub fn create(name: impl AsRef<[u8]>, start: Option<&[u8]>) -> SwitchOptions {
        SwitchOptions::new(Target::Create {
            name: name.as_ref().into(),
            start: start.map(BString::from),
            reset: false,
        })
    }

    /// With [`SwitchOptions::create`]: reset the branch if it exists
    /// (`git switch -C`).
    pub fn reset_existing(mut self, reset: bool) -> SwitchOptions {
        if let Target::Create { reset: r, .. } = &mut self.target {
            *r = reset;
        }
        self
    }

    /// Throw away local changes in the index and work tree that are in
    /// the way (`--discard-changes`, `--force`); without it the switch is
    /// refused when it would overwrite them.
    pub fn force(mut self, force: bool) -> SwitchOptions {
        self.force = force;
        self
    }

    /// Allow switching to a branch another worktree has checked out
    /// (`--ignore-other-worktrees`).
    pub fn ignore_other_worktrees(mut self, yes: bool) -> SwitchOptions {
        self.ignore_other_worktrees = yes;
        self
    }
}

/// What [`Repository::switch`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SwitchOutcome {
    /// Where `HEAD` was.
    pub previous: Head,
    /// Where `HEAD` is now.
    pub head: Head,
    /// A branch was created ([`SwitchOptions::create`]); `false` when an
    /// existing one was reset.
    pub created: bool,
}

fn config_flag(repo: &Repository, key: &str) -> Option<bool> {
    repo.config.bool(key).ok().flatten()
}

/// The standard excludes (`.gitignore`, `info/exclude`,
/// `core.excludesFile`): ignored files may be overwritten by a switch.
fn standard_excludes(repo: &Repository, top: &Path) -> Excludes {
    let env: &dyn Environment = &*repo.env;
    let mut excludes = Excludes::new(top);
    excludes.set_ignore_case(config_flag(repo, "core.ignorecase").unwrap_or(false));
    let excludes_file = match repo.config.path("core.excludesfile", env) {
        Ok(Some(path)) => Some(path),
        _ => default_excludes_file(|name| env.var(name)),
    };
    let info_exclude = repo.common_dir().join("info").join("exclude");
    excludes.add_standard(
        excludes_file
            .as_deref()
            .map(|p| (p, p.display().to_string().into_bytes())),
        (&info_exclude, b".git/info/exclude".to_vec()),
    );
    excludes
}

fn lock_error(e: LockError) -> Error {
    match e {
        LockError::Exists { ref lock_path, .. } => Error::Locked {
            path: lock_path.as_os_str().as_encoded_bytes().into(),
            message: e.to_string(),
        },
        LockError::Io {
            lock_path, source, ..
        } => Error::io(lock_path, source),
    }
}

impl Repository {
    /// The tree of commit `id`.
    pub(crate) fn tree_of_commit(&self, id: &ObjectId) -> Result<ObjectId> {
        let data = self.read_kind(id, rgit_object::ObjectKind::Commit)?;
        rgit_object::Commit::parse(self.object_format(), &data)
            .and_then(|c| c.tree())
            .map_err(Error::corrupt)
    }

    /// Moves the index and work tree of `top` from tree `old` to tree
    /// `new`: a two-way merge that keeps local changes and refuses to
    /// overwrite them, or with `force` a one-way reset to `new`. `new` is
    /// the tree of `commit`, on the branch `refname` if any (for `process`
    /// filter drivers).
    pub(crate) fn move_index(
        &self,
        top: &Path,
        old: ObjectId,
        (new, commit, refname): (ObjectId, ObjectId, Option<String>),
        force: bool,
    ) -> Result<()> {
        let index_path = self.repo.index_path();
        let mut lock = LockFile::acquire(&index_path, &LockOptions::new(self.repo.shared()))
            .map_err(lock_error)?;
        let mut sparse = self.sparse_index();
        let mut index = self.read_index_with(&mut sparse)?;
        let patterns = self.sparse_patterns();
        let mtime = index_mtime(&index_path).map_err(|e| Error::io(&index_path, e))?;
        // The index as it was gives the attributes for comparing files.
        let compare = Rc::new(Filter::new(self, Rc::new(index.clone()))?);
        let checker = Checker::new(top, self.object_format(), stat_options(self), mtime)
            .with_filter(Rc::clone(&compare) as Rc<dyn rgit_worktree::stat::ContentFilter>);
        rgit_porcelain::switch::refresh_stat(&mut index, &checker);
        let mut excludes = standard_excludes(self, top);
        let sink = self.credential_sink();
        let wt = Worktree {
            root: top,
            checker: &checker,
            sink: &sink,
        };
        let merge = if force {
            Merge::OneWay(new)
        } else {
            Merge::TwoWay { old, new }
        };
        let defaults = PathOptions::default();
        let mut opts = Options {
            sparse: patterns.as_ref(),
            reset: force,
            update: true,
            show_all_errors: true,
            initial_checkout: index.is_empty() && mtime.is_none(),
            paths: PathOptions {
                ignore_case: config_flag(self, "core.ignorecase").unwrap_or(false),
                protect_ntfs: config_flag(self, "core.protectntfs")
                    .unwrap_or(defaults.protect_ntfs),
                protect_hfs: config_flag(self, "core.protecthfs").unwrap_or(defaults.protect_hfs),
                ..defaults
            },
            excludes: Some(&mut excludes),
            ..Options::default()
        };
        let plan = match rgit_unpack::plan(&*self.odb, &index, &merge, Some(&wt), &mut opts) {
            Ok(p) => p,
            Err(rgit_unpack::Error::Rejected(r)) => {
                let messages = if force {
                    r.plumbing_messages()
                } else {
                    r.porcelain_messages(Porcelain::Checkout)
                };
                let mut paths: Vec<BString> = Vec::new();
                for (_, path) in r.problems() {
                    if !paths.iter().any(|p| p == path) {
                        paths.push(path.as_slice().into());
                    }
                }
                return Err(Error::Conflict {
                    message: rgit_unpack::messages::ABORTING.to_owned(),
                    paths,
                    diagnostics: messages
                        .into_iter()
                        .map(|text| Diagnostic {
                            level: Level::Error,
                            text,
                        })
                        .collect(),
                });
            }
            Err(e @ rgit_unpack::Error::Unmerged) => {
                return Err(Error::Conflict {
                    message: e.to_string(),
                    paths: Vec::new(),
                    diagnostics: Vec::new(),
                });
            }
            Err(e) => return Err(Error::corrupt(e)),
        };
        sparse.unpacked();
        let smudge = Filter::checkout(self, plan.index(), refname, Some(&commit))?;
        let applied = plan.apply(&*self.odb, &wt, &smudge);
        self.push_sparse_warnings(&applied.sparse_warnings);
        let mut index = applied.index;
        if let Some(reference) = mtime {
            let _ = smudge_racy_entries(&mut index, reference, &checker);
        }
        let skip_hash = config_flag(self, "index.skiphash")
            .unwrap_or_else(|| config_flag(self, "feature.manyfiles").unwrap_or(false));
        let write = rgit_index::WriteOptions {
            skip_hash,
            ..rgit_index::WriteOptions::default()
        };
        rgit_porcelain::sparse::IndexIo::new()
            .sparse(&sparse)
            .write_locked(&index, &mut lock, &write)
            .and_then(|()| lock.commit())
            .map_err(|e| Error::io(&index_path, e))?;
        compare.finish(self)?;
        smudge.finish(self)?;
        if let Some(first) = applied.errors.first() {
            return Err(Error::io(top, std::io::Error::other(first.clone())));
        }
        Ok(())
    }

    /// Switches to a branch or commit like `git switch`: the index and
    /// work tree move from the commit of `HEAD` to the new one, keeping
    /// local changes that do not touch the files that differ between the
    /// two (a two-way merge, git-read-tree(1)); then `HEAD` points to the
    /// branch (or the commit), with a `checkout: moving from <old> to
    /// <new>` reflog entry.
    ///
    /// Like `git switch` it refuses while a merge, rebase, cherry-pick,
    /// revert or `am` session is in progress, and to check out a branch
    /// another worktree has checked out. Warnings (switching while
    /// bisecting) go to [`Repository::take_diagnostics`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::{Error, Repository, SwitchOptions};
    ///
    /// let repo = Repository::open(".")?;
    /// match repo.switch(SwitchOptions::branch("main")) {
    ///     Ok(outcome) => println!("now on {:?}", outcome.head.shorthand()),
    ///     Err(Error::Conflict { diagnostics, .. }) => {
    ///         // Local changes would be overwritten: the files are listed.
    ///         for d in diagnostics {
    ///             eprintln!("{d}");
    ///         }
    ///     }
    ///     Err(e) => return Err(e),
    /// }
    /// repo.switch(SwitchOptions::create("topic", Some(b"main~2")))?;
    /// repo.switch(SwitchOptions::detach("v1.0"))?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`] without a work tree;
    /// [`Error::ReferenceNotFound`] for a branch that does not exist;
    /// [`Error::RevisionNotFound`] and [`Error::Revision`] for a commit that
    /// cannot be resolved; [`Error::InvalidRefName`] for a new branch name
    /// that is not valid; [`Error::Conflict`] when local changes would be
    /// overwritten (the files are in its diagnostics, as git lists them),
    /// an operation is in progress, the new branch exists or the branch
    /// is checked out elsewhere; [`Error::Locked`] when `index.lock` or a
    /// reference lock is held; [`Error::Conversion`] when a `required`
    /// filter driver failed on a file it wrote. In a sparse checkout
    /// only the files inside the patterns are written; files the update
    /// could not bring in line with them are warnings in the diagnostics.
    pub fn switch(&self, options: SwitchOptions) -> Result<SwitchOutcome> {
        crate::cancel::check(options.cancel.as_ref())?;
        use rgit_porcelain::messages::{branch as bmsg, worktree as wmsg};
        let top = self.require_work_dir()?.to_path_buf();
        let store = self.ref_store()?;
        let hooks = self.ref_hooks(options.run_hooks)?;
        if let Some(warning) =
            rgit_porcelain::switch::check_in_progress(self.git_dir(), &store).map_err(conflict)?
        {
            self.push_diagnostics([diagnostic(warning)]);
        }
        let previous = self.head()?;
        // Names below are the backend's (bytes that are not UTF-8
        // escaped); messages show them lossily.
        let old_branch = previous.branch().map(|b| backend_name(b).into_owned());
        let old_oid = previous.id();
        let refuse = |message: String| Error::Conflict {
            message: rgit_bstr::lossy(&message).into_owned(),
            paths: Vec::new(),
            diagnostics: Vec::new(),
        };
        let check_elsewhere = |short: &str, full: &str| -> Result<()> {
            if options.ignore_other_worktrees || old_branch.as_deref() == Some(full) {
                return Ok(());
            }
            match rgit_porcelain::worktrees::checked_out_elsewhere(&self.setup, &self.config, full)
            {
                Some(path) => Err(refuse(wmsg::already_used_by(
                    short,
                    &path.display().to_string(),
                ))),
                None => Ok(()),
            }
        };

        // Where to go: (branch short name, its full name, the commit, the
        // name for the reflog, the branch to create and its start).
        let (branch, new_oid, shown, create) = match &options.target {
            Target::Branch(name) => {
                let short = &*backend_name(name);
                let full = format!("refs/heads/{short}");
                let Some(id) = store.resolve_oid(&full).ok().flatten() else {
                    return Err(Error::ReferenceNotFound {
                        name: name.clone(),
                        message: wmsg::invalid_reference(&name.to_str_lossy()),
                    });
                };
                check_elsewhere(short, &full)?;
                (Some(short.to_owned()), id, short.to_owned(), None)
            }
            Target::Detach(rev) => {
                let id = self.resolve_commit(rev)?;
                (None, id, backend_name(rev).into_owned(), None)
            }
            Target::Create { name, start, reset } => {
                let short = &*backend_name(name);
                if !rgit_porcelain::branch::is_valid_name(short) {
                    return Err(Error::InvalidRefName { name: name.clone() });
                }
                let full = format!("refs/heads/{short}");
                let existing = store.resolve_oid(&full).ok().flatten();
                if existing.is_some() && !reset {
                    return Err(refuse(bmsg::already_exists(short)));
                }
                if existing.is_some() {
                    check_elsewhere(short, &full)?;
                }
                let start_name = start.as_ref().map_or(b"HEAD".as_bstr(), |s| s.as_bstr());
                let id = self.resolve_commit(start_name)?;
                let message = match existing {
                    Some(_) => bmsg::reset_to(&backend_name(start_name)),
                    None => bmsg::created_from(&backend_name(start_name)),
                };
                let update = RefUpdate::update(
                    full.as_str(),
                    id,
                    Some(existing.unwrap_or_else(|| ObjectId::null(self.object_format()))),
                )
                .message(message.as_str());
                let skip_merge = start.is_none();
                (
                    Some(short.to_owned()),
                    id,
                    short.to_owned(),
                    Some((update, existing.is_none(), skip_merge)),
                )
            }
        };

        // Index and work tree.
        let skip_merge =
            !options.force && create.as_ref().is_some_and(|c| c.2) && old_oid == Some(new_oid);
        if !skip_merge {
            let empty = ObjectId::empty_tree(self.object_format());
            let old_tree = match old_oid {
                Some(id) => self.tree_of_commit(&id).unwrap_or(empty),
                None => empty,
            };
            let new_tree = self.tree_of_commit(&new_oid)?;
            let refname = branch.as_ref().map(|b| format!("refs/heads/{b}"));
            crate::cancel::check(options.cancel.as_ref())?;
            self.move_index(&top, old_tree, (new_tree, new_oid, refname), options.force)?;
        }

        // The new branch, then `HEAD`.
        let created = create.as_ref().is_some_and(|c| c.1);
        if let Some((update, _, _)) = create {
            self.run_updates_with(&store, vec![update], &[], hooks.as_ref())?;
        }
        let from = match &old_branch {
            Some(r) => r.strip_prefix("refs/heads/").unwrap_or(r).to_owned(),
            None => old_oid.map(|o| o.to_hex()).unwrap_or_default(),
        };
        let reason = rgit_porcelain::messages::switch::reflog_moving(&from, &shown);
        match &branch {
            None => self.run_updates_with(
                &store,
                vec![
                    RefUpdate::update("HEAD", new_oid, None)
                        .no_deref(true)
                        .message(reason.as_str()),
                ],
                &[],
                hooks.as_ref(),
            )?,
            Some(short) => {
                let full = format!("refs/heads/{short}");
                self.run_updates_with(
                    &store,
                    vec![
                        RefUpdate::symref_update("HEAD", full.as_str(), None)
                            .no_deref(true)
                            .message(reason.as_str()),
                    ],
                    &["HEAD"],
                    hooks.as_ref(),
                )?;
            }
        }
        if let Some(hooks) = &hooks {
            let null = ObjectId::null(self.object_format());
            let old = old_oid.unwrap_or(null).to_hex();
            hooks.run_after("post-checkout", &[&old, &new_oid.to_hex(), "1"]);
        }
        let head = self.head()?;
        Ok(SwitchOutcome {
            previous,
            head,
            created,
        })
    }
}
