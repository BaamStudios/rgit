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

/// A compiled pickaxe criterion (`-S`, `-G`, `--find-object`).
#[derive(Debug, Clone)]
pub enum Pickaxe {
    /// `-S<string>`: pairs where the number of occurrences changes.
    Literal(Vec<u8>),
    /// `-S<regex> --pickaxe-regex` (or `-S` ignoring case): the same,
    /// counting matches.
    Count(regex::bytes::Regex),
    /// `-G<regex>`: pairs whose patch adds or removes a matching line.
    Grep(regex::bytes::Regex),
    /// `--find-object`: pairs where one side is one of the objects.
    Objects(Vec<ObjectId>),
}

impl Pickaxe {
    /// The criterion for `pattern`: `grep` for `-G`, else `-S`
    /// (`regex` for `--pickaxe-regex`); `icase` for
    /// `--pickaxe-ignore-case`; `utf8` when the locale is UTF-8 (case
    /// folding beyond ASCII).
    ///
    /// # Errors
    /// git's message for a pattern that does not compile.
    pub fn new(
        pattern: &str,
        grep: bool,
        regex: bool,
        icase: bool,
        utf8: bool,
    ) -> Result<Pickaxe, String> {
        Ok(if grep {
            Pickaxe::Grep(pickaxe_regex(pattern, icase, utf8)?)
        } else if regex {
            Pickaxe::Count(pickaxe_regex(pattern, icase, utf8)?)
        } else if icase {
            // A literal string ignoring case: the escaped pattern.
            Pickaxe::Count(
                regex::bytes::RegexBuilder::new(&regex::escape(pattern))
                    .unicode(utf8)
                    .case_insensitive(true)
                    .build()
                    .map_err(|e| super::messages::invalid_regex(&e.to_string()))?,
            )
        } else {
            Pickaxe::Literal(pattern.as_bytes().to_vec())
        })
    }
}

/// Compile a pickaxe pattern (an extended POSIX regular expression).
///
/// # Errors
/// git's message for a pattern that does not compile.
pub fn pickaxe_regex(
    pattern: &str,
    icase: bool,
    utf8: bool,
) -> Result<regex::bytes::Regex, String> {
    let translated = rgit_revwalk::walk::grep::translate(pattern, true)
        .map_err(super::messages::invalid_regex)?;
    regex::bytes::RegexBuilder::new(&translated)
        .unicode(icase && utf8)
        .case_insensitive(icase)
        .build()
        .map_err(|e| {
            let reason = rgit_revwalk::walk::grep::reason(&e.to_string());
            super::messages::invalid_regex(reason)
        })
}

/// How [`transform`] runs the pickaxe.
pub struct PickaxeRun<'a> {
    /// The criterion.
    pub how: &'a Pickaxe,
    /// `--pickaxe-all`: keep every pair when one matches.
    pub all: bool,
    /// `-G` treats binary contents as text (`-a`, textconv output).
    pub text: bool,
}

/// Run the diffcore transformations on `pairs`: break, rename and copy
/// detection (`core`), the pickaxe and `--diff-filter`, and put the
/// result back in the pairs' order. `contents` gives a side's contents
/// for diffcore, `converted` the contents the pickaxe looks at (after
/// textconv). Returns the pairs and diffcore's report.
pub fn transform(
    pairs: Vec<Pair>,
    core: &diffcore::Options,
    pickaxe: Option<PickaxeRun<'_>>,
    filter: &diffcore::filter::DiffFilter,
    hash: HashKind,
    contents: &dyn diffcore::Contents<Extra>,
    converted: &dyn diffcore::Contents<Extra>,
) -> (Vec<Pair>, diffcore::Report) {
    use diffcore::pickaxe::Criterion;
    if !core.active() && pickaxe.is_none() && !filter.is_active() {
        return (pairs, diffcore::Report::default());
    }
    let (input, restore) = split(pairs, core.detect == diffcore::Detect::Copies, hash);
    let (mut result, report) = diffcore::run(input, core, contents);
    let mut pickaxe_hit = true;
    let all = pickaxe.as_ref().is_some_and(|p| p.all);
    let picked = pickaxe.is_some();
    if let Some(run) = pickaxe {
        let literal;
        let count_re;
        let grep_re;
        let criterion = match run.how {
            Pickaxe::Literal(s) => {
                literal = move |d: &[u8]| diffcore::pickaxe::count_literal(d, s);
                Criterion::Count(&literal)
            }
            Pickaxe::Count(re) => {
                count_re = move |d: &[u8]| re.find_iter(d).count();
                Criterion::Count(&count_re)
            }
            Pickaxe::Grep(re) => {
                grep_re = move |l: &[u8]| re.is_match(l);
                Criterion::Grep {
                    matches: &grep_re,
                    text: run.text,
                }
            }
            Pickaxe::Objects(ids) => Criterion::Objects(ids),
        };
        result = diffcore::pickaxe::pickaxe(result, &criterion, run.all, converted);
        pickaxe_hit = !result.is_empty();
    }
    // Back to the caller's pairs, in order (unmerged paths where they
    // were; they never match a pickaxe).
    let pairs = restore.restore(result, !picked || (all && pickaxe_hit));
    (
        filter.apply_by(pairs, |p: &Pair| (p.status(), p.is_rewrite())),
        report,
    )
}

/// `-R`: swap the sides of every pair (not of unmerged paths).
pub fn reverse(pairs: &mut [Pair]) {
    for p in pairs {
        if !p.unmerged {
            std::mem::swap(&mut p.old, &mut p.new);
            std::mem::swap(&mut p.old_path, &mut p.path);
        }
    }
}
