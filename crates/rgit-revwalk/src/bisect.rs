// SPDX-License-Identifier: MIT
//! Choosing the commit to test next in a bisection
//! (Documentation/git-bisect-lk2009.adoc, "Bisection algorithm" and "Skip
//! algorithm"; Documentation/rev-list-options.adoc, "Bisection Helpers").
//!
//! The candidates are the commits `rev-list <bad> --not <good>...` lists,
//! in that order. Each candidate gets a weight: the number of candidates it
//! reaches (itself included). The best commit to test splits the candidates
//! in two halves of similar size: it maximises `min(weight, all - weight)`,
//! its "distance".
//!
//! The list is processed oldest first (the reverse of the walk order). The
//! weights are found in two steps. Roots of the candidate graph weigh 1,
//! merges are counted by walking their ancestry. Then the rest is filled in
//! pass by pass: a commit whose only candidate parent has a weight gets
//! that weight plus one. As soon as a merge or a commit filled in this way
//! lies halfway (`|2 * weight - all| <= 1`), it is the answer; otherwise
//! the commit with the largest distance wins, the oldest on a tie.
//!
//! With `find_all` every distance is computed and the candidates come back
//! sorted by distance (largest first), then by object id.
//!
//! Merges that history simplification found TREESAME (only listed with
//! `--sparse` or `--full-history`) stay in the graph but do not count:
//! they are not part of `all`, add nothing to the weight of a commit that
//! reaches them, pass their parent's weight on unchanged and are never
//! chosen or listed (observed with the reference `rev-list --bisect-all`).

use std::collections::HashMap;

use rgit_hash::ObjectId;

/// A candidate with its parents among the candidates.
#[derive(Debug, Clone)]
pub struct Candidate {
    pub id: ObjectId,
    /// Indices into the candidate list.
    pub parents: Vec<usize>,
    /// A TREESAME merge: kept for the graph, but not counted.
    pub treesame: bool,
}

/// Build the candidate list from the walk's output (`list`, in walk order)
/// and the parents of each commit (`--first-parent` keeps only the first).
pub fn candidates(
    list: &[ObjectId],
    mut parents: impl FnMut(&ObjectId) -> Vec<ObjectId>,
    first_parent: bool,
) -> Vec<Candidate> {
    let index: HashMap<ObjectId, usize> = list.iter().enumerate().map(|(i, id)| (*id, i)).collect();
    list.iter()
        .map(|id| {
            let mut ps = parents(id);
            if first_parent {
                ps.truncate(1);
            }
            let mut idx: Vec<usize> = Vec::new();
            for p in &ps {
                if let Some(&i) = index.get(p)
                    && !idx.contains(&i)
                {
                    idx.push(i);
                }
            }
            Candidate {
                id: *id,
                parents: idx,
                treesame: false,
            }
        })
        .collect()
}

/// The candidates of a finished walk as `rev-list --bisect` counts them:
/// `shown` are the commits the walk listed. Path limiting with the
/// default history simplification keeps the commits it hid in the list,
/// linked through their simplified parents: they do not count, but where
/// the search for a commit halfway stops depends on them (observed with
/// the reference `rev-list --bisect-vars`). With `full_history` or
/// `simplify_merges` the listed commits with their rewritten parents are
/// the graph. Listed merges found TREESAME do not count either.
pub fn from_walk<S: crate::walk::CommitSource>(
    walk: &crate::walk::Walk<S>,
    shown: &[ObjectId],
    first_parent: bool,
    simplify_merges: bool,
) -> Vec<Candidate> {
    // `--simplify-merges` rebuilds the list: only the commits it shows
    // remain, linked through their rewritten parents.
    let hidden_too = !simplify_merges;
    let collected = if hidden_too {
        walk.collected_sorted()
    } else {
        // Hidden merges that stand for themselves stay in the list.
        let all = walk.simplified_sorted();
        if all.len() > shown.len() {
            all
        } else {
            Vec::new()
        }
    };
    let list = if collected.is_empty() {
        shown
    } else {
        &collected[..]
    };
    let listed: std::collections::HashSet<&ObjectId> = shown.iter().collect();
    let mut cands = candidates(
        list,
        |id| {
            if hidden_too {
                walk.simplified_parents(id)
            } else {
                walk.parents(id)
            }
            .map(<[ObjectId]>::to_vec)
            .unwrap_or_default()
        },
        first_parent,
    );
    let n = cands.len();
    for c in &mut cands {
        c.treesame = !listed.contains(&c.id)
            || match walk.is_treesame_merge_at_walk(&c.id) {
                Some(t) => t,
                None => walk.is_treesame_merge(&c.id) || walk.was_treesame_merge(&c.id),
            }
            || walk.is_treesame_root(&c.id);
    }
    let mut cands = if hidden_too {
        topo_stable(cands)
    } else {
        cands
    };
    if simplify_merges {
        // The hidden commits the rewriting dropped still stand between a
        // commit and the start of history.
        for i in 0..n {
            if cands[i].parents.is_empty() && walk.reaches_root(&cands[i].id) {
                cands.push(Candidate {
                    id: cands[i].id,
                    parents: Vec::new(),
                    treesame: true,
                });
                let j = cands.len() - 1;
                cands[i].parents.push(j);
            }
        }
    }
    // Parents `--remove-empty` cut are still parents of the commit.
    for i in 0..n {
        let id = cands[i].id;
        for p in walk
            .cut_parents(&id)
            .into_iter()
            .take(if first_parent { 1 } else { usize::MAX })
        {
            if walk.is_uninteresting(&p) {
                continue;
            }
            cands.push(Candidate {
                id: p,
                parents: Vec::new(),
                treesame: true,
            });
            let j = cands.len() - 1;
            cands[i].parents.push(j);
        }
    }
    cands
}

/// The candidates with every commit after all the commits that have it
/// as a parent, otherwise in the given order.
fn topo_stable(cands: Vec<Candidate>) -> Vec<Candidate> {
    let n = cands.len();
    let mut pending = vec![0usize; n];
    for c in &cands {
        for &p in &c.parents {
            pending[p] += 1;
        }
    }
    let mut ready: std::collections::BinaryHeap<std::cmp::Reverse<usize>> = (0..n)
        .filter(|&i| pending[i] == 0)
        .map(std::cmp::Reverse)
        .collect();
    let mut new_index = vec![0usize; n];
    let mut order = Vec::with_capacity(n);
    while let Some(std::cmp::Reverse(i)) = ready.pop() {
        new_index[i] = order.len();
        order.push(i);
        for &p in &cands[i].parents {
            pending[p] -= 1;
            if pending[p] == 0 {
                ready.push(std::cmp::Reverse(p));
            }
        }
    }
    if order.len() != n {
        return cands;
    }
    order
        .iter()
        .map(|&i| {
            let c = &cands[i];
            Candidate {
                id: c.id,
                parents: c.parents.iter().map(|&p| new_index[p]).collect(),
                treesame: c.treesame,
            }
        })
        .collect()
}

/// The result of [`find`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Bisection {
    /// Index of the commit to test (`None` when there are no candidates).
    pub best: Option<usize>,
    /// The weight of every candidate (0 where it was not computed).
    pub weights: Vec<i64>,
}

/// The number of candidates that count (all but the TREESAME merges).
pub fn counted(cands: &[Candidate]) -> usize {
    cands.iter().filter(|c| !c.treesame).count()
}

/// `min(weight, all - weight)`.
pub fn distance(weight: i64, all: usize) -> i64 {
    weight.min(all as i64 - weight)
}

fn halfway(weight: i64, all: i64) -> bool {
    (2 * weight - all).abs() <= 1
}

/// The number of counted candidates `start` reaches, itself included.
fn count_reachable(cands: &[Candidate], start: usize, mark: &mut [u32], stamp: u32) -> usize {
    let mut stack = vec![start];
    mark[start] = stamp;
    let mut n = 0;
    while let Some(i) = stack.pop() {
        if !cands[i].treesame {
            n += 1;
        }
        for &p in &cands[i].parents {
            if mark[p] != stamp {
                mark[p] = stamp;
                stack.push(p);
            }
        }
    }
    n
}

/// Compute the weights and choose the commit to test. Without `find_all`
/// the search stops at the first commit halfway.
pub fn find(cands: &[Candidate], find_all: bool) -> Bisection {
    let all = counted(cands);
    let alli = all as i64;
    // -1: a commit with one parent, to be filled in; -2: a merge.
    let mut weights: Vec<i64> = vec![0; cands.len()];
    let mut counted_n = 0usize;
    for (i, c) in cands.iter().enumerate() {
        weights[i] = match c.parents.len() {
            0 => {
                if c.treesame {
                    0
                } else {
                    counted_n += 1;
                    1
                }
            }
            1 => -1,
            _ => -2,
        };
    }
    let mut mark = vec![0u32; cands.len()];
    let mut stamp = 0;
    let done = |weights: &[i64], best: usize| Bisection {
        best: Some(best),
        weights: weights.to_vec(),
    };
    // Oldest first: the reverse of the walk order.
    for (i, c) in cands.iter().enumerate().rev() {
        if weights[i] != -2 {
            continue;
        }
        stamp += 1;
        let w = count_reachable(cands, i, &mut mark, stamp) as i64;
        weights[i] = w;
        if !find_all && !c.treesame && halfway(w, alli) {
            return done(&weights, i);
        }
        counted_n += 1;
    }
    while counted_n < all {
        let mut changed = false;
        for (i, c) in cands.iter().enumerate().rev() {
            if weights[i] != -1 {
                continue;
            }
            let pw = weights[c.parents[0]];
            if pw < 0 {
                continue;
            }
            let w = pw + i64::from(!c.treesame);
            weights[i] = w;
            changed = true;
            if !c.treesame {
                counted_n += 1;
            }
            if !find_all && !c.treesame && halfway(w, alli) {
                return done(&weights, i);
            }
        }
        if !changed {
            break;
        }
    }
    // The first commit of the oldest-first list stands unless a commit
    // that counts is better (a distance below zero is no better).
    let mut best = if cands.is_empty() {
        None
    } else {
        Some(cands.len() - 1)
    };
    let mut best_dist = -1i64;
    for i in (0..cands.len()).rev() {
        if cands[i].treesame {
            continue;
        }
        let d = weights[i].min(alli - weights[i]);
        if d > best_dist {
            best_dist = d;
            best = Some(i);
        }
    }
    Bisection { best, weights }
}

/// The counted candidates sorted by distance (largest first), then by
/// object id (`--bisect-all`).
pub fn sorted(cands: &[Candidate], weights: &[i64]) -> Vec<usize> {
    let all = counted(cands);
    let mut order: Vec<usize> = (0..cands.len()).filter(|&i| !cands[i].treesame).collect();
    order.sort_by(|&a, &b| {
        distance(weights[b], all)
            .cmp(&distance(weights[a], all))
            .then_with(|| cands[a].id.cmp(&cands[b].id))
    });
    order
}

/// The estimated number of steps left for `all` candidates
/// (`bisect_steps`): `n - 1` or `n`, where `2^n <= all < 2^(n+1)`, the
/// larger one when `all` exceeds `2^n` by more than a third of `2^n`.
pub fn estimate_steps(all: usize) -> usize {
    if all < 3 {
        return 0;
    }
    let n = usize::BITS as usize - 1 - all.leading_zeros() as usize;
    let e = 1usize << n;
    let x = all - e;
    if e < 3 * x { n } else { n - 1 }
}

/// The values `--bisect-vars` prints for the chosen commit of weight
/// `weight` among `all` candidates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Vars {
    pub nr: i64,
    pub good: i64,
    pub bad: i64,
    pub all: usize,
    pub steps: usize,
}

impl Vars {
    pub fn new(weight: i64, all: usize) -> Vars {
        let good = all as i64 - weight - 1;
        let bad = weight - 1;
        Vars {
            nr: good.max(bad),
            good,
            bad,
            all,
            steps: estimate_steps(all),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgit_hash::HashKind;

    fn id(n: u8) -> ObjectId {
        let mut b = [0u8; 20];
        b[19] = n;
        ObjectId::from_bytes(HashKind::Sha1, &b).unwrap()
    }

    /// A linear history of `n` commits, newest first.
    fn linear(n: u8) -> Vec<Candidate> {
        let list: Vec<ObjectId> = (1..=n).rev().map(id).collect();
        candidates(
            &list,
            |c| {
                let k = c.as_bytes()[19];
                if k > 1 { vec![id(k - 1)] } else { vec![] }
            },
            false,
        )
    }

    #[test]
    fn steps() {
        let expect = [
            (1, 0),
            (2, 0),
            (3, 1),
            (5, 1),
            (6, 2),
            (10, 2),
            (11, 3),
            (21, 3),
            (22, 4),
            (42, 4),
            (43, 5),
            (85, 5),
            (86, 6),
            (170, 6),
            (171, 7),
        ];
        for (all, steps) in expect {
            assert_eq!(estimate_steps(all), steps, "{all}");
        }
    }

    #[test]
    fn linear_midpoints() {
        // (length, chosen commit number, oldest = 1)
        for (n, want) in [
            (1, 1),
            (2, 1),
            (3, 2),
            (4, 2),
            (5, 2),
            (6, 3),
            (9, 4),
            (16, 8),
        ] {
            let c = linear(n);
            let b = find(&c, false);
            assert_eq!(c[b.best.unwrap()].id, id(want), "{n}");
        }
    }

    #[test]
    fn treesame_commits_do_not_count() {
        // 5 -> 4 -> 3 -> 2 -> 1, with 1 and 2 hidden (TREESAME): three
        // commits count, and 3 is found halfway while the weights are
        // passed on (with only 3..5 listed, 4 would be chosen).
        let mut c = linear(5);
        for x in &mut c[3..] {
            x.treesame = true;
        }
        assert_eq!(counted(&c), 3);
        let b = find(&c, false);
        assert_eq!(c[b.best.unwrap()].id, id(3));
        let full = find(&c, true);
        assert_eq!(full.weights, vec![3, 2, 1, 0, 0]);
        let order: Vec<ObjectId> = sorted(&c, &full.weights)
            .into_iter()
            .map(|i| c[i].id)
            .collect();
        assert_eq!(order, vec![id(3), id(4), id(5)]);
        let mut plain = linear(5);
        plain.truncate(3);
        plain[2].parents.clear();
        assert_eq!(plain[find(&plain, false).best.unwrap()].id, id(4));
    }

    #[test]
    fn treesame_merge_is_never_chosen() {
        // 4 -> 3 (TREESAME merge of 2 and 1) -> 2 -> 1, 3 -> 1.
        let mut c = linear(4);
        c[1].parents.push(3);
        c[1].treesame = true;
        let full = find(&c, true);
        assert_eq!(counted(&c), 3);
        assert_eq!(full.weights, vec![3, 2, 2, 1]);
        assert!(!sorted(&c, &full.weights).contains(&1));
        assert_ne!(find(&c, false).best, Some(1));
    }

    #[test]
    fn vars() {
        assert_eq!(
            Vars::new(4, 9),
            Vars {
                nr: 4,
                good: 4,
                bad: 3,
                all: 9,
                steps: 2
            }
        );
        assert_eq!(Vars::new(1, 1).good, -1);
    }
}
