// SPDX-License-Identifier: MIT
//! Path limiting for `rev-list` and `log` (the "History Simplification"
//! section of Documentation/rev-list-options.adoc): whether a commit is
//! TREESAME to a parent, comparing only the paths of the pathspec, and
//! `--simplify-by-decoration`.

use std::collections::HashMap;

use rgit_hash::ObjectId;
use rgit_pathspec::{ParseOptions, Pathspec};

use super::Repo;
use super::decorate::Decorations;
use crate::{Context, Die};

/// What decides TREESAME.
pub struct PathFilter {
    /// Empty: every path (only with `--simplify-by-decoration`).
    pub pathspec: Pathspec,
    /// `--simplify-by-decoration`: decorated commits are never TREESAME.
    pub decorations: Option<Decorations>,
    trees: HashMap<ObjectId, Option<ObjectId>>,
    /// The trees compared last (the parent's are the next commit's).
    cache: rgit_porcelain::history::TreeCache,
    /// Changed-path Bloom filters of the commit-graph; set up on first use.
    bloom: Option<Option<crate::commit_graph::BloomFilter>>,
    /// Off for `--walk-reflogs`.
    pub use_bloom: bool,
}

/// Parse the pathspecs `args` relative to the current directory.
pub fn parse_pathspec(ctx: &Context, repo: &Repo<'_>, args: &[String]) -> Result<Pathspec, Die> {
    let prefix = repo
        .setup
        .prefix
        .as_ref()
        .map(|p| {
            let mut p = p.as_encoded_bytes().to_vec();
            if !p.is_empty() && !p.ends_with(b"/") {
                p.push(b'/');
            }
            p
        })
        .unwrap_or_default();
    let root = repo
        .setup
        .work_tree
        .as_ref()
        .map(|w| w.as_os_str().as_encoded_bytes().to_vec());
    let opts = ParseOptions {
        prefix,
        root,
        globals: crate::repository::pathspec_globals(ctx),
        ..Default::default()
    };
    Pathspec::parse(args, &opts).map_err(|e| Die::Fatal(e.to_string()))
}

impl PathFilter {
    pub fn new(pathspec: Pathspec, decorations: Option<Decorations>) -> PathFilter {
        PathFilter {
            pathspec,
            decorations,
            trees: HashMap::new(),
            cache: rgit_porcelain::history::TreeCache::new(),
            bloom: None,
            use_bloom: true,
        }
    }

    /// The walk read commit `id`, whose root tree is `tree`: it is not
    /// read again.
    pub fn note_tree(&mut self, id: &ObjectId, tree: Option<ObjectId>) {
        self.trees.entry(*id).or_insert(tree);
    }

    fn tree(&mut self, repo: &Repo<'_>, commit: &ObjectId) -> Option<ObjectId> {
        if let Some(t) = self.trees.get(commit) {
            return *t;
        }
        let t = match repo.objects.graph_commit(commit) {
            Ok(Some(c)) => Some(c.tree),
            _ => repo.tree_of(commit),
        };
        self.trees.insert(*commit, t);
        t
    }

    /// `id` shows no change against `parent` (the empty tree for `None`)
    /// in the paths of interest.
    pub fn treesame(
        &mut self,
        repo: &Repo<'_>,
        id: &ObjectId,
        parent: Option<&ObjectId>,
    ) -> Result<bool, ObjectId> {
        // A root commit is compared with the empty tree only.
        if parent.is_some() && self.decorations.as_ref().is_some_and(|d| d.contains(id)) {
            return Ok(false);
        }
        if self.bloom.is_none() {
            self.bloom = Some(if self.use_bloom {
                repo.objects
                    .commit_graph()
                    .and_then(|g| crate::commit_graph::BloomFilter::new(g, &self.pathspec))
            } else {
                None
            });
        }
        if let Some(Some(b)) = &mut self.bloom {
            match b.check(repo.objects.commit_graph(), id, parent) {
                crate::commit_graph::BloomAnswer::DefinitelyNot => return Ok(true),
                crate::commit_graph::BloomAnswer::Maybe => {
                    let same = self.paths_same(repo, id, parent)?;
                    if same {
                        if let Some(Some(b)) = &mut self.bloom {
                            b.false_positive(id);
                        }
                    }
                    return Ok(same);
                }
                crate::commit_graph::BloomAnswer::Unknown => {}
            }
        }
        self.paths_same(repo, id, parent)
    }

    /// The paths of interest are the same in `id` and `parent`.
    fn paths_same(
        &mut self,
        repo: &Repo<'_>,
        id: &ObjectId,
        parent: Option<&ObjectId>,
    ) -> Result<bool, ObjectId> {
        if self.decorations.is_some() && self.pathspec.is_empty() {
            // Without paths only a root commit (against the empty tree)
            // changes something.
            return match parent {
                Some(_) => Ok(true),
                None => self.is_empty(repo, id),
            };
        }
        let a = self.tree(repo, id).ok_or(*id)?;
        let b = match parent {
            Some(p) => Some(self.tree(repo, p).ok_or(*p)?),
            None => None,
        };
        if Some(a) == b {
            return Ok(true);
        }
        let mut base = Vec::new();
        Ok(!self.cache.differ(
            repo.objects,
            &self.pathspec,
            Some(&a),
            b.as_ref(),
            &mut base,
        )?)
    }

    /// `--remove-empty`: `parent` has no path of interest and `id` adds
    /// some.
    pub fn only_added(
        &mut self,
        repo: &Repo<'_>,
        id: &ObjectId,
        parent: &ObjectId,
    ) -> Result<bool, ObjectId> {
        Ok(!self.paths_same(repo, id, Some(parent))? && self.is_empty(repo, parent)?)
    }

    /// Commit `id` has no path of interest.
    fn is_empty(&mut self, repo: &Repo<'_>, id: &ObjectId) -> Result<bool, ObjectId> {
        let tree = self.tree(repo, id).ok_or(*id)?;
        let mut base = Vec::new();
        Ok(!self
            .cache
            .has_match(repo.objects, &self.pathspec, &tree, &mut base)?)
    }
}
