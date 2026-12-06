// SPDX-License-Identifier: MIT
//! `--stat`, `--numstat` and `--shortstat` (Documentation/diff-options.adoc).
//!
//! The layout of `--stat` was derived from the documentation and from
//! differential tests against the `git` binary: the line is
//! ` <name> | <count> <graph>`; when it does not fit into the width (see
//! [`write_stat`] for the split between name and graph), names are cut at
//! the front to `...` plus a trailing part starting at a `/`. The width
//! comes from `--stat=<width>`, else (porcelain) `$COLUMNS`, else 80
//! (the caller decides).

use std::io::Write;

use super::messages as msg;

/// The end of a coloured part (`\x1b[m`).
const RESET: &str = "\x1b[m";

/// One line of the stat.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileStat {
    /// The name as shown (quoted, `{old => new}` for renames).
    pub name: Vec<u8>,
    /// What the line counts.
    pub kind: StatKind,
}

/// What one line of the stat counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StatKind {
    /// An unmerged path (`Unmerged`).
    Unmerged,
    /// A binary file: `Bin <old> -> <new> bytes`.
    Binary {
        /// The size of the old side.
        old_size: usize,
        /// The size of the new side.
        new_size: usize,
    },
    /// A binary file renamed or copied without changes: just `Bin`.
    BinarySame,
    /// A text file: lines added and removed.
    Text {
        /// Lines added.
        added: usize,
        /// Lines removed.
        deleted: usize,
    },
}

/// Width settings of `--stat[=<width>[,<name-width>[,<count>]]]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StatLayout {
    /// The columns of a line (`--stat-width`; git's default: the
    /// terminal width, else 80).
    pub width: usize,
    /// At most this many columns for the name (`--stat-name-width`,
    /// `diff.statNameWidth`).
    pub name_width: Option<usize>,
    /// At most this many columns for the graph (`--stat-graph-width`,
    /// `diff.statGraphWidth`).
    pub graph_width: Option<usize>,
    /// Only the first this many files (`--stat-count`), then ` ...`.
    pub count: Option<usize>,
}

/// Columns of a name on the terminal (wide characters take two).
fn display_width(name: &[u8]) -> usize {
    unicode_width::UnicodeWidthStr::width(String::from_utf8_lossy(name).as_ref())
}

fn char_width(c: char) -> usize {
    unicode_width::UnicodeWidthChar::width(c).unwrap_or(0)
}

/// `count` scaled from `0..=max` to `0..=width`: at least one column for
/// a non-zero count.
fn scale(count: usize, width: usize, max: usize) -> usize {
    if count == 0 || max == 0 {
        return 0;
    }
    1 + count * width.saturating_sub(1) / max
}

/// Totals over all files: (files, insertions, deletions).
pub fn totals(files: &[FileStat]) -> (usize, usize, usize) {
    let mut t = (0, 0, 0);
    for f in files {
        match f.kind {
            StatKind::Unmerged => {}
            StatKind::Binary { .. } | StatKind::BinarySame => t.0 += 1,
            StatKind::Text { added, deleted } => {
                t.0 += 1;
                t.1 += added;
                t.2 += deleted;
            }
        }
    }
    t
}

/// Writes the summary line of `--stat` and `--shortstat`
/// (` 2 files changed, ...`).
pub fn write_summary_line(out: &mut Vec<u8>, files: &[FileStat]) {
    let (n, ins, del) = totals(files);
    out.extend_from_slice(msg::stat_summary(n, ins, del).as_bytes());
    out.push(b'\n');
}

/// The cut-down name for a column of `width`.
fn truncate(name: &[u8], width: usize) -> Vec<u8> {
    let len = display_width(name);
    if len <= width {
        return name.to_vec();
    }
    let chars: Vec<char> = String::from_utf8_lossy(name).chars().collect();
    // The longest tail that fits into the columns left after "...".
    let keep = width.saturating_sub(3);
    let mut start = chars.len();
    let mut used = 0;
    while start > 0 && used + char_width(chars[start - 1]) <= keep {
        used += char_width(chars[start - 1]);
        start -= 1;
    }
    let mut tail: &[char] = &chars[start..];
    if let Some(p) = tail.iter().position(|&c| c == '/') {
        tail = &tail[p..];
    }
    let mut s = String::from("...");
    s.extend(tail.iter());
    s.into_bytes()
}

/// Colours of the stat graph: (added, removed), from `color.diff.new`
/// and `color.diff.old`.
pub type StatColors<'a> = Option<(&'a str, &'a str)>;

fn painted(out: &mut Vec<u8>, color: Option<&str>, text: &[u8]) {
    match color {
        Some(c) => {
            out.extend_from_slice(c.as_bytes());
            out.extend_from_slice(text);
            out.extend_from_slice(RESET.as_bytes());
        }
        None => out.extend_from_slice(text),
    }
}

/// Writes the lines of `--stat` and the summary line, as git lays them
/// out; with `colors` the graph is painted.
pub fn write_stat(
    out: &mut Vec<u8>,
    files: &[FileStat],
    layout: &StatLayout,
    colors: StatColors<'_>,
) {
    let (new_color, old_color) = (colors.map(|c| c.0), colors.map(|c| c.1));
    if files.is_empty() {
        return;
    }
    let shown = &files[..layout.count.unwrap_or(files.len()).min(files.len())];
    let mut max_len = 0;
    let mut max_change = 0;
    let mut number_width = 0;
    for f in shown {
        max_len = max_len.max(display_width(&f.name));
        match f.kind {
            StatKind::Text { added, deleted } => max_change = max_change.max(added + deleted),
            StatKind::Binary { .. } | StatKind::BinarySame => number_width = 3,
            StatKind::Unmerged => {}
        }
    }
    number_width = number_width.max(max_change.to_string().len());
    let width = layout.width;
    let mut name_width = layout.name_width.map_or(max_len, |w| w.min(max_len));
    let bar_cap = layout.graph_width.map_or(max_change, |w| w.min(max_change));
    let mut graph_width = bar_cap;
    // A binary file needs room for 6 graph columns (observed).
    if shown
        .iter()
        .any(|f| matches!(f.kind, StatKind::Binary { .. } | StatKind::BinarySame))
    {
        graph_width = graph_width.max(6);
    }
    // A line takes at most `width - 1` columns: " ", name, " | ",
    // count, " ", graph; the width is at least enough for 10 columns of
    // name and 6 of graph. When name and graph do not both fit, the name
    // gets up to 5/8 of the width and the graph the rest; a graph that
    // would get fewer than 6 columns (and less than it needs) gets 6, a
    // graph that needs less leaves the rest to the name.
    let width = width.max(22 + number_width);
    let usable = width - 1;
    let fixed = number_width + 5;
    if name_width + graph_width + fixed > usable {
        let need = graph_width;
        let name = name_width.min(width - width * 3 / 8);
        let graph = usable as isize - (fixed + name) as isize;
        let reserved = if graph < need as isize && graph < 6 {
            6
        } else {
            (graph.max(0) as usize).min(need)
        };
        name_width = name_width.min(usable.saturating_sub(fixed + reserved));
        graph_width = reserved.min(need);
    }
    graph_width = graph_width.min(bar_cap);
    // A cut name is at least "...".
    if name_width < max_len {
        name_width = name_width.max(3);
    }
    for f in shown {
        let name = truncate(&f.name, name_width);
        out.push(b' ');
        out.extend_from_slice(&name);
        for _ in display_width(&name)..name_width {
            out.push(b' ');
        }
        out.extend_from_slice(b" | ");
        match f.kind {
            StatKind::Unmerged => out.extend_from_slice(msg::UNMERGED_STAT.as_bytes()),
            StatKind::BinarySame => write!(out, "{:>number_width$}", "Bin").unwrap(),
            StatKind::Binary { old_size, new_size } => {
                write!(out, "{:>number_width$}", "Bin").unwrap();
                if colors.is_some() {
                    let (old, new) = (old_size.to_string(), new_size.to_string());
                    let text = msg::binary_stat(old_size, new_size);
                    // "Bin <old> -> <new> bytes" with the sizes coloured.
                    let after_old = 4 + old.len();
                    let new_at = text[after_old..]
                        .find(&new)
                        .map_or(after_old, |i| i + after_old);
                    out.extend_from_slice(&text.as_bytes()[3..4]);
                    painted(out, old_color, old.as_bytes());
                    out.extend_from_slice(&text.as_bytes()[after_old..new_at]);
                    painted(out, new_color, new.as_bytes());
                    out.extend_from_slice(&text.as_bytes()[new_at + new.len()..]);
                } else {
                    write!(out, "{}", &msg::binary_stat(old_size, new_size)[3..]).unwrap();
                }
            }
            StatKind::Text { added, deleted } => {
                write!(out, "{:>number_width$}", added + deleted).unwrap();
                let (plus, minus) = bar_lengths(added, deleted, graph_width, max_change);
                if plus + minus > 0 {
                    out.push(b' ');
                }
                if plus > 0 {
                    painted(out, new_color, &vec![b'+'; plus]);
                }
                if minus > 0 {
                    painted(out, old_color, &vec![b'-'; minus]);
                }
            }
        }
        out.push(b'\n');
    }
    if shown.len() < files.len() {
        out.extend_from_slice(b" ...\n");
    }
    write_summary_line(out, files);
}

/// Writes the lines of `--numstat`: added, removed (`-` for binary
/// files) and `names` (one per file, as shown), ended by a line feed or
/// with `nul` a NUL.
pub fn write_numstat(out: &mut Vec<u8>, files: &[FileStat], names: &[Vec<u8>], nul: bool) {
    for (f, name) in files.iter().zip(names) {
        match f.kind {
            StatKind::Unmerged => out.extend_from_slice(b"0\t0\t"),
            StatKind::Binary { .. } | StatKind::BinarySame => out.extend_from_slice(b"-\t-\t"),
            StatKind::Text { added, deleted } => write!(out, "{added}\t{deleted}\t").unwrap(),
        }
        out.extend_from_slice(name);
        out.push(if nul { 0 } else { b'\n' });
    }
}

/// Splits the `+`/`-` bar of one stat line. When the largest change does not
/// fit into `width` columns, the whole bar is scaled first (keeping room for
/// one sign of each kind when both kinds are present) and the smaller side is
/// scaled on its own; the larger side receives the remaining columns.
fn bar_lengths(added: usize, deleted: usize, width: usize, max_change: usize) -> (usize, usize) {
    if width >= max_change {
        return (added, deleted);
    }
    let both = added > 0 && deleted > 0;
    let bar = scale(added + deleted, width, max_change).max(if both { 2 } else { 0 });
    let smaller_is_added = added < deleted;
    let small = scale(
        if smaller_is_added { added } else { deleted },
        width,
        max_change,
    );
    let large = bar - small;
    if smaller_is_added {
        (small, large)
    } else {
        (large, small)
    }
}
