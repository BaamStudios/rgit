// SPDX-License-Identifier: MIT
//! Facts about nested repositories (submodules) read from their files.

use std::path::Path;

use rgit_hash::{HashKind, ObjectId};
use rgit_refs::RefStore;

/// The commit checked out in the submodule (or nested repository) at the
/// directory `dir`: its `.git` directory or `gitdir:` file, then `HEAD`.
/// `None` when there is none or it cannot be read.
pub fn submodule_head(dir: &Path, hash: HashKind) -> Option<ObjectId> {
    let dot_git = dir.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    let git_dir = if meta.is_dir() {
        dot_git
    } else {
        let data = std::fs::read(&dot_git).ok()?;
        let rest = data.strip_prefix(b"gitdir:")?;
        let target = std::str::from_utf8(rest).ok()?.trim();
        dir.join(target)
    };
    rgit_refs::files::FilesStore::new(git_dir, hash)
        .resolve_oid("HEAD")
        .ok()
        .flatten()
}

/// Whether the nested repository at `dir` has a commit checked out but
/// uses another object format than `hash`: its commit cannot be recorded
/// in a gitlink.
pub fn submodule_of_other_hash(dir: &Path, hash: HashKind) -> bool {
    let other = match hash {
        HashKind::Sha1 => HashKind::Sha256,
        HashKind::Sha256 => HashKind::Sha1,
    };
    submodule_head(dir, other).is_some()
}

/// The state of a submodule's work tree against the commit recorded in
/// the superproject.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WtState {
    /// The commit checked out in the submodule, if it is populated.
    pub head: Option<ObjectId>,
    /// `HEAD` differs from the recorded commit.
    pub new_commits: bool,
    /// Tracked files are modified or staged (or a nested submodule is).
    pub modified: bool,
    /// There are untracked files.
    pub untracked: bool,
}

impl WtState {
    /// Modified or untracked content.
    pub fn dirty(&self) -> bool {
        self.modified || self.untracked
    }

    /// Anything to report.
    pub fn changed(&self) -> bool {
        self.new_commits || self.dirty()
    }
}
