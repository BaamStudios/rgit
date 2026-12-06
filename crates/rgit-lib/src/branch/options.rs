// SPDX-License-Identifier: MIT
//! The options of [`Repository::delete_branch_with`],
//! [`Repository::rename_branch_with`] and [`Repository::delete_tag_with`]:
//! what `-D`/`-M` do, and whether the hooks run.
//!
//! [`Repository::delete_branch_with`]: crate::Repository::delete_branch_with
//! [`Repository::rename_branch_with`]: crate::Repository::rename_branch_with
//! [`Repository::delete_tag_with`]: crate::Repository::delete_tag_with

/// How [`Repository::delete_branch_with`](crate::Repository::delete_branch_with)
/// deletes a branch.
///
/// ```
/// // `git branch -D topic`, with the `reference-transaction` hook.
/// let options = rgit::DeleteBranchOptions::new().force(true).run_hooks(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct DeleteBranchOptions {
    pub(crate) force: bool,
    pub(crate) run_hooks: bool,
    pub(crate) cancel: Option<crate::Cancel>,
}

impl DeleteBranchOptions {
    /// `git branch -d`: only a merged branch, no hooks.
    pub fn new() -> DeleteBranchOptions {
        DeleteBranchOptions::default()
    }

    /// Delete it also when it is not merged (`-D`).
    pub fn force(mut self, yes: bool) -> DeleteBranchOptions {
        self.force = yes;
        self
    }

    /// Run the `reference-transaction` hook as `git branch -d` does
    /// (default: no hooks). What it writes goes to
    /// [`Repository::take_diagnostics`](crate::Repository::take_diagnostics);
    /// a hook that refuses in the `prepared` state stops the deletion.
    pub fn run_hooks(mut self, yes: bool) -> DeleteBranchOptions {
        self.run_hooks = yes;
        self
    }

    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled; it is checked before anything changes.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::DeleteBranchOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// # let _ = options;
    /// ```
    pub fn cancel(mut self, cancel: crate::Cancel) -> DeleteBranchOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// How [`Repository::rename_branch_with`](crate::Repository::rename_branch_with)
/// renames a branch.
///
/// ```
/// // `git branch -M master main`, with the hooks.
/// let options = rgit::RenameBranchOptions::new().force(true).run_hooks(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct RenameBranchOptions {
    pub(crate) force: bool,
    pub(crate) run_hooks: bool,
    pub(crate) cancel: Option<crate::Cancel>,
}

impl RenameBranchOptions {
    /// `git branch -m`: an existing new name is refused, no hooks.
    pub fn new() -> RenameBranchOptions {
        RenameBranchOptions::default()
    }

    /// Replace an existing branch of the new name (`-M`), unless a
    /// worktree has it checked out.
    pub fn force(mut self, yes: bool) -> RenameBranchOptions {
        self.force = yes;
        self
    }

    /// Run the `reference-transaction` hook for each update of the
    /// rename, as `git branch -m` does (default: no hooks). What it
    /// writes goes to
    /// [`Repository::take_diagnostics`](crate::Repository::take_diagnostics).
    pub fn run_hooks(mut self, yes: bool) -> RenameBranchOptions {
        self.run_hooks = yes;
        self
    }

    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled; it is checked before anything changes.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::RenameBranchOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// # let _ = options;
    /// ```
    pub fn cancel(mut self, cancel: crate::Cancel) -> RenameBranchOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// How [`Repository::delete_tag_with`](crate::Repository::delete_tag_with)
/// deletes a tag.
///
/// ```
/// let options = rgit::DeleteTagOptions::new().run_hooks(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct DeleteTagOptions {
    pub(crate) run_hooks: bool,
    pub(crate) cancel: Option<crate::Cancel>,
}

impl DeleteTagOptions {
    /// `git tag -d` without hooks.
    pub fn new() -> DeleteTagOptions {
        DeleteTagOptions::default()
    }

    /// Run the `reference-transaction` hook as `git tag -d` does
    /// (default: no hooks). What it writes goes to
    /// [`Repository::take_diagnostics`](crate::Repository::take_diagnostics).
    pub fn run_hooks(mut self, yes: bool) -> DeleteTagOptions {
        self.run_hooks = yes;
        self
    }

    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled; it is checked before anything changes.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::DeleteTagOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// # let _ = options;
    /// ```
    pub fn cancel(mut self, cancel: crate::Cancel) -> DeleteTagOptions {
        self.cancel = Some(cancel);
        self
    }
}
