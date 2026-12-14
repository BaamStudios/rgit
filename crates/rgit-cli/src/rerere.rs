// SPDX-License-Identifier: MIT
//! rerere in the repository (Documentation/git-rerere.adoc,
//! config/rerere.adoc, rerere-options.adoc): [`rgit_rerere`] on the index
//! and work tree, and the hooks the merge commands call.
//!
//! - [`auto`]: the pass after a conflicted merge (merge, cherry-pick,
//!   revert, rebase, am, stash) and before a commit;
//! - [`clear`]: `rerere clear`, run by `rebase` and `am` when they skip or
//!   abort.
//!
//! rerere is on with `rerere.enabled`, or while `rr-cache` exists in the
//! git directory and `rerere.enabled` is not set. `rr-cache` lives in the
//! common directory, `MERGE_RR` in the git directory of the work tree.

use std::path::{Path, PathBuf};

use rgit_fs::LockFile;
use rgit_index::{AddOptions, Index, Stage};
use rgit_merge::PathMerge;
use rgit_rerere::{Cache, Conflicted, Host, RrEntry};

use crate::commands::read_tree::lock_failed;
use crate::prelude::*;
use crate::repo::Mode;
use crate::repository::Repo;

pub(crate) fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        root.join(std::ffi::OsStr::from_bytes(rel))
    }
    #[cfg(not(unix))]
    {
        root.join(rgit_fs::path::path_from_bytes(rel))
    }
}

/// rerere set up for a repository ([`rgit_porcelain::rerere::Rerere`]
/// with the repository of the command).
pub(crate) struct Rerere {
    pub repo: Repo,
    pub cache: Cache,
    inner: rgit_porcelain::rerere::Rerere,
}

impl Rerere {
    /// Opens rerere in the current repository; `None` when it is off.
    /// Creates `rr-cache` when `rerere.enabled` is true.
    pub fn open(ctx: &Context) -> Result<Option<Rerere>, Die> {
        let repo = Repo::open(ctx, Mode::Required)?;
        Rerere::with_repo(repo)
    }

    pub fn with_repo(repo: Repo) -> Result<Option<Rerere>, Die> {
        let Some(inner) =
            rgit_porcelain::rerere::Rerere::open(&repo).map_err(crate::repo_objects::die)?
        else {
            return Ok(None);
        };
        Ok(Some(Rerere {
            repo,
            cache: inner.cache.clone(),
            inner,
        }))
    }

    /// Reads `MERGE_RR` (empty when missing).
    pub fn read_merge_rr(&self) -> Result<Vec<RrEntry>, Die> {
        self.inner.read_merge_rr().map_err(crate::repo_objects::die)
    }

    /// Locks `MERGE_RR` for an update.
    pub fn lock(&self) -> Result<LockFile, Die> {
        self.inner.lock().map_err(lock_failed)
    }

    /// Writes `MERGE_RR` through its lock.
    pub fn write_merge_rr(&self, lock: LockFile, rr: &[RrEntry]) -> Result<(), Die> {
        self.inner
            .write_merge_rr(lock, rr)
            .map_err(crate::repo_objects::die)
    }

    /// `rerere.autoUpdate`.
    pub fn autoupdate_config(&self) -> bool {
        rgit_porcelain::rerere::autoupdate(&self.repo.config)
    }

    pub fn host(&self, ctx: &Context) -> Result<RepoHost<'_>, Die> {
        RepoHost::new(ctx, &self.repo)
    }
}

/// The index and work tree for [`rgit_rerere`].
pub(crate) struct RepoHost<'r> {
    repo: &'r Repo,
    root: PathBuf,
    pub index: Index,
    attrs: std::rc::Rc<dyn PathMerge>,
}

impl<'r> RepoHost<'r> {
    pub fn new(ctx: &Context, repo: &'r Repo) -> Result<RepoHost<'r>, Die> {
        let root = repo.setup.cwd.join(repo.work_tree()?);
        // Conflicts are never inside sparse directories: no need for
        // their files.
        let (index, _) = repo.read_index_sparse()?;
        let attrs = crate::commands::merge::attrs::RepoPathMerge::open_sparse(ctx, repo)?;
        Ok(RepoHost {
            repo,
            root,
            index,
            attrs,
        })
    }

    /// The conflict of `path` as a merge of its stages left it, from the
    /// index or, for a resolved path, from the resolve-undo records.
    pub fn conflict_text(&mut self, path: &[u8]) -> Option<Vec<u8>> {
        let marker_size = self.marker_size(path);
        let repo = self.repo;
        rgit_porcelain::rerere::conflict_text(
            &self.index,
            &mut |id| match repo.read_object(id)? {
                rgit_object::Object::Blob(b) => Some(b.data.to_vec()),
                _ => None,
            },
            &repo.config,
            path,
            marker_size,
        )
    }
}

impl Host for RepoHost<'_> {
    fn conflicts(&mut self) -> Vec<Conflicted> {
        rgit_porcelain::rerere::conflicts(&self.index)
    }

    fn read(&mut self, path: &[u8]) -> std::io::Result<Vec<u8>> {
        std::fs::read(os_path(&self.root, path))
    }

    fn write(&mut self, path: &[u8], data: &[u8]) -> std::io::Result<()> {
        std::fs::write(os_path(&self.root, path), data)
    }

    fn marker_size(&mut self, path: &[u8]) -> usize {
        self.attrs
            .driver(path, false)
            .1
            .unwrap_or(rgit_diff::merge::DEFAULT_MARKER_SIZE)
    }

    fn stage(&mut self, paths: &[Vec<u8>]) -> Result<(), String> {
        let (mut index, mtime) = self.repo.read_index().map_err(die_text)?;
        let checker = self.repo.checker(mtime).map_err(die_text)?;
        for p in paths {
            let old: Vec<_> = index.entries_for_path(p).to_vec();
            let base = old
                .iter()
                .find(|e| e.stage() == Stage::OURS)
                .or(old.first());
            let entry = crate::commands::add::entry_for(
                self.repo, &checker, &self.root, p, base, false, true,
            )
            .map_err(|e| match e {
                crate::commands::add::EntryError::Read(s) => s,
                crate::commands::add::EntryError::Fatal(d) => die_text(d),
            })?;
            let Some(mut entry) = entry else {
                continue;
            };
            entry.flags = Default::default();
            let mut stages: [Option<(u32, rgit_hash::ObjectId)>; 3] = [None, None, None];
            for e in &old {
                let s = usize::from(e.stage().get());
                if (1..=3).contains(&s) {
                    stages[s - 1] = Some((e.mode.0, e.id));
                }
            }
            index.remove_path(p);
            if stages.iter().any(Option::is_some) {
                index.record_resolve_undo(p, stages);
            }
            index
                .add(
                    entry,
                    AddOptions {
                        paths: crate::index_config::path_options(),
                        ok_to_replace: true,
                        ..Default::default()
                    },
                )
                .map_err(|e| e.to_string())?;
        }
        let path = self.repo.setup.cwd.join(self.repo.index_path());
        let opts =
            crate::index_config::write_options(&self.repo.config, &index).map_err(die_text)?;
        crate::sparse_index::write_file(&index, &path, &self.repo.index_lock_options(), &opts)
            .map_err(|e| e.to_string())?;
        self.index = index;
        Ok(())
    }

    fn report(&mut self, line: &str) {
        eprintln!("{line}");
    }
}

fn die_text(d: Die) -> String {
    match d {
        Die::Fatal(s) | Die::Error(s, _) => s,
        _ => String::new(),
    }
}

/// The rerere pass after a conflicted merge or before a commit:
/// `autoupdate` is `--[no-]rerere-autoupdate` (`None`: `rerere.autoUpdate`).
/// Does nothing when rerere is off.
pub(crate) fn auto(ctx: &Context, autoupdate: Option<bool>) -> Result<(), Die> {
    let Some(rr) = Rerere::open(ctx)? else {
        return Ok(());
    };
    rr.run(ctx, autoupdate)
}

impl Rerere {
    /// One pass of [`rgit_rerere::rerere`].
    pub fn run(&self, ctx: &Context, autoupdate: Option<bool>) -> Result<(), Die> {
        let lock = self.lock()?;
        let mut host = self.host(ctx)?;
        let autoupdate = autoupdate.unwrap_or_else(|| self.autoupdate_config());
        self.inner
            .update(lock, &mut host, self.repo.hash, autoupdate)
            .map_err(crate::repo_objects::die)
    }

    /// `rerere clear`.
    pub fn clear(&self) -> Result<(), Die> {
        let lock = self.lock()?;
        self.inner.clear(lock).map_err(crate::repo_objects::die)
    }
}

/// [`auto`] for a command that has `repo` open already: when rerere is
/// plainly off (`rerere.enabled` false, or unset without an `rr-cache`
/// directory), nothing is opened again.
pub(crate) fn auto_in(ctx: &Context, repo: &Repo, autoupdate: Option<bool>) -> Result<(), Die> {
    let off = match repo.config.bool("rerere.enabled") {
        Ok(Some(b)) => !b,
        Ok(None) => !repo
            .setup
            .cwd
            .join(&repo.setup.common_dir)
            .join("rr-cache")
            .is_dir(),
        // Reported by the full check.
        Err(_) => false,
    };
    if off {
        return Ok(());
    }
    auto(ctx, autoupdate)
}

/// `rerere clear` (rebase and am when they skip or abort).
pub(crate) fn clear(ctx: &Context) -> Result<(), Die> {
    match Rerere::open(ctx)? {
        Some(rr) => rr.clear(),
        None => Ok(()),
    }
}

/// The `--rerere-autoupdate` option value of a command line: `-1` unset,
/// else a boolean.
pub(crate) fn flag(v: i32) -> Option<bool> {
    match v {
        -1 => None,
        v => Some(v != 0),
    }
}
