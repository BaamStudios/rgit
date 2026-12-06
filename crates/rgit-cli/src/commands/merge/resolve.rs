// SPDX-License-Identifier: MIT
//! The `resolve` strategy and the trivial in-index merge of `git merge`
//! (Documentation/merge-strategies.adoc, git-read-tree.adoc "3-Way Merge",
//! technical/trivial-merge.adoc), implemented natively in
//! [`rgit_porcelain::merge::resolve`].
//!
//! Every path is first merged with the table of trivial-merge.adoc: the
//! trivial merge (`read-tree -m --trivial`) accepts only results that need
//! no file-level merging; `resolve` also takes the cases of `--aggressive`
//! (a path removed on one side and unchanged on the other, or removed on
//! both) and merges the rest file by file: regular files changed on both
//! sides get a content merge, everything else stays in conflict. The
//! messages were taken from the `git` binary; the conflict marker labels
//! are temporary file names (`.merge_file_XXXXXX`) as with git.

use rgit_diff::merge::ConflictStyle;
use rgit_hash::ObjectId;
use rgit_porcelain::merge::resolve as core;

use crate::commands::read_tree::unpack_failed;
use crate::prelude::*;
use crate::repository::Repo;

/// The result of [`resolve`]: the merge, its output and the paths whose
/// index entries change.
pub(crate) type Resolved = core::Resolved;

/// A line of output, on standard error when `err`.
pub(crate) use rgit_porcelain::merge::resolve::Line;

/// Prints `lines` to their streams.
pub(crate) fn print(lines: &[Line]) {
    use std::io::Write as _;
    for l in lines {
        if l.err {
            let _ = std::io::stdout().flush();
            eprintln!("{}", l.text);
        } else {
            println!("{}", l.text);
        }
    }
    let _ = std::io::stdout().flush();
}

fn die(e: core::Error) -> Die {
    match e {
        core::Error::Unpack(e) => unpack_failed(e),
        core::Error::MissingObject(m) | core::Error::Write(m) => Die::Fatal(m),
    }
}

/// The tree of the trivial in-index merge, `None` when a path needs a
/// file-level merge; `changed` gets the paths whose index entry would
/// change.
pub(super) fn trivial(
    repo: &Repo,
    base: &ObjectId,
    head: &ObjectId,
    theirs: &ObjectId,
    changed: &mut Vec<Vec<u8>>,
) -> Result<Option<ObjectId>, Die> {
    let paths = crate::index_config::path_options();
    core::trivial(repo.odb(), paths, base, head, theirs, changed).map_err(die)
}

/// The `resolve` strategy: the result (with conflict stages and the
/// work-tree versions of conflicted paths in its tree), its output and the
/// paths whose index entries change.
pub(crate) fn resolve(
    repo: &Repo,
    bases: &[ObjectId],
    head: &ObjectId,
    theirs: &ObjectId,
    style: ConflictStyle,
) -> Result<Resolved, Die> {
    let paths = crate::index_config::path_options();
    core::resolve(repo.odb(), paths, bases, head, theirs, style).map_err(die)
}
