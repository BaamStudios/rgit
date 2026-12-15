// SPDX-License-Identifier: MIT
//! Worktrees (`git worktree list`, `add`, `remove`): the main worktree and
//! the linked ones registered in `$GIT_COMMON_DIR/worktrees/<id>`.

use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use bstr::{BString, ByteSlice};
use rgit_fs::path::JoinGit as _;
use rgit_hash::ObjectId;
use rgit_porcelain::messages::worktree as msg;
use rgit_porcelain::worktrees;
use rgit_refs::{RefStore, RefUpdate};

use crate::refs::{api_name_owned, backend_name};
use crate::{Error, OpenOptions, Repository, Result, StatusOptions, UntrackedFiles};

/// A worktree of the repository, as [`Repository::worktrees`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Worktree {
    /// The name below `worktrees/` of a linked worktree; `None` for the
    /// main worktree.
    pub id: Option<String>,
    /// The top of its work tree (the repository directory of a bare main
    /// repository).
    pub path: PathBuf,
    /// Its git directory.
    pub git_dir: PathBuf,
    /// The main worktree of a bare repository.
    pub is_bare: bool,
    /// The worktree of this handle.
    pub is_current: bool,
    /// The commit its `HEAD` leads to (`None`: unborn or unreadable).
    pub head: Option<ObjectId>,
    /// The full name of the branch its `HEAD` is on; `None` when
    /// detached.
    pub branch: Option<BString>,
    /// The reason it is locked (possibly empty), if it is
    /// (`git worktree lock`).
    pub locked: Option<String>,
    /// Why it can be pruned (its directory is gone, its `gitdir` file is
    /// broken), if it can.
    pub prunable: Option<String>,
}

impl Worktree {
    fn from_porcelain(w: worktrees::Worktree) -> Worktree {
        let locked = w.lock_reason();
        let prunable =
            w.id.as_ref()
                .and_then(|_| worktrees::prune_reason(&w.git_dir, None))
                .map(str::to_owned);
        Worktree {
            id: w.id,
            path: w.path,
            git_dir: w.git_dir,
            is_bare: w.bare,
            is_current: w.current,
            head: w.head,
            branch: w.head_ref.map(api_name_owned),
            locked,
            prunable,
        }
    }

    /// Whether this is the main worktree.
    #[must_use]
    pub fn is_main(&self) -> bool {
        self.id.is_none()
    }
}

/// What [`Repository::add_worktree`] checks out in the new worktree.
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct WorktreeAddOptions {
    commit: Option<BString>,
    branch: Option<BString>,
    new_branch: Option<BString>,
    force: bool,
    lock: Option<String>,
    cancel: Option<crate::Cancel>,
    relative_paths: Option<bool>,
    run_hooks: bool,
}

impl WorktreeAddOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::WorktreeAddOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    pub fn cancel(mut self, cancel: crate::Cancel) -> WorktreeAddOptions {
        self.cancel = Some(cancel);
        self
    }

    /// `HEAD` of the new worktree detached at the commit of `HEAD`
    /// (`git worktree add --detach <path>`), unless [`Self::branch`] or
    /// [`Self::new_branch`] say otherwise.
    pub fn new() -> WorktreeAddOptions {
        WorktreeAddOptions::default()
    }

    /// The commit to check out (any revision expression), or the start
    /// point of [`Self::new_branch`]; default `HEAD`.
    pub fn commit(mut self, rev: impl AsRef<[u8]>) -> WorktreeAddOptions {
        self.commit = Some(rev.as_ref().into());
        self
    }

    /// Check out the existing local branch `name` (short): `git worktree
    /// add <path> <branch>`. A branch another worktree has checked out is
    /// refused unless [`Self::force`].
    pub fn branch(mut self, name: impl AsRef<[u8]>) -> WorktreeAddOptions {
        self.branch = Some(name.as_ref().into());
        self
    }

    /// Create branch `name` (short) at the commit and check it out:
    /// `git worktree add -b <name> <path> [<commit>]`.
    pub fn new_branch(mut self, name: impl AsRef<[u8]>) -> WorktreeAddOptions {
        self.new_branch = Some(name.as_ref().into());
        self
    }

    /// Check out a branch that is in use elsewhere, and replace the
    /// registration of a missing worktree at the same path (`-f`).
    pub fn force(mut self, force: bool) -> WorktreeAddOptions {
        self.force = force;
        self
    }

    /// Lock the new worktree with this reason (`--lock --reason`).
    pub fn lock(mut self, reason: impl Into<String>) -> WorktreeAddOptions {
        self.lock = Some(reason.into());
        self
    }

    /// Link the worktree and the repository with relative paths
    /// (`--relative-paths`, `--no-relative-paths`); default
    /// `worktree.useRelativePaths`. Relative links turn on
    /// `extensions.relativeWorktrees` (and repository format version 1),
    /// as git does.
    ///
    /// ```
    /// let options = rgit::WorktreeAddOptions::new().relative_paths(true);
    /// # let _ = options;
    /// ```
    pub fn relative_paths(mut self, yes: bool) -> WorktreeAddOptions {
        self.relative_paths = Some(yes);
        self
    }

    /// Run the hooks `git worktree add` runs: `reference-transaction`
    /// for the update of the new `HEAD` (and of a new branch) and
    /// `post-checkout` (`<null> <commit> 1`) in the new worktree after
    /// the checkout (default: no hooks). What they write goes to
    /// [`Repository::take_diagnostics`] of the repository; a failing
    /// `post-checkout` is a warning there, the worktree stays.
    ///
    /// ```
    /// let options = rgit::WorktreeAddOptions::new().new_branch("topic").run_hooks(true);
    /// # let _ = options;
    /// ```
    pub fn run_hooks(mut self, yes: bool) -> WorktreeAddOptions {
        self.run_hooks = yes;
        self
    }
}

/// Writes a file of the administrative directory. As in git it is not
/// adjusted to `core.sharedRepository` (only the directories are).
fn write_file(path: &Path, data: &[u8]) -> Result<()> {
    std::fs::write(path, data).map_err(|e| Error::io(path, e))
}

fn refuse(message: String) -> Error {
    Error::Conflict {
        message,
        paths: Vec::new(),
        diagnostics: Vec::new(),
    }
}

impl Repository {
    /// All worktrees: the main one first, then the linked ones sorted by
    /// path (`git worktree list`). A list by nature, and short.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for wt in repo.worktrees()? {
    ///     println!("{} {:?} {:?}", wt.path.display(), wt.head, wt.branch);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// None today; the result type leaves room for reading errors.
    pub fn worktrees(&self) -> Result<Vec<Worktree>> {
        let bare = worktrees::main_is_bare(&self.setup, &self.config);
        Ok(worktrees::list(&self.setup, bare)
            .into_iter()
            .map(Worktree::from_porcelain)
            .collect())
    }

    /// The worktree `which` names: its path, or a unique suffix of its
    /// path components (`git-worktree(1)`, `<worktree>`).
    fn find_worktree(&self, which: &Path) -> Result<Worktree> {
        let all = self.worktrees()?;
        let not_found = || refuse(msg::not_a_working_tree(&which.display().to_string()));
        if which.is_absolute() {
            let real = worktrees::real(which);
            return all
                .into_iter()
                .find(|w| worktrees::real(&w.path) == real)
                .ok_or_else(not_found);
        }
        if which
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            return Err(not_found());
        }
        let mut found = all.into_iter().filter(|w| w.path.ends_with(which));
        let first = found.next().ok_or_else(not_found)?;
        if found.next().is_some() {
            return Err(not_found());
        }
        Ok(first)
    }

    /// Adds a linked worktree at `path` and checks out what `options`
    /// say, like `git worktree add`. A relative `path` counts from the top
    /// of the work tree (of the repository directory when it is bare),
    /// not from the current directory of the process.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::WorktreeAddOptions;
    ///
    /// let repo = rgit::Repository::open("/src/project")?;
    /// let wt = repo.add_worktree(
    ///     "/src/project-hotfix",
    ///     WorktreeAddOptions::new().new_branch("hotfix").commit("v1.0"),
    /// )?;
    /// println!("{} on {:?}", wt.path.display(), wt.branch);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Conflict`] if the path exists and is not an empty
    /// directory, belongs to a missing registered worktree (without
    /// [`WorktreeAddOptions::force`]), or the branch is checked out
    /// elsewhere or exists already (`new_branch`);
    /// [`Error::ReferenceNotFound`] for a branch that does not exist;
    /// [`Error::Conflict`] when a `reference-transaction` hook refuses
    /// (with [`WorktreeAddOptions::run_hooks`]); [`Error::Io`]. A failed
    /// add leaves nothing behind.
    ///
    /// Reftable repositories, per-worktree configuration
    /// (`extensions.worktreeConfig`: the new worktree starts with the
    /// main worktree's `config.worktree`) and sparse checkouts (it starts
    /// with the current patterns and checks out only what they select)
    /// work as with `git worktree add`.
    pub fn add_worktree(
        &self,
        path: impl AsRef<Path>,
        options: WorktreeAddOptions,
    ) -> Result<Worktree> {
        crate::cancel::check(options.cancel.as_ref())?;
        // The library has no current directory: a relative path counts
        // from the top of the work tree (the repository of a bare one).
        let base = self.work_dir().unwrap_or(self.common_dir());
        let path = rgit_repo::path::normalize(&base.join(path.as_ref()));
        let shown = path.display().to_string();
        let start = options
            .commit
            .as_ref()
            .map_or(&b"HEAD"[..], |c| c.as_slice());
        let commit = self.resolve_commit(start)?;
        let all = worktrees::list(
            &self.setup,
            worktrees::main_is_bare(&self.setup, &self.config),
        );

        // The branch to check out.
        let branch = match (&options.branch, &options.new_branch) {
            (Some(name), _) => {
                let full = format!("refs/heads/{}", backend_name(name));
                let shown = &*name.to_str_lossy();
                if self.refs.resolve_oid(&full).ok().flatten().is_none() {
                    return Err(Error::ReferenceNotFound {
                        name: name.clone(),
                        message: msg::invalid_reference(shown),
                    });
                }
                if !options.force {
                    if let Some(w) = worktrees::checked_out(&all, &full, true) {
                        return Err(refuse(msg::already_used_by(
                            shown,
                            &w.path.display().to_string(),
                        )));
                    }
                }
                Some(full)
            }
            (None, Some(name)) => {
                self.create_branch_with(
                    name,
                    Some(start),
                    crate::BranchOptions::new().run_hooks(options.run_hooks),
                )?;
                Some(format!("refs/heads/{}", backend_name(name)))
            }
            (None, None) => None,
        };

        // The path must be free.
        if let Ok(meta) = std::fs::symlink_metadata(&path) {
            let empty_dir =
                meta.is_dir() && std::fs::read_dir(&path).is_ok_and(|mut d| d.next().is_none());
            if !empty_dir {
                return Err(refuse(msg::already_exists(&shown)));
            }
        }
        let real = worktrees::real(&path);
        if let Some(w) = all
            .iter()
            .find(|w| !w.is_main() && worktrees::real(&w.path) == real)
        {
            if w.lock_reason().is_some() {
                return Err(refuse(msg::missing_locked(&shown, "add")));
            }
            if !options.force {
                return Err(refuse(msg::missing_registered(&shown, "add")));
            }
            let _ = std::fs::remove_dir_all(&w.git_dir);
        }

        // Register it.
        let common = self.setup.absolute_common_dir();
        let id = worktrees::new_id(&common, &path);
        let admin = common.join_git("worktrees").join_git(&id);
        let shared = self.repo.shared();
        // As git does, the root of the new work tree gets the shared
        // permissions (what is made below it does not).
        rgit_fs::create_dir_all_shared(&path, shared).map_err(|e| Error::io(&path, e))?;
        let made = (|| -> Result<Worktree> {
            // As in git, only `worktrees` and `refs` are adjusted; the
            // directory in between keeps what the umask gives.
            if let Some(parent) = admin.parent() {
                rgit_fs::create_dir_all_shared(parent, shared).map_err(|e| Error::io(&admin, e))?;
            }
            std::fs::create_dir_all(&admin).map_err(|e| Error::io(&admin, e))?;
            rgit_fs::create_dir_all_shared(&admin.join_git("refs"), shared)
                .map_err(|e| Error::io(&admin, e))?;
            write_file(&admin.join_git("locked"), msg::INITIALIZING.as_bytes())?;
            let relative = worktrees::use_relative(&self.config, options.relative_paths);
            worktrees::write_links(&admin, &path, relative).map_err(|(p, e)| Error::io(p, e))?;
            write_file(&admin.join_git("commondir"), b"../..\n")?;
            let null = ObjectId::null(self.object_format());
            if self.setup.format.ref_storage == rgit_repo::RefStorage::Reftable {
                // The worktree gets a stack of its own for its
                // per-worktree references; `HEAD` lives there.
                rgit_refs::reftable::backend::create(&admin, self.object_format(), shared)
                    .map_err(|e| Error::io(&admin, e))?;
            } else {
                write_file(
                    &admin.join_git("HEAD"),
                    format!("{}\n", null.to_hex()).as_bytes(),
                )?;
            }
            if relative {
                worktrees::enable_relative_extension(&common, &self.config, shared).map_err(
                    |e| Error::Config {
                        message: e.to_string(),
                    },
                )?;
            }
            worktrees::copy_worktree_config(
                self.setup.format.worktree_config,
                &common,
                &admin,
                shared,
            )
            .map_err(|(p, e)| Error::io(p, e))?;
            let sparse = self.config.bool("core.sparsecheckout").ok().flatten() == Some(true);
            worktrees::copy_sparse_checkout(
                sparse,
                &rgit_porcelain::sparse::file_path(&self.setup.absolute_git_dir()),
                &admin,
            )
            .map_err(|(p, e)| Error::io(p, e))?;

            // Check out in the new worktree.
            let mut open = OpenOptions::new();
            open.env = Arc::clone(&self.env);
            let wt = open.open(&path)?;
            let store = wt.ref_store()?;
            let head = match &branch {
                Some(full) => RefUpdate::symref_update("HEAD", full.as_str(), None),
                None => RefUpdate::update("HEAD", commit, None),
            };
            let hooks = wt.ref_hooks(options.run_hooks)?;
            wt.run_updates_with(&store, vec![head.no_deref(true)], &["HEAD"], hooks.as_ref())?;
            let tree = wt.tree_of_commit(&commit)?;
            let empty = ObjectId::empty_tree(self.object_format());
            wt.move_index(&path, empty, (tree, commit, branch.clone()), false)?;
            // git checks out with `reset --hard`: `ORIG_HEAD`, a reflog
            // entry for `HEAD`, and `AUTO_MERGE` goes (twice, as git
            // does, for the hooks).
            let hard = [
                RefUpdate::update("ORIG_HEAD", commit, None)
                    .no_deref(true)
                    .message("updating ORIG_HEAD".to_owned()),
                RefUpdate::update("HEAD", commit, Some(commit))
                    .message("reset: moving to HEAD".to_owned()),
                RefUpdate::delete("AUTO_MERGE", self.object_format(), None).no_deref(true),
                RefUpdate::delete("AUTO_MERGE", self.object_format(), None).no_deref(true),
            ];
            for update in hard {
                wt.run_updates_with(&store, vec![update], &[], hooks.as_ref())?;
            }
            if let Some(hooks) = &hooks {
                hooks.run_after("post-checkout", &[&null.to_hex(), &commit.to_hex(), "1"]);
            }
            drop(hooks);
            self.push_diagnostics(wt.take_diagnostics());
            match &options.lock {
                Some(reason) => {
                    write_file(&admin.join_git("locked"), format!("{reason}\n").as_bytes())?
                }
                None => {
                    let _ = std::fs::remove_file(admin.join_git("locked"));
                }
            }
            let listed = worktrees::list(&wt.setup, false)
                .into_iter()
                .find(|w| w.id.as_deref() == Some(id.as_str()));
            listed
                .map(Worktree::from_porcelain)
                .ok_or_else(|| Error::corrupt_message(msg::not_a_working_tree(&shown)))
        })();
        if made.is_err() {
            // Leave nothing half-made behind.
            let _ = std::fs::remove_dir_all(&admin);
            let _ = std::fs::remove_file(path.join_git(".git"));
            let _ = std::fs::remove_dir_all(&path);
            worktrees::prune_worktrees_dir(&common);
        }
        made
    }

    /// Removes the linked worktree `which` (its path, or a unique suffix
    /// of it) with its work tree, like `git worktree remove`. Without
    /// `force` a worktree with local changes or untracked files, a locked
    /// one and one with submodules are refused.
    ///
    /// # Errors
    /// [`Error::Conflict`] when `which` names no worktree or the main one,
    /// or the worktree is locked, dirty or has submodules (without
    /// `force`); [`Error::Io`] when its files cannot be deleted.
    pub fn remove_worktree(&self, which: impl AsRef<Path>, force: bool) -> Result<()> {
        let which = which.as_ref();
        let shown = which.display().to_string();
        let w = self.find_worktree(which)?;
        if w.is_main() {
            return Err(refuse(msg::is_main(&shown)));
        }
        if let Some(reason) = &w.locked {
            if !force {
                return Err(refuse(msg::cannot_locked("remove", reason)));
            }
        }
        if !force && w.git_dir.join_git("modules").exists() {
            return Err(refuse(msg::CONTAINS_SUBMODULES.to_owned()));
        }
        if !force && w.path.join_git(".git").exists() {
            let mut open = OpenOptions::new();
            open.env = Arc::clone(&self.env);
            let clean = open
                .open(&w.path)?
                .status(StatusOptions::new().untracked_files(UntrackedFiles::Normal))?
                .is_clean();
            if !clean {
                return Err(refuse(msg::dirty(&shown)));
            }
        }
        if w.path.exists() {
            std::fs::remove_dir_all(&w.path).map_err(|e| Error::io(&w.path, e))?;
        }
        std::fs::remove_dir_all(&w.git_dir).map_err(|e| Error::io(&w.git_dir, e))?;
        worktrees::prune_worktrees_dir(&self.setup.absolute_common_dir());
        Ok(())
    }
}
