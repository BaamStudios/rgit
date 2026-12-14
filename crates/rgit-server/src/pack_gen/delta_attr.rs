// SPDX-License-Identifier: MIT
//! The `delta` attribute of `git pack-objects` (gitattributes(5)): objects
//! found under a path whose `delta` attribute is unset (`-delta`) are not
//! compared with other objects in the delta search.
//!
//! The object list keeps only a hash of the path, so the paths are found
//! again here, and only when an attribute file mentions `delta` at all.
//! Which attribute files apply is the caller's to say
//! ([`DeltaAttributes`]): nothing is read from the environment.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;

use rgit_attr::{Attributes, Options, Order, Source};
use rgit_hash::{HashKind, ObjectId};
use rgit_index::Index;
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_pack::write::ListedObject;

/// Reads the index of the repository (an empty one without any).
pub type IndexLoader<'a> = Box<dyn Fn() -> Index + Send + Sync + 'a>;

/// Where the attributes come from: the files outside the work tree, the
/// work tree and the index of a repository with one. The index is read
/// when a pack needs it, once.
pub struct DeltaAttributes<'a> {
    /// The system, global and `info/attributes` files and `core.ignoreCase`.
    pub options: Options,
    /// The top of the work tree, `None` for a bare repository.
    pub work_tree: Option<PathBuf>,
    loader: IndexLoader<'a>,
    index: OnceLock<Index>,
}

impl<'a> DeltaAttributes<'a> {
    /// Attributes read from `options` and `work_tree`, with the index
    /// `load_index` reads.
    pub fn new(
        options: Options,
        work_tree: Option<PathBuf>,
        load_index: impl Fn() -> Index + Send + Sync + 'a,
    ) -> DeltaAttributes<'a> {
        DeltaAttributes {
            options,
            work_tree,
            loader: Box::new(load_index),
            index: OnceLock::new(),
        }
    }

    fn index(&self) -> &Index {
        self.index.get_or_init(|| (self.loader)())
    }
}

/// Whether one of the attribute files that apply mentions `delta`.
fn mentions_delta(attrs: &DeltaAttributes<'_>, odb: &ObjectDatabase) -> bool {
    let has = |data: &[u8]| data.windows(5).any(|w| w == b"delta");
    let opts = &attrs.options;
    for (path, _) in [&opts.system, &opts.global, &opts.info]
        .into_iter()
        .flatten()
    {
        if std::fs::read(path).is_ok_and(|d| has(&d)) {
            return true;
        }
    }
    let root = attrs.work_tree.as_deref();
    for e in attrs.index().entries() {
        let p = e.path();
        if p != b".gitattributes" && !p.ends_with(b"/.gitattributes") {
            continue;
        }
        let from_tree = || odb.read(&e.id).ok().flatten().is_some_and(|o| has(&o.data));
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
pub fn mark(
    odb: &ObjectDatabase,
    hash: HashKind,
    attrs: &DeltaAttributes<'_>,
    listed: &mut [ListedObject],
) {
    if listed.is_empty() || !mentions_delta(attrs, odb) {
        return;
    }
    let found = find_paths(odb, hash, listed);
    let source = match &attrs.work_tree {
        Some(root) => Source::WorkTree {
            root: root.clone(),
            index: Some((attrs.index(), odb)),
            order: Order::WorkTreeFirst,
        },
        None => Source::None,
    };
    let mut stack = Attributes::new(&attrs.options, source);
    let delta = stack.id(b"delta");
    for o in listed.iter_mut() {
        let path: &[u8] = found.get(&o.id).map_or(b"", Vec::as_slice);
        if path.is_empty() || o.kind == ObjectKind::Commit {
            continue;
        }
        let path = path.strip_suffix(b"/").unwrap_or(path);
        if stack.lookup(path, false).get(delta).is_unset() {
            o.no_delta = true;
        }
    }
}
