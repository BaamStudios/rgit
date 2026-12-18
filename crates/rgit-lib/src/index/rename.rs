// SPDX-License-Identifier: MIT
//! `git mv` ([`Repository::rename`]).

use std::rc::Rc;
use std::sync::{Arc, Mutex};

use bstr::{BStr, BString};
use rgit_porcelain::mv::{self as pm, MoveError};
use rgit_progress::callback::Sink;

use super::reset::Collect;
use crate::error::Diagnostic;
use crate::{Error, Repository, Result};

/// The options of [`Repository::rename`].
///
/// ```
/// // `git mv -k -f`
/// let options = rgit::MoveOptions::new().force(true).skip_errors(true);
/// ```
#[derive(Debug, Clone, Default)]
pub struct MoveOptions {
    inner: pm::MoveOptions,
    cancel: Option<crate::Cancel>,
}

impl MoveOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::MoveOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cancel(mut self, cancel: crate::Cancel) -> MoveOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Move as `git mv` does: refuse to overwrite, stop at the first
    /// move that fails its check.
    #[must_use]
    pub fn new() -> MoveOptions {
        MoveOptions::default()
    }

    /// Overwrite an existing destination file (`git mv -f`).
    #[must_use]
    pub fn force(mut self, yes: bool) -> MoveOptions {
        self.inner.force = yes;
        self
    }

    /// Skip the sources whose move fails its check, and ignore a failed
    /// rename in the work tree (`git mv -k`).
    #[must_use]
    pub fn skip_errors(mut self, yes: bool) -> MoveOptions {
        self.inner.keep_going = yes;
        self
    }

    /// Check the moves and report them, change nothing (`git mv -n`).
    #[must_use]
    pub fn dry_run(mut self, yes: bool) -> MoveOptions {
        self.inner.dry_run = yes;
        self
    }

    /// Allow paths outside the sparse checkout (`git mv --sparse`).
    #[must_use]
    pub fn sparse(mut self, yes: bool) -> MoveOptions {
        self.inner.sparse = yes;
        self
    }
}

impl Repository {
    /// Move or rename a file, a symbolic link or a directory in the work
    /// tree and the index, as `git mv <src> <dst>` does: when `dst` is a
    /// directory (or a tracked directory that is gone from the work
    /// tree), `src` moves into it. Returns the moves made (with
    /// [`MoveOptions::dry_run`]: that would be made), `(source,
    /// destination)` per file, directories as a whole first, then the
    /// files below them.
    ///
    /// Paths count from the top of the work tree.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// repo.rename("README", "README.md", rgit::MoveOptions::new())?;
    /// repo.rename("src/old.rs", "src/new/", rgit::MoveOptions::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`]; [`Error::Refused`] for a move git
    /// refuses (`bad source`, `destination exists`, `not under version
    /// control`, ... with `, source=<src>, destination=<dst>`), a source
    /// or destination outside the sparse checkout, and a rename the file
    /// system refuses, and a submodule while `.gitmodules` has unstaged
    /// changes; [`Error::Locked`] when another writer holds the index.
    pub fn rename(
        &self,
        src: impl AsRef<[u8]>,
        dst: impl AsRef<[u8]>,
        options: MoveOptions,
    ) -> Result<Vec<(BString, BString)>> {
        crate::cancel::check(options.cancel.as_ref())?;
        let top = self.require_work_dir()?.to_path_buf();
        let (mut index, lock, mtime) = self.read_index_locked()?;
        let patterns = self.sparse_patterns();
        let cx = pm::Context {
            root: &top,
            patterns: patterns.as_ref(),
            ignore_case: self
                .config
                .bool("core.ignorecase")
                .ok()
                .flatten()
                .unwrap_or(false),
            options: options.inner,
            sparse_dirs: &[],
        };
        let refused = |e: MoveError| Error::Refused {
            message: e.message(),
            diagnostics: Vec::new(),
        };
        let src = pm::trim_slashes(src.as_ref()).to_vec();
        let mut plan =
            pm::plan(&cx, &index, vec![src], dst.as_ref(), &mut |_| {}).map_err(refused)?;
        if !plan.outside_sparse.is_empty() {
            if !options.inner.keep_going {
                let shown: Vec<String> = plan
                    .outside_sparse
                    .iter()
                    .map(|p| BStr::new(p).to_string())
                    .collect();
                return Err(Error::Refused {
                    message: format!(
                        "outside of the sparse-checkout definition: {}",
                        shown.join(", ")
                    ),
                    diagnostics: Vec::new(),
                });
            }
            plan.drop_refused();
        }
        plan.check_parents().map_err(refused)?;
        if plan.moves_gitlink(&index) {
            // Moving a submodule edits `.gitmodules`; unstaged changes
            // there would be staged with it.
            self.check_gitmodules_staged(&index, &top, mtime)?;
        }
        let moved: Vec<(BString, BString)> = plan
            .moves
            .iter()
            .map(|m| {
                (
                    BString::from(m.src.as_slice()),
                    BString::from(m.dst.as_slice()),
                )
            })
            .collect();
        let work = self.work(Rc::new(index.clone()), mtime)?;
        let collected = Arc::new(Mutex::new(Vec::new()));
        let sink = Sink::new(Arc::new(Collect(Arc::clone(&collected))));
        let done = pm::execute(
            &cx,
            &plan,
            &mut index,
            &work.checker,
            self.index_path_options(),
            &sink,
            &mut |_| {},
        )
        .map_err(refused)?;
        crate::cancel::check(options.cancel.as_ref())?;
        if options.inner.dry_run {
            return Ok(moved);
        }
        if !done.to_write.is_empty() {
            let smudge = super::reset::Smudge::new(&work.filter);
            let symlinks = crate::status::stat_options(self).symlinks;
            pm::write_entries(
                &top,
                &mut index,
                &self.odb,
                &done.to_write,
                &&smudge,
                symlinks,
                &sink,
            );
            self.push_diagnostics(smudge.notes.into_inner());
            if let Some(e) = smudge.failed.into_inner() {
                return Err(e);
            }
        }
        if !done.dirty.is_empty() {
            let shown: Vec<String> = done
                .dirty
                .iter()
                .map(|p| BStr::new(p).to_string())
                .collect();
            self.push_diagnostics([Diagnostic::warning(format!(
                "{}\n{}",
                rgit_porcelain::messages::mv::DIRTY_OUTSIDE_HEADER,
                shown.join("\n")
            ))]);
        }
        let mut notes = Vec::new();
        for (src, dst) in &done.moved_links {
            let changed = rgit_porcelain::submodule_dirs::moved(&top, src, dst, &mut |w| {
                notes.push(Diagnostic::warning(w));
            })
            .map_err(|e| Error::Refused {
                message: e.to_string(),
                diagnostics: Vec::new(),
            })?;
            if changed {
                let entry = rgit_porcelain::submodule_dirs::gitmodules_entry(&self.odb, &top)
                    .map_err(|e| Error::Refused {
                        message: e.to_string(),
                        diagnostics: Vec::new(),
                    })?;
                index.remove_path(b".gitmodules");
                super::add_entry(&mut index, entry, self.index_path_options())?;
                index.invalidate_path(b".gitmodules");
            }
        }
        self.push_diagnostics(notes);
        work.filter.finish(self)?;
        drop(work);
        self.write_locked_index(&mut index, mtime, lock)?;
        let said = std::mem::take(&mut *collected.lock().unwrap_or_else(|e| e.into_inner()));
        self.push_diagnostics(said);
        Ok(moved)
    }
}
