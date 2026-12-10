// SPDX-License-Identifier: MIT
//! The lines of the formats that list paths (Documentation/
//! diff-format.adoc): raw (`:100644 100644 <id> <id> M\tpath`),
//! `--name-only`, `--name-status`, the names of `--stat` (`dir/{a => b}`)
//! and `--summary` (` create mode 100644 path`).
//!
//! Paths are quoted as git quotes them (`core.quotePath`), or with `-z`
//! (`nul`) written as they are and ended by NUL.

use std::io::Write;

use rgit_diff::quote_path;

use super::collect::{Pair, Side};

/// How paths are written.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PathStyle {
    /// `-z`: paths unquoted, each ended by NUL (status fields too).
    pub nul: bool,
    /// `core.quotePath`: quote bytes above 0x7f too.
    pub quote: bool,
}

impl PathStyle {
    /// Writes `path` and its terminator.
    pub fn write_path(&self, out: &mut Vec<u8>, path: &[u8]) {
        if self.nul {
            out.extend_from_slice(path);
            out.push(0);
        } else {
            quote_path(out, path, self.quote);
            out.push(b'\n');
        }
    }

    /// Writes the status letter (with the score of renames, copies and
    /// rewrites) and the path(s) of a raw or `--name-status` line.
    pub fn write_status(&self, out: &mut Vec<u8>, p: &Pair) {
        out.push(p.status());
        if p.is_rename() || p.is_rewrite() {
            write!(out, "{:03}", p.percent()).unwrap();
        }
        out.push(if self.nul { 0 } else { b'\t' });
        if p.is_rename() {
            if self.nul {
                out.extend_from_slice(&p.old_path);
                out.push(0);
            } else {
                quote_path(out, &p.old_path, self.quote);
                out.push(b'\t');
            }
        }
        self.write_path(out, p.shown_path());
    }

    /// Writes a raw line: `:<old mode> <new mode> <old id> <new id> `
    /// with the ids as given (abbreviated by the caller), then
    /// [`PathStyle::write_status`].
    pub fn write_raw(&self, out: &mut Vec<u8>, p: &Pair, old_id: &str, new_id: &str) {
        let (om, nm) = (
            p.old.as_ref().map_or(0, |s| s.mode),
            p.new.as_ref().map_or(0, |s| s.mode),
        );
        write!(out, ":{om:06o} {nm:06o} {old_id} {new_id} ").unwrap();
        self.write_status(out, p);
    }
}

/// The common leading directories (`pfx` bytes, ending in `/`) and the
/// common trailing components (`sfx` bytes, starting with `/`) of a
/// rename. The suffix may share its `/` with the end of the prefix:
/// `d/e` and `d/f/e` give `d/{ => f}/e`.
pub fn rename_split(a: &[u8], b: &[u8]) -> (usize, usize) {
    let mut pfx = 0;
    for (i, (x, y)) in a.iter().zip(b.iter()).enumerate() {
        if x != y {
            break;
        }
        if *x == b'/' {
            pfx = i + 1;
        }
    }
    let overlap = usize::from(pfx > 0);
    let max = (a.len() + overlap - pfx).min(b.len() + overlap - pfx);
    let mut sfx = 0;
    for i in 1..=max {
        let (x, y) = (a[a.len() - i], b[b.len() - i]);
        if x != y {
            break;
        }
        if x == b'/' {
            sfx = i;
        }
    }
    (pfx, sfx)
}

/// The name of a pair in `--stat` and `--summary`: the path, quoted, or
/// for a rename `dir/{old => new}/rest`.
pub fn display_name(p: &Pair, quote: bool) -> Vec<u8> {
    let q = |path: &[u8]| {
        let mut o = Vec::new();
        quote_path(&mut o, path, quote);
        o
    };
    if p.old_path == p.path {
        return q(&p.path);
    }
    let (a, b) = (&p.old_path, &p.path);
    let (pre, suf) = rename_split(a, b);
    let mut out = Vec::new();
    // A name that needs quoting is never compacted: both names are
    // shown whole, each quoted.
    let needs_quote = q(a) != *a || q(b) != *b;
    if !needs_quote && (pre > 0 || suf > 0) {
        let mid = |x: &[u8]| q(&x[pre.min(x.len() - suf)..x.len() - suf]);
        out.extend_from_slice(&q(&a[..pre]));
        out.push(b'{');
        out.extend_from_slice(&mid(a));
        out.extend_from_slice(b" => ");
        out.extend_from_slice(&mid(b));
        out.push(b'}');
        out.extend_from_slice(&q(&a[a.len() - suf..]));
    } else {
        out.extend_from_slice(&q(a));
        out.extend_from_slice(b" => ");
        out.extend_from_slice(&q(b));
    }
    out
}

/// The `--compact-summary` note of a pair (`new`, `gone`, `mode +x`,
/// ...), if any.
pub fn compact_note(old: Option<&Side>, new: Option<&Side>) -> Option<String> {
    let flags = |mode: u32| match mode & 0o170000 {
        0o120000 => " +l",
        _ if mode & 0o111 != 0 => " +x",
        _ => "",
    };
    match (old, new) {
        (None, Some(n)) => Some(format!("new{}", flags(n.mode))),
        (Some(o), None) => Some(format!("gone{}", flags(o.mode))),
        (Some(o), Some(n)) if o.mode != n.mode && (o.mode & 0o170000) == (n.mode & 0o170000) => {
            Some(
                if n.mode & 0o111 != 0 {
                    "mode +x"
                } else {
                    "mode -x"
                }
                .to_owned(),
            )
        }
        _ => None,
    }
}

/// Writes the `--summary` lines of a pair named `name`
/// ([`display_name`]): renames, copies and rewrites with their score,
/// creations, deletions and mode changes.
pub fn write_summary(out: &mut Vec<u8>, p: &Pair, name: &[u8]) {
    if let Some(c) = p.renamed {
        let word = if c == b'C' { "copy" } else { "rename" };
        write!(out, " {word} ").unwrap();
        out.extend_from_slice(name);
        writeln!(out, " ({}%)", p.percent()).unwrap();
    } else if p.is_rewrite() {
        out.extend_from_slice(b" rewrite ");
        out.extend_from_slice(name);
        writeln!(out, " ({}%)", p.percent()).unwrap();
    }
    let mut line = |what: &str, mode: u32| {
        write!(out, " {what} mode {mode:06o} ").unwrap();
        out.extend_from_slice(name);
        out.push(b'\n');
    };
    match (&p.old, &p.new) {
        (None, Some(s)) => line("create", s.mode),
        (Some(s), None) => line("delete", s.mode),
        (Some(a), Some(b)) if a.mode != b.mode && p.is_rename() => {
            writeln!(out, " mode change {:06o} => {:06o}", a.mode, b.mode).unwrap();
        }
        (Some(a), Some(b)) if a.mode != b.mode => {
            write!(out, " mode change {:06o} => {:06o} ", a.mode, b.mode).unwrap();
            out.extend_from_slice(name);
            out.push(b'\n');
        }
        _ => {}
    }
}
