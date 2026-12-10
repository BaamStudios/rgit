// SPDX-License-Identifier: MIT
//! The diff machinery shared by `diff`, `diff-files`, `diff-index`,
//! `diff-tree` and the library's `Repository::diff` (ADR 0005, step 5,
//! #727):
//!
//! - [`collect`]: the changed paths, as file pairs in path order: tree
//!   against tree ([`collect::TreeDiff`]), tree against index or work tree
//!   ([`collect::index`]), index against work tree ([`collect::files`]);
//! - [`core`]: the pairs through `rgit_diff::diffcore` (rename, copy and
//!   break detection) and back;
//! - [`patch`]: the contents of a pair and its patch in git's format,
//!   over `rgit_diff`'s line diff and per-file patch writer.
//!
//! The objects come through [`TreeSource`] and [`patch::BlobSource`], so
//! the command line's repository (with its caches) and the library's use
//! the same code. Submodule work trees are checked by the caller
//! ([`SubmoduleCheck`]): the command line asks a `status` in the
//! submodule, the library looks at the checked-out commit only.

pub mod collect;
pub mod color;
pub mod combined;
pub mod core;
pub mod dirstat;
pub mod driver;
pub mod external;
pub mod format;
pub mod messages;
pub mod moved;
pub mod order;
pub mod patch;
pub mod settings;
pub mod stat;
pub mod textconv_cache;
pub mod words;

use std::fmt;
use std::path::Path;
use std::rc::Rc;

use rgit_hash::ObjectId;
use rgit_object::{TreeEntry, TreeIter};

/// An error of the diff machinery.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DiffError {
    /// git prints `fatal: <text>` and exits with 128.
    Fatal(String),
    /// git prints `error: <text>` and exits with the code.
    Error(String, i32),
}

impl fmt::Display for DiffError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiffError::Fatal(m) | DiffError::Error(m, _) => f.write_str(m),
        }
    }
}

impl std::error::Error for DiffError {}

impl From<DiffError> for crate::Error {
    fn from(e: DiffError) -> crate::Error {
        match e {
            DiffError::Fatal(m) => crate::Error::fatal(m),
            DiffError::Error(m, _) => {
                crate::Error::fatal(m.clone()).with_diagnostics(vec![crate::Diagnostic::error(m)])
            }
        }
    }
}

/// Where the trees of a diff come from.
pub trait TreeSource {
    /// The content of tree `id`; `None` when it is missing, unreadable or
    /// not a tree (the empty tree need not be stored).
    fn tree_data(&self, id: &ObjectId) -> Option<Rc<[u8]>>;

    /// The parsed entries of tree `id`; `None` as for
    /// [`TreeSource::tree_data`] and when the tree does not parse.
    fn tree_entries(&self, id: &ObjectId) -> Option<Vec<TreeEntry>> {
        let data = self.tree_data(id)?;
        TreeIter::new(id.kind(), &data)
            .map(|e| e.map(|e| e.to_owned()))
            .collect::<Result<Vec<_>, _>>()
            .ok()
    }

    /// `core.maxTreeDepth`: how deep below the top trees are compared.
    ///
    /// # Errors
    /// A value that is not an integer.
    fn max_tree_depth(&self) -> Result<i64, DiffError>;
}

/// `core.maxTreeDepth` from `config` (2048 by default).
///
/// # Errors
/// A value that is not an integer.
pub fn max_tree_depth(config: &rgit_config::ConfigSet) -> Result<i64, DiffError> {
    Ok(config
        .int("core.maxtreedepth")
        .map_err(|e| DiffError::Fatal(e.to_string()))?
        .unwrap_or(2048))
}

/// The state of a submodule's work tree against the commit recorded in
/// the superproject (the type of [`crate::submodule`]).
pub use crate::submodule::WtState as SubmoduleState;

/// How a work tree diff checks a populated submodule.
pub trait SubmoduleCheck {
    /// The state of the submodule at `path` (relative to the top),
    /// checked out in `dir`, whose recorded commit is `recorded`.
    ///
    /// # Errors
    /// A broken submodule that ends the diff.
    fn state(
        &self,
        path: &[u8],
        dir: &Path,
        recorded: &ObjectId,
    ) -> Result<SubmoduleState, DiffError>;
}

/// Looks only at the commit checked out in a submodule (its `HEAD`), not
/// at modified or untracked files in it.
#[derive(Debug, Clone, Copy)]
pub struct HeadOnly(pub rgit_hash::HashKind);

impl SubmoduleCheck for HeadOnly {
    fn state(
        &self,
        _path: &[u8],
        dir: &Path,
        recorded: &ObjectId,
    ) -> Result<SubmoduleState, DiffError> {
        let head = crate::submodule::submodule_head_or_other(dir, self.0);
        Ok(SubmoduleState {
            head,
            new_commits: head.is_some_and(|h| h != *recorded),
            modified: false,
            untracked: false,
        })
    }
}
