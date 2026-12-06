// SPDX-License-Identifier: MIT
//! Reading refs for object names: [`rgit_refs::files::FilesStore`] on the
//! common directory, per-worktree refs (`HEAD`, `refs/bisect/`, ...) from
//! the worktree's git directory, and reflogs (read here until #30).

use std::path::{Path, PathBuf};

use rgit_hash::{HashKind, ObjectId};
use rgit_refs::files::FilesStore;
use rgit_refs::{IterItem, IterOptions, MAX_SYMREF_DEPTH, RefStore, Target};
use rgit_repo::Setup;

/// Names that cannot leave the ref directories (no empty, `.` or `..`
/// components).
fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && !name
            .split('/')
            .any(|c| c.is_empty() || c == "." || c == "..")
        && !name.contains('\\')
}

/// Read access to the refs of a repository.
#[derive(Debug, Clone)]
pub struct Refs {
    git_dir: PathBuf,
    common_dir: PathBuf,
    hash: HashKind,
    /// The store of the common directory, which knows the per-worktree
    /// references of a linked worktree.
    store: FilesStore,
}

impl Refs {
    /// The refs of the repository of `setup`.
    pub fn new(setup: &Setup) -> Refs {
        let hash = setup.format.object_format;
        Refs {
            git_dir: setup.git_dir.clone(),
            common_dir: setup.common_dir.clone(),
            hash,
            store: FilesStore::new(&setup.common_dir, hash).with_worktree(&setup.git_dir),
        }
    }

    /// The reference store (files or reftable backend).
    pub fn store(&self) -> &FilesStore {
        &self.store
    }

    /// Refs that live in the worktree's git directory rather than the
    /// common directory (`gitrepository-layout(5)`).
    fn per_worktree(name: &str) -> bool {
        !name.starts_with("refs/")
            || name.starts_with("refs/bisect/")
            || name.starts_with("refs/worktree/")
            || name.starts_with("refs/rewritten/")
    }

    fn store_for(&self, _name: &str) -> &FilesStore {
        &self.store
    }

    fn dir_for(&self, name: &str) -> &Path {
        if Self::per_worktree(name) {
            &self.git_dir
        } else {
            &self.common_dir
        }
    }

    fn read_raw(&self, name: &str) -> Option<Target> {
        if !valid_name(name) {
            return None;
        }
        self.store_for(name).read_raw(name).ok().flatten()
    }

    /// Resolve `name` to an object id, following symbolic refs.
    pub fn resolve(&self, name: &str) -> Option<ObjectId> {
        let mut cur = name.to_string();
        for _ in 0..=MAX_SYMREF_DEPTH {
            match self.read_raw(&cur)? {
                Target::Object(oid) => return Some(oid),
                Target::Symbolic(next) => cur = next,
            }
        }
        None
    }

    /// `name` is a symbolic ref that resolves to nothing.
    pub fn is_dangling_symref(&self, name: &str) -> bool {
        matches!(self.read_raw(name), Some(Target::Symbolic(_))) && self.resolve(name).is_none()
    }

    /// The ref `HEAD` points to, if it is symbolic.
    pub fn head_target(&self) -> Option<String> {
        match self.read_raw("HEAD")? {
            Target::Symbolic(t) => Some(t),
            Target::Object(_) => None,
        }
    }

    /// All refs below `prefix` (which ends in `/`) with their ids, sorted.
    pub fn list(&self, prefix: &str) -> Vec<(String, ObjectId)> {
        let items = self
            .store_for(prefix)
            .iter(&IterOptions::prefix(prefix))
            .unwrap_or_default();
        items
            .into_iter()
            .filter_map(|item| match item {
                IterItem::Ref(r) => {
                    let oid = self.resolve(&r.name)?;
                    Some((r.name, oid))
                }
                _ => None,
            })
            .collect()
    }

    /// The reflog of `name` as lines of the files format.
    fn reflog_data(&self, name: &str) -> Option<Vec<u8>> {
        if self.store.is_reftable() {
            return rgit_refs::reflog::FilesReflog::new(&self.git_dir, &self.common_dir, self.hash)
                .read_raw(name)
                .ok()
                .flatten();
        }
        std::fs::read(self.dir_for(name).join("logs").join(name)).ok()
    }

    /// The full entries of the reflog of `name`, oldest first.
    pub fn reflog_entries(&self, name: &str) -> Option<Vec<rgit_refs::reflog::Entry>> {
        if !valid_name(name) {
            return None;
        }
        let data = self.reflog_data(name)?;
        Some(rgit_refs::reflog::Entry::parse_all(&data, self.hash))
    }

    /// The new ids recorded in the reflog of `name`, oldest first.
    pub fn reflog(&self, name: &str) -> Option<Vec<ObjectId>> {
        if !valid_name(name) {
            return None;
        }
        let data = self.reflog_data(name)?;
        let hex_len = self.hash.hex_len();
        let mut out = Vec::new();
        for line in data.split(|&b| b == b'\n') {
            if line.len() < 2 * hex_len + 1 {
                continue;
            }
            if let Ok(oid) = ObjectId::from_hex(self.hash, &line[hex_len + 1..2 * hex_len + 1]) {
                out.push(oid);
            }
        }
        Some(out)
    }
}

/// The prefixes a short name is tried with (`refs/<name>`,
/// `refs/tags/<name>`, ...), in git's order, without
/// `refs/remotes/<name>/HEAD`.
const SHORT_PREFIXES: [&str; 4] = ["refs/", "refs/tags/", "refs/heads/", "refs/remotes/"];

/// How many refs the short name `name` matches (`refs/<name>`,
/// `refs/tags/<name>`, `refs/heads/<name>`, `refs/remotes/<name>`,
/// `refs/remotes/<name>/HEAD`); a full name (`refs/...`) counts once.
/// More than one makes the name ambiguous.
#[must_use]
pub fn ref_matches(refs: &Refs, name: &str) -> usize {
    if name.starts_with("refs/") {
        return 1;
    }
    SHORT_PREFIXES
        .iter()
        .map(|p| format!("{p}{name}"))
        .chain(std::iter::once(format!("refs/remotes/{name}/HEAD")))
        .filter(|f| refs.resolve(f).is_some())
        .count()
}

/// The full name of the ref the short name `name` means (the first that
/// exists in git's order), or `name` itself.
#[must_use]
pub fn full_ref_name(refs: &Refs, name: &str) -> String {
    if name.starts_with("refs/") {
        return name.to_owned();
    }
    SHORT_PREFIXES
        .iter()
        .map(|p| format!("{p}{name}"))
        .chain(std::iter::once(format!("refs/remotes/{name}/HEAD")))
        .find(|f| refs.resolve(f).is_some())
        .unwrap_or_else(|| name.to_owned())
}
