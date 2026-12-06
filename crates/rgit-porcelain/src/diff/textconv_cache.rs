// SPDX-License-Identifier: MIT
//! The textconv cache (`diff.<driver>.cachetextconv`, git-config(1)):
//! the output of a driver's textconv filter for blobs, kept as notes in
//! `refs/notes/textconv/<driver>`.
//!
//! Layout as the `git` binary writes it (observed, not specified in the
//! documentation): a root commit without parents whose message is the
//! textconv command line (no trailing newline) and whose tree maps the
//! hex id of each converted blob to a blob with the converted text
//! (possibly fanned out into `xx/` directories). A commit whose message
//! differs from the current command is stale and ignored. Each update
//! (every new entry) writes a new root commit with the reflog message
//! [`REFLOG_MESSAGE`].
//! Only blobs from the object database are cached, never work-tree files.
//!
//! The caller reads the ref and moves it (with its hooks): [`Cache::open`]
//! takes the commit the ref points to, [`Cache::commit`] returns the next.

use std::collections::BTreeMap;

use rgit_hash::{HashKind, ObjectId};
use rgit_index::{AddOptions, Entry, Index, Mode, PathOptions, Stage};
use rgit_object::{Object, ObjectKind, Signature};
use rgit_odb::ObjectDatabase;

/// The reflog message of an update of the cache ref.
pub const REFLOG_MESSAGE: &str = "update notes cache";

/// The ref of the cache of `driver`.
#[must_use]
pub fn ref_name(driver: &str) -> String {
    format!("refs/notes/textconv/{driver}")
}

/// The cache of one driver.
#[derive(Debug, Clone)]
pub struct Cache {
    command: String,
    /// Hex id of the source blob -> blob with the converted text.
    entries: BTreeMap<Vec<u8>, ObjectId>,
}

impl Cache {
    /// The cache in commit `tip` (the cache ref's) that is valid for
    /// `command`; empty without a commit or for another command.
    #[must_use]
    pub fn open(odb: &ObjectDatabase, tip: Option<ObjectId>, command: &str) -> Cache {
        let mut entries = BTreeMap::new();
        if let Some(Ok(Some(Object::Commit(c)))) = tip.map(|id| odb.read_object(&id)) {
            if c.message() == command.as_bytes() {
                if let Ok(tree) = c.tree() {
                    read_tree(odb, &tree, Vec::new(), &mut entries, 0);
                }
            }
        }
        Cache {
            command: command.to_owned(),
            entries,
        }
    }

    /// The cached text of blob `oid`.
    #[must_use]
    pub fn get(&self, odb: &ObjectDatabase, oid: &ObjectId) -> Option<Vec<u8>> {
        let id = self.entries.get(oid.to_hex().as_bytes())?;
        match odb.read_object(id) {
            Ok(Some(Object::Blob(b))) => Some(b.data),
            _ => None,
        }
    }

    /// Remembers the text `conv` of blob `oid` (stored as a blob);
    /// `false` when it could not be stored.
    pub fn insert(&mut self, odb: &ObjectDatabase, oid: &ObjectId, conv: &[u8]) -> bool {
        match odb.write(ObjectKind::Blob, conv) {
            Ok(id) => {
                self.entries.insert(oid.to_hex().into_bytes(), id);
                true
            }
            Err(_) => false,
        }
    }

    /// Writes the cache as a new root commit for the ref; `None` when an
    /// object could not be written (the cache is an optimisation only).
    #[must_use]
    pub fn commit(
        &self,
        odb: &ObjectDatabase,
        hash: HashKind,
        author: &Signature,
        committer: &Signature,
    ) -> Option<ObjectId> {
        let mut index = Index::new(hash);
        let add = AddOptions {
            paths: PathOptions::default(),
            ok_to_replace: true,
            skip_df_check: false,
            skip_path_check: true,
        };
        for (name, id) in &self.entries {
            index
                .add(
                    Entry::new(name.clone(), Stage::MERGED, Mode(0o100644), *id),
                    add,
                )
                .ok()?;
        }
        let tree =
            rgit_commit::write_tree(odb, &index, &rgit_commit::WriteTreeOptions::default()).ok()?;
        let new = rgit_commit::NewCommit {
            tree,
            parents: &[],
            author,
            committer,
            encoding: None,
            message: self.command.as_bytes(),
        };
        rgit_commit::create_commit(odb, &new).ok()
    }
}

/// Collects the notes of `tree`, joining fanout directories.
fn read_tree(
    odb: &ObjectDatabase,
    tree: &ObjectId,
    prefix: Vec<u8>,
    out: &mut BTreeMap<Vec<u8>, ObjectId>,
    depth: usize,
) {
    let Ok(Some(Object::Tree(t))) = odb.read_object(tree) else {
        return;
    };
    for e in t.entries {
        let mut name = prefix.clone();
        name.extend_from_slice(&e.name);
        if e.mode.is_tree() {
            if depth < 40 {
                read_tree(odb, &e.oid, name, out, depth + 1);
            }
        } else {
            out.insert(name, e.oid);
        }
    }
}

/// The identity of `role` for a cache commit, as git takes it: without
/// complaints about a missing name or e-mail address. `None` when the
/// configuration cannot be read.
#[must_use]
pub fn identity(
    config: &rgit_config::ConfigSet,
    env: &dyn rgit_config::Environment,
    role: rgit_ident::ident::Role,
) -> Option<Signature> {
    use rgit_ident::ident::{IdentConfig, Resolver, Strictness};
    let icfg = IdentConfig::from_config(config).ok()?;
    let ident = Resolver::new(&icfg, env)
        .ident(role, Strictness::Lenient)
        .ok()?;
    let raw = ident.to_bstring();
    rgit_object::SignatureRef::parse(&raw).and_then(|s| s.to_owned())
}
