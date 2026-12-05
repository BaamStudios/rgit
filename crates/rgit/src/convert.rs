// SPDX-License-Identifier: MIT
//! The blob form of work tree files for comparisons (gitattributes(5),
//! "Checking-out and checking-in"): filter drivers, line endings, `ident`
//! and `working-tree-encoding` through `rgit_porcelain::worktree_content`.

use std::rc::Rc;
use std::sync::Arc;

use rgit_attr::Order;
use rgit_index::Index;
use rgit_odb::ObjectDatabase;
use rgit_porcelain::worktree_content::Converter;
use rgit_worktree::stat::ContentFilter;

use crate::worktree_content::{conversion_error, diagnostic};
use crate::{Error, Repository, Result};

/// Converts work tree content to its blob form for one comparison of the
/// work tree with `index`: `.gitattributes` from the work tree, else from
/// the index; quietly, as git compares.
pub(crate) struct Filter(Converter<Arc<ObjectDatabase>, Rc<Index>>);

impl Filter {
    pub(crate) fn new(repo: &Repository, index: Rc<Index>) -> Result<Filter> {
        Converter::new(
            &repo.config,
            &repo.attribute_options(),
            repo.work_dir().map(std::path::Path::to_path_buf),
            repo.git_dir(),
            Arc::clone(&repo.odb),
            Some(index),
            Order::WorkTreeFirst,
        )
        .map(Filter)
        .map_err(Error::config)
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
        if let Some((path, e)) = self.0.take_failure() {
            return Err(conversion_error(&path, e, messages));
        }
        if !messages.is_empty() {
            repo.push_diagnostics(messages.into_iter().map(diagnostic));
        }
        Ok(())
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
