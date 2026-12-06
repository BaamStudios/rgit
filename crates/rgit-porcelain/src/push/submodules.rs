// SPDX-License-Identifier: MIT
//! `push --recurse-submodules` (`push.recurseSubmodules`): the submodule
//! commits recorded by the history being pushed.
//!
//! The commits reachable from the pushed values and not from what the
//! remote has are walked; every gitlink they add or change is a
//! submodule commit the remote of that submodule must have
//! ([`pushed_gitlinks`]). Whether a submodule has them is
//! [`first_missing`] over its own refs.
//!
//! ```
//! use rgit_porcelain::push::submodules::Mode;
//! assert_eq!(Mode::parse("on-demand"), Some(Mode::OnDemand));
//! assert_eq!(Mode::parse("bogus"), None);
//! ```

use std::collections::HashSet;

use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_object::{Commit, ObjectKind, Tag, Tree};
use rgit_odb::ObjectDatabase;
use rgit_revwalk::walk::{CommitInfo, CommitSource, Walk, WalkOptions};

/// How a push treats submodules.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Not at all.
    No,
    /// Refuse the push when a recorded submodule commit is on no remote.
    Check,
    /// Push those submodules first.
    OnDemand,
    /// Push only those submodules, not the superproject.
    Only,
    /// What a superproject's `on-demand` push passes to a submodule:
    /// recurse further only if the submodule is configured to.
    OnlyIsOnDemand,
}

impl Mode {
    /// `check`, `on-demand`, `only`, `only-is-on-demand`, `no` (and the
    /// false booleans).
    #[must_use]
    pub fn parse(value: &str) -> Option<Mode> {
        Some(match value {
            "check" => Mode::Check,
            "on-demand" => Mode::OnDemand,
            "only" => Mode::Only,
            "only-is-on-demand" => Mode::OnlyIsOnDemand,
            "no" | "false" | "off" | "0" => Mode::No,
            _ => return None,
        })
    }

    /// `push.recurseSubmodules`, else `submodule.recurse` (which means
    /// `on-demand`).
    ///
    /// # Errors
    ///
    /// The value of a bad `push.recurseSubmodules`.
    pub fn configured(config: &ConfigSet) -> Result<Mode, String> {
        if let Some(e) = config.get("push.recursesubmodules") {
            let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
            return Mode::parse(&v)
                .filter(|m| *m != Mode::OnlyIsOnDemand)
                .ok_or(v);
        }
        Ok(if rgit_submodule::settings::recurse(config) {
            Mode::OnDemand
        } else {
            Mode::No
        })
    }
}

/// A submodule whose commits the pushed history records.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushedGitlink {
    /// The path in the superproject.
    pub path: Vec<u8>,
    /// The name (`.gitmodules` of the commit recording it, else the path).
    pub name: Vec<u8>,
    /// The recorded commits, in the order found.
    pub commits: Vec<ObjectId>,
}

struct Reader<'a> {
    odb: &'a ObjectDatabase,
    hash: HashKind,
}

impl Reader<'_> {
    fn read(&self, id: &ObjectId) -> Option<(ObjectKind, Vec<u8>)> {
        let raw = self.odb.read(id).ok()??;
        Some((raw.kind, raw.data))
    }

    fn peel_commit(&self, id: &ObjectId) -> Option<ObjectId> {
        let mut cur = *id;
        for _ in 0..64 {
            let (kind, data) = self.read(&cur)?;
            match kind {
                ObjectKind::Commit => return Some(cur),
                ObjectKind::Tag => cur = Tag::parse(self.hash, &data).ok()?.object().ok()?,
                _ => return None,
            }
        }
        None
    }

    fn commit(&self, id: &ObjectId) -> Option<Commit> {
        match self.read(id)? {
            (ObjectKind::Commit, data) => Commit::parse(self.hash, &data).ok(),
            _ => None,
        }
    }

    fn tree(&self, id: Option<&ObjectId>) -> Vec<rgit_object::TreeEntry> {
        match id.and_then(|i| self.read(i)) {
            Some((ObjectKind::Tree, data)) => Tree::parse(self.hash, &data)
                .map(|t| t.entries)
                .unwrap_or_default(),
            _ => Vec::new(),
        }
    }

    /// Gitlinks of `new` that differ from `old` (added or changed).
    fn changes(
        &self,
        old: Option<&ObjectId>,
        new: Option<&ObjectId>,
        base: &[u8],
        out: &mut Vec<(Vec<u8>, ObjectId)>,
    ) {
        if old == new {
            return;
        }
        let olds = self.tree(old);
        for e in self.tree(new) {
            let before = olds.iter().find(|o| o.name == e.name);
            let mut path = base.to_vec();
            path.extend_from_slice(&e.name);
            match e.mode.object_kind() {
                ObjectKind::Commit => {
                    let same = before.is_some_and(|b| {
                        b.mode.object_kind() == ObjectKind::Commit && b.oid == e.oid
                    });
                    if !same {
                        out.push((path, e.oid));
                    }
                }
                ObjectKind::Tree => {
                    let prev = before
                        .filter(|b| b.mode.object_kind() == ObjectKind::Tree)
                        .map(|b| b.oid);
                    if prev != Some(e.oid) {
                        path.push(b'/');
                        self.changes(prev.as_ref(), Some(&e.oid), &path, out);
                    }
                }
                _ => {}
            }
        }
    }

    fn gitmodules(&self, tree: &ObjectId) -> Option<rgit_submodule::Gitmodules> {
        use rgit_submodule::{Mode as GmMode, Origin};
        let e = self
            .tree(Some(tree))
            .into_iter()
            .find(|e| e.name == rgit_submodule::GITMODULES.as_bytes())?;
        let (ObjectKind::Blob, data) = self.read(&e.oid)? else {
            return None;
        };
        let origin = Origin::Blob(format!("{}:.gitmodules", tree.to_hex()));
        rgit_submodule::Gitmodules::parse(&data, &origin, GmMode::History)
            .ok()
            .map(|(g, _)| g)
    }
}

impl CommitSource for Reader<'_> {
    type Error = ();
    fn load(&mut self, id: &ObjectId) -> Result<CommitInfo, ()> {
        let commit = self.commit(id).ok_or(())?;
        Ok(CommitInfo {
            parents: commit.parents().map_err(|_| ())?,
            time: commit
                .committer()
                .and_then(|s| s.time())
                .map_or(0, |t| t.seconds),
        })
    }
}

/// The commits reachable from `tips` and not from `hide` (tags peeled,
/// non-commits ignored), newest first.
fn walk(
    odb: &ObjectDatabase,
    hash: HashKind,
    tips: &[ObjectId],
    hide: &[ObjectId],
) -> Vec<ObjectId> {
    let reader = Reader { odb, hash };
    let peel = |id: &ObjectId| reader.peel_commit(id);
    let mut w = Walk::new(Reader { odb, hash }, WalkOptions::default());
    let mut any = false;
    for c in tips.iter().filter_map(peel) {
        any |= w.push(&c, false).is_ok();
    }
    if !any {
        return Vec::new();
    }
    for c in hide.iter().filter_map(peel) {
        let _ = w.push(&c, true);
    }
    w.collect_all().unwrap_or_default()
}

/// The submodules (sorted by path) whose commits the history reachable
/// from `new` and not from `remote_has` records.
#[must_use]
pub fn pushed_gitlinks(
    odb: &ObjectDatabase,
    hash: HashKind,
    new: &[ObjectId],
    remote_has: &[ObjectId],
) -> Vec<PushedGitlink> {
    let reader = Reader { odb, hash };
    let mut subs: Vec<PushedGitlink> = Vec::new();
    for c in walk(odb, hash, new, remote_has) {
        let Some(commit) = reader.commit(&c) else {
            continue;
        };
        let Ok(tree) = commit.tree() else { continue };
        let parents = commit.parents().unwrap_or_default();
        let mut found = Vec::new();
        if parents.is_empty() {
            reader.changes(None, Some(&tree), b"", &mut found);
        }
        for p in &parents {
            let ptree = reader.commit(p).and_then(|pc| pc.tree().ok());
            reader.changes(ptree.as_ref(), Some(&tree), b"", &mut found);
        }
        if found.is_empty() {
            continue;
        }
        let gm = reader.gitmodules(&tree);
        for (path, id) in found {
            let name = gm
                .as_ref()
                .and_then(|g| g.by_path(&path))
                .map_or_else(|| path.clone(), |s| s.name.to_vec());
            match subs.iter_mut().find(|s| s.path == path) {
                Some(s) => {
                    if !s.commits.contains(&id) {
                        s.commits.push(id);
                    }
                }
                None => subs.push(PushedGitlink {
                    path,
                    name,
                    commits: vec![id],
                }),
            }
        }
    }
    subs.sort_by(|a, b| a.path.cmp(&b.path));
    subs
}

/// The first of `commits` (or of their history) that is not reachable
/// from `hide` (`git rev-list <commits> --not <hide> -n 1`); `None` when
/// all are.
#[must_use]
pub fn first_missing(
    odb: &ObjectDatabase,
    hash: HashKind,
    commits: &[ObjectId],
    hide: &[ObjectId],
) -> Option<ObjectId> {
    let hidden: HashSet<ObjectId> = hide.iter().copied().collect();
    if commits.iter().all(|c| hidden.contains(c)) {
        return None;
    }
    walk(odb, hash, commits, hide).into_iter().next()
}
