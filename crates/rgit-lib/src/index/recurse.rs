// SPDX-License-Identifier: MIT
//! `--recurse-submodules` for `reset --hard` and `restore`: active
//! submodules are checked out at the commit the superproject records,
//! in-process (the command line runs `read-tree` in each submodule). A
//! submodule that goes away has its git directory absorbed into
//! `.git/modules/<name>` first (`rgit_porcelain::submodule_dirs`, shared
//! with the command line); one that appears is connected to it again.

use std::cell::RefCell;
use std::path::{Path, PathBuf};

use rgit_hash::ObjectId;
use rgit_porcelain::submodule::Gitmodules;

use crate::error::Diagnostic;
use crate::{OpenOptions, Repository, Result};

/// The submodule hooks of one `reset --hard` or `restore` in a work tree.
pub(crate) struct Recurse<'a> {
    repo: &'a Repository,
    top: PathBuf,
    gitmodules: Gitmodules,
    /// Errors met while updating (the hooks return text only).
    pub(crate) said: RefCell<Vec<Diagnostic>>,
}

impl std::fmt::Debug for Recurse<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Recurse")
            .field("top", &self.top)
            .finish_non_exhaustive()
    }
}

/// Whether `submodule.recurse` asks for the recursion.
pub(crate) fn configured(repo: &Repository) -> bool {
    repo.config
        .bool("submodule.recurse")
        .ok()
        .flatten()
        .unwrap_or(false)
}

impl<'a> Recurse<'a> {
    pub(crate) fn new(repo: &'a Repository) -> Result<Recurse<'a>> {
        let top = repo.require_work_dir()?.to_path_buf();
        let gitmodules = repo.gitmodules(&top);
        Ok(Recurse {
            repo,
            top,
            gitmodules,
            said: RefCell::new(Vec::new()),
        })
    }

    fn name(&self, path: &[u8]) -> String {
        let path = String::from_utf8_lossy(path);
        self.gitmodules
            .name_for_path(&path)
            .unwrap_or_else(|| path.into_owned())
    }

    fn dir(&self, path: &[u8]) -> PathBuf {
        super::os_path(&self.top, path)
    }

    /// The submodule at `dir` opened like the superproject (with its
    /// environment).
    fn open(&self, dir: &Path) -> Result<Repository> {
        let mut open = OpenOptions::new();
        open.env = std::sync::Arc::clone(&self.repo.env);
        open.open(dir)
    }

    /// git does not work in a submodule whose path is, or leads through,
    /// a symbolic link.
    fn symlinked(&self, path: &[u8]) -> Option<String> {
        let parts: Vec<&[u8]> = path.split(|&b| b == b'/').collect();
        for i in 1..=parts.len() {
            let leading = parts[..i].join(&b'/');
            if std::fs::symlink_metadata(self.dir(&leading))
                .is_ok_and(|m| m.file_type().is_symlink())
            {
                let shown = String::from_utf8_lossy(path);
                return Some(if i == parts.len() {
                    crate::messages::submodule_path_is_symlink(&shown)
                } else {
                    crate::messages::submodule_dir_is_symlink(
                        &String::from_utf8_lossy(&leading),
                        &shown,
                    )
                });
            }
        }
        None
    }

    fn failed(path: &[u8]) -> String {
        rgit_unpack::messages::submodule_new_head(&String::from_utf8_lossy(path))
    }

    /// Resets the submodule at `path` to `new` (`None`: removes its
    /// work tree, keeping the git directory).
    fn move_to(&self, path: &[u8], new: Option<&ObjectId>) -> std::result::Result<(), String> {
        if let Some(text) = self.symlinked(path) {
            return Err(text);
        }
        let dir = self.dir(path);
        let fail = |e: crate::Error| {
            self.said.borrow_mut().push(Diagnostic {
                level: crate::Level::Error,
                text: e.to_string(),
            });
            Self::failed(path)
        };
        let populated = rgit_submodule::gitdir::is_populated(&dir);
        let name = self.name(path);
        match new {
            None => {
                if !populated {
                    return Ok(());
                }
                self.absorb(&dir, path, &name)?;
                let sub = self.open(&dir).map_err(fail)?;
                sub.reset_hard(None, true).map_err(fail)?;
                if rgit_submodule::gitdir::is_absorbed(&dir) {
                    if let Some(git_dir) = rgit_submodule::gitdir::git_dir_of(&dir) {
                        let _ = std::fs::remove_file(dir.join(".git"));
                        let _ = rgit_porcelain::submodule::set_in_file(
                            &git_dir.join("config"),
                            self.repo.repo.shared(),
                            "core.worktree",
                            None,
                        );
                    }
                }
                Ok(())
            }
            Some(id) => {
                let is_file =
                    std::fs::symlink_metadata(dir.join(".git")).is_ok_and(|m| m.is_file());
                let modules =
                    rgit_porcelain::submodule_dirs::module_dir(&self.repo.repo, name.as_bytes());
                if populated && !is_file {
                    // An embedded git directory: used as it is.
                } else if modules.join("HEAD").is_file() {
                    std::fs::create_dir_all(&dir).map_err(|_| Self::failed(path))?;
                    rgit_porcelain::submodule::connect(&dir, &modules)
                        .map_err(|_| Self::failed(path))?;
                } else if !populated {
                    // Not initialized: the empty directory stays.
                    return Ok(());
                }
                let sub = self.open(&dir).map_err(fail)?;
                let head = sub.head().map_err(fail)?.id();
                sub.update_ref("HEAD", *id, head, "", None, true)
                    .map_err(fail)?;
                let tree = sub.parse_commit(id).map_err(fail)?.tree;
                sub.reset_hard(Some(tree), true).map_err(fail)
            }
        }
    }

    fn absorb(&self, dir: &Path, path: &[u8], name: &str) -> std::result::Result<(), String> {
        if !std::fs::symlink_metadata(dir.join(".git")).is_ok_and(|m| m.is_dir()) {
            return Ok(());
        }
        rgit_porcelain::submodule_dirs::absorb_git_dir(
            &self.repo.repo,
            dir,
            name.as_bytes(),
            Some(path),
            &mut |_| {},
        )
        .map_err(|e| e.to_string())
    }

    /// Whether the index of the submodule at `path` matches its `HEAD`.
    fn clean_index(&self, path: &[u8]) -> bool {
        let dir = self.dir(path);
        if !rgit_submodule::gitdir::is_populated(&dir) {
            return true;
        }
        let Ok(sub) = self.open(&dir) else {
            return false;
        };
        sub.status(crate::StatusOptions::new().untracked_files(crate::UntrackedFiles::No))
            .is_ok_and(|s| {
                s.entries.iter().all(|e| {
                    !matches!(e.state, crate::State::Tracked { index, .. } if index != crate::Change::Unmodified)
                })
            })
    }
}

impl rgit_unpack::Submodules for Recurse<'_> {
    fn active(&self, path: &[u8]) -> bool {
        rgit_submodule::is_active(&self.repo.config, self.name(path).as_bytes(), path)
    }

    fn index_clean(&self, path: &[u8]) -> bool {
        self.clean_index(path)
    }

    fn check(
        &self,
        path: &[u8],
        _old: Option<&ObjectId>,
        _new: Option<&ObjectId>,
        force: bool,
    ) -> bool {
        force || self.clean_index(path)
    }

    fn update(
        &self,
        path: &[u8],
        _old: Option<&ObjectId>,
        new: Option<&ObjectId>,
        _force: bool,
    ) -> std::result::Result<(), String> {
        self.move_to(path, new)
    }
}

impl rgit_porcelain::restore::Submodules for Recurse<'_> {
    fn active(&self, path: &[u8]) -> bool {
        rgit_unpack::Submodules::active(self, path)
    }

    fn refuse_symlinks(&self, _path: &[u8]) {
        // Checked by `update`, which reports instead of ending.
    }

    fn update(&self, path: &[u8], id: &ObjectId) -> std::result::Result<(), String> {
        self.move_to(path, Some(id))
    }
}

impl Repository {
    /// Whether `reset`/`restore` recurse: `given`, else
    /// `submodule.recurse`.
    pub(crate) fn recurse_submodules(&self, given: Option<bool>) -> bool {
        given.unwrap_or_else(|| configured(self))
    }

    /// Hands the errors the hooks met to the diagnostics.
    pub(crate) fn finish_recurse(&self, r: Recurse<'_>) {
        self.push_diagnostics(r.said.into_inner());
    }
}
