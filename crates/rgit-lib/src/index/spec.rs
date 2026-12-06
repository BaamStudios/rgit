// SPDX-License-Identifier: MIT
//! Pathspec matching with `attr:` magic for the index operations: the
//! attributes are read only when an item has `attr:` and a path reaches
//! it (`rgit_porcelain::pathspec_attrs`, shared with the command line).

use std::cell::RefCell;

use rgit_index::Index;
use rgit_pathspec::{MatchKind, Pathspec};
use rgit_porcelain::pathspec_attrs::PathspecAttrs;

use crate::Repository;
use crate::error::Diagnostic;

/// A parsed pathspec and, when one of its items has `attr:` magic, the
/// attributes to check them against.
pub(crate) struct SpecMatch<'a> {
    spec: &'a Pathspec,
    attrs: Option<RefCell<PathspecAttrs<'a>>>,
}

impl<'a> SpecMatch<'a> {
    /// Whether `path` is selected, the strongest match.
    pub(crate) fn match_path(&self, path: &[u8]) -> Option<MatchKind> {
        match &self.attrs {
            None => self.spec.match_path(path),
            Some(a) => self
                .spec
                .match_path_with(path, None, &mut |p, s| a.borrow_mut().check(p, s)),
        }
    }

    /// [`SpecMatch::match_path`], recording the items that matched.
    pub(crate) fn match_path_seen(&self, path: &[u8], seen: &mut [bool]) -> Option<MatchKind> {
        match &self.attrs {
            None => self.spec.match_path_seen(path, seen),
            Some(a) => self
                .spec
                .match_path_with(path, Some(seen), &mut |p, s| a.borrow_mut().check(p, s)),
        }
    }

    /// Whether `path` meets the attribute requirements of `spec` (true
    /// without `attr:` items).
    pub(crate) fn attrs_met(&self, path: &[u8], spec: &rgit_pathspec::AttrSpec) -> bool {
        self.attrs
            .as_ref()
            .is_none_or(|a| a.borrow_mut().check(path, spec))
    }

    /// Hands the warnings about attribute files to the diagnostics of
    /// `repo`.
    pub(crate) fn finish(self, repo: &Repository) {
        if let Some(a) = self.attrs {
            repo.push_diagnostics(
                a.into_inner()
                    .take_warnings()
                    .into_iter()
                    .map(Diagnostic::warning),
            );
        }
    }
}

impl Repository {
    /// The matcher of `spec` over the paths of `index`; `attr:` items read
    /// the attributes as git's porcelain does (`attr.tree`, else the work
    /// tree with the index as fall-back).
    pub(crate) fn spec_match<'a>(&'a self, spec: &'a Pathspec, index: &'a Index) -> SpecMatch<'a> {
        let attrs = spec.items().iter().any(|i| i.attr().is_some()).then(|| {
            RefCell::new(PathspecAttrs::new(
                &self.config,
                Some(self.common_dir()),
                &*self.env,
                &self.odb,
                index,
                self.work_dir(),
                self.attr_tree(),
            ))
        });
        SpecMatch { spec, attrs }
    }
}
