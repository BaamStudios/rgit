// SPDX-License-Identifier: MIT

//! Rename and directory rename detection for the merge.
//!
//! Before the tree walk, renames are detected on each side relative to
//! the base. The walk then runs on rewritten trees: the base version of a
//! renamed file and the other side's version of it move to the new path,
//! so that the walk merges the three versions there like any other path.
//! What is about the renames themselves (rename/delete, rename/rename,
//! files moved by a directory rename) is either reported here or noted
//! per path for the walk ([`Notes`]).
//!
//! The rules come from `Documentation/technical/directory-rename-detection.adoc`,
//! `Documentation/merge-strategies.adoc`, `Documentation/config/merge.adoc`
//! and differential tests against the `git` binary:
//!
//! - Only files deleted on a side are rename sources, only files added on
//!   it destinations. Exact renames are found for all sources; the
//!   similarity search only uses sources the merge needs: those the other
//!   side did not keep unchanged, and those in a directory the side removed
//!   while the other side added something to it. Before it, each needed
//!   source is compared with one destination of the same file name (the
//!   only one, or the one in the directory the exact renames out of its
//!   directory went to); sources needed only for their directory drop out
//!   once the renames found decide where that directory went. Each step
//!   fetches the contents it compares in one batch in a partial clone
//!   (t6421).
//! - A renamed file the other side changed is merged at the new path; the
//!   conflict markers then name the path on each side (`HEAD:new`).
//! - Renamed on one side, deleted on the other: rename/delete, the renamed
//!   version stays. Renamed to two different paths: rename/rename, the
//!   merged contents at both new paths (markers one character longer) and
//!   the base version at the old path. A rename onto a path the other
//!   side also added (or renamed something to) becomes an add/add of the
//!   renamed version (merged with the other side's changes) and that file.
//! - A directory counts as renamed on a side when the side removed it and
//!   the renames out of it agree on a target: the one with the most files
//!   wins, a tie is a "directory rename split". A rename `a/b/c/f` to
//!   `a/x/c/f` also counts for `a/b` to `a/x`. Paths the other side added
//!   to such a directory (by adding or renaming files) move along, to the
//!   deepest renamed directory, unless a file or directory of that side is
//!   in the way or several paths would end up at the same place.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::rc::Rc;

/// The entries of a tree, shared by the cache.
type TreeRc = Rc<TreeEntries>;

use rgit_diff::diffcore::{self, Detect, FilePair, Side};

use super::{Case, Engine, Entry, Kind, TreeEntries, classify, kind, read_tree};
use crate::{DirectoryRenames, Error, MessageKind, ObjectId, ObjectKind, Version, messages};
use rgit_object::{EntryMode, Tree, TreeEntry};

/// What the tree walk needs to know about paths that renames touched.
#[derive(Debug, Default)]
pub(super) struct Notes {
    /// The paths of the base, ours and theirs of a file merged at a path
    /// it was renamed to; they go into the conflict marker labels.
    pub labels: HashMap<Vec<u8>, [Vec<u8>; 3]>,
    /// Renamed on one side and deleted on the other: a conflict even when
    /// the renamed file is unchanged.
    pub rename_delete: HashSet<Vec<u8>>,
    /// Moved by a directory rename with `merge.directoryRenames=conflict`.
    pub location: HashSet<Vec<u8>>,
    /// Renamed on one side and moved back by the other side's directory
    /// rename, which deleted the file: a modify/delete conflict even when
    /// the file is unchanged.
    pub modify_delete: HashSet<Vec<u8>>,
    /// Of those, the ones a directory rename moved: the conflict is the
    /// move's, no modify/delete is reported.
    pub quiet_modify_delete: HashSet<Vec<u8>>,
    /// Paths where a renamed file meets a file of another type the other
    /// side has of its own: a conflict although one side kept the base.
    pub distinct_types: HashSet<Vec<u8>>,
    /// The directories that contain a noted path.
    dirs: HashSet<Vec<u8>>,
    /// Files a directory rename moved, and for each directory above them
    /// the side (1 ours, 2 theirs) that renamed the directory. When that
    /// side left such a directory as the base has it, git writes nothing
    /// of the directory but the moved files.
    pub relocated: HashSet<Vec<u8>>,
    pub relocated_in: HashMap<Vec<u8>, usize>,
    /// Per side: the directories that hold a path the side added or
    /// deleted (a rename counts for both ends).
    pub changed_dirs: [HashSet<Vec<u8>>; 2],
}

impl Notes {
    /// Whether the walk must look at `path` (without a trailing slash)
    /// itself instead of taking it from one side as a whole.
    pub fn touches(&self, path: &[u8]) -> bool {
        self.dirs.contains(path)
            || self.relocated_in.contains_key(path)
            || self.rename_delete.contains(path)
            || self.location.contains(path)
            || self.modify_delete.contains(path)
            || self.distinct_types.contains(path)
    }

    fn mark(&mut self, path: &[u8]) {
        let mut p = path;
        while let Some(i) = p.iter().rposition(|&c| c == b'/') {
            p = &p[..i];
            if !self.dirs.insert(p.to_vec()) {
                break;
            }
        }
    }
}

/// Files deleted and added on one side.
#[derive(Debug, Default)]
struct Changes {
    deleted: Vec<(Vec<u8>, Version)>,
    added: Vec<(Vec<u8>, Version)>,
    /// Paths in both lists because their type changed (a file became a
    /// symbolic link): no reason to look for renames on their own.
    typechanged: HashSet<Vec<u8>>,
    /// A deleted file that rename detection may need (see
    /// [`collect_changes`]).
    relevant: Vec<Vec<u8>>,
    /// Files all three trees agree on, met in the directories walked late.
    agreed: usize,
    /// The directories holding a file this side added, deleted or
    /// changed ("" for the top directory).
    changed_dirs: HashSet<Vec<u8>>,
}

/// The parent directory of a path ("" at the top).
fn dirname(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&c| c == b'/') {
        Some(i) => &path[..i],
        None => b"",
    }
}

fn basename(path: &[u8]) -> &[u8] {
    match path.iter().rposition(|&c| c == b'/') {
        Some(i) => &path[i + 1..],
        None => path,
    }
}

/// The directories above `path`, deepest first (not the top level).
fn ancestors(path: &[u8]) -> impl Iterator<Item = &[u8]> {
    let mut p = path;
    std::iter::from_fn(move || {
        let i = p.iter().rposition(|&c| c == b'/')?;
        p = &p[..i];
        Some(p)
    })
}

/// The directory rename of `side` (0 ours, 1 theirs) that applies to a
/// path the other side added: the deepest renamed directory above it that
/// was not split, and the new path (`None` when the other side renamed
/// the target directory away).
fn dir_rename_target<'p>(
    dirs: &[HashMap<Vec<u8>, Option<Vec<u8>>>; 2],
    side: usize,
    path: &'p [u8],
) -> Option<(&'p [u8], Option<Vec<u8>>)> {
    let (dir, t) = ancestors(path).find_map(|d| match dirs[side].get(d) {
        Some(Some(t)) => Some((d, t)),
        _ => None,
    })?;
    // A split rename of the target does not count.
    if matches!(dirs[1 - side].get(t), Some(Some(_))) {
        return Some((dir, None));
    }
    Some((dir, Some(join_path(t, &path[dir.len() + 1..]))))
}

fn join_path(dir: &[u8], rest: &[u8]) -> Vec<u8> {
    if dir.is_empty() {
        rest.to_vec()
    } else {
        [dir, b"/", rest].concat()
    }
}

const TYPE_MASK: u32 = 0o170000;

/// Why a rename source matters to the merge.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Need {
    No,
    /// The other side changed the file.
    Content,
    /// The other side added files where a directory rename of the
    /// source's directory would move them.
    Location,
}

/// Where each directory went by the exact renames directly out of it:
/// the target most of them went to (on a tie, the last one in order).
fn dir_guesses<'a>(exact: &[(&'a [u8], &'a [u8])]) -> HashMap<&'a [u8], Vec<u8>> {
    let mut votes: HashMap<&[u8], BTreeMap<&[u8], usize>> = HashMap::new();
    for (src, dst) in exact {
        let (s, d) = (dirname(src), dirname(dst));
        if s != d {
            *votes.entry(s).or_default().entry(d).or_default() += 1;
        }
    }
    votes
        .into_iter()
        .filter_map(|(dir, targets)| {
            let best = targets.values().copied().max()?;
            let t = targets.into_iter().rfind(|&(_, n)| n == best)?.0;
            Some((dir, t.to_vec()))
        })
        .collect()
}

/// The state of the rename pass: the three input trees and the edits to
/// them (`None` removes a path).
struct Pass {
    roots: [Option<ObjectId>; 3],
    edits: [BTreeMap<Vec<u8>, Option<Version>>; 3],
    /// Paths moved by a directory rename: new path to the path the side
    /// gave it (conflict marker labels use that one).
    moved: HashMap<Vec<u8>, Vec<u8>>,
    cache: HashMap<ObjectId, TreeRc>,
}

impl Engine<'_> {
    /// Whether directory renames are detected. The merges of merge bases
    /// skip them (t6423 13e; git behaves so with `true` as well).
    fn dir_renames_on(&self) -> bool {
        self.opts.directory_renames != DirectoryRenames::False && self.depth == 0
    }

    /// Finds the renames of both sides and returns the trees to merge
    /// instead of `base`, `ours` and `theirs`, or `None` when nothing was
    /// renamed.
    pub(super) fn prepare_renames(
        &mut self,
        base: &ObjectId,
        ours: &ObjectId,
        theirs: &ObjectId,
    ) -> Result<Option<[ObjectId; 3]>, Error> {
        // Without a source the merge could need (see `maybe_relevant`),
        // no rename is detected: do not walk the directories only one
        // side changed.
        if self.remembered.as_ref().is_none_or(HashMap::is_empty)
            && !maybe_relevant(self, Some(*base), Some(*ours), Some(*theirs), false)?
            && !maybe_relevant(self, Some(*base), Some(*theirs), Some(*ours), false)?
        {
            self.remember(&Default::default(), &BTreeMap::new());
            return Ok(None);
        }
        // The collection is redone once, with the renames found so far
        // known, when walking the directories only one side changed
        // brought many more paths (git then does not walk them again).
        // What the walk finds does not depend on the pairs found, so the
        // second round uses the same paths.
        let mut again = false;
        let mut changes = [Changes::default(), Changes::default()];
        let known = self.remembered.clone();
        let (before, after) =
            collect_changes(self, *base, [*ours, *theirs], known.as_ref(), &mut changes)?;
        let (changes, mut pass, added_dirs, mut renames) = loop {
            for (side, c) in changes.iter().enumerate() {
                for (p, _) in c.added.iter().chain(&c.deleted) {
                    let mut up = p.as_slice();
                    while let Some(i) = up.iter().rposition(|&c| c == b'/') {
                        up = &up[..i];
                        if !self.notes.changed_dirs[side].insert(up.to_vec()) {
                            break;
                        }
                    }
                }
            }
            if changes.iter().all(|c| c.deleted.is_empty()) {
                self.remember(&Default::default(), &BTreeMap::new());
                return Ok(None);
            }
            let mut pass = Pass {
                roots: [Some(*base), Some(*ours), Some(*theirs)],
                edits: Default::default(),
                moved: HashMap::new(),
                cache: HashMap::new(),
            };
            // Directories each side added paths to directly: only they matter
            // for directory renames of the other side. (git looks for the
            // renames out of them even when directory renames are off.)
            let mut added_dirs: [HashSet<Vec<u8>>; 2] = Default::default();
            {
                for (side, c) in changes.iter().enumerate() {
                    for (p, _) in &c.added {
                        // A file that became a link (or back) is no addition.
                        if c.typechanged.contains(p) {
                            continue;
                        }
                        let d = dirname(p);
                        if !d.is_empty() {
                            added_dirs[side].insert(d.to_vec());
                        }
                    }
                }
            }
            let mut renames: [BTreeMap<Vec<u8>, Vec<u8>>; 2] = Default::default();
            // The detection before a redo is not one git makes.
            let redoing = !again && after >= 3 * before;
            self.quiet = redoing;
            {
                let _r = rgit_trace::trace2::region("merge", "regular renames", true);
                for side in 0..2 {
                    renames[side] = self.detect_renames(
                        &mut pass,
                        side,
                        &changes[side],
                        &added_dirs[1 - side],
                    )?;
                }
            }
            self.quiet = false;
            if redoing {
                again = true;
                for side in 0..2 {
                    self.redo[side] = changes[side]
                        .relevant
                        .iter()
                        .map(|p| (p.clone(), renames[side].get(p).cloned()))
                        .collect();
                }
                self.notes.changed_dirs = Default::default();
                self.cacheable.clear();
                continue;
            }
            break (changes, pass, added_dirs, renames);
        };
        if renames.iter().all(BTreeMap::is_empty) {
            self.remember(&renames, &BTreeMap::new());
            return Ok(None);
        }
        let mut moved_by_ours = BTreeMap::new();
        if self.dir_renames_on() {
            let mut dirs: [HashMap<Vec<u8>, Option<Vec<u8>>>; 2] = Default::default();
            for side in 0..2 {
                dirs[side] =
                    self.renamed_dirs(&mut pass, side, &renames[side], &added_dirs[1 - side])?;
            }
            self.dir_renames_found = dirs.iter().any(|d| !d.is_empty());
            // Where each side's added paths would go by the other side's
            // directory renames. A path that the other side's own file
            // moves to stays (the two meet in an add/add).
            let mut wanted: [HashSet<Vec<u8>>; 2] = Default::default();
            for side in 0..2 {
                wanted[1 - side] = changes[1 - side]
                    .added
                    .iter()
                    .filter(|(p, _)| !changes[1 - side].typechanged.contains(p))
                    .filter_map(|(p, _)| match dir_rename_target(&dirs, side, p) {
                        Some((_, Some(new))) => Some(new),
                        _ => None,
                    })
                    .collect();
            }
            let mut moves: [BTreeMap<Vec<u8>, Vec<u8>>; 2] = Default::default();
            // Our paths moved by their directory renames are reported
            // first.
            for side in [1, 0] {
                moves[1 - side] = self.directory_renames(
                    &mut pass,
                    side,
                    &dirs,
                    &renames,
                    &changes[1 - side],
                    &wanted[side],
                )?;
            }
            moved_by_ours.clone_from(&moves[1]);
            for (other, m) in moves.iter().enumerate() {
                for (from, to) in m {
                    let v = pass.get(self, other + 1, from)?;
                    pass.edits[other + 1].insert(from.clone(), None);
                    pass.edits[other + 1].insert(to.clone(), v);
                    for d in renames[other].values_mut() {
                        if d == from {
                            d.clone_from(to);
                        }
                    }
                }
            }
            // A rename that a directory rename took back is none. If the
            // side that renamed the directory deleted the file, git still
            // reports a modify/delete conflict.
            for (other, r) in renames.iter_mut().enumerate() {
                let back: Vec<Vec<u8>> = r
                    .iter()
                    .filter(|(s, d)| s == d)
                    .map(|(s, _)| s.clone())
                    .collect();
                for s in back {
                    r.remove(&s);
                    if pass.get(self, 2 - other, &s)?.is_none() {
                        self.notes.modify_delete.insert(s.clone());
                        self.notes.mark(&s);
                    }
                }
            }
        }
        self.remember(&renames, &moved_by_ours);
        self.pair_renames(&mut pass, &renames)?;
        let mut out = [*base, *ours, *theirs];
        for (i, slot) in out.iter_mut().enumerate() {
            let edits = std::mem::take(&mut pass.edits[i]);
            if edits.is_empty() {
                continue;
            }
            *slot = match self.edit_tree(pass.roots[i], &edits, &mut pass.cache)? {
                Some(id) => id,
                None => self.write(ObjectKind::Tree, &[])?,
            };
        }
        Ok(Some(out))
    }

    /// Notes what the next merge of a sequence may take over from our
    /// side's renames: the remembered and the relevant sources with their
    /// final targets (or none), and the paths the other side added that
    /// our directory renames moved. A file both sides renamed the same
    /// way is left out: the next merge's base has it at the new path.
    fn remember(
        &mut self,
        renames: &[BTreeMap<Vec<u8>, Vec<u8>>; 2],
        moved_by_ours: &BTreeMap<Vec<u8>, Vec<u8>>,
    ) {
        let mut pairs = HashMap::new();
        for src in std::mem::take(&mut self.cacheable) {
            match renames[0].get(&src) {
                Some(d) if renames[1].get(&src) == Some(d) => {}
                d => {
                    pairs.insert(src, d.cloned());
                }
            }
        }
        for (from, to) in moved_by_ours {
            pairs.insert(from.clone(), Some(to.clone()));
        }
        self.new_pairs = Some(pairs);
    }

    /// Whether the side added the path in a directory only it changed and
    /// that was not walked (it is no source's business).
    fn added_unseen(&self, pass: &mut Pass, side: usize, dst: &[u8]) -> Result<bool, Error> {
        Ok(pass.get(self, side + 1, dst)?.is_some() && pass.get(self, 0, dst)?.is_none())
    }

    /// The renames of one side (0 ours, 1 theirs): source to destination.
    fn detect_renames(
        &mut self,
        pass: &mut Pass,
        side: usize,
        changes: &Changes,
        other_added_dirs: &HashSet<Vec<u8>>,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, Error> {
        let mut out = BTreeMap::new();
        // Our renames remembered from the previous merge of a sequence
        // stand for themselves: a target this side added, or no rename.
        let own = if side == 0 {
            self.remembered.take()
        } else {
            None
        };
        let redo = !self.redo[side].is_empty();
        let merged: Option<HashMap<Vec<u8>, Option<Vec<u8>>>> = redo.then(|| {
            let mut m = own.clone().unwrap_or_default();
            m.extend(self.redo[side].iter().map(|(k, v)| (k.clone(), v.clone())));
            m
        });
        let remembered = if redo { merged.as_ref() } else { own.as_ref() };
        let added: HashSet<&[u8]> = changes
            .added
            .iter()
            .filter(|(p, _)| !changes.typechanged.contains(p))
            .map(|(p, _)| p.as_slice())
            .collect();
        let mut taken: HashSet<Vec<u8>> = HashSet::new();
        let mut fresh: Vec<&(Vec<u8>, Version)> = Vec::new();
        for entry in &changes.deleted {
            let path = &entry.0;
            // A file whose type changed is neither a source nor a
            // destination of a rename.
            if changes.typechanged.contains(path) {
                continue;
            }
            match remembered.and_then(|m| m.get(path)) {
                Some(Some(dst))
                    if (redo && self.redo[side].contains_key(path)
                        || added.contains(dst.as_slice())
                        || self.added_unseen(pass, side, dst)?)
                        && !taken.contains(dst) =>
                {
                    taken.insert(dst.clone());
                    out.insert(path.clone(), dst.clone());
                    self.cacheable.push(path.clone());
                }
                Some(None) if !changes.typechanged.contains(path) => {
                    self.cacheable.push(path.clone());
                }
                _ => fresh.push(entry),
            }
        }
        self.remembered = own;
        // The sources the merge needs. Without any, nothing is detected;
        // otherwise exact renames are found for all sources and the
        // similarity search uses the needed ones. A source whose type
        // changed does not make git look for renames.
        let other = 2 - side;
        let mut relevant = Vec::with_capacity(fresh.len());
        let mut call = false;
        for (path, v) in fresh.iter().copied() {
            let theirs = pass.get(self, other, path)?;
            // Needed for the contents (the other side changed the file)
            // or only for where the other side's additions go.
            let need = if theirs != Some(*v) {
                Need::Content
            } else if pass.relevant_dir(self, side, dirname(path), other_added_dirs)? {
                Need::Location
            } else {
                Need::No
            };
            if need != Need::No && !changes.typechanged.contains(path) {
                call = true;
                if side == 0 {
                    self.cacheable.push(path.clone());
                }
            }
            relevant.push(need);
        }
        let _region = (call && !self.quiet)
            .then(|| rgit_trace::trace2::region("diff", "diffcore_rename", true));
        // Empty files are never rename sources.
        let empty = self.objects.hash_kind().empty_blob();
        let mut sources: Vec<(&(Vec<u8>, Version), Need)> = fresh
            .into_iter()
            .zip(relevant)
            .filter(|((_, v), _)| v.oid != empty)
            .collect();
        let dests: Vec<&(Vec<u8>, Version)> = changes
            .added
            .iter()
            .filter(|(p, _)| !taken.contains(p) && !changes.typechanged.contains(p))
            .collect();
        if sources.is_empty() || dests.is_empty() || sources.iter().all(|(_, r)| *r == Need::No) {
            return Ok(out);
        }

        // Exact renames: the same blob and type. Among several sources one
        // with the same file name wins, else the first.
        let mut by_oid: HashMap<ObjectId, Vec<usize>> = HashMap::new();
        for (k, ((_, v), _)) in sources.iter().enumerate() {
            by_oid.entry(v.oid).or_default().push(k);
        }
        let mut used = vec![false; sources.len()];
        let mut matched = vec![false; dests.len()];
        let mut exact = Vec::new();
        // Destinations in list order take, among the sources of the same
        // content and type not used yet (at most 100, in list order), the
        // first with the same name, else the first.
        for (di, (dpath, dv)) in dests.iter().enumerate() {
            let Some(cands) = by_oid.get(&dv.oid) else {
                continue;
            };
            let mut first = None;
            let mut named = None;
            for &k in cands.iter().take(100) {
                if used[k] || sources[k].0.1.mode & TYPE_MASK != dv.mode & TYPE_MASK {
                    continue;
                }
                first.get_or_insert(k);
                if basename(&sources[k].0.0) == basename(dpath) {
                    named = Some(k);
                    break;
                }
            }
            if let Some(k) = named.or(first) {
                used[k] = true;
                matched[di] = true;
                exact.push((sources[k].0.0.as_slice(), dpath.as_slice()));
                out.insert(sources[k].0.0.clone(), dpath.clone());
            }
        }

        let similar = |s: &Version, d: &Version| {
            s.mode & TYPE_MASK == d.mode & TYPE_MASK
                && matches!(kind(d.mode), Kind::Regular | Kind::Link)
        };

        // Files moved under the same name (gitdiffcore(7)), compared once
        // each with a higher threshold: a needed source with the one
        // destination of its name when the name is unique among the
        // remaining sources and destinations, else with the destination
        // of that name where the exact renames out of the source's
        // directory mostly went. Their contents are fetched together.
        let mut src_names: HashMap<&[u8], usize> = HashMap::new();
        for (k, ((p, _), _)) in sources.iter().enumerate() {
            if !used[k] {
                *src_names.entry(basename(p)).or_default() += 1;
            }
        }
        let mut dst_names: HashMap<&[u8], (usize, usize)> = HashMap::new();
        let mut dst_index: HashMap<&[u8], usize> = HashMap::new();
        for (di, (p, _)) in dests.iter().enumerate() {
            if !matched[di] {
                dst_names.entry(basename(p)).or_insert((di, 0)).1 += 1;
                dst_index.insert(p.as_slice(), di);
            }
        }
        let guesses = dir_guesses(&exact);
        let mut candidates: Vec<(usize, usize)> = Vec::new();
        for (k, ((path, v), need)) in sources.iter().enumerate() {
            if used[k] || *need == Need::No {
                continue;
            }
            let name = basename(path);
            let guessed = guesses
                .get(dirname(path))
                .and_then(|g| dst_index.get(join_path(g, name).as_slice()).copied());
            let unique = match (src_names.get(name), dst_names.get(name)) {
                (Some(1), Some(&(di, 1))) => Some(di),
                _ => None,
            };
            if let Some(di) = guessed.or(unique)
                && similar(v, &dests[di].1)
            {
                candidates.push((k, di));
            }
        }
        if !candidates.is_empty() {
            let ids: Vec<ObjectId> = candidates
                .iter()
                .flat_map(|&(k, di)| [sources[k].0.1.oid, dests[di].1.oid])
                .collect();
            self.objects.prefetch(&ids);
            let threshold = diffcore::same_name_threshold(self.opts.rename_score);
            for (k, di) in candidates {
                if matched[di] {
                    continue;
                }
                let a = self.read_blob(&sources[k].0.1.oid)?;
                let b = self.read_blob(&dests[di].1.oid)?;
                if diffcore::content_score(&a, &b, threshold) >= threshold {
                    used[k] = true;
                    matched[di] = true;
                    out.insert(sources[k].0.0.clone(), dests[di].0.clone());
                }
            }
        }

        // A source needed only for its location no longer is when the
        // renames found so far decide where its directory went, whatever
        // the remaining sources there turn out to be.
        let mut counts: HashMap<&[u8], HashMap<&[u8], usize>> = HashMap::new();
        for (src, dst) in &out {
            let (mut s, mut d) = (dirname(src), dirname(dst));
            while !s.is_empty() && s != d {
                *counts.entry(s).or_default().entry(d).or_default() += 1;
                if d.is_empty() || basename(s) != basename(d) {
                    break;
                }
                (s, d) = (dirname(s), dirname(d));
            }
        }
        let mut left: HashMap<&[u8], usize> = HashMap::new();
        for (k, ((p, _), need)) in sources.iter().enumerate() {
            if !used[k] && *need != Need::No {
                *left.entry(dirname(p)).or_default() += 1;
            }
        }
        let mut no_more = Vec::new();
        for (k, ((p, _), need)) in sources.iter().enumerate() {
            if used[k] || *need != Need::Location {
                continue;
            }
            let dir = dirname(p);
            let Some(targets) = counts.get(dir) else {
                continue;
            };
            let mut n: Vec<usize> = targets.values().copied().collect();
            n.sort_unstable_by(|a, b| b.cmp(a));
            let (first, second) = (n[0], n.get(1).copied().unwrap_or(0));
            if first > second + left.get(dir).copied().unwrap_or(0) {
                no_more.push(k);
            }
        }
        for k in no_more {
            sources[k].1 = Need::No;
        }

        // The similarity search: the remaining needed sources against all
        // remaining destinations, fetched together unless there are too
        // many to compare.
        let mut pairs: Vec<FilePair<()>> = Vec::new();
        for (k, ((path, v), need)) in sources.iter().enumerate() {
            if *need != Need::No && !used[k] && kind(v.mode) != Kind::Gitlink {
                pairs.push(FilePair::new(Some(side_of(path, v)), None));
            }
        }
        if pairs.is_empty() {
            return Ok(out);
        }
        let nsrc = pairs.len();
        let open: Vec<usize> = (0..dests.len())
            .filter(|&di| !matched[di] && kind(dests[di].1.mode) != Kind::Gitlink)
            .collect();
        for di in open {
            let (path, v) = dests[di];
            pairs.push(FilePair::new(None, Some(side_of(path, v))));
        }
        let ndst = pairs.len() - nsrc;
        let limit = self.opts.rename_limit as u128;
        if ndst > 0 && (limit == 0 || (nsrc as u128) * (ndst as u128) <= limit * limit) {
            let ids: Vec<ObjectId> = pairs
                .iter()
                .filter_map(|p| p.one.as_ref().or(p.two.as_ref()))
                .filter(|s| matches!(kind(s.mode), Kind::Regular | Kind::Link))
                .map(|s| s.oid)
                .collect();
            self.objects.prefetch(&ids);
        }
        let dopts = diffcore::Options {
            detect: Detect::Renames,
            rename_score: self.opts.rename_score,
            rename_limit: self.opts.rename_limit,
            rename_empty: false,
            same_name: false,
            ..diffcore::Options::default()
        };
        let contents = |s: &Side<()>| self.read_blob(&s.oid).unwrap_or_default();
        let (found, report) = diffcore::run(pairs, &dopts, &contents);
        if let Some(n) = report.rename_limit_needed {
            self.rename_limit_needed = Some(self.rename_limit_needed.map_or(n, |m| m.max(n)));
        }
        for p in found {
            if p.status == diffcore::Status::Renamed
                && let (Some(a), Some(b)) = (p.one, p.two)
            {
                out.insert(a.path, b.path);
            }
        }
        Ok(out)
    }

    /// The directories `side` (0 ours, 1 theirs) renamed, among those
    /// where that matters ([`Pass::relevant_dir`]): old to new, `None`
    /// when split.
    fn renamed_dirs(
        &mut self,
        pass: &mut Pass,
        side: usize,
        renames: &BTreeMap<Vec<u8>, Vec<u8>>,
        other_added_dirs: &HashSet<Vec<u8>>,
    ) -> Result<HashMap<Vec<u8>, Option<Vec<u8>>>, Error> {
        // Votes per removed directory for its new place.
        let mut votes: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, usize>> = BTreeMap::new();
        for (src, dst) in renames {
            let (mut s, mut d) = (dirname(src), dirname(dst));
            while !s.is_empty() && s != d {
                // Only a directory the other side added files to itself
                // counts (not one above or below it).
                if other_added_dirs.contains(s) && !pass.is_dir(self, side + 1, s)? {
                    *votes
                        .entry(s.to_vec())
                        .or_default()
                        .entry(d.to_vec())
                        .or_default() += 1;
                }
                if d.is_empty() || basename(s) != basename(d) {
                    break;
                }
                (s, d) = (dirname(s), dirname(d));
            }
        }
        // `None`: split between several targets.
        let mut renamed: HashMap<Vec<u8>, Option<Vec<u8>>> = HashMap::new();
        for (dir, targets) in votes {
            let best = targets.values().copied().max().unwrap_or(0);
            let mut winners = targets.into_iter().filter(|&(_, n)| n == best);
            let first = winners.next().map(|(t, _)| t);
            if winners.next().is_some() {
                self.clean = false;
                let text = messages::directory_rename_split(&dir);
                self.message(vec![dir.clone()], MessageKind::DirectoryRenameSplit, text);
                renamed.insert(dir, None);
            } else {
                renamed.insert(dir, first);
            }
        }
        Ok(renamed)
    }

    /// The directory renames of `side` (0 ours, 1 theirs), applied to the
    /// paths the other side added: returns where they move.
    fn directory_renames(
        &mut self,
        pass: &mut Pass,
        side: usize,
        dirs: &[HashMap<Vec<u8>, Option<Vec<u8>>>; 2],
        renames: &[BTreeMap<Vec<u8>, Vec<u8>>; 2],
        other_changes: &Changes,
        own_targets: &HashSet<Vec<u8>>,
    ) -> Result<BTreeMap<Vec<u8>, Vec<u8>>, Error> {
        let mut moves = BTreeMap::new();
        let renamed = &dirs[side];
        if renamed.is_empty() {
            return Ok(moves);
        }
        let other = 1 - side;
        let (this_label, other_label) = if side == 0 {
            (self.labels.ours, self.labels.theirs)
        } else {
            (self.labels.theirs, self.labels.ours)
        };
        let renamed_from: HashMap<&[u8], &[u8]> = renames[other]
            .iter()
            .map(|(s, d)| (d.as_slice(), s.as_slice()))
            .collect();
        let mut targets: BTreeMap<Vec<u8>, Vec<Vec<u8>>> = BTreeMap::new();
        // A file that became a symbolic link (or back) is not an addition
        // a directory rename moves.
        let mut added: Vec<&Vec<u8>> = other_changes
            .added
            .iter()
            .map(|(p, _)| p)
            .filter(|p| !other_changes.typechanged.contains(*p))
            .collect();
        added.sort();
        for path in added {
            if own_targets.contains(path) {
                continue;
            }
            match dir_rename_target(dirs, side, path) {
                None => {}
                Some((dir, None)) => {
                    // The other side renamed the target away.
                    let t = renamed[dir].clone().unwrap_or_default();
                    let text = messages::directory_rename_skipped(dir, &t, path);
                    self.message(
                        vec![dir.to_vec(), path.clone(), t],
                        MessageKind::DirectoryRenameSkipped,
                        text,
                    );
                }
                Some((_, Some(new))) => targets.entry(new).or_default().push(path.clone()),
            }
        }
        for (new, paths) in targets {
            let refs: Vec<&[u8]> = paths.iter().map(Vec::as_slice).collect();
            let mut msg_paths = vec![new.clone()];
            msg_paths.extend(paths.iter().cloned());
            // In the way: a file or directory of the other side, or of the
            // base unless the path is the rename of that very file.
            let back =
                paths.len() == 1 && renamed_from.get(paths[0].as_slice()) == Some(&new.as_slice());
            if pass.get_any(self, other + 1, &new)? || (!back && pass.get_any(self, 0, &new)?) {
                self.clean = false;
                let text = messages::file_in_the_way(&new, &refs);
                self.message(msg_paths, MessageKind::FileInTheWay, text);
                continue;
            }
            if paths.len() > 1 {
                self.clean = false;
                let text = messages::directory_rename_collision(&new, &refs);
                self.message(msg_paths, MessageKind::DirectoryRenameCollision, text);
                continue;
            }
            let path = &paths[0];
            let from = renamed_from.get(path.as_slice()).copied();
            if self.opts.directory_renames == DirectoryRenames::Conflict {
                let text = messages::file_location(path, from, other_label, this_label, &new);
                self.message(msg_paths, MessageKind::DirectoryRenameSuggested, text);
                self.notes.location.insert(new.clone());
                self.notes.mark(&new);
            } else {
                let text = messages::path_updated(path, from, other_label, this_label, &new);
                self.message(msg_paths, MessageKind::PathUpdated, text);
            }
            // Both sides may move a file to the same place (an add/add):
            // each side's label keeps the path that side gave its file.
            match self.notes.labels.get_mut(&new) {
                Some(labels) => labels[other + 1].clone_from(path),
                None => {
                    let mut labels = [path.clone(), path.clone(), path.clone()];
                    labels[0].clone_from(&new);
                    labels[side + 1].clone_from(&new);
                    self.notes.labels.insert(new.clone(), labels);
                }
            }
            pass.moved.insert(new.clone(), path.clone());
            self.notes.relocated.insert(new.clone());
            // A file that goes back to a path the renaming side has too
            // leaves the directories as they are.
            let mut up = new.as_slice();
            let there = pass.get(self, side + 1, &new)?.is_some();
            while !there && let Some(i) = up.iter().rposition(|&c| c == b'/') {
                up = &up[..i];
                self.notes
                    .relocated_in
                    .entry(up.to_vec())
                    .or_insert(side + 1);
            }
            moves.insert(path.clone(), new);
        }
        Ok(moves)
    }

    /// Rewrites the trees for the renames of both sides and reports the
    /// conflicts that are about renames.
    fn pair_renames(
        &mut self,
        pass: &mut Pass,
        renames: &[BTreeMap<Vec<u8>, Vec<u8>>; 2],
    ) -> Result<(), Error> {
        let mut sources: Vec<&Vec<u8>> = renames[0].keys().chain(renames[1].keys()).collect();
        sources.sort();
        sources.dedup();
        // Whether the other side has its own file at a rename target,
        // before any rename moves something there.
        let mut collides = HashMap::new();
        for (side, r) in renames.iter().enumerate() {
            for (src, dst) in r {
                let same = renames[1 - side].get(src) == Some(dst);
                let other_has = pass.get(self, 2 - side, dst)?.is_some();
                collides.insert((side, src.clone()), other_has && !same && src != dst);
            }
        }
        for src in sources {
            let base = pass.get(self, 0, src)?;
            match (renames[0].get(src), renames[1].get(src)) {
                (Some(d1), Some(d2)) if d1 == d2 => {
                    pass.edits[0].insert(src.clone(), None);
                    pass.edits[0].insert(d1.clone(), base);
                }
                (Some(d1), Some(d2)) => self.rename_rename(pass, src, d1, d2, base)?,
                (Some(d), None) => {
                    let collide = collides[&(0, src.clone())];
                    self.one_sided(pass, 0, src, d, base, collide)?;
                }
                (None, Some(d)) => {
                    let collide = collides[&(1, src.clone())];
                    self.one_sided(pass, 1, src, d, base, collide)?;
                }
                (None, None) => {}
            }
        }
        Ok(())
    }

    /// A file renamed on one side only (`side` 0 ours, 1 theirs).
    fn one_sided(
        &mut self,
        pass: &mut Pass,
        side: usize,
        src: &[u8],
        dst: &[u8],
        base: Entry,
        collide: bool,
    ) -> Result<(), Error> {
        let (x, y) = (side + 1, 2 - side);
        // A different type on the other side is a new file there.
        let theirs = pass.get(self, y, src)?;
        let other = theirs.filter(|v| base.is_none_or(|b| kind(b.mode) == kind(v.mode)));
        let retyped = theirs.is_some() && other.is_none();
        pass.edits[0].insert(src.to_vec(), None);
        if retyped
            && collide
            && let Some(theirs_dst) = pass.get(self, y, dst)?
        {
            // The other side turned the file into another type and added
            // a file at the new path: that file is the other side's
            // version of the renamed one (the old path keeps what the
            // other side put there). One of another type than the
            // renamed file is a plain collision.
            if base.is_some_and(|b| kind(b.mode) != kind(theirs_dst.mode)) {
                pass.edits[0].insert(dst.to_vec(), base);
                self.notes.distinct_types.insert(dst.to_vec());
                self.notes.mark(dst);
                return Ok(());
            }
            let mut paths = [src.to_vec(), src.to_vec(), src.to_vec()];
            paths[x] = pass.moved.get(dst).map_or(dst, Vec::as_slice).to_vec();
            paths[y] = dst.to_vec();
            self.notes.labels.insert(dst.to_vec(), paths);
            pass.edits[0].insert(dst.to_vec(), base);
            pass.edits[y].insert(dst.to_vec(), Some(theirs_dst));
            return Ok(());
        }
        let Some(other) = other else {
            // Deleted on the other side.
            let (renamed_in, deleted_in) = if side == 0 {
                (self.labels.ours, self.labels.theirs)
            } else {
                (self.labels.theirs, self.labels.ours)
            };
            // Where the other side put another type of file, the merge
            // reports a modify/delete conflict at the new path instead.
            if !retyped {
                let text = messages::rename_delete(src, dst, renamed_in, deleted_in);
                self.message(
                    vec![dst.to_vec(), src.to_vec()],
                    MessageKind::RenameDelete,
                    text,
                );
            }
            if collide && !retyped {
                // The other side's own file at the target meets the
                // renamed one there.
                let (o, t) = (pass.get(self, 1, dst)?, pass.get(self, 2, dst)?);
                self.conflict(dst.to_vec(), meet_stages(o, t));
            }
            if !collide {
                pass.edits[0].insert(dst.to_vec(), base);
                if retyped {
                    self.notes.modify_delete.insert(dst.to_vec());
                    if pass.moved.contains_key(dst) {
                        self.notes.quiet_modify_delete.insert(dst.to_vec());
                    }
                } else {
                    self.notes.rename_delete.insert(dst.to_vec());
                }
                self.notes.mark(dst);
            }
            return Ok(());
        };
        pass.edits[y].insert(src.to_vec(), None);
        let mut paths = [src.to_vec(), src.to_vec(), src.to_vec()];
        paths[x] = pass.moved.get(dst).map_or(dst, Vec::as_slice).to_vec();
        let before = self.notes.labels.insert(dst.to_vec(), paths);
        if !collide {
            pass.edits[0].insert(dst.to_vec(), base);
            pass.edits[y].insert(dst.to_vec(), Some(other));
            return Ok(());
        }
        // The other side has its own file at `dst`: the renamed version,
        // merged with the other side's changes, meets it there.
        let mine = pass.get(self, x, dst)?;
        let (o, t) = if side == 0 {
            (mine, Some(other))
        } else {
            (Some(other), mine)
        };
        let merged = match classify(base, o, t) {
            Case::Take(v) => v,
            Case::Both(Kind::Regular) => {
                let (o, t) = (o.expect("both sides"), t.expect("both sides"));
                // Reported at the old path; markers one longer, as they
                // may end up inside the add/add conflict markers.
                let labels = self.notes.labels.get(dst).cloned();
                let saved = labels.and_then(|l| self.notes.labels.insert(src.to_vec(), l));
                self.extra_marker = 1;
                self.quiet_conflict = true;
                let r = self.merge_regular(src, base, o, t);
                self.extra_marker = 0;
                self.quiet_conflict = false;
                match saved {
                    Some(l) => self.notes.labels.insert(src.to_vec(), l),
                    None => self.notes.labels.remove(src),
                };
                let (v, clean) = r?;
                if !clean {
                    let text = messages::rename_collision(src, dst);
                    self.message(
                        vec![dst.to_vec(), src.to_vec()],
                        MessageKind::RenameCollision,
                        text,
                    );
                }
                Some(v)
            }
            _ => mine,
        };
        match before {
            Some(l) => self.notes.labels.insert(dst.to_vec(), l),
            None => self.notes.labels.remove(dst),
        };
        // The other side's own file is the renamed version, byte for byte:
        // there is no add/add. What the other side changed at the old path
        // reaches the new one only when ours renamed (git drops it, but
        // still reports a conflict, when theirs renamed).
        let merged = if mine.is_some() && pass.get(self, y, dst)? == mine {
            let merged = if side == 1 { mine } else { merged };
            pass.edits[y].insert(dst.to_vec(), merged);
            merged
        } else {
            merged
        };
        pass.edits[x].insert(dst.to_vec(), merged);
        Ok(())
    }

    /// A file renamed to different paths on the two sides.
    fn rename_rename(
        &mut self,
        pass: &mut Pass,
        src: &[u8],
        d1: &[u8],
        d2: &[u8],
        base: Entry,
    ) -> Result<(), Error> {
        let o = pass.get(self, 1, d1)?;
        let t = pass.get(self, 2, d2)?;
        let (mut mo, mut mt) = (o, t);
        if let (Some(ov), Some(tv)) = (o, t)
            && kind(ov.mode) == Kind::Regular
            && kind(tv.mode) == Kind::Regular
            && base.is_some_and(|b| kind(b.mode) == Kind::Regular)
        {
            self.notes
                .labels
                .insert(src.to_vec(), [src.to_vec(), d1.to_vec(), d2.to_vec()]);
            self.extra_marker = 1;
            self.quiet_conflict = true;
            self.binary_conflict = false;
            let r = self.merge_regular(src, base, ov, tv);
            self.extra_marker = 0;
            self.quiet_conflict = false;
            self.notes.labels.remove(src);
            let merged = r?.0;
            // Unmerged binary files keep each side's version.
            if !std::mem::take(&mut self.binary_conflict) {
                (mo, mt) = (Some(merged), Some(merged));
            }
        }
        let text = messages::rename_rename(src, d1, self.labels.ours, d2, self.labels.theirs);
        self.message(
            vec![src.to_vec(), d1.to_vec(), d2.to_vec()],
            MessageKind::RenameRename,
            text,
        );
        self.conflict(src.to_vec(), [base, None, None]);
        // A file the other side has at a target stays in the index there.
        // Files of other types there are moved aside by the walk.
        let (t_at_d1, o_at_d2) = (pass.get(self, 2, d1)?, pass.get(self, 1, d2)?);
        self.conflict(d1.to_vec(), meet_stages(mo, t_at_d1));
        self.conflict(d2.to_vec(), meet_stages(o_at_d2, mt));
        pass.edits[0].insert(src.to_vec(), None);
        pass.edits[1].insert(d1.to_vec(), mo);
        pass.edits[2].insert(d2.to_vec(), mt);
        Ok(())
    }

    /// Applies `edits` (paths below `root`) and writes the changed trees.
    fn edit_tree(
        &self,
        root: Option<ObjectId>,
        edits: &BTreeMap<Vec<u8>, Option<Version>>,
        cache: &mut HashMap<ObjectId, TreeRc>,
    ) -> Result<Option<ObjectId>, Error> {
        // By name and whether it is a directory: a file may take the name
        // of a directory that is still there (the tree walk sorts it out).
        let mut entries: BTreeMap<(Vec<u8>, bool), Version> = match root {
            Some(id) => cached_tree(self, cache, &id)?
                .iter()
                .map(|(n, v)| ((n.to_vec(), kind(v.mode) == Kind::Tree), v))
                .collect(),
            None => BTreeMap::new(),
        };
        let mut sub: BTreeMap<Vec<u8>, BTreeMap<Vec<u8>, Option<Version>>> = BTreeMap::new();
        for (path, v) in edits {
            match path.iter().position(|&c| c == b'/') {
                Some(i) => {
                    sub.entry(path[..i].to_vec())
                        .or_default()
                        .insert(path[i + 1..].to_vec(), *v);
                }
                None => match v {
                    Some(v) => {
                        entries.insert((path.clone(), false), *v);
                    }
                    None => {
                        entries.remove(&(path.clone(), false));
                    }
                },
            }
        }
        for (name, e) in sub {
            let key = (name, true);
            let old = entries.get(&key).map(|v| v.oid);
            match self.edit_tree(old, &e, cache)? {
                Some(id) => {
                    let mode = super::MODE_TREE;
                    entries.insert(key, Version { mode, oid: id });
                }
                None => {
                    entries.remove(&key);
                }
            }
        }
        if entries.is_empty() {
            return Ok(None);
        }
        let mut tree = Tree {
            entries: entries
                .into_iter()
                .map(|((name, _), v)| TreeEntry::new(EntryMode::from_bits(v.mode), name, v.oid))
                .collect(),
        };
        tree.sort();
        Ok(Some(self.write(ObjectKind::Tree, &tree.serialize())?))
    }
}

impl Pass {
    /// The entry at `path` in tree `which` (0 base, 1 ours, 2 theirs) as
    /// edited so far; directories count as absent.
    fn get(&mut self, e: &Engine<'_>, which: usize, path: &[u8]) -> Result<Entry, Error> {
        if let Some(v) = self.edits[which].get(path) {
            return Ok(*v);
        }
        Ok(self
            .lookup(e, which, path)?
            .filter(|v| kind(v.mode) != Kind::Tree))
    }

    /// Whether anything (file or directory) is at `path` in tree `which`.
    fn get_any(&mut self, e: &Engine<'_>, which: usize, path: &[u8]) -> Result<bool, Error> {
        if let Some(v) = self.edits[which].get(path) {
            return Ok(v.is_some());
        }
        Ok(self.lookup(e, which, path)?.is_some())
    }

    /// Whether a rename of `dir` by `side` (0 ours, 1 theirs) can matter:
    /// the side removed it, and the other side added paths to it or to a
    /// directory above it that the side removed too.
    fn relevant_dir(
        &mut self,
        e: &Engine<'_>,
        side: usize,
        dir: &[u8],
        other_added: &HashSet<Vec<u8>>,
    ) -> Result<bool, Error> {
        let mut d = dir;
        while !d.is_empty() {
            if self.is_dir(e, side + 1, d)? {
                return Ok(false);
            }
            if other_added.contains(d) {
                return Ok(true);
            }
            d = dirname(d);
        }
        Ok(false)
    }

    /// Whether `path` is a directory in the unedited tree `which`.
    fn is_dir(&mut self, e: &Engine<'_>, which: usize, path: &[u8]) -> Result<bool, Error> {
        Ok(self
            .lookup(e, which, path)?
            .is_some_and(|v| kind(v.mode) == Kind::Tree))
    }

    fn lookup(&mut self, e: &Engine<'_>, which: usize, path: &[u8]) -> Result<Entry, Error> {
        let Some(mut tree) = self.roots[which] else {
            return Ok(None);
        };
        let mut parts = path.split(|&c| c == b'/').peekable();
        while let Some(name) = parts.next() {
            let entries = cached_tree(e, &mut self.cache, &tree)?;
            let Some((_, v)) = entries.iter().find(|(n, _)| *n == name) else {
                return Ok(None);
            };
            if parts.peek().is_none() {
                return Ok(Some(v));
            }
            if kind(v.mode) != Kind::Tree {
                return Ok(None);
            }
            tree = v.oid;
        }
        Ok(None)
    }
}

/// The index stages of two files meeting at one path: of different types,
/// the regular file (or both) moves aside and loses its stage here.
fn meet_stages(o: Entry, t: Entry) -> [Entry; 3] {
    let (Some(ov), Some(tv)) = (o, t) else {
        return [None, o, t];
    };
    let (ko, kt) = (kind(ov.mode), kind(tv.mode));
    if ko == kt {
        return [None, o, t];
    }
    let move_o = ko == Kind::Regular || kt != Kind::Regular;
    let move_t = kt == Kind::Regular || ko != Kind::Regular;
    [None, o.filter(|_| !move_o), t.filter(|_| !move_t)]
}

/// 32-bit FNV-1 of `bytes`.
fn fnv1(bytes: &[u8]) -> u32 {
    bytes.iter().fold(0x811c_9dc5_u32, |h, &c| {
        h.wrapping_mul(0x0100_0193) ^ u32::from(c)
    })
}

fn cached_tree(
    e: &Engine<'_>,
    cache: &mut HashMap<ObjectId, TreeRc>,
    id: &ObjectId,
) -> Result<TreeRc, Error> {
    if let Some(v) = cache.get(id) {
        return Ok(Rc::clone(v));
    }
    let v = Rc::new(read_tree(e.objects, id)?);
    cache.insert(*id, Rc::clone(&v));
    Ok(v)
}

fn side_of(path: &[u8], v: &Version) -> Side<()> {
    Side {
        path: path.to_vec(),
        mode: v.mode,
        oid: v.oid,
        extra: (),
    }
}

/// The directories walked after the normal walk (see [`collect_changes`]),
/// kept in the iteration order of a string-keyed hash table with 64
/// buckets at first, growing four-fold beyond 80 % load; entries go to
/// the head of their chain and a growth reverses chains that land
/// together.
struct Deferred {
    buckets: Vec<Vec<usize>>,
    items: Vec<(Vec<u8>, [Option<ObjectId>; 3])>,
}

impl Deferred {
    fn new() -> Self {
        Self {
            buckets: vec![Vec::new(); 64],
            items: Vec::new(),
        }
    }

    fn add(&mut self, path: Vec<u8>, trees: [Option<ObjectId>; 3]) {
        let n = self.items.len();
        let b = fnv1(&path) as usize & (self.buckets.len() - 1);
        self.items.push((path, trees));
        // The chain is stored tail first: its head is the last element.
        self.buckets[b].push(n);
        if self.items.len() * 5 > self.buckets.len() * 4 {
            let size = self.buckets.len() * 4;
            let old = std::mem::replace(&mut self.buckets, vec![Vec::new(); size]);
            for chain in old {
                for &i in chain.iter().rev() {
                    let b = fnv1(&self.items[i].0) as usize & (size - 1);
                    self.buckets[b].push(i);
                }
            }
        }
    }

    /// The entries in iteration order.
    fn order(&self) -> Vec<usize> {
        self.buckets
            .iter()
            .flat_map(|chain| chain.iter().rev().copied())
            .collect()
    }
}

/// The files each side (0 ours, 1 theirs) deleted and added relative to
/// `base`, in the order git collects them: the three trees together in
/// tree order, depth first; a directory only one side changed is left
/// for later (unless an ancestor was removed by one side while the other
/// added a file in it), and the left directories follow in the order of
/// a hash table of their paths.
fn collect_changes(
    e: &Engine<'_>,
    base: ObjectId,
    sides: [ObjectId; 2],
    known: Option<&HashMap<Vec<u8>, Option<Vec<u8>>>>,
    out: &mut [Changes; 2],
) -> Result<(usize, usize), Error> {
    let mut deferred = Deferred::new();
    let mut prefix = Vec::new();
    let walk = Walk { known };
    walk.run(
        e,
        &mut prefix,
        [Some(base), Some(sides[0]), Some(sides[1])],
        false,
        Some(&mut deferred),
        [true; 2],
        out,
    )?;
    // A side without a deleted file rename detection may need does not
    // look into the directories only it changed.
    let enabled = [!out[0].relevant.is_empty(), !out[1].relevant.is_empty()];
    let before = known_paths(out, &deferred);
    for i in deferred.order() {
        let (path, trees) = &deferred.items[i];
        let changed = [trees[0] != trees[1], trees[0] != trees[2]];
        if !(0..2).any(|s| changed[s] && enabled[s]) {
            continue;
        }
        let mut prefix = path.clone();
        prefix.push(b'/');
        walk.run(e, &mut prefix, *trees, false, None, enabled, out)?;
    }
    Ok((before, known_paths(out, &deferred)))
}

/// How many paths the collection knows: the files collected, the
/// directories on the way to them and the directories left for later.
fn known_paths(out: &[Changes; 2], deferred: &Deferred) -> usize {
    let mut all: HashSet<&[u8]> = HashSet::new();
    let paths = out
        .iter()
        .flat_map(|c| c.added.iter().chain(&c.deleted).map(|(p, _)| p.as_slice()))
        .chain(deferred.items.iter().map(|(p, _)| p.as_slice()));
    for p in paths {
        let mut up = p;
        while all.insert(up) {
            match up.iter().rposition(|&c| c == b'/') {
                Some(i) => up = &up[..i],
                None => break,
            }
        }
    }
    all.len() + out[0].agreed
}

struct Walk<'a> {
    known: Option<&'a HashMap<Vec<u8>, Option<Vec<u8>>>>,
}

impl Walk<'_> {
    #[allow(clippy::too_many_arguments)]
    fn run(
        &self,
        e: &Engine<'_>,
        prefix: &mut Vec<u8>,
        trees: [Option<ObjectId>; 3],
        full: bool,
        mut deferred: Option<&mut Deferred>,
        enabled: [bool; 2],
        out: &mut [Changes; 2],
    ) -> Result<(), Error> {
        let read = trees.map(|t| t.map(|id| read_tree(e.objects, &id)).transpose());
        let [t0, t1, t2] = read;
        let (t0, t1, t2) = (t0?, t1?, t2?);
        let mut names: BTreeMap<&[u8], [Entry; 3]> = BTreeMap::new();
        for (i, tree) in [&t0, &t1, &t2].into_iter().enumerate() {
            if let Some(tree) = tree {
                for (name, v) in tree.iter() {
                    names.entry(name).or_default()[i] = Some(v);
                }
            }
        }
        let mut names: Vec<(&[u8], [Entry; 3])> = names.into_iter().collect();
        // Tree order: a directory sorts as if its name ended in a slash.
        names.sort_by_cached_key(|(name, es)| {
            let mut k = name.to_vec();
            if es.iter().flatten().any(|v| kind(v.mode) == Kind::Tree) {
                k.push(b'/');
            }
            k
        });
        let split = |x: Entry| match x {
            Some(v) if kind(v.mode) == Kind::Tree => (None, Some(v.oid)),
            other => (other, None),
        };
        // A directory one side removed while the other added a file in it:
        // everything below is walked at once.
        let full = full
            || [(1, 2), (2, 1)].into_iter().any(|(gone, kept)| {
                trees[0].is_some()
                    && trees[gone].is_none()
                    && names.iter().any(|(_, es)| {
                        es[0].is_none() && es[kept].is_some_and(|v| kind(v.mode) != Kind::Tree)
                    })
            });
        let mut marked = [false; 2];
        for (name, es) in names {
            if es[0] == es[1] && es[0] == es[2] {
                if deferred.is_none() && es[0].is_some_and(|v| kind(v.mode) != Kind::Tree) {
                    out[0].agreed += 1;
                }
                continue;
            }
            let path = [prefix.as_slice(), name].concat();
            let (bf, bd) = split(es[0]);
            for side in 0..2 {
                let (sf, _) = split(es[1 + side]);
                if es[0] == es[1 + side] || !enabled[side] {
                    continue;
                }
                let c = &mut out[side];
                if bf != sf && !marked[side] {
                    marked[side] = true;
                    let dir = prefix.strip_suffix(b"/").unwrap_or(prefix);
                    c.changed_dirs.insert(dir.to_vec());
                }
                match (bf, sf) {
                    (Some(v), None) => {
                        // Needed unless the other side kept the file, or the
                        // remembered pairs know it.
                        let kept = es[0] == es[2 - side];
                        let known = self.known.is_some_and(|k| k.contains_key(&path));
                        if (!kept || full) && !known {
                            c.relevant.push(path.clone());
                        }
                        c.deleted.push((path.clone(), v));
                    }
                    (None, Some(v)) => c.added.push((path.clone(), v)),
                    // A file that became a symbolic link (or the other way)
                    // is gone as far as renames are concerned.
                    (Some(b), Some(s)) if kind(b.mode) != kind(s.mode) => {
                        c.deleted.push((path.clone(), b));
                        c.added.push((path.clone(), s));
                        c.typechanged.insert(path.clone());
                    }
                    _ => {}
                }
            }
            let dirs = [bd, split(es[1]).1, split(es[2]).1];
            if dirs[0] == dirs[1] && dirs[0] == dirs[2] {
                continue;
            }
            // Left for later: only one side changed it (a directory new on
            // one side included, whatever it holds).
            let one_side = dirs[0] == dirs[1] || dirs[0] == dirs[2];
            if !full
                && one_side
                && let Some(d) = deferred.as_deref_mut()
            {
                d.add(path, dirs);
                continue;
            }
            let len = prefix.len();
            prefix.extend_from_slice(&path[len..]);
            prefix.push(b'/');
            let r = self.run(e, prefix, dirs, full, deferred.as_deref_mut(), enabled, out);
            prefix.truncate(len);
            r?;
        }
        Ok(())
    }
}

/// Whether `side` deleted a file in this directory (or below) that the
/// rename detection could need as a source: one the `other` side changed
/// or deleted, or any in a directory `side` removed while `other` added a
/// file to it (`full`). Only the directories both sides changed are
/// read, except below such a removed directory. A false answer means that
/// [`Engine::detect_renames`] finds nothing for `side` and the merge has
/// no rename (a true one may be wrong: the caller then runs the full
/// detection).
fn maybe_relevant(
    e: &Engine<'_>,
    base: Option<ObjectId>,
    side: Option<ObjectId>,
    other: Option<ObjectId>,
    full: bool,
) -> Result<bool, Error> {
    let [t0, t1, t2] =
        [base, side, other].map(|t| t.map(|id| read_tree(e.objects, &id)).transpose());
    let (t0, t1, t2) = (t0?, t1?, t2?);
    let mut names: BTreeMap<&[u8], [Entry; 3]> = BTreeMap::new();
    for (i, tree) in [&t0, &t1, &t2].into_iter().enumerate() {
        if let Some(tree) = tree {
            for (name, v) in tree.iter() {
                names.entry(name).or_default()[i] = Some(v);
            }
        }
    }
    let split = |x: Entry| match x {
        Some(v) if kind(v.mode) == Kind::Tree => (None, Some(v.oid)),
        other => (other, None),
    };
    // A removed directory the other side added a file to.
    let full = full
        || (side.is_none()
            && names
                .values()
                .any(|[b, _, o]| b != o && o.is_some_and(|v| kind(v.mode) != Kind::Tree)));
    for [b, s, o] in names.into_values() {
        if b == s {
            continue;
        }
        let (bf, bd) = split(b);
        let (sf, sd) = split(s);
        let (of, od) = split(o);
        if let Some(bv) = bf {
            let deleted = sf.is_none_or(|sv| kind(sv.mode) != kind(bv.mode));
            if deleted && (full || of != Some(bv)) {
                return Ok(true);
            }
        }
        if bd.is_some() && bd != sd && (full || od != bd) && maybe_relevant(e, bd, sd, od, full)? {
            return Ok(true);
        }
    }
    Ok(false)
}
