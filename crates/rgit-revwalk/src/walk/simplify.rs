// SPDX-License-Identifier: MIT
//! History simplification: TREESAME, the default mode, `--full-history`,
//! `--sparse`, `--show-pulls`, `--remove-empty`, parent rewriting and
//! `--simplify-merges`.
//!
//! Written from the "History Simplification" section of
//! `Documentation/rev-list-options.adoc` and from the observable output of
//! the `git` binary.
//!
//! A commit is TREESAME to a parent when a diff limited to the paths of
//! interest shows no change ([`CommitSource::treesame`]); a root commit is
//! compared to the empty tree.
//!
//! - Default mode: when a commit is TREESAME to one of its parents, only
//!   that parent is walked (the first such parent) and the commit's parent
//!   list shrinks to it. Otherwise all parents are walked.
//! - `--full-history`: all parents are walked. A merge is TREESAME when it
//!   is TREESAME to all of its *relevant* parents: interesting parents and
//!   excluded tips (bottoms), but with `--ancestry-path` only those on the
//!   path. Without relevant parents every parent counts.
//! - TREESAME commits are hidden, unless `--sparse`.
//! - Parent rewriting replaces every parent of a shown commit by the first
//!   commit along its line that is shown, excluded or off the ancestry
//!   path; parents that lead to nothing (a hidden root) are dropped. With
//!   `--full-history` merges with at least two relevant parents are shown.
//! - `--simplify-merges` simplifies the rewritten graph further, see
//!   [`Walk::simplify_merges`].

use std::collections::{HashMap, HashSet};

use rgit_hash::ObjectId;

use super::{
    ADDED, BOTTOM, CommitSource, DROPPED, KEEP, PULL, RELATED, SEEN, SIMPLIFIED, STANDS, STOP,
    TREESAME, TraverseFailure, UNINTERESTING, Walk,
};

impl<S: CommitSource> Walk<S> {
    /// Compare an interesting commit with its parents when the walk takes
    /// it out of the queue; in the default mode keep only the first
    /// TREESAME parent.
    pub(super) fn simplify_parents(&mut self, n: u32) -> Result<(), S::Error> {
        self.nodes[n as usize].flags |= SIMPLIFIED;
        let id = self.nodes[n as usize].id;
        let parents = self.nodes[n as usize].parents.clone();
        if parents.is_empty() {
            if self.source.treesame(&id, None)? {
                self.nodes[n as usize].flags |= TREESAME;
            }
            return Ok(());
        }
        let count = if self.opts.first_parent {
            1
        } else {
            parents.len()
        };
        let mut keep = Vec::with_capacity(parents.len());
        let mut same = Vec::with_capacity(parents.len());
        let mut rel_now = Vec::new();
        for (i, p) in parents.iter().enumerate() {
            if self.opts.full_history && parents.len() > 1 && i < count {
                let bottom = self
                    .index
                    .get(p)
                    .is_some_and(|&pn| self.nodes[pn as usize].flags & BOTTOM != 0);
                rel_now.push(!self.flagged_excluded(p) || bottom);
            }
            if i >= count {
                keep.push(*p);
                same.push(false);
                continue;
            }
            if let Err(e) = self.node(p) {
                self.traverse_failure = Some(TraverseFailure::Simplify {
                    commit: id,
                    parent: *p,
                });
                return Err(e);
            }
            let mut ts = self.source.treesame(&id, Some(p))?;
            let mut forced = false;
            // `--first-parent`: a merge whose first parent is excluded, but
            // not named itself (the exclusion came from another tip), while
            // another parent is not excluded (yet), counts as TREESAME to
            // that first parent (observed; once every parent is excluded,
            // or the first parent is a tip, the comparison stands).
            if i == 0
                && self.opts.first_parent
                && parents.len() > 1
                && self.index.get(p).is_some_and(|&pn| {
                    let f = self.nodes[pn as usize].flags;
                    f & UNINTERESTING != 0 && f & BOTTOM == 0
                })
                && parents[1..].iter().any(|q| !self.flagged_excluded(q))
            {
                ts = true;
                forced = true;
            }
            // An excluded parent that is not a bottom only counts when no
            // parent is relevant (observed with merges of side branches
            // that start below the excluded tip).
            let counts = forced || self.relevant(p);
            if ts && counts && !self.opts.full_history {
                let node = &mut self.nodes[n as usize];
                node.flags |= TREESAME;
                if i > 0 && self.opts.show_pulls {
                    node.flags |= PULL;
                }
                node.orig_parents = Some(parents.as_slice().into());
                node.parents = vec![*p];
                node.same = Box::new([true]);
                return Ok(());
            }
            // Paths that were added on an excluded parent do not cut it
            // (the parent stays in the rewritten parent list).
            let excluded = self
                .index
                .get(p)
                .is_some_and(|&pn| self.nodes[pn as usize].flags & UNINTERESTING != 0);
            if !ts
                && self.opts.remove_empty
                && !self.opts.sparse
                && !self.opts.full_history
                && !excluded
                && self.source.only_added(&id, p)?
            {
                // Not walked, but the commit still differs from it.
                self.nodes[n as usize].flags |= ADDED;
                continue;
            }
            if !ts
                && self.opts.remove_empty
                && (self.opts.sparse || (self.opts.full_history && !excluded))
                && (count > 1 || (self.opts.full_history && !self.opts.sparse))
                && self.source.only_added(&id, p)?
            {
                // With `--sparse` or `--full-history` the parent stays, but
                // it ends the history there (it is still shown, without
                // parents) unless it was looked at already.
                if let Some(&pn) = self.index.get(p) {
                    let pnode = &mut self.nodes[pn as usize];
                    if pnode.flags & SIMPLIFIED == 0 && !pnode.parents.is_empty() {
                        pnode.orig_parents = Some(std::mem::take(&mut pnode.parents).into());
                    }
                }
            }
            keep.push(*p);
            same.push(ts);
        }
        // A merge TREESAME to parents that are all excluded (and none a
        // bottom) is not rewritten away when it is hidden.
        let stop = self.opts.rewrite_parents
            && keep.len() >= 2
            && !self.opts.first_parent
            && same.iter().all(|&s| s)
            && !keep.iter().any(|p| self.relevant(p));
        let node = &mut self.nodes[n as usize];
        node.rel = rel_now.into();
        if stop {
            node.flags |= STOP;
        }
        let walked = &same[..count.min(same.len())];
        let treesame = if keep.is_empty() {
            // Every parent lost the paths: like a root commit.
            self.source.treesame(&id, None)?
        } else {
            node.flags & ADDED == 0 && !walked.is_empty() && walked.iter().all(|&s| s)
        };
        let node_flags = &mut node.flags;
        if treesame {
            *node_flags |= TREESAME;
        }
        if self.opts.show_pulls && walked.len() > 1 && !walked[0] && walked[1..].iter().any(|&s| s)
        {
            *node_flags |= PULL;
        }
        if keep.len() != parents.len() {
            node.orig_parents = Some(parents.into());
        }
        node.parents = keep;
        node.same = same.into();
        Ok(())
    }

    /// Parent rewriting during a limited walk: follow each parent of `n`
    /// down the commits that will be simplified away and put their parents
    /// in the queue right away, as the reference implementation does
    /// (this decides the order of the result).
    pub(super) fn prewalk(&mut self, n: u32) -> Result<(), S::Error> {
        // Every parent is rewritten, also with `--first-parent`; but then
        // a later parent is looked at only when the walk already met it.
        for i in 0..self.nodes[n as usize].parents.len() {
            let mut p = self.nodes[n as usize].parents[i];
            if i > 0
                && self.opts.first_parent
                && self
                    .index
                    .get(&p)
                    .is_none_or(|&pn| self.nodes[pn as usize].flags & SEEN == 0)
            {
                continue;
            }
            loop {
                let pn = self.node(&p)?;
                if self.uninteresting(pn) || self.too_old(pn) {
                    break;
                }
                self.expand(pn)?;
                let node = &self.nodes[pn as usize];
                if self.shown_now(pn) || node.parents.len() != 1 {
                    break;
                }
                p = node.parents[0];
            }
        }
        Ok(())
    }

    /// Shown as far as the walk knows yet (merges count as shown with
    /// `--full-history`).
    pub(super) fn shown_now(&self, n: u32) -> bool {
        let node = &self.nodes[n as usize];
        self.opts.sparse
            || node.flags & (TREESAME | PULL) != TREESAME
            || (self.opts.full_history && node.parents.len() > 1)
    }

    /// Hidden by history simplification.
    pub(super) fn simplified_away(&self, n: u32) -> bool {
        if !self.opts.prune || self.opts.sparse {
            return false;
        }
        let f = self.nodes[n as usize].flags;
        f & DROPPED != 0 || (f & TREESAME != 0 && f & (PULL | KEEP) == 0)
    }

    /// Whether `p` is excluded as far as the walk knows: read and marked,
    /// or known to get the mark when it is read.
    fn flagged_excluded(&self, p: &ObjectId) -> bool {
        match self.index.get(p) {
            Some(&n) => self.nodes[n as usize].flags & UNINTERESTING != 0,
            None => self
                .pending_flags
                .get(p)
                .is_some_and(|f| f & UNINTERESTING != 0),
        }
    }

    /// A parent that counts when deciding whether a merge is TREESAME.
    fn relevant(&self, p: &ObjectId) -> bool {
        let Some(&pn) = self.index.get(p) else {
            return true;
        };
        let f = self.nodes[pn as usize].flags;
        if f & UNINTERESTING != 0 {
            return f & BOTTOM != 0;
        }
        !self.opts.ancestry_path || f & RELATED != 0
    }

    /// Off the ancestry path: such commits end parent rewriting like
    /// excluded ones.
    fn off_path(&self, n: u32) -> bool {
        self.opts.ancestry_path && self.nodes[n as usize].flags & RELATED == 0
    }

    /// After a limited walk, before sorting: settle TREESAME of merges.
    pub(super) fn settle(&mut self, list: &[u32]) {
        if self.opts.full_history {
            for &n in list {
                self.settle_merge(n);
            }
        }
    }

    /// After sorting: rewrite parents or run `--simplify-merges`. Commits
    /// simplified away stay in `list`; [`Walk::simplified_away`] hides
    /// them.
    pub(super) fn rewrite_all(&mut self, list: &[u32]) {
        if self.opts.simplify_merges {
            self.simplify_merges(list);
        } else if self.opts.rewrite_parents {
            for &n in list {
                if !self.simplified_away(n) {
                    self.rewrite(n);
                }
            }
        }
    }

    /// `--full-history`: a merge is TREESAME when it is TREESAME to all
    /// relevant parents (all parents when none is relevant). With parent
    /// rewriting, merges with two or more relevant parents are shown.
    fn settle_merge(&mut self, n: u32) {
        let node = &self.nodes[n as usize];
        if node.flags & SIMPLIFIED == 0 || node.parents.len() < 2 {
            return;
        }
        let count = if self.opts.first_parent {
            1
        } else {
            node.parents.len()
        };
        let relevant: Vec<usize> = (0..count)
            .filter(|&i| self.relevant(&node.parents[i]))
            .collect();
        let treesame = if node.flags & ADDED != 0 {
            false
        } else if relevant.is_empty() {
            node.same[..count].iter().all(|&s| s)
        } else {
            relevant.iter().all(|&i| node.same[i])
        };
        let keep = self.opts.rewrite_parents && relevant.len() >= 2;
        let stop = self.opts.rewrite_parents && relevant.is_empty();
        let node = &mut self.nodes[n as usize];
        node.flags &= !(TREESAME | KEEP | STOP);
        if stop {
            node.flags |= STOP;
        }
        if treesame {
            node.flags |= TREESAME;
        }
        if keep {
            node.flags |= KEEP;
        }
    }

    /// The commit that stands for parent `p` of a shown commit: `p` itself
    /// when it is shown, excluded or off the ancestry path, else (for a
    /// hidden commit) what its parent stands for. `None` when the line ends
    /// in a hidden root.
    fn rewrite_one(&self, mut p: ObjectId) -> Option<ObjectId> {
        let mut steps = 0usize;
        loop {
            let Some(&pn) = self.index.get(&p) else {
                return Some(p);
            };
            let node = &self.nodes[pn as usize];
            if node.flags & UNINTERESTING != 0
                || node.flags & SIMPLIFIED == 0
                || self.off_path(pn)
                || self.opts.sparse
                || node.flags & (TREESAME | PULL) != TREESAME
            {
                return Some(p);
            }
            // A TREESAME commit. Shown merges are rewritten in output
            // order, in place: one whose parents all vanished counts as a
            // hidden root, one left with a single parent is passed through.
            p = match node.parents.len() {
                0 => return None,
                1 => node.parents[0],
                _ if node.flags & (KEEP | STOP) != 0 => return Some(p),
                _ => node.parents[self.hidden_merge_pick(pn)],
            };
            steps += 1;
            if steps > self.nodes.len() {
                return Some(p);
            }
        }
    }

    /// The parent a hidden merge stands for: the first relevant parent it
    /// is TREESAME to, else the first relevant one, else the first.
    fn hidden_merge_pick(&self, n: u32) -> usize {
        let node = &self.nodes[n as usize];
        let len = node.parents.len();
        if self.opts.first_parent {
            return 0;
        }
        let same = |i: usize| node.same.get(i).copied().unwrap_or(false);
        (0..len)
            .find(|&i| same(i) && self.relevant(&node.parents[i]))
            .or_else(|| (0..len).find(|&i| self.relevant(&node.parents[i])))
            .unwrap_or(0)
    }

    /// Rewrite the parents of `n` and remove duplicates.
    fn rewrite(&mut self, n: u32) {
        let current = self.nodes[n as usize].parents.clone();
        let mut parents = current.clone();
        let mut same = self.nodes[n as usize].same.to_vec();
        // A parent `--remove-empty` cut stays when it turned out to be
        // excluded (observed with `rev-list --remove-empty --parents`).
        if self.nodes[n as usize].flags & ADDED != 0
            && let Some(orig) = self.nodes[n as usize].orig_parents.clone()
        {
            let mut merged = Vec::with_capacity(orig.len());
            let mut merged_same = Vec::with_capacity(orig.len());
            for p in orig.iter() {
                if let Some(i) = parents.iter().position(|x| x == p) {
                    merged.push(*p);
                    merged_same.push(same.get(i).copied().unwrap_or(false));
                } else if self
                    .index
                    .get(p)
                    .is_some_and(|&pn| self.nodes[pn as usize].flags & UNINTERESTING != 0)
                {
                    merged.push(*p);
                    merged_same.push(false);
                }
            }
            if merged.len() != parents.len() {
                parents = merged;
                same = merged_same;
            }
        }
        let mut out: Vec<ObjectId> = Vec::with_capacity(parents.len());
        let mut out_same = Vec::with_capacity(parents.len());
        for (i, p) in parents.iter().enumerate() {
            let s = same.get(i).copied().unwrap_or(false);
            let Some(r) = self.rewrite_one(*p) else {
                continue;
            };
            match out.iter().position(|o| *o == r) {
                Some(j) => out_same[j] |= s,
                None => {
                    out.push(r);
                    out_same.push(s);
                }
            }
        }
        if out != current {
            self.unrewritten.insert(n, parents.clone());
            let node = &mut self.nodes[n as usize];
            if node.orig_parents.is_none() {
                node.orig_parents = Some(parents.into());
            }
            node.parents = out;
            node.same = out_same.into();
        }
    }

    /// `--simplify-merges`: starting from the graph `--full-history` with
    /// parent rewriting shows, replace each commit `C` by its
    /// simplification: its parents are replaced by theirs, parents that
    /// are ancestors of other parents, hidden roots and duplicates are
    /// dropped (keeping at least one parent `C` is TREESAME to). A commit
    /// that then has exactly one parent, is not excluded and is TREESAME
    /// (and not a pull) is replaced by that parent; the others remain.
    /// The result comes in topological order.
    fn simplify_merges(&mut self, list: &[u32]) {
        // Parents before children.
        for &n in list {
            if self.nodes[n as usize].flags & TREESAME != 0 {
                self.nodes[n as usize].flags |= super::WAS_TREESAME;
            }
        }
        let order = self.sort_topologically(list, super::Order::Topo, None);
        let gens = self.generations();
        let in_list: HashSet<u32> = list.iter().copied().collect();
        // Commit -> what it is replaced by (None: removed).
        let mut simp: HashMap<u32, Option<ObjectId>> = HashMap::new();
        for &n in order.iter().rev() {
            let node = &self.nodes[n as usize];
            if node.flags & SIMPLIFIED == 0 {
                simp.insert(n, Some(node.id));
                continue;
            }
            let parents = node.parents.clone();
            let same = node.same.to_vec();
            let mut cand: Vec<(ObjectId, bool)> = Vec::new();
            // Results whose original parent counted (see `relevant`).
            let mut rel_ids: Vec<ObjectId> = Vec::new();
            for (i, p) in parents.iter().enumerate() {
                let s = same.get(i).copied().unwrap_or(false);
                let r = match self.index.get(p) {
                    Some(pn) if in_list.contains(pn) && !self.off_path(*pn) => {
                        simp.get(pn).copied().unwrap_or(Some(*p))
                    }
                    _ => Some(*p),
                };
                let Some(r) = r else {
                    continue;
                };
                // Roots TREESAME to the empty tree are dropped (with
                // `--sparse` they are still shown).
                if let Some(&rn) = self.index.get(&r) {
                    let f = self.nodes[rn as usize].flags;
                    if in_list.contains(&rn)
                        && f & (TREESAME | UNINTERESTING | SIMPLIFIED) == TREESAME | SIMPLIFIED
                        && self.nodes[rn as usize].parents.is_empty()
                    {
                        continue;
                    }
                }
                if self.relevant(p) {
                    rel_ids.push(r);
                }
                match cand.iter_mut().find(|c| c.0 == r) {
                    Some(c) => c.1 |= s,
                    None => cand.push((r, s)),
                }
            }
            // Drop parents that are ancestors of other parents.
            let mut drop = vec![false; cand.len()];
            if cand.len() > 1 {
                for i in 0..cand.len() {
                    for j in 0..cand.len() {
                        if i != j && !drop[j] && self.is_ancestor(&cand[i].0, &cand[j].0, &gens) {
                            drop[i] = true;
                            break;
                        }
                    }
                }
                let had_same = cand.iter().any(|c| c.1);
                let kept_same = cand.iter().zip(&drop).any(|(c, d)| c.1 && !d);
                if had_same
                    && !kept_same
                    && let Some(i) = cand.iter().position(|c| c.1)
                {
                    drop[i] = false;
                }
            }
            let kept: Vec<(ObjectId, bool)> = cand
                .into_iter()
                .zip(drop)
                .filter(|(_, d)| !d)
                .map(|(c, _)| c)
                .collect();
            let flags = self.nodes[n as usize].flags;
            // A merge with one relevant parent left counts as having only
            // that parent.
            let relevant: Vec<&(ObjectId, bool)> =
                kept.iter().filter(|c| rel_ids.contains(&c.0)).collect();
            let single = match (kept.len(), relevant.len()) {
                (1, _) => Some(kept[0]),
                (k, 1) if k > 1 => Some(*relevant[0]),
                _ => None,
            };
            let treesame = match (kept.len(), single) {
                (0, _) => flags & TREESAME != 0,
                (_, Some(c)) => c.1,
                _ => false,
            };
            // A TREESAME merge whose parents all ended up excluded stays
            // hidden but is still named when a shown commit has it as
            // parent (observed; excluded tips themselves do not count).
            // `--sparse` keeps every commit.
            let pull = flags & PULL != 0 || self.opts.sparse;
            let all_excl = kept.iter().all(|c| {
                self.index.get(&c.0).is_some_and(|&k| {
                    let f = self.nodes[k as usize].flags;
                    f & UNINTERESTING != 0 && f & BOTTOM == 0
                })
            });
            let node = &mut self.nodes[n as usize];
            let new_parents: Vec<ObjectId> = kept.iter().map(|c| c.0).collect();
            if new_parents != node.parents {
                if node.orig_parents.is_none() {
                    node.orig_parents = Some(node.parents.as_slice().into());
                }
                node.parents = new_parents;
                node.same = kept.iter().map(|c| c.1).collect();
            }
            node.flags &= !(TREESAME | KEEP | DROPPED | STANDS);
            let id = node.id;
            if kept.is_empty() {
                if treesame && !pull {
                    node.flags |= TREESAME | DROPPED;
                    simp.insert(n, None);
                } else {
                    simp.insert(n, Some(id));
                }
            } else if (flags & (STOP | TREESAME) == STOP | TREESAME
                || (flags & TREESAME != 0 && all_excl))
                && kept.len() > 1
                && !pull
            {
                node.flags |= TREESAME | DROPPED | STANDS;
                simp.insert(n, Some(id));
            } else if let Some(c) = single.filter(|_| treesame && !pull) {
                node.flags |= TREESAME | DROPPED;
                simp.insert(n, Some(c.0));
            } else {
                if treesame {
                    node.flags |= TREESAME | KEEP;
                }
                simp.insert(n, Some(id));
            }
        }
    }

    /// Generation numbers of all commits read (a root is 1, else one more
    /// than the largest of its parents), from the parents as read.
    fn generations(&self) -> Vec<u32> {
        let n = self.nodes.len();
        let mut gens = vec![0u32; n];
        let mut stack: Vec<u32> = Vec::new();
        for start in 0..n as u32 {
            if gens[start as usize] != 0 {
                continue;
            }
            stack.push(start);
            while let Some(&u) = stack.last() {
                let node = &self.nodes[u as usize];
                let mut best = 0u32;
                let mut pending = false;
                for p in &node.parents {
                    if let Some(&pn) = self.index.get(p) {
                        let g = gens[pn as usize];
                        if g == 0 {
                            stack.push(pn);
                            pending = true;
                        } else {
                            best = best.max(g);
                        }
                    }
                }
                if !pending {
                    gens[u as usize] = best + 1;
                    stack.pop();
                }
            }
        }
        gens
    }

    /// `a` is an ancestor of `b` in the simplified graph.
    ///
    /// `gens` holds generation numbers ([`Walk::generations`]): a commit
    /// with a lower number than `a` cannot reach it.
    fn is_ancestor(&self, a: &ObjectId, b: &ObjectId, gens: &[u32]) -> bool {
        let floor = self.index.get(a).map_or(0, |&n| gens[n as usize]);
        let mut stack = vec![*b];
        let mut seen = HashSet::new();
        while let Some(c) = stack.pop() {
            if c == *a {
                return true;
            }
            let Some(&cn) = self.index.get(&c) else {
                continue;
            };
            if gens[cn as usize] <= floor {
                continue;
            }
            if seen.insert(cn) {
                stack.extend(self.nodes[cn as usize].parents.iter().copied());
            }
        }
        false
    }
}

#[cfg(test)]
#[path = "simplify_tests.rs"]
mod tests;
