// SPDX-License-Identifier: MIT
//! `rgit::diff_text` against `git diff --no-index` (rgit-cove #994).

use rgit::{DiffAlgorithm, LineOrigin, TextDiffOptions, diff_text};
use rgit_difftest::Fixture;

const OLD: &str = "fn main() {\n    let a = 1;\n    let b = 2;\n    println!(\"x\");\n}\n\n// one\n// two\n// three\n// four\n// five\n// six\n// seven\n";
const NEW: &str = "fn main() {\n    let a = 1;\n    let  b = 2;\n    let c = 3;\n    println!(\"x\");\n}\n\n// one\n// two\n// three\n// four\n// five\n// six\n// SEVEN\n// eight\n";

fn git_hunks(fx: &Fixture, flags: &[&str]) -> Vec<u8> {
    let out = fx.git_output(
        ["diff", "--no-index", "--no-color"]
            .into_iter()
            .chain(flags.iter().copied())
            .chain(["old.txt", "new.txt"]),
    );
    let text = out.stdout;
    let at = text
        .windows(2)
        .position(|w| w == b"@@")
        .unwrap_or(text.len());
    text[at..].to_vec()
}

#[test]
fn diff_text_agrees_with_git() {
    let fx = Fixture::new();
    if fx.is_skipped() {
        return;
    }
    std::fs::write(fx.work_dir().join("old.txt"), OLD).unwrap();
    std::fs::write(fx.work_dir().join("new.txt"), NEW).unwrap();
    let cases: Vec<(Vec<&str>, TextDiffOptions)> = vec![
        (vec![], TextDiffOptions::new()),
        (vec!["-U1"], TextDiffOptions::new().context_lines(1)),
        (vec!["-U0"], TextDiffOptions::new().context_lines(0)),
        (vec!["-w"], TextDiffOptions::new().ignore_all_space(true)),
        (
            vec!["-b"],
            TextDiffOptions::new().ignore_whitespace_change(true),
        ),
        (
            vec!["--diff-algorithm=patience"],
            TextDiffOptions::new().algorithm(DiffAlgorithm::Patience),
        ),
        (
            vec!["--diff-algorithm=histogram", "-U2"],
            TextDiffOptions::new()
                .algorithm(DiffAlgorithm::Histogram)
                .context_lines(2),
        ),
    ];
    for (flags, options) in cases {
        let d = diff_text(OLD.as_bytes(), NEW.as_bytes(), &options);
        assert_eq!(
            String::from_utf8_lossy(d.as_bytes()),
            String::from_utf8_lossy(&git_hunks(&fx, &flags)),
            "flags {flags:?}"
        );
    }
}

#[test]
fn diff_text_exposes_hunks_and_renders_unified() {
    let d = diff_text(b"a\nb\nc\n", b"a\nB\nc\nd", &TextDiffOptions::new());
    assert_eq!((d.insertions(), d.deletions()), (2, 1));
    let hunks: Vec<_> = d.hunks().collect();
    assert_eq!(hunks.len(), 1);
    let h = hunks[0];
    assert_eq!(
        (h.old_start(), h.old_lines(), h.new_start(), h.new_lines()),
        (1, 3, 1, 4)
    );
    let origins: Vec<_> = h.lines().map(|l| l.origin).collect();
    assert!(origins.contains(&LineOrigin::NoNewlineAtEnd));
    let text = d.unified("a/f", "b/f");
    assert!(text.starts_with(b"--- a/f\n+++ b/f\n@@ -1,3 +1,4 @@\n"));

    let same = diff_text(b"x\n", b"x\n", &TextDiffOptions::new());
    assert!(same.is_empty());
    assert!(same.unified("a", "b").is_empty());
    let ws = diff_text(
        b"a  b\n",
        b"a b\n",
        &TextDiffOptions::new().ignore_all_space(true),
    );
    assert!(ws.is_empty());
}
