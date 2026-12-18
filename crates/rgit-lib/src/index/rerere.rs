// SPDX-License-Identifier: MIT
//! rerere for the operations of the library (git-rerere(1)): the pass
//! `git commit` runs before it commits and `git stash` after a
//! conflicted application. The bookkeeping (`rr-cache`, `MERGE_RR`, the
//! conflict texts) is `rgit_porcelain::rerere`, shared with the command
//! line; this is the [`rgit_rerere::Host`] on the index and work tree of
//! a [`Repository`].

use std::path::PathBuf;
use std::rc::Rc;

use rgit_index::{Index, Stage};
use rgit_porcelain::rerere::Rerere;
use rgit_rerere::{Conflicted, Host};

use super::os_path;
use crate::error::{Diagnostic, Level};
use crate::{Error, Repository, Result};

struct LibHost<'a> {
    repo: &'a Repository,
    top: PathBuf,
    index: Index,
    drivers: Option<Rc<dyn rgit_merge::PathMerge>>,
    said: Vec<Diagnostic>,
}

impl LibHost<'_> {
    fn stage_paths(&mut self, paths: &[Vec<u8>]) -> Result<()> {
        let (index, lock, mtime) = self.repo.read_index_locked()?;
        let index = Rc::new(index);
        let work = self.repo.work(Rc::clone(&index), mtime)?;
        let mut notes = Vec::new();
        let mut entries = Vec::new();
        for p in paths {
            let old: Vec<_> = index.entries_for_path(p).to_vec();
            let base = old
                .iter()
                .find(|e| e.stage() == Stage::OURS)
                .or(old.first())
                .map(|e| e.mode);
            if let Some(mut entry) = self.repo.worktree_entry(&work, p, base, true, &mut notes)? {
                entry.flags = Default::default();
                let mut stages: [Option<(u32, rgit_hash::ObjectId)>; 3] = [None, None, None];
                for e in &old {
                    let s = usize::from(e.stage().get());
                    if (1..=3).contains(&s) {
                        stages[s - 1] = Some((e.mode.0, e.id));
                    }
                }
                entries.push((entry, stages));
            }
        }
        work.filter.finish(self.repo)?;
        drop(work);
        self.said.extend(notes);
        let mut index = Rc::try_unwrap(index).unwrap_or_else(|rc| (*rc).clone());
        for (entry, stages) in entries {
            let path = entry.path().to_vec();
            index.remove_path(&path);
            if stages.iter().any(Option::is_some) {
                index.record_resolve_undo(&path, stages);
            }
            super::add_entry(&mut index, entry, self.repo.index_path_options())?;
        }
        self.repo.write_locked_index(&mut index, mtime, lock)?;
        self.index = index;
        Ok(())
    }
}

impl Host for LibHost<'_> {
    fn conflicts(&mut self) -> Vec<Conflicted> {
        rgit_porcelain::rerere::conflicts(&self.index)
    }

    fn read(&mut self, path: &[u8]) -> std::io::Result<Vec<u8>> {
        std::fs::read(os_path(&self.top, path))
    }

    fn write(&mut self, path: &[u8], data: &[u8]) -> std::io::Result<()> {
        std::fs::write(os_path(&self.top, path), data)
    }

    fn marker_size(&mut self, path: &[u8]) -> usize {
        if self.drivers.is_none() {
            let empty = self.repo.object_format().empty_tree();
            self.drivers = self.repo.merge_drivers(false, &empty).ok();
        }
        self.drivers
            .as_ref()
            .and_then(|d| d.driver(path, false).1)
            .unwrap_or(rgit_diff::merge::DEFAULT_MARKER_SIZE)
    }

    fn stage(&mut self, paths: &[Vec<u8>]) -> std::result::Result<(), String> {
        self.stage_paths(paths).map_err(|e| e.to_string())
    }

    fn report(&mut self, line: &str) {
        self.said.push(Diagnostic {
            level: Level::Info,
            text: line.to_owned(),
        });
    }
}

impl Repository {
    /// One rerere pass (`git rerere` as the merge commands run it): does
    /// nothing unless rerere is on (`rerere.enabled`, or an `rr-cache`
    /// directory). What git prints (`Recorded preimage for '<path>'`,
    /// `Resolved '<path>' using previous resolution.`) goes to the
    /// diagnostics.
    pub(crate) fn rerere_auto(&self) -> Result<()> {
        self.rerere_auto_with(None)
    }

    /// [`Repository::rerere_auto`] with `--[no-]rerere-autoupdate`
    /// (`None`: `rerere.autoUpdate`).
    pub(crate) fn rerere_auto_with(&self, autoupdate: Option<bool>) -> Result<()> {
        let refused = |e: rgit_porcelain::Error| Error::Refused {
            message: e.to_string(),
            diagnostics: Vec::new(),
        };
        let Some(rr) = Rerere::open(&self.repo).map_err(refused)? else {
            return Ok(());
        };
        let lock = rr.lock().map_err(|e| Error::Locked {
            path: bstr::BString::from(e.lock_path().as_os_str().as_encoded_bytes()),
            message: e.to_string(),
        })?;
        let mut host = LibHost {
            repo: self,
            top: self.require_work_dir()?.to_path_buf(),
            index: self.read_index()?,
            drivers: None,
            said: Vec::new(),
        };
        let autoupdate =
            autoupdate.unwrap_or_else(|| rgit_porcelain::rerere::autoupdate(&self.config));
        let done = rr.update(lock, &mut host, self.object_format(), autoupdate);
        self.push_diagnostics(std::mem::take(&mut host.said));
        done.map_err(refused)
    }

    /// `git rerere clear` as `rebase --skip`, `--abort` and `am --skip`,
    /// `--abort` run it: forgets the conflicts recorded for the stopped
    /// step. Nothing when rerere is off.
    pub(crate) fn rerere_clear(&self) -> Result<()> {
        let refused = |e: rgit_porcelain::Error| Error::Refused {
            message: e.to_string(),
            diagnostics: Vec::new(),
        };
        let Some(rr) = Rerere::open(&self.repo).map_err(refused)? else {
            return Ok(());
        };
        let lock = rr.lock().map_err(|e| Error::Locked {
            path: bstr::BString::from(e.lock_path().as_os_str().as_encoded_bytes()),
            message: e.to_string(),
        })?;
        rr.clear(lock).map_err(refused)
    }
}
