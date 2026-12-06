// SPDX-License-Identifier: MIT
//! Changed-path Bloom filters of the commit-graph for a path-limited
//! history walk (`log -- <path>`, `rev-list -- <path>`, `--follow`): a
//! commit whose filter has none of the paths is TREESAME to its first
//! parent without diffing trees (Documentation/gitformat-commit-graph.adoc).
//! Shared by the commands and the library (#728). Pure: what the filters
//! report goes to the caller's diagnostics, the statistics are read with
//! [`BloomFilter::statistics`].

use rgit_commitgraph::{Diag, Graph};
use rgit_hash::ObjectId;

/// What a changed-path filter says about a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BloomAnswer {
    /// No path of interest changed: the commit is TREESAME.
    DefinitelyNot,
    /// Some path of interest may have changed: diff the trees.
    Maybe,
    /// No usable filter: diff the trees.
    Unknown,
}

/// The changed-path filters of the commit-graph for a pathspec (path
/// limited `log`/`rev-list`). A commit's filter covers the diff against
/// its first parent (a root commit: against the empty tree).
#[derive(Debug)]
pub struct BloomFilter {
    settings: rgit_commitgraph::bloom::Settings,
    /// Per pathspec item: the keys of the path and its leading
    /// directories; an item may match when all its keys are in a filter.
    keys: Vec<Vec<rgit_commitgraph::bloom::Key>>,
    /// The single path the keys are for (`--follow`).
    path: Option<Vec<u8>>,
    verdicts: std::collections::HashMap<ObjectId, BloomAnswer>,
    false_positives: std::collections::HashSet<ObjectId>,
    not_present: u64,
    maybe: u64,
    definitely_not: u64,
}

impl BloomFilter {
    /// `None` when the graph has no usable filters or the pathspec cannot
    /// use them (no path, `icase`/`exclude` magic, a pathspec that starts
    /// with a wildcard).
    #[must_use]
    pub fn new(graph: &Graph, pathspec: &rgit_pathspec::Pathspec) -> Option<BloomFilter> {
        let settings = graph.bloom_settings()?;
        if pathspec.is_empty() {
            return None;
        }
        let mut keys = Vec::new();
        for item in pathspec.items() {
            let magic = item.magic();
            if magic.intersects(rgit_pathspec::Magic::ICASE)
                || magic.intersects(rgit_pathspec::Magic::EXCLUDE)
            {
                return None;
            }
            let pat = item.pattern();
            let mut len = item.nowildcard_len().min(pat.len());
            if len < pat.len() {
                len = pat[..len].iter().rposition(|&b| b == b'/').unwrap_or(0);
            }
            let mut p = &pat[..len];
            while let Some(rest) = p.strip_suffix(b"/") {
                p = rest;
            }
            if p.is_empty() {
                return None;
            }
            keys.push(rgit_commitgraph::bloom::keys_for_path(p, &settings));
        }
        Some(BloomFilter {
            settings,
            keys,
            path: None,
            verdicts: std::collections::HashMap::new(),
            false_positives: std::collections::HashSet::new(),
            not_present: 0,
            maybe: 0,
            definitely_not: 0,
        })
    }

    /// Filters for the single path `path` (`log --follow`).
    #[must_use]
    pub fn for_path(graph: &Graph, path: &[u8]) -> Option<BloomFilter> {
        let settings = graph.bloom_settings()?;
        if path.is_empty() {
            return None;
        }
        Some(BloomFilter {
            settings,
            keys: vec![rgit_commitgraph::bloom::keys_for_path(path, &settings)],
            path: Some(path.to_vec()),
            verdicts: std::collections::HashMap::new(),
            false_positives: std::collections::HashSet::new(),
            not_present: 0,
            maybe: 0,
            definitely_not: 0,
        })
    }

    /// Look for `path` from now on (`--follow` after a rename).
    pub fn set_path(&mut self, path: &[u8]) {
        if self.path.as_deref() != Some(path) && !path.is_empty() {
            self.keys = vec![rgit_commitgraph::bloom::keys_for_path(path, &self.settings)];
            self.path = Some(path.to_vec());
        }
    }

    /// Whether `id` may differ from `parent` (`None`: it is a root commit)
    /// in the paths of interest. Problems of the filter data go to
    /// `diags`.
    pub fn check(
        &mut self,
        graph: Option<&Graph>,
        id: &ObjectId,
        parent: Option<&ObjectId>,
        diags: &mut Vec<Diag>,
    ) -> BloomAnswer {
        let Some(g) = graph else {
            return BloomAnswer::Unknown;
        };
        let Some(pos) = g.lookup(id) else {
            return BloomAnswer::Unknown;
        };
        let Ok(data) = g.commit_at(pos) else {
            return BloomAnswer::Unknown;
        };
        let first = data.parents.first().and_then(|&p| g.id_at(p));
        if first.as_ref() != parent {
            return BloomAnswer::Unknown;
        }
        if let Some(v) = self.verdicts.get(id) {
            return *v;
        }
        let filter = g.bloom_filter(pos, diags);
        let v = match filter {
            None => {
                self.not_present += 1;
                BloomAnswer::Unknown
            }
            Some(f) => {
                let hit = self
                    .keys
                    .iter()
                    .any(|ks| ks.iter().all(|k| rgit_commitgraph::bloom::contains(f, k)));
                if hit {
                    self.maybe += 1;
                    BloomAnswer::Maybe
                } else {
                    self.definitely_not += 1;
                    BloomAnswer::DefinitelyNot
                }
            }
        };
        self.verdicts.insert(*id, v);
        v
    }

    /// The filter said "maybe" but `id` is TREESAME.
    pub fn false_positive(&mut self, id: &ObjectId) {
        self.false_positives.insert(*id);
    }

    /// The `bloom/statistics` trace2 value: how often a filter was
    /// missing, said "maybe" or "definitely not", and the false
    /// positives.
    #[must_use]
    pub fn statistics(&self) -> String {
        format!(
            "{{\"filter_not_present\":{},\"maybe\":{},\"definitely_not\":{},\"false_positive\":{}}}",
            self.not_present,
            self.maybe,
            self.definitely_not,
            self.false_positives.len()
        )
    }
}
