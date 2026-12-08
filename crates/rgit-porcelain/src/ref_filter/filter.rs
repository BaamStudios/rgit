// SPDX-License-Identifier: MIT
//! Which references a listing shows (Documentation/for-each-ref-options.adoc,
//! ref-reachability-filters.adoc): name patterns, `--points-at` and the
//! reachability filters `--[no-]merged` and `--[no-]contains`.

use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_pathspec::wildmatch::{WildmatchFlags, wildmatch};

use super::RefObjects;
use super::eval::RefItem;
use super::messages as msg;
use crate::{Error, Result};

/// A reachability filter option.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Which {
    /// `--merged`: references whose commit the given commit reaches.
    Merged,
    /// `--no-merged`: references whose commit it does not reach.
    NoMerged,
    /// `--contains`: references whose commit reaches the given commit.
    Contains,
    /// `--no-contains`: references whose commit does not reach it.
    NoContains,
}

/// The filters, resolved to objects (`points_at`) and commits (the
/// others). Empty lists filter nothing; several commits of one option
/// combine like git's: any of them.
#[derive(Clone, Debug, Default)]
pub struct Filters {
    /// `--points-at`: the reference, a tag in its chain of tags or the
    /// object at its end is one of these.
    pub points_at: Vec<ObjectId>,
    /// `--merged`.
    pub merged: Vec<ObjectId>,
    /// `--no-merged`.
    pub no_merged: Vec<ObjectId>,
    /// `--contains`.
    pub contains: Vec<ObjectId>,
    /// `--no-contains`.
    pub no_contains: Vec<ObjectId>,
}

impl Filters {
    /// Whether a reachability filter is set (only references to commits
    /// can pass then).
    #[must_use]
    pub fn by_commit(&self) -> bool {
        !(self.merged.is_empty()
            && self.no_merged.is_empty()
            && self.contains.is_empty()
            && self.no_contains.is_empty())
    }

    /// Adds the commit `id` (tags peeled) to the filter `which`.
    ///
    /// # Errors
    /// `id` does not peel to a commit: the type of the object it peels to,
    /// `None` when that is missing.
    pub fn add<O: RefObjects + ?Sized>(
        &mut self,
        objects: &O,
        which: Which,
        id: ObjectId,
    ) -> std::result::Result<(), Option<ObjectKind>> {
        let peeled = objects.peel(&id).unwrap_or(id);
        match objects.kind(&peeled) {
            Some(ObjectKind::Commit) => {}
            other => return Err(other),
        }
        match which {
            Which::Merged => self.merged.push(peeled),
            Which::NoMerged => self.no_merged.push(peeled),
            Which::Contains => self.contains.push(peeled),
            Which::NoContains => self.no_contains.push(peeled),
        }
        Ok(())
    }
}

/// Whether the reference at `oid`, one of the tags it points to (in a
/// chain of tags) or the object at the end of the chain is one of
/// `points`.
pub fn points_at_any<O: RefObjects + ?Sized>(
    objects: &O,
    oid: &ObjectId,
    points: &[ObjectId],
) -> bool {
    let mut cur = *oid;
    for _ in 0..64 {
        if points.contains(&cur) {
            return true;
        }
        match objects.read(&cur) {
            Some((ObjectKind::Tag, data)) => {
                match rgit_object::Tag::parse(objects.hash(), &data)
                    .ok()
                    .and_then(|t| t.object().ok())
                {
                    Some(next) => cur = next,
                    None => return false,
                }
            }
            _ => return false,
        }
    }
    false
}

/// Reachability for `--[no-]contains` and `--[no-]merged`, with the
/// answers for every commit seen kept across references.
pub struct Reach<'a, O: RefObjects + ?Sized> {
    objects: &'a O,
    contains: Memo,
    no_contains: Memo,
    /// Commits reachable from the `--merged` commits.
    merged: Option<Reached>,
    no_merged: Option<Reached>,
}

/// Whether commits reach one of `targets`.
struct Memo {
    targets: Vec<ObjectId>,
    known: rgit_hash::OidMap<bool>,
    /// The lowest generation number of the targets (`Some(None)`: some
    /// target has none): commits below it cannot reach any of them.
    min_gen: Option<Option<u64>>,
}

fn parents<O: RefObjects + ?Sized>(objects: &O, id: &ObjectId) -> Option<Vec<ObjectId>> {
    if let Some(p) = objects.commit_parents(id) {
        return Some(p);
    }
    match objects.read(id)? {
        (ObjectKind::Commit, data) => rgit_object::Commit::parse(objects.hash(), &data)
            .ok()?
            .parents()
            .ok(),
        _ => None,
    }
}

impl Memo {
    fn new(targets: &[ObjectId]) -> Memo {
        Memo {
            targets: targets.to_vec(),
            known: Default::default(),
            min_gen: None,
        }
    }

    /// Whether `tip` reaches a target; `Err` names a commit that cannot be
    /// read.
    fn reaches<O: RefObjects + ?Sized>(
        &mut self,
        objects: &O,
        tip: ObjectId,
    ) -> std::result::Result<bool, ObjectId> {
        let min_gen = *self.min_gen.get_or_insert_with(|| {
            self.targets
                .iter()
                .map(|t| objects.commit_generation(t))
                .try_fold(u64::MAX, |m, g| g.map(|g| m.min(g)))
        });
        let mut stack: Vec<(ObjectId, Option<Vec<ObjectId>>)> = vec![(tip, None)];
        while let Some((id, ps)) = stack.pop() {
            if self.known.contains_key(&id) {
                continue;
            }
            if self.targets.contains(&id) {
                self.known.insert(id, true);
                continue;
            }
            match ps {
                None => {
                    if let (Some(low), Some(g)) = (min_gen, objects.commit_generation(&id)) {
                        if g < low {
                            self.known.insert(id, false);
                            continue;
                        }
                    }
                    let ps = parents(objects, &id).ok_or(id)?;
                    let pending: Vec<ObjectId> = ps
                        .iter()
                        .filter(|p| !self.known.contains_key(p))
                        .copied()
                        .collect();
                    stack.push((id, Some(ps)));
                    stack.extend(pending.into_iter().map(|p| (p, None)));
                }
                Some(ps) => {
                    let v = ps.iter().any(|p| self.known.get(p) == Some(&true));
                    self.known.insert(id, v);
                }
            }
        }
        Ok(self.known.get(&tip) == Some(&true))
    }
}

/// The commits reachable from some bases, found as far as the questions
/// asked need: with a commit-graph the walk goes down generation by
/// generation, only as deep as the oldest commit asked about (a commit
/// cannot reach one of a higher generation).
struct Reached {
    bases: Vec<ObjectId>,
    lazy: Option<Lazy>,
    /// Every ancestor, when a commit is not in the graph.
    full: Option<rgit_hash::OidSet>,
}

struct Lazy {
    seen: Vec<u64>,
    queue: std::collections::BinaryHeap<(u64, u32)>,
    parents: Vec<u32>,
}

impl Lazy {
    fn mark(&mut self, pos: u32, generation: u64) {
        let (w, b) = (pos as usize / 64, pos % 64);
        if self.seen[w] >> b & 1 == 0 {
            self.seen[w] |= 1 << b;
            self.queue.push((generation, pos));
        }
    }

    /// Whether the commit at `pos` (generation `generation`) is reached.
    fn contains<O: RefObjects + ?Sized>(&mut self, objects: &O, pos: u32, generation: u64) -> bool {
        while self.queue.peek().is_some_and(|&(g, _)| g >= generation) {
            let (_, p) = self.queue.pop().expect("peeked");
            self.parents.clear();
            if objects.graph_parents_at(p, &mut self.parents) {
                for k in 0..self.parents.len() {
                    let q = self.parents[k];
                    let (w, b) = (q as usize / 64, q % 64);
                    if self.seen[w] >> b & 1 == 0 {
                        if let Some(g) = objects.graph_generation_at(q) {
                            self.mark(q, g);
                        }
                    }
                }
            }
        }
        self.seen[pos as usize / 64] >> (pos % 64) & 1 == 1
    }
}

impl Reached {
    fn new<O: RefObjects + ?Sized>(objects: &O, bases: &[ObjectId]) -> Reached {
        let mut lazy = None;
        let len = objects.graph_len();
        let positions: Option<Vec<u32>> = bases.iter().map(|b| objects.graph_position(b)).collect();
        if let Some(positions) = positions.filter(|_| len > 0) {
            let mut l = Lazy {
                seen: vec![0; (len as usize).div_ceil(64)],
                queue: Default::default(),
                parents: Vec::new(),
            };
            for p in positions {
                if let Some(g) = objects.graph_generation_at(p) {
                    l.mark(p, g);
                }
            }
            lazy = Some(l);
        }
        Reached {
            bases: bases.to_vec(),
            lazy,
            full: None,
        }
    }

    fn contains<O: RefObjects + ?Sized>(&mut self, objects: &O, commit: &ObjectId) -> bool {
        if let Some(l) = &mut self.lazy {
            if let Some(pos) = objects.graph_position(commit) {
                if let Some(g) = objects.graph_generation_at(pos) {
                    return l.contains(objects, pos, g);
                }
            }
        }
        let bases = &self.bases;
        self.full
            .get_or_insert_with(|| ancestors(objects, bases))
            .contains(commit)
    }
}

/// Every commit reachable from `tips` (unreadable commits end the walk).
fn ancestors<O: RefObjects + ?Sized>(objects: &O, tips: &[ObjectId]) -> rgit_hash::OidSet {
    let mut seen = rgit_hash::OidSet::default();
    let mut todo = tips.to_vec();
    while let Some(id) = todo.pop() {
        if !seen.insert(id) {
            continue;
        }
        todo.extend(parents(objects, &id).unwrap_or_default());
    }
    seen
}

impl<'a, O: RefObjects + ?Sized> Reach<'a, O> {
    /// The reachability state for the commit filters of `f` (the
    /// histories of the `--[no-]merged` commits are walked here).
    pub fn new(objects: &'a O, f: &Filters) -> Reach<'a, O> {
        Reach {
            objects,
            contains: Memo::new(&f.contains),
            no_contains: Memo::new(&f.no_contains),
            merged: (!f.merged.is_empty()).then(|| Reached::new(objects, &f.merged)),
            no_merged: (!f.no_merged.is_empty()).then(|| Reached::new(objects, &f.no_merged)),
        }
    }

    /// Whether the reference at `oid` passes; only references to commits
    /// (after peeling tags) do.
    ///
    /// # Errors
    /// A commit of its history cannot be read (`failed to check
    /// reachability`, after two diagnostics naming the commit).
    pub fn passes(&mut self, oid: &ObjectId) -> Result<bool> {
        let Some(commit) = self.objects.peel(oid) else {
            return Ok(false);
        };
        if self.objects.kind(&commit) != Some(ObjectKind::Commit) {
            return Ok(false);
        }
        let objects = self.objects;
        let failed = |id: ObjectId| {
            let hex = id.to_hex();
            Error::fatal(msg::REACHABILITY_FAILED).with_diagnostics(vec![
                crate::Diagnostic::error(msg::could_not_read(&hex)),
                crate::Diagnostic::error(msg::could_not_parse_commit(&hex)),
            ])
        };
        if !self.contains.targets.is_empty()
            && !self.contains.reaches(objects, commit).map_err(failed)?
        {
            return Ok(false);
        }
        if !self.no_contains.targets.is_empty()
            && self.no_contains.reaches(objects, commit).map_err(failed)?
        {
            return Ok(false);
        }
        if self
            .merged
            .as_mut()
            .is_some_and(|m| !m.contains(objects, &commit))
        {
            return Ok(false);
        }
        if self
            .no_merged
            .as_mut()
            .is_some_and(|m| m.contains(objects, &commit))
        {
            return Ok(false);
        }
        Ok(true)
    }
}

/// Whether `name` matches one of `patterns` the way `for-each-ref` matches
/// them: a literal prefix ending at a `/`, or a glob whose `*` does not
/// cross `/`. `icase`: ignoring ASCII case.
#[must_use]
pub fn matches_any<P: AsRef<str>>(patterns: &[P], name: &str, icase: bool) -> bool {
    patterns.iter().any(|p| {
        let p = p.as_ref();
        let (p, n) = if icase {
            (
                std::borrow::Cow::Owned(p.to_ascii_lowercase()),
                std::borrow::Cow::Owned(name.to_ascii_lowercase()),
            )
        } else {
            (
                std::borrow::Cow::Borrowed(p),
                std::borrow::Cow::Borrowed(name),
            )
        };
        if let Some(rest) = n.strip_prefix(&*p) {
            if rest.is_empty() || p.ends_with('/') || rest.starts_with('/') {
                return true;
            }
        }
        p.contains(['*', '?', '[', '\\'])
            && wildmatch(
                &rgit_bstr::to_bytes(&p),
                &rgit_bstr::to_bytes(&n),
                WildmatchFlags::PATHNAME,
            )
    })
}

/// Which references a listing takes, by name.
#[derive(Clone, Copy, Debug, Default)]
pub struct Selection<'p> {
    /// Patterns (see [`matches_any`]); empty: every reference.
    pub patterns: &'p [String],
    /// `--exclude` patterns.
    pub excludes: &'p [String],
    /// `--ignore-case` for the patterns.
    pub ignore_case: bool,
    /// `--start-after=<marker>`: only names after the marker.
    pub start_after: Option<&'p str>,
    /// `--include-root-refs`: `HEAD` and the other root references too.
    pub include_root_refs: bool,
}

/// What [`Select`] hands out.
#[derive(Debug, Clone)]
pub enum Listed {
    /// A reference that passes the name patterns and the filters.
    Ref(RefItem),
    /// A matching reference that is not readable or has the null id: git
    /// warns `ignoring broken ref <name>`.
    Broken(String),
    /// A matching reference whose name breaks the rules: git warns with
    /// [`rgit_refs::messages::ignoring_broken_name`].
    BadName(String),
}

/// The references of a store that pass a [`Selection`] and [`Filters`],
/// in name order (byte order), read as the iteration goes.
pub struct Select<'a, O: RefObjects + ?Sized> {
    refs: rgit_refs::files::RefIter<'a>,
    selection: Selection<'a>,
    objects: &'a O,
    filters: Filters,
    reach: Reach<'a, O>,
}

impl<'a, O: RefObjects + ?Sized> Select<'a, O> {
    /// Starts listing the references of `store`.
    ///
    /// # Errors
    /// `packed-refs` cannot be read.
    pub fn new(
        store: &'a rgit_refs::files::FilesStore,
        objects: &'a O,
        selection: Selection<'a>,
        filters: Filters,
    ) -> Result<Select<'a, O>> {
        let opts = rgit_refs::IterOptions {
            prefix: String::new(),
            include_root_refs: selection.include_root_refs,
        };
        let refs = store.refs(&opts).map_err(|e| Error::fatal(e.to_string()))?;
        Ok(Select {
            refs,
            selection,
            objects,
            reach: Reach::new(objects, &filters),
            filters,
        })
    }

    fn named(&self, name: &str) -> bool {
        self.selection.patterns.is_empty()
            || matches_any(self.selection.patterns, name, self.selection.ignore_case)
    }
}

impl<O: RefObjects + ?Sized> Iterator for Select<'_, O> {
    type Item = Result<Listed>;

    fn next(&mut self) -> Option<Result<Listed>> {
        loop {
            let entry = match self.refs.next()? {
                Ok(e) => e,
                Err(e) => return Some(Err(Error::fatal(e.to_string()))),
            };
            let r = match entry {
                rgit_refs::IterItem::Ref(r) => r,
                rgit_refs::IterItem::Broken(n) => {
                    if self.named(&n) {
                        return Some(Ok(Listed::Broken(n)));
                    }
                    continue;
                }
                rgit_refs::IterItem::BadName(n) => {
                    if self.named(&n) {
                        return Some(Ok(Listed::BadName(n)));
                    }
                    continue;
                }
            };
            let Some(oid) = r.oid else { continue };
            // Special refs are not root refs (gitglossary(7), "special ref").
            if matches!(r.name.as_str(), "FETCH_HEAD" | "MERGE_HEAD") {
                continue;
            }
            if oid.is_null() {
                if self.named(&r.name) {
                    return Some(Ok(Listed::Broken(r.name)));
                }
                continue;
            }
            let sel = self.selection;
            if !self.named(&r.name) || matches_any(sel.excludes, &r.name, sel.ignore_case) {
                continue;
            }
            if sel
                .start_after
                .is_some_and(|marker| r.name.as_bytes() <= marker.as_bytes())
            {
                continue;
            }
            if !self.filters.points_at.is_empty()
                && !points_at_any(self.objects, &oid, &self.filters.points_at)
            {
                continue;
            }
            if self.filters.by_commit() {
                match self.reach.passes(&oid) {
                    Ok(true) => {}
                    Ok(false) => continue,
                    Err(e) => return Some(Err(e)),
                }
            }
            let symref = match r.target {
                rgit_refs::Target::Symbolic(t) => Some(t),
                rgit_refs::Target::Object(_) => None,
            };
            return Some(Ok(Listed::Ref(RefItem {
                name: r.name,
                oid,
                symref,
                peeled: match r.peeled {
                    rgit_refs::Peeled::Tag(p) => Some(p),
                    rgit_refs::Peeled::NotTag => Some(oid),
                    rgit_refs::Peeled::Unknown => None,
                },
            })));
        }
    }
}
