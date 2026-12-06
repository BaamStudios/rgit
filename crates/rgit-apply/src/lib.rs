// SPDX-License-Identifier: MIT

//! Patches for `git apply` and the commands built on it: parsing git and
//! traditional unified diffs ([`parse`]) and applying their hunks to a
//! file's content ([`apply_hunks`]).
//!
//! Written from `Documentation/git-apply.adoc`,
//! `Documentation/diff-generate-patch.adoc` and the behaviour of the
//! reference `git apply`; see the module documentation of [`parse`] and
//! [`apply_hunks`] for the spec gaps that were decided by experiment.

pub mod messages;
mod parse;

pub use parse::{ParseError, ParseOptions, Parsed, parse, unquote_prefix};

/// The kind of a hunk line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum LineKind {
    #[default]
    Context,
    Remove,
    Add,
}

/// One line of a hunk; `text` keeps its line feed unless the line was
/// marked `\ No newline at end of file`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HunkLine {
    pub kind: LineKind,
    pub text: Vec<u8>,
    /// 1-based line number in the patch (0 when not from a patch).
    pub line: usize,
}

/// One `@@` section of a patch.
#[derive(Debug, Clone, Default)]
pub struct Hunk {
    pub old_start: usize,
    pub old_count: usize,
    pub new_start: usize,
    pub new_count: usize,
    pub lines: Vec<HunkLine>,
    /// Context lines before the first change.
    pub leading: usize,
    /// Context lines after the last change.
    pub trailing: usize,
    /// The hunk as it appeared in the patch (for `.rej` files).
    pub raw: Vec<u8>,
}

impl Hunk {
    /// Computes `leading` and `trailing`.
    pub fn finish(&mut self) {
        let is_ctx = |l: &HunkLine| l.kind == LineKind::Context;
        self.leading = self.lines.iter().take_while(|l| is_ctx(l)).count();
        self.trailing = if self.leading == self.lines.len() {
            0
        } else {
            self.lines.iter().rev().take_while(|l| is_ctx(l)).count()
        };
    }

    /// Turns the hunk around (`-R`): added lines become removed ones.
    pub fn reverse(&mut self) {
        std::mem::swap(&mut self.old_start, &mut self.new_start);
        std::mem::swap(&mut self.old_count, &mut self.new_count);
        for l in &mut self.lines {
            l.kind = match l.kind {
                LineKind::Add => LineKind::Remove,
                LineKind::Remove => LineKind::Add,
                LineKind::Context => LineKind::Context,
            };
        }
    }
}

/// Largest patch (and largest inflated binary hunk) accepted, in bytes.
pub const MAX_PATCH_SIZE: usize = 1024 * 1024 * 1023;

/// One hunk of a binary patch, inflated: the new contents, or (`delta`)
/// a delta in the pack format against the old contents.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BinaryHunk {
    pub delta: bool,
    pub data: Vec<u8>,
}

/// The patch for one file.
#[derive(Debug, Clone, Default)]
pub struct FilePatch {
    /// Name before the change (`None` for a created file).
    pub old_name: Option<Vec<u8>>,
    /// Name after the change (`None` for a deleted file).
    pub new_name: Option<Vec<u8>>,
    /// Whether the file is created; `None` when a traditional patch does
    /// not say (decided when the patch is applied).
    pub is_new: Option<bool>,
    /// Whether the file is deleted; `None` when unknown.
    pub is_delete: Option<bool>,
    pub is_rename: bool,
    pub is_copy: bool,
    pub old_mode: Option<u32>,
    pub new_mode: Option<u32>,
    /// Similarity (or, for a rewrite, dissimilarity) in percent.
    pub score: Option<u32>,
    pub is_rewrite: bool,
    /// The (possibly abbreviated) object names of the `index` line.
    pub old_oid: Option<String>,
    pub new_oid: Option<String>,
    pub hunks: Vec<Hunk>,
    /// A binary patch (`GIT binary patch` or `Binary files ... differ`).
    pub binary: bool,
    /// The data of a `GIT binary patch`: the forward hunk and, when
    /// given, the reverse one.
    pub binary_data: Option<(BinaryHunk, Option<BinaryHunk>)>,
    /// Whether the patch came with a `diff --git` header.
    pub is_git: bool,
    /// Lines added and deleted.
    pub added: usize,
    pub deleted: usize,
    /// A header followed by garbage instead of hunks: the error to report
    /// when the patch is checked or applied (statistics ignore it).
    pub garbage: Option<String>,
}

impl FilePatch {
    /// Whether the patch changes more than content: creation, deletion,
    /// rename, copy or mode.
    pub fn has_metadata(&self) -> bool {
        self.is_new == Some(true)
            || self.is_delete == Some(true)
            || self.is_rename
            || self.is_copy
            || matches!((self.old_mode, self.new_mode), (Some(a), Some(b)) if a != b)
    }

    /// Turns the patch around (`-R`).
    pub fn reverse(&mut self) {
        std::mem::swap(&mut self.old_name, &mut self.new_name);
        std::mem::swap(&mut self.is_new, &mut self.is_delete);
        std::mem::swap(&mut self.old_mode, &mut self.new_mode);
        std::mem::swap(&mut self.old_oid, &mut self.new_oid);
        std::mem::swap(&mut self.added, &mut self.deleted);
        self.binary_data = self
            .binary_data
            .take()
            .and_then(|(f, r)| r.map(|r| (r, Some(f))));
        for h in &mut self.hunks {
            h.reverse();
        }
    }

    /// The name shown in messages: `old => new` for renames and copies,
    /// otherwise the existing name. Quoting is up to `quote`.
    pub fn display_name(&self, quote: impl Fn(&[u8]) -> String) -> String {
        match (&self.old_name, &self.new_name) {
            (Some(o), Some(n)) if o != n => format!("{} => {}", quote(o), quote(n)),
            (_, Some(n)) => quote(n),
            (Some(o), None) => quote(o),
            (None, None) => String::new(),
        }
    }
}

/// Matching settings for [`apply_hunks`].
#[derive(Debug, Clone, Copy)]
pub struct ApplyOptions {
    /// `-C<n>`: context lines that must match; `usize::MAX` keeps all.
    pub min_context: usize,
    /// `--unidiff-zero`.
    pub unidiff_zero: bool,
    /// `--allow-overlap`.
    pub allow_overlap: bool,
    /// `--ignore-space-change`: lines match when they differ only in the
    /// amount of whitespace (not in whether there is any) or in their
    /// line ends; context lines keep the file's whitespace.
    pub ignore_whitespace: bool,
}

impl Default for ApplyOptions {
    fn default() -> Self {
        ApplyOptions {
            min_context: usize::MAX,
            unidiff_zero: false,
            allow_overlap: false,
            ignore_whitespace: false,
        }
    }
}

/// What happened to one hunk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkResult {
    /// Applied at line `line` (1-based) of the result; `offset` is the
    /// distance from where the patch expected it, `reduced` the context
    /// that was kept when context had to be dropped.
    Applied {
        line: usize,
        offset: i64,
        reduced: Option<(usize, usize)>,
    },
    /// Not applicable; `preimage` holds the lines that were searched for.
    Failed { preimage: Vec<u8> },
}

/// The outcome of [`apply_hunks`]: the new content (failed hunks
/// skipped) and one result per hunk.
#[derive(Debug, Clone)]
pub struct Applied {
    pub content: Vec<u8>,
    pub hunks: Vec<HunkResult>,
}

impl Applied {
    /// Whether every hunk applied.
    pub fn is_clean(&self) -> bool {
        self.hunks
            .iter()
            .all(|h| matches!(h, HunkResult::Applied { .. }))
    }
}

struct Line {
    text: Vec<u8>,
    patched: bool,
}

fn split_image(data: &[u8]) -> Vec<Line> {
    let mut out = Vec::new();
    let mut start = 0;
    for (i, &b) in data.iter().enumerate() {
        if b == b'\n' {
            out.push(Line {
                text: data[start..=i].to_vec(),
                patched: false,
            });
            start = i + 1;
        }
    }
    if start < data.len() {
        out.push(Line {
            text: data[start..].to_vec(),
            patched: false,
        });
    }
    out
}

/// Whitespace for `--ignore-whitespace` matching: space, tab, CR, LF
/// (form feed and vertical tab are not).
fn is_ws(c: u8) -> bool {
    matches!(c, b' ' | b'\t' | b'\r' | b'\n')
}

/// `line` without its line end: every trailing CR and LF.
fn strip_eol(line: &[u8]) -> &[u8] {
    let n = line
        .iter()
        .rposition(|&c| c != b'\r' && c != b'\n')
        .map_or(0, |i| i + 1);
    &line[..n]
}

/// Whether `p` and `l` differ only in the amount of whitespace, as
/// `--ignore-whitespace` matches lines (determined against the reference
/// git): the line ends (trailing CRs and LFs) are ignored; elsewhere a
/// run of whitespace matches any other run, but whitespace on one side
/// never matches none on the other, at the start and end of the line
/// as well as inside it.
fn same_but_whitespace(p: &[u8], l: &[u8]) -> bool {
    let (p, l) = (strip_eol(p), strip_eol(l));
    let (mut i, mut j) = (0, 0);
    while i < p.len() && j < l.len() {
        let (a, b) = (p[i], l[j]);
        if is_ws(a) && is_ws(b) {
            while i < p.len() && is_ws(p[i]) {
                i += 1;
            }
            while j < l.len() && is_ws(l[j]) {
                j += 1;
            }
        } else if a == b {
            i += 1;
            j += 1;
        } else {
            return false;
        }
    }
    i == p.len() && j == l.len()
}

fn same_line(p: &[u8], l: &[u8], ignore_ws: bool) -> bool {
    p == l || (ignore_ws && same_but_whitespace(p, l))
}

/// Fixes the whitespace of one line (`--whitespace=fix`).
pub type Fixer<'a> = &'a dyn Fn(&[u8]) -> Vec<u8>;

/// A line that holds only whitespace.
fn is_blank(line: &[u8]) -> bool {
    line.iter().all(u8::is_ascii_whitespace)
}

/// Whether the preimage line `p` matches the image line `l`: `Some(true)`
/// when it does as it is, `Some(false)` when only after fixing the
/// whitespace of both.
fn line_matches(p: &[u8], l: &[u8], opts: &ApplyOptions, fix: Option<Fixer>) -> Option<bool> {
    if same_line(p, l, opts.ignore_whitespace) {
        return Some(true);
    }
    let fix = fix?;
    (fix(p) == fix(l)).then_some(false)
}

/// Whether `pre` matches at `at`: `Some(true)` when exactly, `Some(false)`
/// when only after fixing whitespace (which also lets blank lines at the
/// end of the preimage lie beyond the end of the image, as long as a
/// non-blank line matches inside it).
///
/// Unless `strict_end`, a last preimage line without its line feed (`\ No
/// newline at end of file`, or `--inaccurate-eof`) also matches the same
/// line with one, as git matches it (the bytes of the preimage are a
/// prefix of the image there); the line is then replaced whole.
fn matches_at(
    img: &[Line],
    pre: &[&[u8]],
    at: usize,
    opts: &ApplyOptions,
    fix: Option<Fixer>,
    strict_end: bool,
) -> Option<bool> {
    let inside = img.len().checked_sub(at)?.min(pre.len());
    let mut exact = true;
    if inside < pre.len() {
        fix?;
        if !pre[inside..].iter().all(|l| is_blank(l)) || pre[..inside].iter().all(|l| is_blank(l)) {
            return None;
        }
        exact = false;
    }
    for (k, (p, l)) in pre[..inside].iter().zip(&img[at..at + inside]).enumerate() {
        if l.patched && !opts.allow_overlap {
            return None;
        }
        let last = k + 1 == pre.len();
        if last && !strict_end && !p.ends_with(b"\n") && l.text.strip_suffix(b"\n") == Some(p) {
            continue;
        }
        exact &= line_matches(p, &l.text, opts, fix)?;
    }
    Some(exact)
}

/// Finds where `pre` matches: at the start only, at the end only, or the
/// position closest to `pos` (looking forward first on ties). Returns the
/// position and whether the match was exact.
fn find_pos(
    img: &[Line],
    pre: &[&[u8]],
    pos: usize,
    begin: bool,
    end: bool,
    opts: &ApplyOptions,
    fix: Option<Fixer>,
) -> Option<(usize, bool)> {
    // The last start position: the preimage must fit, unless fixing
    // whitespace lets its blank tail hang over the end.
    let fits = img.len().checked_sub(pre.len());
    let limit = match (fix, img.len().checked_sub(1)) {
        (Some(_), Some(over)) => Some(fits.map_or(over, |f| f.max(over))),
        _ => fits,
    }?;
    let try_at = |at: usize| matches_at(img, pre, at, opts, fix, end).map(|e| (at, e));
    if begin || end {
        let ends = |at: usize| at + pre.len() >= img.len();
        if begin {
            return if !end || ends(0) { try_at(0) } else { None };
        }
        return (fits.unwrap_or(0)..=limit)
            .filter(|&at| ends(at))
            .find_map(try_at);
    }
    let start = pos.min(limit);
    if let Some(m) = try_at(start) {
        return Some(m);
    }
    let mut d = 1;
    loop {
        let fwd = start + d;
        let back = start.checked_sub(d);
        if fwd > limit && back.is_none() {
            return None;
        }
        if fwd <= limit {
            if let Some(m) = try_at(fwd) {
                return Some(m);
            }
        }
        if let Some(m) = back.and_then(try_at) {
            return Some(m);
        }
        d += 1;
    }
}

/// Applies `hunks` to `image` in order.
///
/// Matching rules (spec gaps of git-apply.adoc, determined against the
/// reference git):
///
/// - The search starts at the hunk's new start line and takes the
///   nearest match, forward first on a tie.
/// - A hunk starting at old line 0, or at line 1 without
///   `--unidiff-zero`, must match at the start of the file; a hunk
///   without trailing context must match at the end (not with
///   `--unidiff-zero`).
/// - With `-C<n>`, a hunk that does not match drops one line of context
///   from the side that has more (both sides when equal) until both sides
///   are at most `n` lines; dropping leading context lifts the start
///   anchor and moves the expected position up by one line, dropping
///   trailing context lifts the end anchor.
/// - Lines changed by an earlier hunk do not match again unless
///   `allow_overlap` is set.
pub fn apply_hunks(image: &[u8], hunks: &[Hunk], opts: &ApplyOptions) -> Applied {
    apply_hunks_fixing(image, hunks, opts, None)
}

/// [`apply_hunks`] for `--whitespace=fix`: `fix` fixes the whitespace of
/// a line (added lines are expected to be fixed already).
///
/// A preimage that does not match as it is also matches where every line
/// is the same after fixing the whitespace of both sides, and its blank
/// lines at the end may then lie beyond the end of the file (one
/// non-blank line must match). Such a hunk writes its context lines
/// fixed; with `--ignore-space-change` the file's lines instead (the
/// patch's for lines beyond the end of the file).
pub fn apply_hunks_fixing(
    image: &[u8],
    hunks: &[Hunk],
    opts: &ApplyOptions,
    fix: Option<Fixer>,
) -> Applied {
    let mut img = split_image(image);
    let mut results = Vec::with_capacity(hunks.len());
    for hunk in hunks {
        let pre_all: Vec<&[u8]> = hunk
            .lines
            .iter()
            .filter(|l| l.kind != LineKind::Add)
            .map(|l| l.text.as_slice())
            .collect();
        let post_all: Vec<&[u8]> = hunk
            .lines
            .iter()
            .filter(|l| l.kind != LineKind::Remove)
            .map(|l| l.text.as_slice())
            .collect();
        let mut leading = hunk.leading;
        let mut trailing = hunk.trailing;
        let mut begin = hunk.old_start == 0 || (hunk.old_start == 1 && !opts.unidiff_zero);
        let mut end = !opts.unidiff_zero && hunk.trailing == 0;
        let expected = hunk.new_start.saturating_sub(1) as i64;
        let mut pos = expected;
        let mut reduced = false;
        let result = loop {
            let drop_lead = hunk.leading - leading;
            let drop_trail = hunk.trailing - trailing;
            let pre = &pre_all[drop_lead..pre_all.len() - drop_trail];
            let post = &post_all[drop_lead..post_all.len() - drop_trail];
            let start = usize::try_from(pos.max(0)).unwrap_or(0);
            if let Some((at, exact)) = find_pos(&img, pre, start, begin, end, opts, fix) {
                let new_lines: Vec<Line> = if opts.ignore_whitespace || !exact {
                    // Context lines keep the file's whitespace, or are
                    // fixed after a match that needed fixing.
                    let window = &hunk.lines[drop_lead..hunk.lines.len() - drop_trail];
                    let mut k = at;
                    let mut lines = Vec::with_capacity(post.len());
                    for l in window {
                        match l.kind {
                            LineKind::Context => {
                                let text = match (img.get(k), fix) {
                                    (Some(i), _) if opts.ignore_whitespace => i.text.clone(),
                                    (_, Some(f)) if !opts.ignore_whitespace => f(&l.text),
                                    _ => l.text.clone(),
                                };
                                lines.push(Line {
                                    text,
                                    patched: true,
                                });
                                k += 1;
                            }
                            LineKind::Remove => k += 1,
                            LineKind::Add => lines.push(Line {
                                text: l.text.clone(),
                                patched: true,
                            }),
                        }
                    }
                    lines
                } else {
                    post.iter()
                        .map(|t| Line {
                            text: t.to_vec(),
                            patched: true,
                        })
                        .collect()
                };
                let stop = (at + pre.len()).min(img.len());
                img.splice(at..stop, new_lines);
                break HunkResult::Applied {
                    line: at + 1,
                    offset: at as i64 - pos,
                    reduced: reduced.then_some((leading, trailing)),
                };
            }
            if leading <= opts.min_context && trailing <= opts.min_context {
                break HunkResult::Failed {
                    preimage: pre_all.concat(),
                };
            }
            reduced = true;
            let (cut_lead, cut_trail) = match leading.cmp(&trailing) {
                std::cmp::Ordering::Greater => (true, false),
                std::cmp::Ordering::Less => (false, true),
                std::cmp::Ordering::Equal => (true, true),
            };
            if cut_lead {
                leading -= 1;
                begin = false;
                pos -= 1;
            }
            if cut_trail {
                trailing -= 1;
                end = false;
            }
        };
        results.push(result);
    }
    let content = img.into_iter().flat_map(|l| l.text).collect();
    Applied {
        content,
        hunks: results,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn patch(text: &str) -> FilePatch {
        let mut o = ParseOptions::default();
        parse(text.as_bytes(), "t", &mut o)
            .patches
            .unwrap()
            .remove(0)
    }

    #[test]
    fn simple_offset() {
        let p = patch("--- a/f\n+++ b/f\n@@ -3,3 +3,3 @@\n 1\n-2\n+X\n 3\n");
        let r = apply_hunks(b"1\n2\n3\n4\n", &p.hunks, &ApplyOptions::default());
        assert_eq!(r.content, b"1\nX\n3\n4\n");
        assert_eq!(
            r.hunks[0],
            HunkResult::Applied {
                line: 1,
                offset: -2,
                reduced: None
            }
        );
    }

    #[test]
    fn anchors() {
        // No trailing context: must match at the end.
        let p = patch("--- a/f\n+++ b/f\n@@ -1,2 +1,3 @@\n a\n b\n+c\n");
        let r = apply_hunks(b"a\nb\nc\n", &p.hunks, &ApplyOptions::default());
        assert!(!r.is_clean());
        let r = apply_hunks(b"a\nb\n", &p.hunks, &ApplyOptions::default());
        assert_eq!(r.content, b"a\nb\nc\n");
    }

    #[test]
    fn fuzz() {
        let p = patch("--- a/f\n+++ b/f\n@@ -7,7 +7,7 @@\n 7\n Q\n 9\n-10\n+X\n 11\n 12\n 13\n");
        let img: Vec<u8> = (1..=20)
            .flat_map(|i| format!("{i}\n").into_bytes())
            .collect();
        let opts = ApplyOptions {
            min_context: 1,
            ..Default::default()
        };
        let r = apply_hunks(&img, &p.hunks, &opts);
        assert_eq!(
            r.hunks[0],
            HunkResult::Applied {
                line: 9,
                offset: 4,
                reduced: Some((1, 1))
            }
        );
        let opts = ApplyOptions {
            min_context: 2,
            ..Default::default()
        };
        assert!(!apply_hunks(&img, &p.hunks, &opts).is_clean());
    }
}
