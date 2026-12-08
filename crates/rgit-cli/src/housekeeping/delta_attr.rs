// SPDX-License-Identifier: MIT
//! The `delta` attribute of `git pack-objects` (gitattributes(5)): objects
//! found under a path whose `delta` attribute is unset (`-delta`) are not
//! compared with other objects in the delta search.
//!
//! The object list keeps only a hash of the path, so the paths are found
//! again here, and only when an attribute file mentions `delta` at all.

use std::collections::HashMap;

use rgit_hash::{HashKind, ObjectId};
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_pack::write::ListedObject;

use crate::{Context, Die};

/// Whether one of the attribute files that apply mentions `delta`.
fn mentions_delta(repo: &crate::repository::Repo, index: &rgit_index::Index) -> bool {
    let has = |data: &[u8]| data.windows(5).any(|w| w == b"delta");
    let opts = crate::attributes::options(repo);
    for (path, _) in [&opts.system, &opts.global, &opts.info]
        .into_iter()
        .flatten()
    {
        if std::fs::read(path).is_ok_and(|d| has(&d)) {
            return true;
        }
    }
    let root = repo.setup.work_tree.as_deref();
    for e in index.entries() {
        let p = e.path();
        if p != b".gitattributes" && !p.ends_with(b"/.gitattributes") {
            continue;
        }
        let from_tree = || {
            repo.odb()
                .read(&e.id)
                .ok()
                .flatten()
                .is_some_and(|o| has(&o.data))
        };
        let file =
            root.and_then(|r| std::fs::read(r.join(String::from_utf8_lossy(p).as_ref())).ok());
        if file.map_or_else(from_tree, |d| has(&d)) {
            return true;
        }
    }
    false
}

/// The first path each tree and blob of the commits and trees in `listed`
/// is found under.
fn find_paths(
    odb: &ObjectDatabase,
    hash: HashKind,
    listed: &[ListedObject],
) -> HashMap<ObjectId, Vec<u8>> {
    let mut paths: HashMap<ObjectId, Vec<u8>> = HashMap::new();
    for o in listed {
        let root = match o.kind {
            ObjectKind::Commit => odb
                .read(&o.id)
                .ok()
                .flatten()
                .and_then(|c| rgit_object::Commit::tree_of_data(hash, &c.data).ok()),
            ObjectKind::Tree => Some(o.id),
            _ => None,
        };
        let Some(root) = root else { continue };
        if paths.contains_key(&root) {
            continue;
        }
        paths.insert(root, Vec::new());
        let mut stack = vec![(root, Vec::new())];
        while let Some((tree, prefix)) = stack.pop() {
            let Some(raw) = odb.read(&tree).ok().flatten() else {
                continue;
            };
            let mut subs = Vec::new();
            for e in rgit_object::TreeIter::new(hash, &raw.data).flatten() {
                let mut path = prefix.clone();
                path.extend_from_slice(e.name);
                match e.mode_bits & 0o170000 {
                    0o160000 => {}
                    0o040000 => {
                        let oid = e.oid;
                        if let std::collections::hash_map::Entry::Vacant(slot) = paths.entry(oid) {
                            slot.insert(path.clone());
                            path.push(b'/');
                            subs.push((oid, path));
                        }
                    }
                    _ => {
                        paths.entry(e.oid).or_insert(path);
                    }
                }
            }
            subs.reverse();
            stack.extend(subs);
        }
    }
    paths
}

/// Mark the objects of `listed` that the `delta` attribute keeps out of
/// the delta search (the paths are searched in the trees of the commits).
///
/// # Errors
/// A repository that cannot be opened.
pub fn mark(
    ctx: &Context,
    setup: &rgit_repo::Setup,
    odb: &ObjectDatabase,
    hash: HashKind,
    listed: &mut [ListedObject],
) -> Result<(), Die> {
    if listed.is_empty() {
        return Ok(());
    }
    let repo = crate::repository::Repo::from_setup(ctx, setup.clone())?;
    let index = repo
        .read_index()
        .map(|(i, _)| i)
        .unwrap_or_else(|_| rgit_index::Index::new(hash));
    if !mentions_delta(&repo, &index) {
        return Ok(());
    }
    let found = find_paths(odb, hash, listed);
    let mut attrs = crate::attributes::open(&repo, &index, None, false);
    let delta = attrs.id(b"delta");
    for o in listed.iter_mut() {
        let path: &[u8] = found.get(&o.id).map_or(b"", Vec::as_slice);
        if path.is_empty() || o.kind == ObjectKind::Commit {
            continue;
        }
        let path = path.strip_suffix(b"/").unwrap_or(path);
        if attrs.lookup(path, false).get(delta).is_unset() {
            o.no_delta = true;
        }
    }
    Ok(())
}
