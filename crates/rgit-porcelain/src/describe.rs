// SPDX-License-Identifier: MIT
//! `git describe` without the command line (Documentation/git-describe.adoc):
//! the names references give to commits, and the search for the nearest
//! named ancestor. The walk itself is [`rgit_revwalk::describe`]; the
//! command line formats the result and prints `--debug` output.

use std::collections::HashSet;

use rgit_hash::{ObjectId, OidMap};
use rgit_object::{Commit, ObjectKind, Tag, TreeIter};
use rgit_pathspec::wildmatch::{WildmatchFlags, wildmatch};
use rgit_refs::{IterItem, IterOptions, RefStore};
use rgit_revwalk::describe::{self, NameUse, Outcome};
use rgit_revwalk::revision::ObjectLookup;
use rgit_revwalk::walk::{CommitInfo, CommitSource, Walk, WalkOptions};

use crate::history::{Commits, peel};

/// A name found for a commit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Name {
    /// As printed (`v1.0`, or `tags/v1.0` with `--all`).
    pub path: String,
    /// 2 annotated tag, 1 lightweight tag, 0 other reference.
    pub prio: u8,
    /// The tag object of an annotated tag.
    pub tag: Option<ObjectId>,
}

impl Name {
    /// The name is an annotated tag.
    #[must_use]
    pub fn annotated(&self) -> bool {
        self.prio == 2
    }
}

/// Which references name commits.
#[derive(Debug, Clone, Copy, Default)]
pub struct Names<'a> {
    /// `--all`: every reference, not only tags.
    pub all: bool,
    /// `--match`: glob patterns (without `refs/tags/` etc.) a name must
    /// match one of.
    pub patterns: &'a [String],
    /// `--exclude`: glob patterns no name may match.
    pub excludes: &'a [String],
}

/// The names references give to commits (peeled), the best one per
/// commit: annotated tags before lightweight tags before other
/// references, the newer of two annotated tags.
///
/// # Errors
/// The message of a failed reference listing.
pub fn collect_names<S: RefStore + ?Sized>(
    objects: &dyn ObjectLookup,
    store: &S,
    opts: &Names<'_>,
) -> Result<OidMap<Name>, String> {
    let listed = store
        .iter_streaming(&IterOptions {
            // Without `--all` only tags are candidates.
            prefix: if opts.all {
                String::new()
            } else {
                "refs/tags/".to_owned()
            },
            include_root_refs: false,
        })
        .map_err(|e| e.to_string())?;
    let filtered = !opts.patterns.is_empty() || !opts.excludes.is_empty();
    let mut names: OidMap<Name> = OidMap::default();
    names.reserve(512);
    for item in listed {
        let item = item.map_err(|e| e.to_string())?;
        let IterItem::Ref(r) = item else { continue };
        let Some(oid) = r.oid else { continue };
        let refname = r.name.as_str();
        let is_tag = refname.starts_with("refs/tags/");
        if !opts.all && !is_tag {
            continue;
        }
        let matched_path = ["refs/tags/", "refs/heads/", "refs/remotes/"]
            .iter()
            .find_map(|p| refname.strip_prefix(p));
        match matched_path {
            Some(path) => {
                let hit =
                    |p: &String| wildmatch(p.as_bytes(), path.as_bytes(), WildmatchFlags::NONE);
                if opts.excludes.iter().any(hit) {
                    continue;
                }
                if !opts.patterns.is_empty() && !opts.patterns.iter().any(hit) {
                    continue;
                }
            }
            None if filtered => continue,
            None => {}
        }
        // The store's peeled value (packed-refs) spares reading the tag.
        let peeled = match r.peeled {
            rgit_refs::Peeled::Tag(p) => p,
            rgit_refs::Peeled::NotTag => oid,
            rgit_refs::Peeled::Unknown => peel(objects, &oid).unwrap_or(oid),
        };
        let annotated = peeled != oid;
        let prio = match (is_tag, annotated) {
            (true, true) => 2,
            (true, false) => 1,
            _ => 0,
        };
        let path = if opts.all {
            refname.strip_prefix("refs/").unwrap_or(refname)
        } else {
            refname.strip_prefix("refs/tags/").unwrap_or(refname)
        };
        let new = Name {
            path: path.to_owned(),
            prio,
            tag: annotated.then_some(oid),
        };
        let replace = match names.get(&peeled) {
            None => true,
            Some(old) if old.prio < prio => true,
            Some(old) if old.prio == 2 && prio == 2 => match tag_date(objects, old.tag.as_ref()) {
                None => true,
                Some(od) => tag_date(objects, new.tag.as_ref()).is_some_and(|nd| nd > od),
            },
            _ => false,
        };
        if replace {
            names.insert(peeled, new);
        }
    }
    Ok(names)
}

fn read_tag(objects: &dyn ObjectLookup, id: Option<&ObjectId>) -> Option<Vec<u8>> {
    let (kind, data) = objects.read(id?).ok().flatten()?;
    (kind == ObjectKind::Tag).then_some(data)
}

/// Tagger date of a tag object; `None` if it cannot be read.
fn tag_date(objects: &dyn ObjectLookup, id: Option<&ObjectId>) -> Option<i64> {
    let data = read_tag(objects, id)?;
    let tag = Tag::parse(objects.hash_kind(), &data).ok()?;
    Some(tag.tagger().and_then(|s| s.time()).map_or(0, |t| t.seconds))
}

/// The name to print for `n` (`all`: names carry their `tags/` prefix).
/// The second value is the tag's own name when it differs from the
/// reference's: git then warns `tag '<path>' is externally known as
/// '<own>'` and always prints the long form.
#[must_use]
pub fn display(objects: &dyn ObjectLookup, n: &Name, all: bool) -> (String, Option<String>) {
    if n.prio != 2 {
        return (n.path.clone(), None);
    }
    let own = read_tag(objects, n.tag.as_ref()).and_then(|d| {
        Tag::parse(objects.hash_kind(), &d)
            .ok()
            .and_then(|t| t.name().map(|b| rgit_bstr::from_bytes(b).into_owned()))
    });
    let Some(own) = own else {
        return (n.path.clone(), None);
    };
    let short = if all {
        n.path.strip_prefix("tags/").unwrap_or(&n.path)
    } else {
        n.path.as_str()
    };
    if own == short {
        return (n.path.clone(), None);
    }
    let shown = if all {
        format!("tags/{own}")
    } else {
        own.clone()
    };
    (shown, Some(own))
}

/// How the nearest name is searched.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Search {
    /// `--tags`: lightweight tags may describe.
    pub tags: bool,
    /// `--all`: every reference may describe.
    pub all: bool,
    /// `--first-parent`.
    pub first_parent: bool,
    /// `--candidates`.
    pub candidates: usize,
}

impl Search {
    /// Whether `n` may describe a commit.
    #[must_use]
    pub fn usable(&self, n: &Name) -> bool {
        self.tags || self.all || n.prio == 2
    }
}

/// Walk the history of `commit` for the nearest usable name of `names`
/// (`commit` itself has no usable name).
///
/// # Errors
/// The id of a commit that cannot be read.
pub fn search(
    objects: &dyn ObjectLookup,
    names: &OidMap<Name>,
    commit: &ObjectId,
    s: &Search,
) -> Result<Outcome, ObjectId> {
    search_with(objects, names, commit, s, None)
}

/// [`search`] with the commits it reads kept in `cache`, for many searches
/// over the same history (`for-each-ref --format=%(describe)`). Parents
/// and dates come from the commit-graph when `objects` has one.
///
/// # Errors
/// The id of a commit that cannot be read.
pub fn search_cached(
    objects: &dyn ObjectLookup,
    names: &OidMap<Name>,
    commit: &ObjectId,
    s: &Search,
    cache: &mut OidMap<CommitInfo>,
) -> Result<Outcome, ObjectId> {
    search_with(objects, names, commit, s, Some(cache))
}

fn search_with(
    objects: &dyn ObjectLookup,
    names: &OidMap<Name>,
    commit: &ObjectId,
    s: &Search,
    cache: Option<&mut OidMap<CommitInfo>>,
) -> Result<Outcome, ObjectId> {
    let use_of = |id: &ObjectId| {
        names.get(id).map(|n| {
            if s.usable(n) {
                NameUse::Usable {
                    annotated: n.prio == 2,
                }
            } else {
                NameUse::Unusable
            }
        })
    };
    describe::describe(
        &mut CachedCommits { objects, cache },
        commit,
        use_of,
        describe::Options {
            max_candidates: s.candidates,
            first_parent: s.first_parent,
            total_names: names.len(),
        },
    )
}

/// [`Commits`] that remember what they read and take it from the
/// commit-graph when there is one.
struct CachedCommits<'a> {
    objects: &'a dyn ObjectLookup,
    cache: Option<&'a mut OidMap<CommitInfo>>,
}

impl CommitSource for CachedCommits<'_> {
    type Error = ObjectId;
    fn load(&mut self, id: &ObjectId) -> Result<CommitInfo, ObjectId> {
        if let Some(c) = self.cache.as_ref().and_then(|c| c.get(id)) {
            return Ok(c.clone());
        }
        let info = match self.objects.commit_summary(id) {
            Ok(Some(c)) if !self.objects.is_shallow(id) => CommitInfo {
                parents: c.parents,
                time: i64::try_from(c.time).unwrap_or(0),
            },
            _ => Commits {
                objects: self.objects,
            }
            .load(id)?,
        };
        if let Some(cache) = self.cache.as_mut() {
            cache.insert(*id, info.clone());
        }
        Ok(info)
    }
}

/// Where `git describe <blob>` finds a blob: the oldest commit reachable
/// from `head` (a commit) whose tree holds `blob`, and the path there
/// (`None` when no commit does). Trees are searched depth first in their
/// own order, each tree once.
///
/// # Errors
/// The id of a commit that cannot be read.
pub fn find_blob(
    objects: &dyn ObjectLookup,
    head: &ObjectId,
    blob: &ObjectId,
) -> Result<Option<(ObjectId, Vec<u8>)>, ObjectId> {
    let mut walk = Walk::new(
        Commits { objects },
        WalkOptions {
            reverse: true,
            ..WalkOptions::default()
        },
    );
    walk.push(head, false)?;
    let mut seen = HashSet::new();
    let mut path = Vec::new();
    while let Some(c) = walk.next_commit()? {
        let Some((_, data)) = objects.read(&c).ok().flatten() else {
            continue;
        };
        let Ok(tree) = Commit::parse(objects.hash_kind(), &data).and_then(|c| c.tree()) else {
            continue;
        };
        if blob_in_tree(objects, &tree, blob, &mut path, &mut seen) {
            return Ok(Some((c, path)));
        }
    }
    Ok(None)
}

/// Whether `tree` holds `blob`; `path` ends as its path when it does.
fn blob_in_tree(
    objects: &dyn ObjectLookup,
    tree: &ObjectId,
    blob: &ObjectId,
    path: &mut Vec<u8>,
    seen: &mut HashSet<ObjectId>,
) -> bool {
    if !seen.insert(*tree) {
        return false;
    }
    let Some((ObjectKind::Tree, data)) = objects.read(tree).ok().flatten() else {
        return false;
    };
    let len = path.len();
    for e in TreeIter::new(objects.hash_kind(), &data) {
        let Ok(e) = e else { break };
        path.extend_from_slice(e.name);
        if e.is_tree() {
            path.push(b'/');
            if blob_in_tree(objects, &e.oid, blob, path, seen) {
                return true;
            }
        } else if e.oid == *blob {
            return true;
        }
        path.truncate(len);
    }
    false
}
