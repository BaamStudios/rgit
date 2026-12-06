// SPDX-License-Identifier: MIT
//! Combined diffs (Documentation/diff-generate-patch.adoc "Combined diff
//! format"): a result compared with several parents at once, `-c`
//! (`--combined`) and `--cc` (dense). Used for merges (`diff-tree -c`,
//! `log --cc`) and for unmerged paths of a work tree diff (stages 2 and
//! 3 against the work tree file, what `git diff` shows for a conflict).
//!
//! A patch has one column per parent: `+` for a result line that parent
//! does not have, `-` for a parent line the result lost (equal lost lines
//! of several parents share a row). Rows that differ from some parent
//! form changes; `--cc` keeps only the changes that are not simply one
//! parent's version taken over, and the hunks show three lines of context
//! around the changes kept (lines of other changes do not count as
//! context). These rules, the hunk header and the funcname quirk (the
//! line found loses its last character) were derived from the
//! documentation and the `git` binary.

use rgit_diff::{DiffOptions, diff_lines, split_lines};
use rgit_hash::{HashKind, ObjectId};

use super::DiffError;

const CONTEXT: usize = 3;
const FUNCNAME_MAX: usize = 40;

/// A tree entry: mode and object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Side {
    /// The mode.
    pub mode: u32,
    /// The object.
    pub oid: ObjectId,
}

/// A path that differs from every parent.
#[derive(Debug, Clone)]
pub struct File {
    /// The path in the result.
    pub path: Vec<u8>,
    /// Each parent's side (`None`: not there).
    pub parents: Vec<Option<Side>>,
    /// The result's side (`None`: deleted).
    pub result: Option<Side>,
    /// The path in each parent (another one after rename detection).
    pub parent_paths: Vec<Vec<u8>>,
    /// The status against each parent (`R` for a rename).
    pub statuses: Vec<u8>,
    /// The result's contents when they are not in the object database
    /// (a work tree file).
    pub result_data: Option<Vec<u8>>,
}

/// The status letter of `result` against one parent (`A`, `D`, `T`,
/// `M`).
pub fn status(parent: Option<Side>, result: Option<Side>) -> char {
    match (parent, result) {
        (None, _) => 'A',
        (_, None) => 'D',
        (Some(p), Some(r)) if p.mode & 0o170000 != r.mode & 0o170000 => 'T',
        _ => 'M',
    }
}

/// Reads a work tree file (a side at a path) in its blob form.
pub type ReadContents<'a, E> = dyn FnMut(&super::collect::Side, &[u8]) -> Result<Vec<u8>, E> + 'a;

/// How a work tree diff shows unmerged paths.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnmergedAs {
    /// "Unmerged" and the diff against stage 2 (ours).
    Default,
    /// "Unmerged" and the diff against stage 1, 2 or 3 (`-1`, `-2`,
    /// `-3`), or nothing more (`-0`).
    Stage(usize),
    /// The combined diff of stages 2 and 3 with the work tree file
    /// (`-c`, `--cc`, the patch of `git diff`), where it differs from
    /// both.
    Combined,
}

/// Work tree diffs (`diff`, `diff-files`) with unmerged paths: replaces
/// the pairs `collect::files` made for them according to `how`, and
/// returns the paths shown as combined diffs.
///
/// `contents` reads a work tree file in its blob form.
///
/// # Errors
/// What `contents` returns; a work tree file that cannot be hashed.
pub fn worktree<E: From<DiffError>>(
    unmerged: &[super::collect::Unmerged],
    pairs: Vec<super::collect::Pair>,
    how: UnmergedAs,
    hash: HashKind,
    contents: &mut ReadContents<'_, E>,
) -> Result<(Vec<File>, Vec<super::collect::Pair>), E> {
    use super::collect::Pair;
    if how == UnmergedAs::Default || unmerged.is_empty() {
        return Ok((Vec::new(), pairs));
    }
    let side = |s: &super::collect::Side| Side {
        mode: s.mode,
        oid: s.oid,
    };
    let mut files = Vec::new();
    let mut combined: std::collections::HashSet<&[u8]> = std::collections::HashSet::new();
    if how == UnmergedAs::Combined {
        for u in unmerged {
            let parents = [
                u.stages[1].as_ref().map(side),
                u.stages[2].as_ref().map(side),
            ];
            let (result, data) = match &u.file {
                Some(f) => {
                    let data = contents(f, &u.path)?;
                    let oid = match (&f.file, f.mode == super::collect::GITLINK_MODE) {
                        // A submodule: the commit checked out there.
                        (Some(dir), true) => crate::submodule::submodule_head(dir, hash)
                            .unwrap_or_else(|| ObjectId::null(hash)),
                        _ => rgit_hash::hash_object(hash, "blob", &data)
                            .map_err(|e| DiffError::Fatal(e.to_string()))?,
                    };
                    (Some(Side { mode: f.mode, oid }), Some(data))
                }
                None => (None, None),
            };
            if parents.contains(&result) {
                continue;
            }
            // The work tree file is not hashed: its id shows as zeros.
            let result = result.map(|r| Side {
                mode: r.mode,
                oid: ObjectId::null(hash),
            });
            combined.insert(&u.path);
            files.push(File {
                path: u.path.clone(),
                parent_paths: vec![u.path.clone(); 2],
                statuses: parents.iter().map(|p| status(*p, result) as u8).collect(),
                parents: parents.to_vec(),
                result,
                result_data: data,
            });
        }
    }
    let mut rest = Vec::with_capacity(pairs.len());
    let mut last_unmerged: Option<Vec<u8>> = None;
    for p in pairs {
        if combined.contains(&p.path[..]) {
            continue;
        }
        if p.unmerged {
            last_unmerged = Some(p.path.clone());
            let path = p.path.clone();
            rest.push(p);
            if let UnmergedAs::Stage(n @ 1..=3) = how {
                let u = unmerged.iter().find(|u| u.path == path);
                if let Some((Some(s), Some(f))) = u.map(|u| (&u.stages[n - 1], &u.file)) {
                    rest.push(Pair::new(path, Some(s.clone()), Some(f.clone())));
                }
            }
            continue;
        }
        // The pair against "ours" that follows the "Unmerged" one.
        if matches!(how, UnmergedAs::Stage(_)) && last_unmerged.as_deref() == Some(&p.path[..]) {
            continue;
        }
        rest.push(p);
    }
    Ok((files, rest))
}

/// How [`write_file`] writes a combined patch.
#[derive(Debug, Clone, Copy)]
pub struct CombinedOptions<'a> {
    /// `--cc`: leave out changes that take over one parent's version.
    pub dense: bool,
    /// `--combined-all-paths`: a `---` line for every parent.
    pub all_paths: bool,
    /// `core.quotePath`.
    pub quote: bool,
    /// The line diff with each parent.
    pub diff: &'a DiffOptions,
    /// The prefixes of the `---` and `+++` names (`a/` and `b/`,
    /// `diff.noprefix`, `diff.mnemonicPrefix`, `--src-prefix`).
    pub prefixes: (&'a [u8], &'a [u8]),
}

/// A row of the combined patch.
#[derive(Debug, Clone)]
struct Row<'a> {
    line: &'a [u8],
    /// The parents the row is new to (a result line) or was lost from.
    mask: u64,
    /// A line lost from the parents in `mask`; otherwise a result line.
    lost: bool,
    /// Index of the result line (for lost rows: the next one).
    at: usize,
}

/// Merges `new` (lost lines of parent `bit`) into `rows` by their longest
/// common subsequence: equal lines share a row. Matches are taken as late
/// as possible, and where both lists have lines of their own the earlier
/// parents' lines come first (as git shows them). Lines are compared
/// with the whitespace options `ws` (the earlier parent's text is kept).
fn merge_lost<'a>(
    rows: &mut Vec<(&'a [u8], u64)>,
    new: &[&'a [u8]],
    bit: u64,
    ws: &rgit_diff::Whitespace,
) {
    let same = |a: &[u8], b: &[u8]| match rgit_diff::whitespace::key(a, ws) {
        Some(k) => rgit_diff::whitespace::key(b, ws) == Some(k),
        None => a == b,
    };
    if rows.is_empty() {
        rows.extend(new.iter().map(|l| (*l, bit)));
        return;
    }
    // Work on the reversed lists so that greedy matches are the latest.
    let old: Vec<(&[u8], u64)> = rows.iter().rev().copied().collect();
    let new: Vec<&[u8]> = new.iter().rev().copied().collect();
    let (n, m) = (old.len(), new.len());
    let mut lcs = vec![vec![0usize; m + 1]; n + 1];
    for i in (0..n).rev() {
        for j in (0..m).rev() {
            lcs[i][j] = if same(old[i].0, new[j]) {
                lcs[i + 1][j + 1] + 1
            } else {
                lcs[i + 1][j].max(lcs[i][j + 1])
            };
        }
    }
    let mut out = Vec::with_capacity(n + m);
    let (mut i, mut j) = (0, 0);
    while i < n || j < m {
        if i < n && j < m && same(old[i].0, new[j]) {
            out.push((old[i].0, old[i].1 | bit));
            i += 1;
            j += 1;
        } else if j < m && (i == n || lcs[i][j + 1] >= lcs[i + 1][j]) {
            out.push((new[j], bit));
            j += 1;
        } else {
            out.push(old[i]);
            i += 1;
        }
    }
    out.reverse();
    *rows = out;
}

/// Appends the combined patch of `f`, whose contents are `result` and
/// `parents` (one per parent of `f`, after any textconv), `binary` when
/// any of them is (or the `diff` attribute says so). `abbrev` writes the
/// ids of the `index` line. A dense patch of a file without interesting
/// changes writes nothing.
pub fn write_file(
    out: &mut Vec<u8>,
    f: &File,
    result: &[u8],
    parents: &[Vec<u8>],
    binary: bool,
    opts: &CombinedOptions<'_>,
    abbrev: &dyn Fn(Option<Side>) -> String,
) {
    let r_lines = split_lines(result);
    let n = r_lines.len();
    let all: u64 = (1u64 << f.parents.len()) - 1;
    let mut added = vec![0u64; n];
    let mut lost: Vec<Vec<(&[u8], u64)>> = vec![Vec::new(); n + 1];
    let p_lines: Vec<Vec<&[u8]>> = parents.iter().map(|p| split_lines(p)).collect();
    if !binary {
        for (p, pl) in p_lines.iter().enumerate() {
            let bit = 1u64 << p;
            for c in diff_lines(pl, &r_lines, opts.diff) {
                for a in added.iter_mut().skip(c.b_start).take(c.b_len) {
                    *a |= bit;
                }
                if c.a_len > 0 {
                    merge_lost(
                        &mut lost[c.b_start],
                        &pl[c.a_start..c.a_start + c.a_len],
                        bit,
                        &opts.diff.whitespace,
                    );
                }
            }
        }
    }

    // The rows in order.
    let mut rows: Vec<Row<'_>> = Vec::new();
    for j in 0..=n {
        for (line, mask) in &lost[j] {
            rows.push(Row {
                line,
                mask: *mask,
                lost: true,
                at: j,
            });
        }
        if j < n {
            rows.push(Row {
                line: r_lines[j],
                mask: added[j],
                lost: false,
                at: j,
            });
        }
    }
    let changed = |r: &Row<'_>| r.lost || r.mask != 0;

    // Changes: runs of changed rows, joined when fewer than CONTEXT
    // unchanged lines lie between them; with --cc only those that are not
    // one parent's version taken over (or several equal parents' versions).
    let mut keep = vec![false; rows.len()];
    let mut i = 0;
    while i < rows.len() {
        if !changed(&rows[i]) {
            i += 1;
            continue;
        }
        let start = i;
        let mut end = i;
        let mut gap = 0;
        while i < rows.len() {
            if changed(&rows[i]) {
                end = i + 1;
                gap = 0;
            } else {
                gap += 1;
                if gap >= CONTEXT {
                    break;
                }
            }
            i += 1;
        }
        let group = &rows[start..end];
        let union = group
            .iter()
            .filter(|r| changed(r))
            .fold(0, |m, r| m | r.mask);
        let simple = union != all && group.iter().filter(|r| changed(r)).all(|r| r.mask == union);
        if !(opts.dense && simple) {
            for (k, r) in keep[start..end].iter_mut().zip(group) {
                *k = changed(r);
            }
        }
        i = end;
    }
    let interesting = keep.iter().any(|k| *k);

    // Header.
    let shown_path = |out: &mut Vec<u8>, prefix: &[u8]| {
        let mut full = prefix.to_vec();
        full.extend_from_slice(&f.path);
        rgit_diff::quote_path(out, &full, opts.quote);
    };
    if !binary && !interesting && opts.dense {
        return;
    }
    out.extend_from_slice(if opts.dense {
        b"diff --cc "
    } else {
        b"diff --combined "
    });
    rgit_diff::quote_path(out, &f.path, opts.quote);
    out.push(b'\n');
    let abbr = abbrev;
    let modes: Vec<u32> = f.parents.iter().map(|s| s.map_or(0, |s| s.mode)).collect();
    let rmode = f.result.map_or(0, |s| s.mode);
    let added_file = f.parents.iter().all(Option::is_none);
    let deleted = f.result.is_none();
    let ids: Vec<String> = f.parents.iter().map(|s| abbr(*s)).collect();
    out.extend_from_slice(format!("index {}..{}\n", ids.join(","), abbr(f.result)).as_bytes());
    if added_file {
        out.extend_from_slice(format!("new file mode {rmode:06o}\n").as_bytes());
    } else if deleted {
        let m: Vec<String> = modes.iter().map(|m| format!("{m:06o}")).collect();
        out.extend_from_slice(format!("deleted file mode {}\n", m.join(",")).as_bytes());
    }
    if !added_file && !deleted && modes.iter().any(|m| *m != rmode) {
        let m: Vec<String> = modes.iter().map(|m| format!("{m:06o}")).collect();
        out.extend_from_slice(format!("mode {}..{rmode:06o}\n", m.join(",")).as_bytes());
    }
    if binary {
        out.extend_from_slice(b"Binary files differ\n");
        return;
    }
    if opts.all_paths {
        for (s, p) in f.parents.iter().zip(&f.parent_paths) {
            if s.is_none() {
                out.extend_from_slice(b"--- /dev/null\n");
            } else {
                out.extend_from_slice(b"--- ");
                let mut full = opts.prefixes.0.to_vec();
                full.extend_from_slice(p);
                rgit_diff::quote_path(out, &full, opts.quote);
                out.push(b'\n');
            }
        }
    } else if added_file {
        out.extend_from_slice(b"--- /dev/null\n");
    } else {
        out.extend_from_slice(b"--- ");
        shown_path(out, opts.prefixes.0);
        out.push(b'\n');
    }
    if deleted {
        out.extend_from_slice(b"+++ /dev/null\n");
    } else {
        out.extend_from_slice(b"+++ ");
        shown_path(out, opts.prefixes.1);
        out.push(b'\n');
    }

    // Windows: kept rows with CONTEXT unchanged lines before and after;
    // a change that falls into a window is shown with its own context.
    let mut show = vec![false; rows.len()];
    let mut seeds: Vec<usize> = (0..rows.len()).filter(|&k| keep[k]).collect();
    while let Some(k) = seeds.pop() {
        show[k] = true;
        let mut ctx = 0;
        let mut j = k;
        while j > 0 && ctx < CONTEXT {
            j -= 1;
            if !changed(&rows[j]) {
                ctx += 1;
            } else if !keep[j] {
                keep[j] = true;
                seeds.push(j);
            }
            show[j] = true;
        }
        let mut ctx = 0;
        let mut j = k + 1;
        while j < rows.len() && ctx < CONTEXT {
            if !changed(&rows[j]) {
                ctx += 1;
            } else if !keep[j] {
                keep[j] = true;
                seeds.push(j);
            }
            show[j] = true;
            j += 1;
        }
    }
    // A row between two shown windows closes the gap.
    let np = f.parents.len();
    let mut since = 0;
    let mut i = 0;
    while i < rows.len() {
        if !show[i] {
            i += 1;
            continue;
        }
        let start = i;
        while i < rows.len() && show[i] {
            i += 1;
        }
        hunk(&rows[start..i], &rows[..start], since, np, &r_lines, out);
        since = rows[i - 1].at + usize::from(!rows[i - 1].lost);
    }
}

/// One hunk of `rows`; `before` are the rows above it, `since` the first
/// result line after the previous hunk.
fn hunk(
    rows: &[Row<'_>],
    before: &[Row<'_>],
    since: usize,
    np: usize,
    r_lines: &[&[u8]],
    out: &mut Vec<u8>,
) {
    let mut header = vec![b'@'; np + 1];
    // Per parent: lines before the hunk and in it.
    for p in 0..np {
        let bit = 1u64 << p;
        let has = |r: &Row<'_>| {
            if r.lost {
                r.mask & bit != 0
            } else {
                r.mask & bit == 0
            }
        };
        let pre = before.iter().filter(|r| has(r)).count();
        let len = rows.iter().filter(|r| has(r)).count();
        let start = if len == 0 && pre > 0 { pre } else { pre + 1 };
        header.extend_from_slice(format!(" -{start},{len}").as_bytes());
    }
    let pre = before.iter().filter(|r| !r.lost).count();
    let len = rows.iter().filter(|r| !r.lost).count();
    let start = if len == 0 && pre > 0 { pre } else { pre + 1 };
    header.extend_from_slice(format!(" +{start},{len} ").as_bytes());
    header.extend(std::iter::repeat_n(b'@', np + 1));
    // The function line: searched upwards from the line above the hunk to
    // the end of the previous hunk in the result. git shows at most its
    // first FUNCNAME_MAX characters, trailing whitespace trimmed, and
    // drops the last character.
    let first = rows.first().map_or(0, |r| r.at);
    if let Some(l) = r_lines[since.min(first)..first.min(r_lines.len())]
        .iter()
        .rev()
        .find(|l| rgit_diff::default_funcname(l))
    {
        let mut text: &[u8] = l.strip_suffix(b"\n").unwrap_or(l);
        if text.len() > FUNCNAME_MAX {
            text = &text[..FUNCNAME_MAX];
        }
        while let Some((&c, rest)) = text.split_last() {
            if c.is_ascii_whitespace() {
                text = rest;
            } else {
                break;
            }
        }
        text = &text[..text.len().saturating_sub(1)];
        if !text.is_empty() {
            header.push(b' ');
            header.extend_from_slice(text);
        }
    }
    out.extend_from_slice(&header);
    out.push(b'\n');
    for r in rows {
        for p in 0..np {
            let set = r.mask & (1u64 << p) != 0;
            out.push(match (set, r.lost) {
                (true, true) => b'-',
                (true, false) => b'+',
                _ => b' ',
            });
        }
        out.extend_from_slice(r.line);
        // A missing newline at the end gets no "\ No newline" line.
        if !r.line.ends_with(b"\n") {
            out.push(b'\n');
        }
    }
}
