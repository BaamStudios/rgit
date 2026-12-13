// SPDX-License-Identifier: MIT
//! Creating and deleting branches through the code `git branch` uses
//! (`rgit_porcelain::branch::{create, delete}`).

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_porcelain::branch::{CreateOptions, DeleteError};
use rgit_porcelain::ref_update::UpdateHooks;
use rgit_porcelain::tracking::{AutoSetup, AutoSetupError, Track, TrackingError};
use rgit_refs::RefStore;
use rgit_refs::files::FilesStore;

use super::{Kinds, RefHooks, branch_ref, conflict, diagnostic, transaction_error};
use crate::refs::backend_name;
use crate::{Diagnostic, Error, Repository, Result};

/// Whether a new branch tracks its start point (`git branch --track`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum Tracking {
    /// As `branch.autoSetupMerge` says (by default: when the start point
    /// is a remote-tracking branch).
    #[default]
    Auto,
    /// Never (`--no-track`).
    Never,
    /// Track the start point, also a local branch (`--track`); an error
    /// if it is no branch.
    Direct,
    /// Copy the start point's tracking configuration (`--track=inherit`).
    Inherit,
}

impl Tracking {
    fn porcelain(self) -> Track {
        match self {
            Tracking::Auto => Track::Unspecified,
            Tracking::Never => Track::Never,
            Tracking::Direct => Track::Direct,
            Tracking::Inherit => Track::Inherit,
        }
    }
}

/// How [`Repository::create_branch_with`] makes a branch.
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct BranchOptions {
    force: bool,
    tracking: Tracking,
    create_reflog: bool,
    run_hooks: bool,
    cancel: Option<crate::Cancel>,
}

impl BranchOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::BranchOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    pub fn cancel(mut self, cancel: crate::Cancel) -> BranchOptions {
        self.cancel = Some(cancel);
        self
    }

    /// A new branch, tracking as `branch.autoSetupMerge` says, no hooks.
    pub fn new() -> BranchOptions {
        BranchOptions::default()
    }

    /// Moves an existing branch (`git branch -f`), unless a worktree has
    /// it checked out.
    pub fn force(mut self, force: bool) -> BranchOptions {
        self.force = force;
        self
    }

    /// The upstream to set up ([`Tracking::Auto`] by default).
    pub fn tracking(mut self, tracking: Tracking) -> BranchOptions {
        self.tracking = tracking;
        self
    }

    /// Creates the branch's reflog whatever `core.logAllRefUpdates` says
    /// (`--create-reflog`).
    pub fn create_reflog(mut self, yes: bool) -> BranchOptions {
        self.create_reflog = yes;
        self
    }

    /// Runs the `reference-transaction` hook, as `git branch` does
    /// (default: no hooks). What it writes goes to
    /// [`Repository::take_diagnostics`].
    pub fn run_hooks(mut self, yes: bool) -> BranchOptions {
        self.run_hooks = yes;
        self
    }
}

/// What [`Repository::create_branch_with`] did.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BranchCreated {
    /// The commit the branch points to.
    pub id: ObjectId,
    /// The upstreams set up, as git shows them (`origin/main`; `main`
    /// for a local branch); empty without tracking.
    pub upstreams: Vec<BString>,
    /// Warnings git prints (an incomplete inherited configuration).
    pub diagnostics: Vec<Diagnostic>,
}

impl Repository {
    /// The library's view of this repository for the branch operations
    /// of `rgit-porcelain`; runs `f` with it.
    pub(super) fn with_branch_context<T>(
        &self,
        store: &FilesStore,
        ref_hooks: Option<&RefHooks<'_>>,
        f: impl FnOnce(&rgit_porcelain::branch::Context<'_, Kinds<'_>>) -> T,
    ) -> T {
        let kinds = Kinds(&self.odb);
        let current = self.current_branch(store);
        let make = || {
            let writer =
                rgit_porcelain::ref_update::reflog_writer(&self.setup, &self.config, &*self.env);
            UpdateHooks::new(&kinds, store.clone(), writer)
                .with_transaction_hook(ref_hooks.map(RefHooks::transaction_hook))
        };
        let c = rgit_porcelain::branch::Context {
            setup: &self.setup,
            config: &self.config,
            shared: self.repo.shared(),
            store,
            objects: &kinds,
            current: current.as_deref(),
            hooks: &make,
        };
        f(&c)
    }

    /// Creates branch `name` (short, `topic`) at the commit `start` names
    /// (any revision expression; a tag is peeled), like
    /// `git branch <name> <start>`. With `force` an existing branch is
    /// moved (`git branch -f`), unless a worktree has it checked out.
    /// The reflog says `branch: Created from <start>` (or `Reset to`).
    /// A remote-tracking start point becomes the upstream as
    /// `branch.autoSetupMerge` says; see [`Repository::create_branch_with`]
    /// for more control.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let id = repo.create_branch("topic", "HEAD~2", false)?;
    /// println!("topic is at {id}");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::create_branch_with`].
    pub fn create_branch(
        &self,
        name: impl AsRef<[u8]>,
        start: impl AsRef<[u8]>,
        force: bool,
    ) -> Result<ObjectId> {
        let options = BranchOptions::new().force(force);
        Ok(self
            .create_branch_with(name, Some(start.as_ref()), options)?
            .id)
    }

    /// Creates branch `name` (short) at the commit `start` names (`None`:
    /// where `HEAD` is; `<a>...<b>`: their merge base), with the upstream
    /// `options` ask for, like `git branch [--track] [-f] <name> [<start>]`.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::{BranchOptions, Tracking};
    ///
    /// let repo = rgit::Repository::open(".")?;
    /// let made = repo.create_branch_with(
    ///     "topic",
    ///     Some(b"origin/topic".as_slice()),
    ///     BranchOptions::new().tracking(Tracking::Direct),
    /// )?;
    /// for up in &made.upstreams {
    ///     println!("topic tracks {up}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidRefName`] for a name that is not a valid branch
    /// name, [`Error::RevisionNotFound`] for a start point that names
    /// nothing, [`Error::Revision`] for an ambiguous one,
    /// [`Error::Conflict`] if the branch exists (without force) or is
    /// checked out, the start point is no branch for
    /// [`Tracking::Direct`], several remotes map it (the branch is made
    /// without upstream then), or a hook refused; [`Error::Config`] for a
    /// bad `branch.autoSetupMerge`; [`Error::Locked`].
    pub fn create_branch_with(
        &self,
        name: impl AsRef<[u8]>,
        start: Option<&[u8]>,
        options: BranchOptions,
    ) -> Result<BranchCreated> {
        crate::cancel::check(options.cancel.as_ref())?;
        let (short, _) = branch_ref(name.as_ref())?;
        let start = start.map(backend_name);
        let auto = match AutoSetup::from_config(&self.config) {
            Ok(a) => a,
            Err(AutoSetupError::Merge(e)) => return Err(Error::config(e.to_string())),
            Err(_) => {
                return Err(Error::config(
                    "malformed value for branch.autosetuprebase".to_owned(),
                ));
            }
        };
        let porcelain = CreateOptions::new(auto)
            .with_force(options.force)
            .with_create_reflog(options.create_reflog)
            .with_track(options.tracking.porcelain());
        let store = self.ref_store()?;
        let hooks = self.ref_hooks(options.run_hooks)?;
        let made = self.with_branch_context(&store, hooks.as_ref(), |c| {
            self.with_resolver(|r| {
                rgit_porcelain::branch::create(c, r, &short, start.as_deref(), &porcelain)
            })
        });
        let made = made.map_err(|e| tracking_error(e, start.as_deref().unwrap_or("HEAD")))?;
        let (upstreams, diagnostics) = match made.tracking {
            Some(t) => (
                t.upstreams.into_iter().map(BString::from).collect(),
                t.diagnostics.into_iter().map(diagnostic).collect(),
            ),
            None => (Vec::new(), Vec::new()),
        };
        Ok(BranchCreated {
            id: made.id,
            upstreams,
            diagnostics,
        })
    }

    /// Deletes branch `name` (short) and its `branch.<name>`
    /// configuration and reflog, like `git branch -d`; with `force` also
    /// when it is not merged (`-D`). A symbolic branch (made with
    /// `git symbolic-ref`) is deleted by itself, not what it points to.
    /// Returns the commit it pointed to (for a symbolic branch the commit
    /// its target held, the null id for a dangling one).
    ///
    /// Without `force` the branch must be merged into its upstream, or
    /// into `HEAD` when it has none. Warnings git prints when the two
    /// differ go to [`Repository::take_diagnostics`].
    ///
    /// # Errors
    /// [`Error::ReferenceNotFound`] if there is no such branch,
    /// [`Error::Conflict`] if a worktree has it checked out or it is not
    /// fully merged, [`Error::Locked`].
    pub fn delete_branch(&self, name: impl AsRef<[u8]>, force: bool) -> Result<ObjectId> {
        self.delete_branch_with(name, super::DeleteBranchOptions::new().force(force))
    }

    /// [`Repository::delete_branch`] with [`DeleteBranchOptions`](super::DeleteBranchOptions):
    /// `-D` and the `reference-transaction` hook.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::DeleteBranchOptions;
    ///
    /// let repo = rgit::Repository::open(".")?;
    /// repo.delete_branch_with("topic", DeleteBranchOptions::new().force(true).run_hooks(true))?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::delete_branch`]; [`Error::Conflict`] when a hook
    /// refuses.
    pub fn delete_branch_with(
        &self,
        name: impl AsRef<[u8]>,
        options: super::DeleteBranchOptions,
    ) -> Result<ObjectId> {
        let cancel = options.cancel.as_ref();
        crate::cancel::check(cancel)?;
        let force = options.force;
        let ref_hooks = self.ref_hooks(options.run_hooks)?;
        let name = name.as_ref();
        let short = &*backend_name(name);
        let store = self.ref_store()?;
        let head = self.head()?.id();
        // A symbolic branch shows what it led to.
        let led_to = store
            .resolve_oid(&format!("refs/heads/{short}"))
            .ok()
            .flatten();
        let r = self.with_branch_context(&store, ref_hooks.as_ref(), |c| {
            self.with_resolver(|r| {
                rgit_porcelain::branch::delete(c, r, short, force, false, head.as_ref())
            })
        });
        // Messages show names that are not UTF-8 the lossy way.
        let refuse = |message: String, diagnostics: Vec<Diagnostic>| Error::Conflict {
            message: rgit_bstr::lossy(&message).into_owned(),
            paths: Vec::new(),
            diagnostics,
        };
        match r {
            Ok(deleted) => {
                self.push_diagnostics(deleted.warnings.into_iter().map(diagnostic));
                Ok(deleted
                    .id
                    .or(led_to)
                    .unwrap_or_else(|| ObjectId::null(self.object_format())))
            }
            Err(DeleteError::NotFound(message)) => Err(Error::ReferenceNotFound {
                name: name.into(),
                message: rgit_bstr::lossy(&message).into_owned(),
            }),
            Err(DeleteError::NotMerged { message, warnings }) => Err(refuse(
                message,
                warnings.into_iter().map(diagnostic).collect(),
            )),
            Err(DeleteError::Failed(e)) => Err(transaction_error(e)),
            Err(e) => Err(refuse(e.to_string(), Vec::new())),
        }
    }
}

/// The facade's error for an error of creating a branch.
fn tracking_error(e: TrackingError, start: &str) -> Error {
    use rgit_porcelain::messages::tracking as msg;
    let refuse = |message: String| Error::Conflict {
        message: rgit_bstr::lossy(&message).into_owned(),
        paths: Vec::new(),
        diagnostics: Vec::new(),
    };
    match e {
        TrackingError::Ambiguous(spec) => Error::Revision {
            message: msg::ambiguous_object_name(&rgit_bstr::lossy(&spec)),
            spec: rgit_bstr::to_bytes(&spec).into_owned().into(),
            diagnostics: vec![Diagnostic {
                level: crate::Level::Warning,
                text: msg::refname_ambiguous(&rgit_bstr::lossy(&spec)),
            }],
        },
        TrackingError::UpstreamMissing(spec) | TrackingError::InvalidStart { start: spec, .. } => {
            Error::RevisionNotFound {
                spec: rgit_bstr::to_bytes(&spec).into_owned().into(),
            }
        }
        TrackingError::Transaction(e) => transaction_error(e),
        TrackingError::Other(e) => conflict(e),
        TrackingError::NotABranch(_) | TrackingError::AmbiguousRemotes { .. } => {
            refuse(e.to_string())
        }
        _ => refuse(format!("{e} ({start})")),
    }
}
