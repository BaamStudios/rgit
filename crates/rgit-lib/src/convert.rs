// SPDX-License-Identifier: MIT
//! The blob form of work tree files for comparisons (gitattributes(5),
//! "Checking-out and checking-in"): filter drivers, line endings, `ident`
//! and `working-tree-encoding` through `rgit_porcelain::worktree_content`.

use std::cell::RefCell;
use std::rc::Rc;
use std::sync::Arc;

use rgit_attr::Order;
use rgit_hash::ObjectId;
use rgit_index::Index;
use rgit_odb::ObjectDatabase;
use rgit_porcelain::worktree_content::Converter;
use rgit_worktree::stat::ContentFilter;

use crate::worktree_content::{conversion_error, diagnostic};
use crate::{Error, Repository, Result};

/// Converts work tree content to its blob form for one comparison of the
/// work tree with `index`: `.gitattributes` from the work tree, else from
/// the index; quietly, as git compares. Made with [`Filter::checkout`] it
/// converts blobs to their work tree form for a checkout instead.
pub(crate) struct Filter(
    Converter<Arc<ObjectDatabase>, Rc<Index>>,
    /// The first checkout conversion that failed (a `required` filter
    /// driver), with its path: [`rgit_unpack::Filter`] cannot return
    /// errors.
    RefCell<Option<(Vec<u8>, rgit_porcelain::Error)>>,
);

impl Filter {
    pub(crate) fn new(repo: &Repository, index: Rc<Index>) -> Result<Filter> {
        Filter::with_order(repo, index, Order::WorkTreeFirst)
    }

    /// [`Filter::new`] with `.gitattributes` read in `order` (a checkout
    /// takes them from the new index first).
    pub(crate) fn with_order(repo: &Repository, index: Rc<Index>, order: Order) -> Result<Filter> {
        Converter::new(
            &repo.config,
            &repo.attribute_options(),
            repo.work_dir().map(std::path::Path::to_path_buf),
            repo.git_dir(),
            Arc::clone(&repo.odb),
            Some(index),
            order,
        )
        .map(|c| c.child_env(repo.repo.child_env.clone()))
        .map(|c| Filter(c, RefCell::new(None)))
        .map_err(Error::config)
    }

    /// For checking out the entries of `index`, the index a checkout
    /// moves to: `.gitattributes` from it first, else from the work tree.
    /// `process` filters learn the branch `refname` (`refs/heads/...`)
    /// and the commit `treeish` the files come from.
    pub(crate) fn checkout(
        repo: &Repository,
        index: &Index,
        refname: Option<String>,
        treeish: Option<&ObjectId>,
    ) -> Result<Filter> {
        let converter = Converter::new(
            &repo.config,
            &repo.attribute_options(),
            repo.work_dir().map(std::path::Path::to_path_buf),
            repo.git_dir(),
            Arc::clone(&repo.odb),
            Some(Rc::new(index.clone())),
            Order::IndexFirst,
        )
        .map_err(Error::config)?
        .child_env(repo.repo.child_env.clone());
        converter.set_checkout_meta(refname, treeish);
        Ok(Filter(converter, RefCell::new(None)))
    }

    /// Ends the `process` filters of the comparison and hands their
    /// messages to `repo`.
    ///
    /// # Errors
    /// [`Error::Conversion`] for the first file a `required` filter driver
    /// failed on.
    pub(crate) fn finish(&self, repo: &Repository) -> Result<()> {
        self.0.finish();
        let messages = self.0.take_diagnostics();
        let failure = self.1.borrow_mut().take();
        if let Some((path, e)) = failure.or_else(|| self.0.take_failure()) {
            return Err(conversion_error(&path, e, messages));
        }
        if !messages.is_empty() {
            repo.push_diagnostics(messages.into_iter().map(diagnostic));
        }
        Ok(())
    }

    /// The work tree form of blob `id` with content `data` at `path`
    /// (line endings, `ident`, `working-tree-encoding`, the `smudge` or
    /// `process` filter driver). Messages go to `notes`.
    ///
    /// # Errors
    /// [`Error::Conversion`] if a `required` filter driver fails.
    pub(crate) fn to_worktree(
        &self,
        path: &[u8],
        id: &rgit_hash::ObjectId,
        data: Vec<u8>,
        notes: &mut Vec<crate::Diagnostic>,
    ) -> Result<Vec<u8>> {
        let r = self.0.to_worktree(path, data, Some(id));
        self.result(path, r, notes)
    }

    /// The stage-0 entry for the work tree file `path`
    /// ([`rgit_porcelain::add::worktree_entry`]): its content converted
    /// for storing and (with `write`) stored. Messages go to `notes`.
    ///
    /// # Errors
    /// [`Error::Io`] for a file that cannot be read,
    /// [`Error::Conversion`] for a conversion git refuses.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn worktree_entry(
        &self,
        odb: &ObjectDatabase,
        checker: &rgit_worktree::stat::Checker,
        top: &std::path::Path,
        path: &[u8],
        old_mode: Option<rgit_index::Mode>,
        write: bool,
        notes: &mut Vec<crate::Diagnostic>,
    ) -> Result<Option<rgit_index::Entry>> {
        use rgit_porcelain::add::{EntryError, worktree_entry};
        let r = worktree_entry(odb, checker, top, path, old_mode, write, false, || {
            Ok::<_, std::convert::Infallible>(&self.0)
        });
        let messages = self.0.take_diagnostics();
        match r {
            Ok(entry) => {
                notes.extend(messages.into_iter().map(diagnostic));
                Ok(entry)
            }
            Err(EntryError::Convert(e)) => Err(conversion_error(path, e, messages)),
            Err(EntryError::Read(_, Some(e))) => Err(Error::io(
                top.join(String::from_utf8_lossy(path).as_ref()),
                e,
            )),
            Err(EntryError::Read(m, None)) => Err(Error::corrupt_message(m)),
            Err(EntryError::Converter(never)) => match never {},
        }
    }

    fn result(
        &self,
        path: &[u8],
        r: rgit_porcelain::Result<Vec<u8>>,
        notes: &mut Vec<crate::Diagnostic>,
    ) -> Result<Vec<u8>> {
        let messages = self.0.take_diagnostics();
        match r {
            Ok(data) => {
                notes.extend(messages.into_iter().map(diagnostic));
                Ok(data)
            }
            Err(e) => Err(conversion_error(path, e, messages)),
        }
    }
}

impl ContentFilter for Filter {
    fn to_git(&self, path: &[u8], data: Vec<u8>) -> Vec<u8> {
        ContentFilter::to_git(&self.0, path, data)
    }

    fn converts(&self, path: &[u8]) -> bool {
        self.0.converts(path)
    }
}

/// The work tree form of blobs (checkout): `ident`, line endings,
/// `working-tree-encoding` and the filter drivers. A `required` driver
/// that fails gives an empty file; [`Filter::finish`] reports it.
impl rgit_unpack::Filter for Filter {
    fn to_worktree(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Vec<u8> {
        match self.0.to_worktree(path, data, Some(id)) {
            Ok(d) => d,
            Err(e) => {
                self.1
                    .borrow_mut()
                    .get_or_insert_with(|| (path.to_vec(), e));
                Vec::new()
            }
        }
    }

    fn passes_unchanged(&self, path: &[u8]) -> bool {
        !self.0.converts(path)
    }
}
