// SPDX-License-Identifier: MIT
//! Line diff of two buffers ([`diff_text`]), without a repository.

use crate::DiffAlgorithm;
use crate::diff::{Hunks, Patch};

/// How [`diff_text`] compares two buffers.
///
/// The defaults are those of `git diff`: Myers, three lines of context,
/// the indent heuristic on, nothing ignored.
///
/// ```
/// use rgit::{DiffAlgorithm, TextDiffOptions};
///
/// let options = TextDiffOptions::new()
///     .algorithm(DiffAlgorithm::Patience)
///     .context_lines(1)
///     .ignore_all_space(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TextDiffOptions {
    algorithm: DiffAlgorithm,
    context: usize,
    interhunk: usize,
    indent_heuristic: bool,
    whitespace: rgit_diff::Whitespace,
    ignore_blank_lines: bool,
}

impl Default for TextDiffOptions {
    fn default() -> Self {
        TextDiffOptions {
            algorithm: DiffAlgorithm::Myers,
            context: 3,
            interhunk: 0,
            indent_heuristic: true,
            whitespace: rgit_diff::Whitespace::default(),
            ignore_blank_lines: false,
        }
    }
}

impl TextDiffOptions {
    /// The defaults of `git diff`.
    #[must_use]
    pub fn new() -> TextDiffOptions {
        TextDiffOptions::default()
    }

    /// The line-diff algorithm (default Myers).
    #[must_use]
    pub fn algorithm(mut self, algorithm: DiffAlgorithm) -> TextDiffOptions {
        self.algorithm = algorithm;
        self
    }

    /// Lines of context around each change (default 3).
    #[must_use]
    pub fn context_lines(mut self, lines: usize) -> TextDiffOptions {
        self.context = lines;
        self
    }

    /// Unchanged lines between two hunks that still join them (default 0).
    #[must_use]
    pub fn interhunk_context(mut self, lines: usize) -> TextDiffOptions {
        self.interhunk = lines;
        self
    }

    /// Shift hunks to where they read best (on by default).
    #[must_use]
    pub fn indent_heuristic(mut self, on: bool) -> TextDiffOptions {
        self.indent_heuristic = on;
        self
    }

    /// Ignore whitespace when comparing lines (`-w`).
    #[must_use]
    pub fn ignore_all_space(mut self, on: bool) -> TextDiffOptions {
        self.whitespace.all = on;
        self
    }

    /// Ignore changes in the amount of whitespace (`-b`).
    #[must_use]
    pub fn ignore_whitespace_change(mut self, on: bool) -> TextDiffOptions {
        self.whitespace.change = on;
        self
    }

    /// Ignore whitespace at the end of lines.
    #[must_use]
    pub fn ignore_space_at_eol(mut self, on: bool) -> TextDiffOptions {
        self.whitespace.at_eol = on;
        self
    }

    /// Ignore a carriage return at the end of lines.
    #[must_use]
    pub fn ignore_cr_at_eol(mut self, on: bool) -> TextDiffOptions {
        self.whitespace.cr_at_eol = on;
        self
    }

    /// Ignore changes whose lines are all blank.
    #[must_use]
    pub fn ignore_blank_lines(mut self, on: bool) -> TextDiffOptions {
        self.ignore_blank_lines = on;
        self
    }

    fn lower(&self) -> rgit_diff::DiffOptions {
        let (algorithm, minimal) = match self.algorithm {
            DiffAlgorithm::Minimal => (rgit_diff::Algorithm::Myers, true),
            DiffAlgorithm::Patience => (rgit_diff::Algorithm::Patience, false),
            DiffAlgorithm::Histogram => (rgit_diff::Algorithm::Histogram, false),
            _ => (rgit_diff::Algorithm::Myers, false),
        };
        rgit_diff::DiffOptions {
            context: self.context,
            interhunk_context: self.interhunk,
            indent_heuristic: self.indent_heuristic,
            minimal,
            algorithm,
            whitespace: self.whitespace,
            ignore_blank_lines: self.ignore_blank_lines,
            ..rgit_diff::DiffOptions::default()
        }
    }
}

/// The line diff of two buffers ([`diff_text`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TextDiff {
    patch: Patch,
    insertions: usize,
    deletions: usize,
}

impl TextDiff {
    /// The hunks in unified format (`@@ -a,b +c,d @@` lines and their
    /// bodies, without file headers); empty when nothing is shown.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        self.patch.as_bytes()
    }

    /// The unified-diff text with `--- a/<old>` and `+++ b/<new>` headers
    /// in front of the hunks; empty when nothing is shown.
    #[must_use]
    pub fn unified(&self, old_name: &str, new_name: &str) -> Vec<u8> {
        if self.is_empty() {
            return Vec::new();
        }
        let mut out = format!("--- {old_name}\n+++ {new_name}\n").into_bytes();
        out.extend_from_slice(self.as_bytes());
        out
    }

    /// The hunks, in order.
    pub fn hunks(&self) -> Hunks<'_> {
        self.patch.hunks()
    }

    /// Whether the buffers show no difference (equal, or only ignored
    /// differences).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.patch.as_bytes().is_empty()
    }

    /// The number of added lines.
    #[must_use]
    pub fn insertions(&self) -> usize {
        self.insertions
    }

    /// The number of removed lines.
    #[must_use]
    pub fn deletions(&self) -> usize {
        self.deletions
    }
}

/// The line diff of two buffers, as `git diff --no-index` would compute it
/// for the same options.
///
/// ```
/// let d = rgit::diff_text(b"a\nb\nc\n", b"a\nB\nc\n", &rgit::TextDiffOptions::new());
/// assert_eq!(d.insertions(), 1);
/// assert!(d.as_bytes().starts_with(b"@@ -1,3 +1,3 @@"));
/// for hunk in d.hunks() {
///     assert_eq!(hunk.old_start(), 1);
/// }
/// ```
#[must_use]
pub fn diff_text(old: &[u8], new: &[u8], options: &TextDiffOptions) -> TextDiff {
    let r = rgit_diff::diff_text(old, new, &options.lower());
    TextDiff {
        patch: Patch::from_text(r.hunks),
        insertions: r.stats.insertions,
        deletions: r.stats.deletions,
    }
}
