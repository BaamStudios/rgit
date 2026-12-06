// SPDX-License-Identifier: MIT
//! The status of a work tree as data (ADR 0005, step 4, #726): what
//! `git status` computes before it renders anything.
//!
//! The pieces are shared by the `status` command of `rgit-cli` (all its
//! formats) and by `rgit::Repository::status`:
//!
//! - [`head_changes`]: the paths whose `HEAD` entry differs from the index,
//!   found by walking the `HEAD` tree against the sorted index entries and
//!   skipping every directory the cache tree records as unchanged;
//! - [`assemble`]: one [`Change`] per path with something to show (staged,
//!   conflicted, changed in the work tree), in path order;
//! - [`renames`]: staged renames and copies, and work tree renames to
//!   intent-to-add paths ([`renames::options`] reads the settings);
//! - [`operation`]: the merge, rebase, cherry-pick, revert, `am` or
//!   bisection in progress;
//! - [`upstream`]: the upstream of the current branch and how far ahead
//!   and behind it is.
//!
//! Everything here works on the plumbing types (index, object ids,
//! configuration, the revision resolver); objects and work tree files are
//! read through closures, so the command line and the library each use
//! their own object access and content conversion. Nothing is printed.

use std::collections::BTreeMap;

use rgit_hash::ObjectId;
use rgit_index::{Entry, Index};

use crate::submodule::WtState;

mod head;
pub mod operation;
pub mod renames;
pub mod upstream;

pub use head::{HeadChanges, HeadEntry, UnreadableTree, head_changes, head_changes_flat};

/// The type bits of a mode (`S_IFMT`).
pub fn type_bits(mode: u32) -> u32 {
    mode & 0o170_000
}

/// One path with something to show: its `HEAD`, index and work tree
/// state.
#[derive(Debug, Default, Clone)]
pub struct Change {
    /// The `HEAD` entry (mode, id); `None` when `HEAD` does not have the
    /// path.
    pub head: HeadEntry,
    /// The stage-0 entry (mode, id, intent-to-add).
    pub index: Option<(u32, ObjectId, bool)>,
    /// The conflict stages 1 to 3 (mode, id).
    pub stages: [Option<(u32, ObjectId)>; 3],
    /// The mode of the work tree file; `None` when it is deleted.
    pub wt_mode: Option<u32>,
    /// The work tree letter of the short format: `b' '`, `M`, `T`, `D`,
    /// `A` (intent-to-add) or `R` (see [`Change::wt_rename`]); 0 when the
    /// file was not examined (outside a sparse checkout, vouched for by the
    /// file system monitor, an unchanged submodule): unchanged.
    pub wt: u8,
    /// A staged rename or copy to this path: source path, `R`/`C`, score
    /// (percent) and the source's `HEAD` mode and id.
    pub rename: Option<(Vec<u8>, u8, u32, u32, ObjectId)>,
    /// The source of a staged rename (shown at the new path only).
    pub renamed_away: bool,
    /// An intent-to-add path found to be a work tree rename of a deleted
    /// file.
    pub wt_rename: Option<WtRename>,
    /// The work tree state of a submodule (gitlink in the index).
    pub sub: Option<WtState>,
}

/// A work tree rename (see [`Change::wt_rename`]): the source path, the
/// score (percent), and the source's `HEAD` and index sides (mode, id).
#[derive(Debug, Clone)]
pub struct WtRename {
    /// The deleted file whose content reappeared.
    pub from: Vec<u8>,
    /// Similarity in percent.
    pub score: u32,
    /// The source's `HEAD` side (mode, id).
    pub head: (u32, ObjectId),
    /// The source's index side (mode, id).
    pub index: (u32, ObjectId),
}

impl Change {
    /// The index letter of the short format (`HEAD` against the index):
    /// `b' '`, `A`, `D`, `M`, `T`, `R` or `C`.
    pub fn index_letter(&self) -> u8 {
        if let Some(r) = &self.rename {
            return r.1;
        }
        if self.renamed_away {
            return b' ';
        }
        match (self.head, self.index) {
            (None, Some((_, _, false))) => b'A',
            (Some(_), None) => b'D',
            (Some(_), Some((_, _, true))) => b'D',
            (Some((hm, hid)), Some((im, iid, false))) => {
                if type_bits(hm) != type_bits(im) {
                    b'T'
                } else if hm != im || hid != iid {
                    b'M'
                } else {
                    b' '
                }
            }
            _ => b' ',
        }
    }

    /// The two letters of an unresolved conflict (`UU`, `AA`, `DU`, ...)
    /// from the stages present; `None` without conflict stages.
    pub fn conflict_code(&self) -> Option<&'static str> {
        let s = [
            self.stages[0].is_some(),
            self.stages[1].is_some(),
            self.stages[2].is_some(),
        ];
        Some(match s {
            [false, false, false] => return None,
            [true, false, false] => "DD",
            [false, true, false] => "AU",
            [false, false, true] => "UA",
            [true, true, false] => "UD",
            [true, false, true] => "DU",
            [false, true, true] => "AA",
            [true, true, true] => "UU",
        })
    }
}

/// The paths of a status in path order.
pub type Changes = BTreeMap<Vec<u8>, Change>;

/// One [`Change`] for every path with something to show: those in
/// `heads` (sorted by path, from [`head_changes`]), conflicts,
/// intent-to-add entries, submodules and files changed in the work tree.
///
/// `unborn`: there is no `HEAD` commit (every index entry is new).
/// `conflict_mode(pos, entry)` gives the work tree mode of a conflicted
/// entry (`None`: no file). `worktree(pos, entry, change)` fills
/// [`Change::wt`], [`Change::wt_mode`] and [`Change::sub`] of a stage-0
/// entry, which starts out as `Change::default()`; an error ends the
/// assembly.
///
/// Only the paths that are shown are allocated: a clean path costs one
/// comparison.
pub fn assemble<E>(
    index: &Index,
    heads: &[(Vec<u8>, HeadEntry)],
    unborn: bool,
    mut conflict_mode: impl FnMut(usize, &Entry) -> Option<u32>,
    mut worktree: impl FnMut(usize, &Entry, &mut Change) -> Result<(), E>,
) -> Result<Changes, E> {
    let mut changes = Changes::new();
    for (path, head) in heads {
        changes.entry(path.clone()).or_default().head = *head;
    }
    let mut next_head = 0;
    for (pos, e) in index.entries().iter().enumerate() {
        // `heads` and the index are both sorted by path.
        while heads
            .get(next_head)
            .is_some_and(|h| h.0.as_slice() < e.path())
        {
            next_head += 1;
        }
        let listed = unborn || heads.get(next_head).is_some_and(|h| h.0 == e.path());
        if e.stage().is_conflict() {
            let c = changes.entry(e.path().to_vec()).or_default();
            c.stages[usize::from(e.stage().get()) - 1] = Some((e.mode.0, e.id));
            if let Some(mode) = conflict_mode(pos, e) {
                c.wt_mode = Some(mode);
            }
            continue;
        }
        let mut wt = Change::default();
        worktree(pos, e, &mut wt)?;
        let c = if listed {
            changes.entry(e.path().to_vec()).or_default()
        } else if wt.wt != b' ' || e.flags.intent_to_add || e.mode.is_gitlink() {
            let c = changes.entry(e.path().to_vec()).or_default();
            // Not among the HEAD changes: HEAD has the same entry.
            c.head = Some((e.mode.0, e.id));
            c
        } else {
            continue;
        };
        c.index = Some((e.mode.0, e.id, e.flags.intent_to_add));
        c.wt = wt.wt;
        c.wt_mode = wt.wt_mode;
        c.sub = wt.sub;
    }
    Ok(changes)
}
