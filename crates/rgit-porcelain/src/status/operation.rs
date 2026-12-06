// SPDX-License-Identifier: MIT
//! The operation in progress in a repository: a merge, rebase,
//! cherry-pick, revert, `am` session or bisection, read from the files
//! they leave in the git directory.
//!
//! Commit ids in the results are abbreviated by a function of the caller
//! (`abbrev`), as the status banners show them.

use std::path::Path;

use rgit_hash::{HashKind, ObjectId};

/// A cherry-pick or revert in progress.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Sequencing {
    /// A revert, not a cherry-pick.
    pub revert: bool,
    /// The abbreviated commit of `CHERRY_PICK_HEAD` or `REVERT_HEAD`;
    /// `None` when only the sequence (`sequencer/`) is left.
    pub commit: Option<String>,
}

/// A rebase in progress (`rebase-merge/`, or `rebase-apply/` of
/// `rebase --apply`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Rebase {
    /// `rebase --apply`: no todo list.
    pub apply: bool,
    /// The new base, when `onto` names a commit.
    pub onto: Option<ObjectId>,
    /// The branch being rebased (short name); `None` for a detached
    /// `HEAD`.
    pub branch: Option<String>,
    /// The commands done, with abbreviated commits.
    pub done: Vec<String>,
    /// The commands still to do, with abbreviated commits.
    pub todo: Vec<String>,
    /// Stopped for the user to edit (`edit`, `break`, a failed `exec`),
    /// not at a conflict (whose message waits in `MERGE_MSG`).
    pub editing: bool,
}

/// Whether a merge is being concluded (`MERGE_HEAD`).
pub fn merging(git_dir: &Path) -> bool {
    git_dir.join("MERGE_HEAD").exists()
}

/// The cherry-pick or revert in progress, if any. `None` during a rebase
/// (its banner replaces this one).
pub fn sequencing(
    git_dir: &Path,
    hash: HashKind,
    abbrev: impl Fn(ObjectId) -> String,
) -> Option<Sequencing> {
    if git_dir.join("rebase-merge").is_dir() {
        return None;
    }
    let pseudo = |name: &str| {
        rgit_refs::read_root_ref_text(git_dir, name)
            .ok()
            .and_then(|s| ObjectId::from_hex(hash, s.trim_end().as_bytes()).ok())
    };
    if let Some(id) = pseudo("CHERRY_PICK_HEAD") {
        return Some(Sequencing {
            revert: false,
            commit: Some(abbrev(id)),
        });
    }
    if let Some(id) = pseudo("REVERT_HEAD") {
        return Some(Sequencing {
            revert: true,
            commit: Some(abbrev(id)),
        });
    }
    let todo = std::fs::read_to_string(git_dir.join("sequencer/todo")).ok()?;
    let first = todo
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty() && !l.starts_with('#'))?;
    let word = first.split([' ', '\t']).next().unwrap_or_default();
    let revert = match word {
        "pick" | "p" => false,
        "revert" => true,
        _ => return None,
    };
    Some(Sequencing {
        revert,
        commit: None,
    })
}

/// A bisection in progress (`BISECT_LOG`): `Some(start)` with the branch
/// it started from (an abbreviated commit when it started on a detached
/// `HEAD`), `start` is `None` when that is not known.
pub fn bisecting(
    git_dir: &Path,
    hash: HashKind,
    abbrev: impl Fn(ObjectId) -> String,
) -> Option<Option<String>> {
    if !git_dir.join("BISECT_LOG").exists() {
        return None;
    }
    let start = std::fs::read(git_dir.join("BISECT_START"))
        .ok()
        .map(rgit_bstr::from_vec);
    let start = start
        .map(|s| s.trim_end_matches('\n').to_string())
        .filter(|s| !s.is_empty());
    Some(start.map(|s| match ObjectId::from_hex(hash, s.as_bytes()) {
        Ok(id) => abbrev(id),
        Err(_) => s,
    }))
}

/// The `am` session in progress (`rebase-apply/applying`), if any:
/// whether its current patch is empty.
pub fn am_session(git_dir: &Path) -> Option<bool> {
    let dir = git_dir.join("rebase-apply");
    if !dir.join("applying").exists() {
        return None;
    }
    Some(std::fs::metadata(dir.join("patch")).is_ok_and(|m| m.len() == 0))
}

/// The rebase in progress, if any.
pub fn rebasing(
    git_dir: &Path,
    hash: HashKind,
    abbrev: impl Fn(ObjectId) -> String,
) -> Option<Rebase> {
    let mut dir = git_dir.join("rebase-merge");
    let mut apply = false;
    if !dir.is_dir() {
        dir = git_dir.join("rebase-apply");
        if !dir.is_dir() || dir.join("applying").exists() {
            return None;
        }
        apply = true;
    }
    let read = |name: &str| {
        std::fs::read(dir.join(name))
            .map(rgit_bstr::from_vec)
            .unwrap_or_default()
    };
    let onto = ObjectId::from_hex(hash, read("onto").trim().as_bytes()).ok();
    let head_name = read("head-name");
    let branch = head_name
        .trim_end()
        .strip_prefix("refs/heads/")
        .map(str::to_owned);
    let lines = |text: String| -> Vec<String> {
        text.lines()
            .map(str::trim)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(|l| todo_line(l, hash, &abbrev))
            .collect()
    };
    Some(Rebase {
        apply,
        onto,
        branch,
        done: lines(read("done")),
        todo: lines(read("git-rebase-todo")),
        editing: !git_dir.join("MERGE_MSG").exists(),
    })
}

/// A line of a todo list with its commits abbreviated.
fn todo_line(l: &str, hash: HashKind, abbrev: &impl Fn(ObjectId) -> String) -> String {
    let mut parts = l.splitn(3, [' ', '\t']);
    let mut word = parts.next().unwrap_or_default().to_owned();
    let Some(mut name) = parts.next() else {
        return l.to_owned();
    };
    let mut rest = parts.next();
    // `fixup -C <commit>`, `merge -c <commit>`.
    if matches!(name, "-C" | "-c")
        && let Some(r) = rest
    {
        word = format!("{word} {name}");
        let mut more = r.splitn(2, [' ', '\t']);
        name = more.next().unwrap_or_default();
        rest = more.next();
    }
    let name = ObjectId::from_hex(hash, name.as_bytes())
        .map(abbrev)
        .unwrap_or_else(|_| name.to_owned());
    // The parents of a `merge` are abbreviated too.
    let merged;
    if matches!(word.as_str(), "merge" | "m")
        && let Some(r) = rest
    {
        let mut words: Vec<String> = Vec::new();
        let mut comment = false;
        for w in r.split(' ') {
            comment |= w.starts_with('#');
            words.push(match ObjectId::from_hex(hash, w.as_bytes()) {
                Ok(id) if !comment => abbrev(id),
                _ => w.to_owned(),
            });
        }
        merged = words.join(" ");
        rest = Some(merged.as_str());
    }
    match rest {
        Some(r) => format!("{word} {name} {r}"),
        None => format!("{word} {name}"),
    }
}
