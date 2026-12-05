// SPDX-License-Identifier: MIT
//! File pairs of [`super::collect`] through `rgit_diff::diffcore` (break,
//! rename and copy detection, pickaxe) and back.
//!
//! [`split`] turns the pairs into diffcore's input and keeps what
//! diffcore does not carry (unmerged paths, the names of the original
//! pairs); [`Restore::restore`] puts the result back in the original
//! order. In between the caller runs `rgit_diff::diffcore::run` and
//! anything else on diffcore's pairs (the command line's pickaxe).

use std::collections::HashSet;
use std::path::PathBuf;

use rgit_diff::diffcore;
use rgit_hash::{HashKind, ObjectId};

use super::collect::{Pair, Side};

/// What diffcore carries along for each side: the index of the original
/// pair and the file holding the contents.
pub type Extra = (usize, Option<PathBuf>);
/// One side as diffcore sees it.
pub type CoreSide = diffcore::Side<Extra>;
/// One pair as diffcore sees it.
pub type CorePair = diffcore::FilePair<Extra>;

/// The side of a pair a diffcore side stands for.
pub fn side_of(side: &CoreSide) -> Side {
    Side {
        mode: side.mode,
        oid: side.oid,
        file: side.extra.1.clone(),
    }
}

/// What [`split`] keeps for [`Restore::restore`].
pub struct Restore {
    /// The original pairs, to keep their names (`--no-index` shows
    /// `/dev/null` for a missing side); `None` for unmerged ones.
    originals: Vec<Option<Pair>>,
    /// The unmerged pairs with their position.
    unmerged: Vec<(usize, Pair)>,
    /// Positions of pairs that only serve as copy sources.
    source_only: HashSet<usize>,
}

/// The pairs as diffcore's input. With `copies` (copy detection) the old
/// side of an unmerged path is a copy source like a modified file's; the
/// pair itself is not shown.
pub fn split(pairs: Vec<Pair>, copies: bool, hash: HashKind) -> (Vec<CorePair>, Restore) {
    let side = |i: usize, path: &[u8], s: &Option<Side>| {
        s.as_ref().map(|s| diffcore::Side {
            path: path.to_vec(),
            mode: s.mode,
            oid: s.oid,
            extra: (i, s.file.clone()),
        })
    };
    let mut restore = Restore {
        originals: Vec::with_capacity(pairs.len()),
        unmerged: Vec::new(),
        source_only: HashSet::new(),
    };
    let mut input: Vec<CorePair> = Vec::with_capacity(pairs.len());
    for (i, p) in pairs.into_iter().enumerate() {
        if p.unmerged {
            if copies && let Some(old) = &p.old {
                let one = side(i, &p.old_path, &p.old);
                let two = diffcore::Side {
                    path: p.path.clone(),
                    mode: old.mode,
                    oid: ObjectId::null(hash),
                    extra: (i, None),
                };
                input.push(diffcore::FilePair::new(one, Some(two)));
                restore.source_only.insert(i);
            }
            restore.unmerged.push((i, p));
            restore.originals.push(None);
            continue;
        }
        let one = side(i, &p.old_path, &p.old);
        let mut two = side(i, &p.path, &p.new);
        if p.dirty_submodule != 0 {
            // A dirty submodule keeps the recorded commit; diffcore must
            // not drop it as unmodified.
            if let Some(t) = two.as_mut() {
                t.oid = ObjectId::null(hash);
            }
        }
        input.push(diffcore::FilePair::new(one, two));
        restore.originals.push(Some(p));
    }
    (input, restore)
}

impl Restore {
    /// diffcore's `result` as pairs, in the original order; the unmerged
    /// paths where they were when `keep_unmerged`.
    pub fn restore(mut self, result: Vec<CorePair>, keep_unmerged: bool) -> Vec<Pair> {
        let mut out: Vec<(usize, Pair)> = Vec::with_capacity(result.len() + self.unmerged.len());
        for fp in result {
            let anchor = fp.two.as_ref().or(fp.one.as_ref()).map_or(0, |s| s.extra.0);
            let back = |s: &Option<CoreSide>| s.as_ref().map(side_of);
            let path = fp
                .two
                .as_ref()
                .or(fp.one.as_ref())
                .map(|s| s.path.clone())
                .unwrap_or_default();
            let old_path = fp
                .one
                .as_ref()
                .map_or_else(|| path.clone(), |s| s.path.clone());
            let renamed = match fp.status {
                diffcore::Status::Renamed => Some(b'R'),
                diffcore::Status::Copied => Some(b'C'),
                _ => None,
            };
            if renamed.is_none() && self.source_only.contains(&anchor) {
                continue;
            }
            if renamed.is_none() {
                if let Some(mut p) = self.originals.get_mut(anchor).and_then(Option::take) {
                    p.score = fp.score;
                    out.push((anchor, p));
                    continue;
                }
            }
            out.push((
                anchor,
                Pair {
                    old_path,
                    path,
                    old: back(&fp.one),
                    new: back(&fp.two),
                    unmerged: false,
                    renamed,
                    score: fp.score,
                    dirty_submodule: 0,
                },
            ));
        }
        if keep_unmerged {
            for (i, p) in self.unmerged {
                let pos = out.partition_point(|(a, _)| *a < i);
                out.insert(pos, (i, p));
            }
        }
        out.into_iter().map(|(_, p)| p).collect()
    }
}
