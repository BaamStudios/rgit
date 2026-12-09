// SPDX-License-Identifier: MIT
//! Naming commits relative to references, like `git name-rev`
//! (Documentation/git-name-rev.adoc): which references are tips, how
//! their names are shown, the naming walk ([`rgit_revwalk::name_rev`])
//! fed in git's order, and the order `--all` lists commits in. Shared by
//! the command, `describe --contains` and the library (#728).

use std::collections::HashMap;

use rgit_hash::ObjectId;
use rgit_object::{Commit, ObjectKind, Tag};
use rgit_pathspec::wildmatch::{WildmatchFlags, wildmatch};
use rgit_refs::files::FilesStore;
use rgit_refs::{IterItem, IterOptions, RefStore};
use rgit_revwalk::name_rev::{CUTOFF_SLOP, Namer, RevName, Tip};
use rgit_revwalk::revision::ObjectLookup;
use rgit_revwalk::walk::{CommitInfo, CommitSource};

use crate::history::Commits as Source;

/// What to name and how (the options of `name-rev`).
#[derive(Debug, Default, Clone)]
pub struct Options {
    /// `--name-only`.
    pub name_only: bool,
    /// `--tags`.
    pub tags: bool,
    /// `--refs=<pattern>`.
    pub refs: Vec<String>,
    /// `--exclude=<pattern>`.
    pub exclude: Vec<String>,
    /// `--all`.
    pub all: bool,
    /// `--annotate-stdin`.
    pub annotate_stdin: bool,
    /// `--undefined`.
    pub allow_undefined: bool,
    /// `--always`.
    pub always: bool,
    /// `--peel-tag`.
    pub peel_tag: bool,
}

/// Where `pattern` matches `path` or one of its tails after a `/`: the
/// offset of the first matching tail.
#[must_use]
pub fn subpath_match(path: &str, pattern: &str) -> Option<usize> {
    let mut starts = vec![0];
    starts.extend(path.match_indices('/').map(|(i, _)| i + 1));
    starts.into_iter().find(|&s| {
        wildmatch(
            pattern.as_bytes(),
            &path.as_bytes()[s..],
            WildmatchFlags::NONE,
        )
    })
}

/// The type and content of `id`.
fn read(objects: &dyn ObjectLookup, id: &ObjectId) -> Option<(ObjectKind, Vec<u8>)> {
    objects.read(id).ok().flatten()
}

/// Committer date of a commit, 0 if unreadable.
#[must_use]
pub fn commit_date(objects: &dyn ObjectLookup, id: &ObjectId) -> i64 {
    read(objects, id)
        .and_then(|(_, d)| {
            Commit::parse(objects.hash_kind(), &d).ok().map(|c| {
                c.committer()
                    .and_then(|s| s.time())
                    .map_or(0, |t| t.seconds)
            })
        })
        .unwrap_or(0)
}

/// Names for every object a reference leads to.
#[derive(Debug, Default)]
pub struct Names {
    /// Names of non-commit objects (tag objects and what they point to
    /// when that is not a commit).
    pub objects: HashMap<ObjectId, RevName>,
    /// Tips in processing order.
    pub tips: Vec<Tip>,
    /// Objects as git would have loaded them, for the `--all` order. The
    /// flag is false for an object only looked up (the target of a tag
    /// that the filters left out), true when its commit is read as well.
    pub loaded: Vec<(ObjectId, bool)>,
}

/// The tips (and the names of non-commit objects) the references of
/// `store` give, filtered by `opts`.
///
/// # Errors
/// The references cannot be listed.
pub fn collect_tips(
    objects: &dyn ObjectLookup,
    store: &FilesStore,
    opts: &Options,
) -> Result<Names, String> {
    let listed = store
        .iter(&IterOptions {
            prefix: String::new(),
            include_root_refs: false,
        })
        .map_err(|e| e.to_string())?;
    let mut names = Names {
        objects: HashMap::new(),
        tips: Vec::new(),
        loaded: Vec::new(),
    };
    for item in listed {
        let IterItem::Ref(r) = item else { continue };
        let Some(oid) = r.oid else { continue };
        names.loaded.push((oid, true));
        let refname = r.name.as_str();
        // A reference that the filters leave out still has its tag peeled
        // (each hop looks its target up in git's object table).
        let mut skip = opts.tags && !refname.starts_with("refs/tags/");
        if !skip
            && opts
                .exclude
                .iter()
                .any(|p| subpath_match(refname, p).is_some())
        {
            skip = true;
        }
        let mut abbreviate = false;
        if !skip && !opts.refs.is_empty() {
            let mut matched = false;
            for p in &opts.refs {
                match subpath_match(refname, p) {
                    None => {}
                    Some(0) => matched = true,
                    Some(_) => {
                        matched = true;
                        abbreviate = true;
                    }
                }
            }
            skip = !matched;
        }
        if skip {
            let mut cur = oid;
            for _ in 0..64 {
                let Some((ObjectKind::Tag, data)) = read(objects, &cur) else {
                    break;
                };
                let Ok(tag) = Tag::parse(objects.hash_kind(), &data) else {
                    break;
                };
                let Ok(next) = tag.object() else { break };
                cur = next;
                names.loaded.push((cur, false));
                names.loaded.push((cur, false));
            }
            continue;
        }
        let from_tag = refname.starts_with("refs/tags/");
        let shown = if abbreviate {
            shorten_unambiguous(store, refname)
        } else if let Some(s) = refname.strip_prefix("refs/heads/") {
            s.to_owned()
        } else {
            refname.strip_prefix("refs/").unwrap_or(refname).to_owned()
        };
        let mut cur = oid;
        let mut deref = false;
        let mut date = None;
        for _ in 0..64 {
            let Some((kind, data)) = read(objects, &cur) else {
                break;
            };
            match kind {
                ObjectKind::Tag => {
                    let Ok(tag) = Tag::parse(objects.hash_kind(), &data) else {
                        break;
                    };
                    let offered = RevName {
                        tip: shown.as_str().into(),
                        generation: 0,
                        distance: 0,
                        from_tag,
                        date: date.unwrap_or(0),
                        deref,
                        via_merge: false,
                    };
                    offer(&mut names.objects, cur, offered);
                    if date.is_none() {
                        date = Some(tag.tagger().and_then(|s| s.time()).map_or(0, |t| t.seconds));
                    }
                    let Ok(next) = tag.object() else { break };
                    cur = next;
                    deref = true;
                    // Reading the tag and peeling it each look the target
                    // up (twice in git's object table).
                    names.loaded.push((cur, true));
                    names.loaded.push((cur, true));
                }
                ObjectKind::Commit => {
                    names.tips.push(Tip {
                        commit: cur,
                        name: shown.clone(),
                        from_tag,
                        date: date.unwrap_or_else(|| commit_date(objects, &cur)),
                        deref,
                    });
                    break;
                }
                _ => {
                    let offered = RevName {
                        tip: shown.as_str().into(),
                        generation: 0,
                        distance: 0,
                        from_tag,
                        date: date.unwrap_or(0),
                        deref,
                        via_merge: false,
                    };
                    offer(&mut names.objects, cur, offered);
                    break;
                }
            }
        }
    }
    Ok(names)
}

/// The shortest unambiguous short name of `refname` (`refs/heads/x` is
/// `x` unless `refs/x` or `refs/tags/x` exists, ...).
#[must_use]
pub fn shorten_unambiguous(store: &FilesStore, refname: &str) -> String {
    const RULES: [(&str, &str); 6] = [
        ("", ""),
        ("refs/", ""),
        ("refs/tags/", ""),
        ("refs/heads/", ""),
        ("refs/remotes/", ""),
        ("refs/remotes/", "/HEAD"),
    ];
    for i in (1..RULES.len()).rev() {
        let (pre, suf) = RULES[i];
        let Some(short) = refname
            .strip_prefix(pre)
            .and_then(|s| s.strip_suffix(suf))
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let taken = RULES.iter().enumerate().any(|(j, (p, s))| {
            let other = format!("{p}{short}{s}");
            j != i && other != refname && matches!(store.read_raw(&other), Ok(Some(_)))
        });
        if !taken {
            return short.to_owned();
        }
    }
    refname.to_owned()
}

fn offer(map: &mut HashMap<ObjectId, RevName>, id: ObjectId, name: RevName) {
    match map.get(&id) {
        Some(old) if !name.better_than(old) => {}
        _ => {
            map.insert(id, name);
        }
    }
}

/// The name as printed: `tags/` dropped for `--tags --name-only`.
#[must_use]
pub fn shown(opts: &Options, name: &RevName) -> String {
    let s = name.display();
    if opts.tags && opts.name_only {
        if let Some(rest) = s.strip_prefix("tags/") {
            return rest.to_owned();
        }
    }
    s
}

/// The naming walk's commits with their generation number (from the
/// commit-graph) in place of the commit date: the cut-off then compares
/// generations. A commit missing from the graph has an infinite
/// generation.
pub struct GenerationSource<'a> {
    /// The commits.
    pub inner: Source<'a>,
    /// The commit-graph with the generation numbers.
    pub graph: &'a rgit_commitgraph::Graph,
}

impl GenerationSource<'_> {
    /// The generation number of `id` (`i64::MAX` when not in the graph).
    #[must_use]
    pub fn generation(&self, id: &ObjectId) -> i64 {
        self.graph
            .lookup(id)
            .and_then(|pos| self.graph.generation(pos).ok())
            .map_or(i64::MAX, |g| i64::try_from(g).unwrap_or(i64::MAX))
    }
}

impl CommitSource for GenerationSource<'_> {
    type Error = ObjectId;
    fn load(&mut self, id: &ObjectId) -> Result<CommitInfo, ObjectId> {
        let mut info = self.inner.load(id)?;
        info.time = self.generation(id);
        Ok(info)
    }
}

/// The date (or generation) limit of the naming walk for commits whose
/// oldest date (generation) is `oldest`: everything with `all`.
#[must_use]
pub fn cutoff(oldest: Option<i64>, generations: bool, all: bool) -> i64 {
    if all {
        return i64::MIN;
    }
    match oldest {
        // Generation numbers never decrease towards a descendant: no
        // slop needed (a commit missing from the graph has an infinite
        // one, and so have all its descendants).
        Some(g) if generations => g,
        Some(d) if d > CUTOFF_SLOP => d - CUTOFF_SLOP,
        Some(_) => i64::MIN,
        None => i64::MAX,
    }
}

/// Name the tips in `names` in git's order: every reference's commit is
/// read first, then tags (lightweight ones too), then the other
/// references, each group oldest first.
///
/// # Errors
/// The commit that cannot be read.
pub fn name_tips<S: CommitSource<Error = ObjectId>>(
    objects: &dyn ObjectLookup,
    names: &Names,
    namer: &mut Namer<'_, S>,
) -> Result<(), ObjectId> {
    for (id, read) in &names.loaded {
        if *read && objects.kind(id).ok().flatten() == Some(ObjectKind::Commit) {
            namer.load(id)?;
        }
    }
    // Tips of the same kind and date stay in an order git leaves to the C
    // library's `qsort`: ref order with glibc's merge sort, the
    // quicksort's order on macOS.
    let mut tips = names.tips.clone();
    rgit_fs::qsort::system_qsort_by(&mut tips, |a, b| {
        (!a.from_tag, a.date).cmp(&(!b.from_tag, b.date))
    });
    for tip in &tips {
        namer.name_tip(tip)?;
    }
    Ok(())
}

/// Replace every run of exactly `hexlen` lowercase hex digits that names a
/// known object by `<hex> (<name>)` (or the name alone).
#[must_use]
pub fn annotate_line(
    line: &[u8],
    hexlen: usize,
    objects: &dyn ObjectLookup,
    name_of: impl Fn(&ObjectId) -> Option<String>,
    name_only: bool,
) -> Vec<u8> {
    let is_hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    let mut out = Vec::with_capacity(line.len());
    let mut i = 0;
    while i < line.len() {
        if !is_hex(line[i]) {
            out.push(line[i]);
            i += 1;
            continue;
        }
        let start = i;
        while i < line.len() && is_hex(line[i]) {
            i += 1;
        }
        let run = &line[start..i];
        let name = (run.len() == hexlen)
            .then(|| ObjectId::from_hex(objects.hash_kind(), run).ok())
            .flatten()
            .and_then(|id| name_of(&id));
        match name {
            Some(n) if name_only => out.extend_from_slice(&rgit_bstr::to_bytes(&n)),
            Some(n) => {
                out.extend_from_slice(run);
                out.extend_from_slice(b" (");
                out.extend_from_slice(&rgit_bstr::to_bytes(&n));
                out.push(b')');
            }
            None => out.extend_from_slice(run),
        }
    }
    out
}

/// The commits `--all` lists, in the order git's object table holds them:
/// slots by the first four bytes of the id (little endian), linear probing,
/// the table doubling from 32 entries whenever it would be half full (the
/// entries move over in slot order). A lookup that finds its object behind
/// the slot it started at swaps it into that slot (observed: a reference
/// to an object already in the table moves it ahead of the objects it
/// collides with).
///
/// The lookups: every reference's object (`refs`, in listing order; a
/// tag's target twice, for reading the tag and for peeling it), each
/// reference's commit read right after that, then for every commit as the
/// naming walk reads it (`read`): its tree (without a commit-graph) and its
/// parents.
#[must_use]
pub fn all_order(
    refs: &[(ObjectId, bool)],
    read: &[ObjectId],
    objects: &dyn ObjectLookup,
    with_trees: bool,
) -> Vec<ObjectId> {
    let mut table = ObjectTable::default();
    let parse = |table: &mut ObjectTable, id: &ObjectId| {
        if let Some((ObjectKind::Commit, data)) = read_obj(objects, id)
            && let Ok(c) = Commit::parse(objects.hash_kind(), &data)
        {
            if let Some(t) = c.tree().ok().filter(|_| with_trees) {
                table.lookup(t, false);
            }
            for p in c.parents().unwrap_or_default() {
                table.lookup(p, true);
            }
        }
    };
    let mut parsed = std::collections::HashSet::new();
    // Each reference's commit is read right after its lookups.
    for (i, (id, read_it)) in refs.iter().enumerate() {
        let is_commit = matches!(objects.kind(id).ok().flatten(), Some(ObjectKind::Commit));
        table.lookup(*id, is_commit);
        if is_commit && *read_it && refs.get(i + 1).map(|r| &r.0) != Some(id) && parsed.insert(*id)
        {
            parse(&mut table, id);
        }
    }
    for id in read {
        if parsed.insert(*id) {
            parse(&mut table, id);
        }
    }
    table.commits()
}

/// A model of git's object table for [`all_order`].
#[derive(Default)]
struct ObjectTable {
    slots: Vec<Option<(ObjectId, bool)>>,
    count: usize,
}

impl ObjectTable {
    fn home(id: &ObjectId, size: usize) -> usize {
        let b = id.as_bytes();
        u32::from_le_bytes([b[0], b[1], b[2], b[3]]) as usize & (size - 1)
    }

    fn place(slots: &mut [Option<(ObjectId, bool)>], e: (ObjectId, bool)) {
        let size = slots.len();
        let mut i = Self::home(&e.0, size);
        while slots[i].is_some() {
            i = (i + 1) & (size - 1);
        }
        slots[i] = Some(e);
    }

    /// Find `id`, inserting it when missing.
    fn lookup(&mut self, id: ObjectId, commit: bool) {
        if !self.slots.is_empty() {
            let size = self.slots.len();
            let first = Self::home(&id, size);
            let mut i = first;
            while let Some((other, _)) = self.slots[i] {
                if other == id {
                    if i != first {
                        self.slots.swap(i, first);
                    }
                    return;
                }
                i = (i + 1) & (size - 1);
            }
        }
        if self.slots.len() <= self.count * 2 + 1 {
            let size = if self.slots.len() < 32 {
                32
            } else {
                self.slots.len() * 2
            };
            let old = std::mem::replace(&mut self.slots, vec![None; size]);
            for o in old.into_iter().flatten() {
                Self::place(&mut self.slots, o);
            }
        }
        Self::place(&mut self.slots, (id, commit));
        self.count += 1;
    }

    /// The commits in slot order.
    fn commits(self) -> Vec<ObjectId> {
        self.slots
            .into_iter()
            .flatten()
            .filter(|(_, commit)| *commit)
            .map(|(id, _)| id)
            .collect()
    }
}

fn read_obj(objects: &dyn ObjectLookup, id: &ObjectId) -> Option<(ObjectKind, Vec<u8>)> {
    read(objects, id)
}
