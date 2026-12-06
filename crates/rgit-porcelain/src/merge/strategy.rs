// SPDX-License-Identifier: MIT
//! The merge strategies of `git merge` (git-merge(1), MERGE STRATEGIES)
//! that `merge` and the library share (#731): their names, which heads
//! still need merging, and the `octopus` strategy for several heads.

use rgit_hash::ObjectId;
use rgit_merge::{Commits, MergeResult, Objects, Options};

use crate::messages::merge as msg;

/// A built-in merge strategy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// `ort`, the default for one head.
    Ort,
    /// `recursive`, an alias of `ort`.
    Recursive,
    /// `resolve`: the trivial in-index merge, then file by file.
    Resolve,
    /// `octopus`, the default for several heads.
    Octopus,
    /// `ours`: the result is our tree.
    Ours,
    /// `subtree`: `ort` with the trees shifted to match.
    Subtree,
}

impl Strategy {
    /// The strategy called `name`.
    pub fn from_name(name: &str) -> Option<Strategy> {
        Some(match name {
            "ort" => Strategy::Ort,
            "recursive" => Strategy::Recursive,
            "resolve" => Strategy::Resolve,
            "octopus" => Strategy::Octopus,
            "ours" => Strategy::Ours,
            "subtree" => Strategy::Subtree,
            _ => return None,
        })
    }

    /// Its name.
    pub fn name(self) -> &'static str {
        match self {
            Strategy::Ort => "ort",
            Strategy::Recursive => "recursive",
            Strategy::Resolve => "resolve",
            Strategy::Octopus => "octopus",
            Strategy::Ours => "ours",
            Strategy::Subtree => "subtree",
        }
    }

    /// Whether the merge engine of `rgit-merge` does the work (`ort`,
    /// `recursive`, `subtree`).
    pub fn is_ort(self) -> bool {
        matches!(
            self,
            Strategy::Ort | Strategy::Recursive | Strategy::Subtree
        )
    }
}

/// Whether `name` is a built-in strategy.
pub fn is_builtin(name: &str) -> bool {
    Strategy::from_name(name).is_some()
}

/// The commits of `tips` that no other one contains, in their order.
///
/// # Errors
/// When the history cannot be read.
pub fn independent(
    commits: &dyn Commits,
    tips: &[ObjectId],
) -> Result<Vec<ObjectId>, rgit_merge::Error> {
    let mut out = Vec::new();
    'outer: for (i, a) in tips.iter().enumerate() {
        for (j, b) in tips.iter().enumerate() {
            if i == j || a == b {
                continue;
            }
            if rgit_merge::merge_bases(commits, a, b)?.contains(a) {
                continue 'outer;
            }
        }
        out.push(*a);
    }
    Ok(out)
}

/// What the `octopus` strategy did ([`octopus`]).
#[derive(Debug)]
pub struct Octopus {
    /// What it reports, line by line ("Trying simple merge with x", the
    /// engine's messages, ...), each line ending in a newline.
    pub out: Vec<u8>,
    /// The commits merged: `HEAD` (unless a fast-forward replaced it) and
    /// the heads merged or fast-forwarded to, in order. One commit only:
    /// every head was a fast-forward to it.
    pub merged: Vec<ObjectId>,
    /// The merged tree.
    pub tree: ObjectId,
    /// The merge of the last head when it left conflicts.
    pub conflicted: Option<MergeResult>,
    /// A head before the last one left conflicts: the strategy failed
    /// (`out` ends with "Should not be doing an octopus.").
    pub failed: bool,
}

/// The `octopus` strategy: the heads (`(commit, name)`, the name as given)
/// are merged into `head` (with the tree `head_tree`) one after the other,
/// fast-forwarding while nothing was merged yet and `fast_forward`
/// allows it; only the last one may leave conflicts (git-merge(1), MERGE
/// STRATEGIES). Each head is merged file by file without renames with
/// the engine options `options(i)` gives for head `i`; `tree_of` gives
/// the tree of a commit.
///
/// # Errors
/// When the history or an object cannot be read (`merge_error` turns
/// the engine's errors into the caller's), or as `options` and `tree_of`
/// fail.
#[allow(clippy::too_many_arguments)]
pub fn octopus<E>(
    objects: &dyn Objects,
    commits: &dyn Commits,
    head: ObjectId,
    head_tree: ObjectId,
    heads: &[(ObjectId, &str)],
    fast_forward: bool,
    mut options: impl FnMut(usize) -> Result<Options, E>,
    mut tree_of: impl FnMut(&ObjectId) -> Result<ObjectId, E>,
    merge_error: impl Fn(rgit_merge::Error) -> E,
) -> Result<Octopus, E> {
    let mut merged: Vec<ObjectId> = vec![head];
    let mut tree = head_tree;
    let mut trees_merged = false;
    let mut out = Vec::new();
    for (i, (commit, arg)) in heads.iter().enumerate() {
        let mut bases: Vec<ObjectId> = Vec::new();
        for m in &merged {
            for b in rgit_merge::merge_bases(commits, m, commit).map_err(&merge_error)? {
                if !bases.contains(&b) {
                    bases.push(b);
                }
            }
        }
        let bases = independent(commits, &bases).map_err(&merge_error)?;
        if bases.contains(commit) {
            out.extend_from_slice(msg::octopus_up_to_date(arg).as_bytes());
            continue;
        }
        if !trees_merged && fast_forward && bases == merged {
            out.extend_from_slice(msg::octopus_fast_forward(arg).as_bytes());
            tree = tree_of(commit)?;
            merged = vec![*commit];
            continue;
        }
        out.extend_from_slice(msg::octopus_trying(arg).as_bytes());
        trees_merged = true;
        let base_tree = match bases.first() {
            Some(b) => tree_of(b)?,
            None => ObjectId::empty_tree(head.kind()),
        };
        let their_tree = tree_of(commit)?;
        let mut opts = options(i)?;
        // The octopus strategy merges file by file, without renames.
        opts.renames = false;
        let r = rgit_merge::merge_trees(objects, &base_tree, &tree, &their_tree, &opts)
            .map_err(&merge_error)?;
        for m in &r.messages {
            out.extend_from_slice(&m.text);
            out.push(b'\n');
        }
        merged.push(*commit);
        tree = r.tree;
        if !r.clean {
            let failed = i + 1 < heads.len();
            if failed {
                out.extend_from_slice(msg::OCTOPUS_STOP.as_bytes());
            }
            return Ok(Octopus {
                out,
                merged,
                tree,
                conflicted: Some(r),
                failed,
            });
        }
    }
    Ok(Octopus {
        out,
        merged,
        tree,
        conflicted: None,
        failed: false,
    })
}
