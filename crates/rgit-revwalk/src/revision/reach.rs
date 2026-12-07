// SPDX-License-Identifier: MIT
//! Reachability queries between commits (Documentation/git-merge-base.adoc):
//! merge bases of several commits, octopus merge bases, independent
//! commits, is-ancestor, and ahead/behind counts.
//!
//! All functions take commit ids (callers peel tags first). Results do not
//! depend on commit dates being monotonic: dates only order the walks.

use std::collections::{BinaryHeap, HashMap};

use rgit_hash::ObjectId;

use super::{Error, Resolver};

/// The generation of a commit without one (outside the commit-graph).
const GEN_INFINITY: u64 = u64::MAX;
const PAINT_P1: u8 = 1;
const PAINT_P2: u8 = 2;
const PAINT_STALE: u8 = 4;
const PAINT_RESULT: u8 = 8;

/// What [`Resolver::paint_down_to_common`] found.
pub(crate) struct PaintWalk {
    /// Common ancestors that did not turn stale, in the order found.
    pub result: Vec<ObjectId>,
    /// Commits taken from the queue.
    pub steps: usize,
    flags: HashMap<ObjectId, u8>,
}

impl PaintWalk {
    fn flags(&self, oid: &ObjectId) -> u8 {
        self.flags.get(oid).copied().unwrap_or(0)
    }
}

impl Resolver<'_> {
    /// The best common ancestors of `one` and any of `twos`
    /// (`git merge-base --all <one> <two>...`): the merge bases of `one`
    /// and a hypothetical merge of all `twos`. Newest commit first, like
    /// git prints them.
    pub fn merge_bases_many(
        &self,
        one: &ObjectId,
        twos: &[ObjectId],
    ) -> Result<Vec<ObjectId>, Error> {
        Ok(self.merge_bases_many_steps(one, twos)?.0)
    }

    /// [`Self::merge_bases_many`] that also returns the number of commits
    /// each paint-down walk took from its queue, in walk order (git reports
    /// them as the trace2 data `paint_down_to_common/steps`): one walk for
    /// the candidates, and one per candidate to drop redundant ones when
    /// no candidate has a generation number.
    pub fn merge_bases_many_steps(
        &self,
        one: &ObjectId,
        twos: &[ObjectId],
    ) -> Result<(Vec<ObjectId>, Vec<usize>), Error> {
        if twos.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        if twos.contains(one) {
            return Ok((vec![*one], Vec::new()));
        }
        let walk = self.paint_down_to_common(one, twos, 0)?;
        let mut steps = vec![walk.steps];
        let candidates = walk.result;
        let bases = if candidates.len() < 2 {
            candidates
        } else {
            let mut gens = Vec::with_capacity(candidates.len());
            for c in &candidates {
                gens.push(self.walk_generation(c)?);
            }
            if gens.iter().all(|g| *g == GEN_INFINITY) {
                self.remove_redundant_by_painting(&candidates, &gens, &mut steps)?
            } else {
                self.remove_redundant(candidates)?
            }
        };
        Ok((self.sort_newest_first(bases)?, steps))
    }

    /// The generation number a paint-down walk orders `oid` by
    /// ([`GEN_INFINITY`] without a commit-graph entry).
    fn walk_generation(&self, oid: &ObjectId) -> Result<u64, Error> {
        if self.repo.objects.is_shallow(oid) {
            return Ok(GEN_INFINITY);
        }
        Ok(self
            .repo
            .objects
            .commit_summary(oid)?
            .map_or(GEN_INFINITY, |c| c.generation))
    }

    /// Drop the candidates reachable from another one by painting each of
    /// them against the others: a candidate the others reach is redundant,
    /// as is every other candidate it reaches.
    fn remove_redundant_by_painting(
        &self,
        candidates: &[ObjectId],
        gens: &[u64],
        steps: &mut Vec<usize>,
    ) -> Result<Vec<ObjectId>, Error> {
        let mut redundant = vec![false; candidates.len()];
        for i in 0..candidates.len() {
            if redundant[i] {
                continue;
            }
            let mut others = Vec::new();
            let mut idx = Vec::new();
            let mut min_gen = gens[i];
            for j in 0..candidates.len() {
                if j != i && !redundant[j] {
                    others.push(candidates[j]);
                    idx.push(j);
                    min_gen = min_gen.min(gens[j]);
                }
            }
            if others.is_empty() {
                continue;
            }
            let walk = self.paint_down_to_common(&candidates[i], &others, min_gen)?;
            steps.push(walk.steps);
            if walk.flags(&candidates[i]) & PAINT_P2 != 0 {
                redundant[i] = true;
            }
            for (o, j) in others.iter().zip(idx) {
                if walk.flags(o) & PAINT_P1 != 0 {
                    redundant[j] = true;
                }
            }
        }
        Ok(candidates
            .iter()
            .zip(redundant)
            .filter(|(_, r)| !r)
            .map(|(c, _)| *c)
            .collect())
    }

    /// Paint `one` PARENT1 and `twos` PARENT2 and walk their ancestry
    /// ("paint down to common", `Documentation/technical/paint-down-to-common.adoc`)
    /// until no unpainted common ancestor can turn up any more. The queue
    /// is ordered by generation number (commits outside the commit-graph
    /// first), then commit date, then insertion; a commit is queued at most
    /// once at a time. A popped commit with both colours is a result and
    /// paints its ancestors STALE. The walk ends when only stale commits
    /// are queued, when a popped commit is below `min_gen` (if not 0), or,
    /// once no commit without a generation number is queued, when no
    /// queued non-stale commit carries one of the two colours.
    pub(crate) fn paint_down_to_common(
        &self,
        one: &ObjectId,
        twos: &[ObjectId],
        min_gen: u64,
    ) -> Result<PaintWalk, Error> {
        struct Node {
            flags: u8,
            gen_: u64,
            time: u64,
            parents: Option<Vec<ObjectId>>,
            queued: bool,
        }
        #[derive(Default)]
        struct Counts {
            nonstale: usize,
            p1: usize,
            p2: usize,
            infinite: usize,
        }
        impl Counts {
            fn adjust(&mut self, flags: u8, add: bool) {
                let d = |v: &mut usize| {
                    if add {
                        *v += 1;
                    } else {
                        *v -= 1;
                    }
                };
                if flags & PAINT_STALE == 0 {
                    d(&mut self.nonstale);
                    if flags & PAINT_P1 != 0 {
                        d(&mut self.p1);
                    }
                    if flags & PAINT_P2 != 0 {
                        d(&mut self.p2);
                    }
                }
            }
        }
        let mut nodes: HashMap<ObjectId, Node> = HashMap::new();
        let mut heap: BinaryHeap<(u64, u64, u64, ObjectId)> = BinaryHeap::new();
        let mut counter = u64::MAX;
        let mut counts = Counts::default();

        // Add `f` to the colours of `oid`; queue it unless it is queued.
        let mut paint = |r: &Self,
                         oid: ObjectId,
                         f: u8,
                         nodes: &mut HashMap<ObjectId, Node>,
                         heap: &mut BinaryHeap<(u64, u64, u64, ObjectId)>,
                         counts: &mut Counts|
         -> Result<(), Error> {
            if let std::collections::hash_map::Entry::Vacant(e) = nodes.entry(oid) {
                let gen_ = r.walk_generation(&oid)?;
                let (time, parents) = r.walk_info(&oid)?.unwrap_or((0, Vec::new()));
                e.insert(Node {
                    flags: 0,
                    gen_,
                    time,
                    parents: Some(parents),
                    queued: false,
                });
            }
            let n = nodes.get_mut(&oid).expect("inserted");
            let old = n.flags;
            n.flags |= f;
            if n.queued {
                counts.adjust(old, false);
                counts.adjust(n.flags, true);
            } else {
                n.queued = true;
                counts.adjust(n.flags, true);
                if n.gen_ == GEN_INFINITY {
                    counts.infinite += 1;
                }
                counter -= 1;
                heap.push((n.gen_, n.time, counter, oid));
            }
            Ok(())
        };
        paint(self, *one, PAINT_P1, &mut nodes, &mut heap, &mut counts)?;
        for t in twos {
            if nodes.get(t).is_some_and(|n| n.flags & PAINT_P2 != 0) {
                continue;
            }
            paint(self, *t, PAINT_P2, &mut nodes, &mut heap, &mut counts)?;
        }
        let mut result = Vec::new();
        let mut steps = 0;
        while counts.nonstale > 0 {
            let Some((_, _, _, oid)) = heap.pop() else {
                break;
            };
            let n = nodes.get_mut(&oid).expect("queued commits are known");
            n.queued = false;
            counts.adjust(n.flags, false);
            if n.gen_ == GEN_INFINITY {
                counts.infinite -= 1;
            }
            if min_gen != 0 && n.gen_ < min_gen {
                break;
            }
            steps += 1;
            let mut f = n.flags & (PAINT_P1 | PAINT_P2 | PAINT_STALE);
            if f == PAINT_P1 | PAINT_P2 {
                if n.flags & PAINT_RESULT == 0 {
                    n.flags |= PAINT_RESULT;
                    result.push(oid);
                }
                f |= PAINT_STALE;
            }
            let parents = n.parents.take().unwrap_or_default();
            for p in &parents {
                if nodes.get(p).is_some_and(|pn| pn.flags & f == f) {
                    continue;
                }
                paint(self, *p, f, &mut nodes, &mut heap, &mut counts)?;
            }
            if let Some(n) = nodes.get_mut(&oid) {
                n.parents = Some(parents);
            }
            // With only commits from the commit-graph queued, the queue
            // pops every commit after all of its descendants: once one
            // colour is gone, no new common ancestor can appear.
            if counts.infinite == 0 && (counts.p1 == 0 || counts.p2 == 0) {
                break;
            }
        }
        result.retain(|o| nodes.get(o).is_some_and(|n| n.flags & PAINT_STALE == 0));
        Ok(PaintWalk {
            result,
            steps,
            flags: nodes.into_iter().map(|(k, n)| (k, n.flags)).collect(),
        })
    }

    /// The best common ancestors of all `commits` for an n-way merge
    /// (`git merge-base --octopus --all`), newest first.
    pub fn octopus_merge_bases(&self, commits: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        let Some((first, rest)) = commits.split_first() else {
            return Ok(Vec::new());
        };
        let mut result = vec![*first];
        for c in rest {
            let mut next: Vec<ObjectId> = Vec::new();
            for r in &result {
                for b in self.merge_bases_many(r, std::slice::from_ref(c))? {
                    if !next.contains(&b) {
                        next.push(b);
                    }
                }
            }
            result = next;
            if result.is_empty() {
                break;
            }
        }
        let result = self.remove_redundant(result)?;
        self.sort_newest_first(result)
    }

    /// The `commits` not reachable from any other of them
    /// (`git merge-base --independent`), in input order without
    /// duplicates.
    pub fn independent(&self, commits: &[ObjectId]) -> Result<Vec<ObjectId>, Error> {
        let mut unique: Vec<ObjectId> = Vec::new();
        for c in commits {
            if !unique.contains(c) {
                unique.push(*c);
            }
        }
        self.remove_redundant(unique)
    }

    /// Whether `ancestor` is reachable from (or equal to) `descendant`
    /// (`git merge-base --is-ancestor`).
    pub fn is_ancestor(&self, ancestor: &ObjectId, descendant: &ObjectId) -> Result<bool, Error> {
        self.is_ancestor_of_any(ancestor, std::slice::from_ref(descendant))
    }

    /// How many commits are reachable from `a` but not from `b` (ahead) and
    /// from `b` but not from `a` (behind): `git rev-list --left-right
    /// --count a...b`.
    ///
    /// Both sides are walked newest first and painted LEFT and RIGHT;
    /// commits with both colours pass both colours on to their parents.
    /// The walk stops once only doubly painted commits are queued; then the
    /// double colour is still carried into already visited commits, so the
    /// counts are exact even when commit dates are skewed.
    pub fn ahead_behind(&self, a: &ObjectId, b: &ObjectId) -> Result<(usize, usize), Error> {
        const LEFT: u8 = 1;
        const RIGHT: u8 = 2;
        const BOTH: u8 = LEFT | RIGHT;
        struct Node {
            flags: u8,
            time: u64,
            parents: Vec<ObjectId>,
            queued: bool,
        }
        struct State {
            nodes: HashMap<ObjectId, Node>,
            heap: BinaryHeap<(u64, u64, ObjectId)>,
            counter: u64,
            /// Queued commits that are not painted BOTH.
            single: usize,
        }
        impl State {
            fn mark(&mut self, r: &Resolver<'_>, oid: ObjectId, f: u8) -> Result<(), Error> {
                if let std::collections::hash_map::Entry::Vacant(e) = self.nodes.entry(oid) {
                    let (time, parents) = r.walk_info(&oid)?.unwrap_or((0, Vec::new()));
                    e.insert(Node {
                        flags: 0,
                        time,
                        parents,
                        queued: false,
                    });
                }
                let n = self.nodes.get_mut(&oid).expect("inserted");
                let old = n.flags;
                let new = old | f;
                if new == old {
                    return Ok(());
                }
                n.flags = new;
                if n.queued {
                    if new == BOTH {
                        self.single -= 1;
                    }
                } else {
                    n.queued = true;
                    self.counter -= 1;
                    self.heap.push((n.time, self.counter, oid));
                    if new != BOTH {
                        self.single += 1;
                    }
                }
                Ok(())
            }
        }
        if a == b {
            return Ok((0, 0));
        }
        let mut s = State {
            nodes: HashMap::new(),
            heap: BinaryHeap::new(),
            counter: u64::MAX,
            single: 0,
        };
        s.mark(self, *a, LEFT)?;
        s.mark(self, *b, RIGHT)?;
        while let Some((_, _, oid)) = s.heap.pop() {
            let n = s.nodes.get_mut(&oid).expect("queued commits are known");
            n.queued = false;
            let f = n.flags;
            if f != BOTH {
                s.single -= 1;
            }
            let draining = s.single == 0 && f == BOTH;
            let parents = std::mem::take(&mut n.parents);
            for p in &parents {
                // Once no single colour is queued, it can never reach an
                // unvisited commit again: only visited ones need BOTH.
                if draining && s.nodes.get(p).is_none_or(|n| n.flags == BOTH) {
                    continue;
                }
                s.mark(self, *p, f)?;
            }
            s.nodes.get_mut(&oid).expect("known").parents = parents;
        }
        let mut ahead = 0;
        let mut behind = 0;
        for n in s.nodes.values() {
            match n.flags {
                LEFT => ahead += 1,
                RIGHT => behind += 1,
                _ => {}
            }
        }
        Ok((ahead, behind))
    }

    /// [`Resolver::ahead_behind`] of every `tips` entry against `base`,
    /// from one combined walk.
    ///
    /// Each commit carries a bit set naming the tips (and the base) that
    /// reach it. Commits are taken highest generation first, so every
    /// child has passed its bits on before a commit is taken. The walk
    /// ends when only commits that everything reaches are queued: they
    /// and their ancestors count for nobody. Generation numbers come from
    /// the commit-graph; a commit outside it gets one more than its
    /// highest parent, so the order is exact without a graph, too.
    ///
    /// # Errors
    /// A commit is missing or damaged; callers fall back to
    /// [`Resolver::ahead_behind`] per tip then.
    pub fn ahead_behind_many(
        &self,
        base: &ObjectId,
        tips: &[ObjectId],
    ) -> Result<Vec<(usize, usize)>, Error> {
        struct Node {
            parents: Vec<u32>,
            key: u64,
            loaded: bool,
            queued: bool,
            count: u32,
            /// Block of `Walk::bits` holding the bit set while the commit
            /// is queued ([`NO_SLOT`] otherwise).
            slot: u32,
        }
        const NO_SLOT: u32 = u32::MAX;
        struct Walk<'r, 'a> {
            r: &'r Resolver<'a>,
            ids: Vec<ObjectId>,
            index: rgit_hash::OidMap<u32>,
            nodes: Vec<Node>,
            /// Bit sets of the queued commits, `words` per block.
            bits: Vec<u64>,
            /// Blocks of `bits` free for reuse (zeroed).
            free: Vec<u32>,
            words: usize,
        }
        impl Walk<'_, '_> {
            /// The offset in `bits` of the bit set of `i`, given one first.
            fn at(&mut self, i: u32) -> usize {
                let n = &mut self.nodes[i as usize];
                if n.slot == NO_SLOT {
                    n.slot = match self.free.pop() {
                        Some(s) => s,
                        None => {
                            let s = (self.bits.len() / self.words) as u32;
                            self.bits.resize(self.bits.len() + self.words, 0);
                            s
                        }
                    };
                }
                n.slot as usize * self.words
            }

            fn intern(&mut self, id: ObjectId) -> u32 {
                if let Some(&i) = self.index.get(&id) {
                    return i;
                }
                let i = self.nodes.len() as u32;
                self.index.insert(id, i);
                self.ids.push(id);
                self.nodes.push(Node {
                    parents: Vec::new(),
                    key: 0,
                    loaded: false,
                    queued: false,
                    count: 0,
                    slot: NO_SLOT,
                });
                i
            }

            fn load(&mut self, i: u32) -> Result<(), Error> {
                if self.nodes[i as usize].loaded {
                    return Ok(());
                }
                let id = self.ids[i as usize];
                let (parents, key) = 'info: {
                    if !self.r.repo.objects.is_shallow(&id) {
                        if let Some(c) = self.r.repo.objects.commit_summary(&id)? {
                            break 'info (c.parents, c.generation);
                        }
                    }
                    match self.r.commit_info(&id)? {
                        Some(c) => (c.parents, 0),
                        None => return Err(Error::NotFound),
                    }
                };
                let parents: Vec<u32> = parents.into_iter().map(|p| self.intern(p)).collect();
                let n = &mut self.nodes[i as usize];
                n.parents = parents;
                n.key = key;
                n.loaded = true;
                Ok(())
            }

            /// The order key of `i`: the graph's generation, else one
            /// more than the highest parent.
            fn key(&mut self, i: u32) -> Result<u64, Error> {
                let mut stack = vec![i];
                while let Some(&top) = stack.last() {
                    self.load(top)?;
                    if self.nodes[top as usize].key != 0 {
                        stack.pop();
                        continue;
                    }
                    let mut max = 0;
                    let mut pending = false;
                    for k in 0..self.nodes[top as usize].parents.len() {
                        let p = self.nodes[top as usize].parents[k];
                        self.load(p)?;
                        let pk = self.nodes[p as usize].key;
                        if pk == 0 {
                            stack.push(p);
                            pending = true;
                        } else {
                            max = max.max(pk);
                        }
                    }
                    if !pending {
                        self.nodes[top as usize].key = max + 1;
                        stack.pop();
                    }
                }
                Ok(self.nodes[i as usize].key)
            }
        }

        let mut unique: Vec<ObjectId> = Vec::new();
        let mut slot: HashMap<ObjectId, usize> = HashMap::new();
        for t in tips {
            slot.entry(*t).or_insert_with(|| {
                unique.push(*t);
                unique.len() - 1
            });
        }
        // Bit 0 is the base, bit `1 + k` the unique tip `k`.
        let nbits = unique.len() + 1;
        let words = nbits.div_ceil(64);
        let mut w = Walk {
            r: self,
            ids: Vec::new(),
            index: Default::default(),
            nodes: Vec::new(),
            bits: Vec::new(),
            free: Vec::new(),
            words,
        };
        let mut heap: BinaryHeap<(u64, u32)> = BinaryHeap::new();
        let mut nonfull = 0usize;
        let seeds = std::iter::once((*base, 0usize))
            .chain(unique.iter().enumerate().map(|(k, t)| (*t, k + 1)));
        for (id, bit) in seeds {
            let i = w.intern(id);
            let key = w.key(i)?;
            let at = w.at(i) + bit / 64;
            if w.bits[at] >> (bit % 64) & 1 == 0 {
                w.bits[at] |= 1 << (bit % 64);
                w.nodes[i as usize].count += 1;
            }
            let n = &mut w.nodes[i as usize];
            if !n.queued {
                n.queued = true;
                heap.push((key, i));
            }
        }
        for &(_, i) in &heap {
            if w.nodes[i as usize].count as usize != nbits {
                nonfull += 1;
            }
        }
        let mut ahead = vec![0usize; unique.len()];
        let mut both = vec![0usize; unique.len()];
        let mut base_total = 0usize;
        let mut mine = vec![0u64; words];
        while nonfull > 0 {
            let Some((_, i)) = heap.pop() else { break };
            let iu = i as usize;
            w.nodes[iu].queued = false;
            let at = w.at(i);
            mine.copy_from_slice(&w.bits[at..at + words]);
            // The bit set is no longer needed once it is taken.
            w.bits[at..at + words].fill(0);
            w.free.push(w.nodes[iu].slot);
            w.nodes[iu].slot = NO_SLOT;
            if w.nodes[iu].count as usize != nbits {
                nonfull -= 1;
                let has_base = mine[0] & 1 == 1;
                if has_base {
                    base_total += 1;
                }
                for (wi, &word) in mine.iter().enumerate() {
                    let mut word = if wi == 0 { word & !1 } else { word };
                    while word != 0 {
                        let b = word.trailing_zeros() as usize;
                        word &= word - 1;
                        let k = wi * 64 + b - 1;
                        if has_base {
                            both[k] += 1;
                        } else {
                            ahead[k] += 1;
                        }
                    }
                }
            }
            w.load(i)?;
            for pi in 0..w.nodes[iu].parents.len() {
                let p = w.nodes[iu].parents[pi];
                let key = w.key(p)?;
                let pu = p as usize;
                let mut added = 0u32;
                let at = w.at(p);
                for (k, m) in mine.iter().enumerate() {
                    let cell = &mut w.bits[at + k];
                    let new = *cell | m;
                    added += (new ^ *cell).count_ones();
                    *cell = new;
                }
                if added == 0 {
                    continue;
                }
                let n = &mut w.nodes[pu];
                let was_full = n.count as usize == nbits;
                n.count += added;
                let now_full = n.count as usize == nbits;
                if n.queued {
                    if !was_full && now_full {
                        nonfull -= 1;
                    }
                } else {
                    n.queued = true;
                    heap.push((key, p));
                    if !now_full {
                        nonfull += 1;
                    }
                }
            }
            w.nodes[iu].parents = Vec::new();
        }
        Ok(tips
            .iter()
            .map(|t| {
                let k = slot[t];
                (ahead[k], base_total - both[k])
            })
            .collect())
    }

    /// Order commits newest first (by committer date; ties keep their
    /// order).
    fn sort_newest_first(&self, commits: Vec<ObjectId>) -> Result<Vec<ObjectId>, Error> {
        let mut keyed = Vec::with_capacity(commits.len());
        for c in commits {
            let time = self.commit_info(&c)?.map_or(0, |i| i.time);
            keyed.push((time, c));
        }
        keyed.sort_by_key(|k| std::cmp::Reverse(k.0));
        Ok(keyed.into_iter().map(|(_, c)| c).collect())
    }
}
