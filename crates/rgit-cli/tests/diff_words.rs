// SPDX-License-Identifier: MIT
//! Differential tests of `--word-diff`, `--word-diff-regex`,
//! `--color-words`, `diff.wordRegex` and `diff.<driver>.wordRegex`
//! against the reference git.

use rgit_difftest::{Check, Fixture};

/// (old, new) contents, one file each.
const CASES: &[(&str, &str)] = &[
    (
        "ctx1\nfoo bar  baz\nqux\nctx2\nctx3\nctx4\nctx5\nctx6\nctx7\nlast one\n",
        "ctx1\nfoo  BAR baz quux\nctx2\nctx3\nctx4\nctx5\nctx6\nctx7\nlast two\nadded line\n",
    ),
    ("a b\n", "a b c"),
    ("a\n\nb\n", "a\nb\n"),
    ("a\nb\n", "a\n\n\nb\n"),
    ("x  y\n", "x y\n"),
    ("a\nx  y\nb\n", "a\nb\n"),
    ("a\n  \nb\n", "a\n\t\nb\n"),
    ("a\nb c\nd\n", "a\nb\nc d\n"),
    ("p q r\ns\n", "p q\n"),
    ("a b\nc d\n", "x b\nc y\n"),
    ("  lead x\n", "lead  y\n"),
    ("f(a, b);\nint x = 1;\n", "f(a,b, c);\nlong x = 2;\n"),
    ("one two three four five\n", "one 2 three 4 five six\n"),
    ("", "new\nfile\n"),
    ("old\nfile\n", ""),
];

fn fixture() -> Fixture {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write(".gitattributes", "*.c diff=cee\n");
    for (i, (old, _)) in CASES.iter().enumerate() {
        fx = fx.write(format!("f{i}"), old).write(format!("f{i}.c"), old);
    }
    fx = fx.git(["add", "."]).git(["commit", "-q", "-m", "first"]);
    for (i, (_, new)) in CASES.iter().enumerate() {
        fx = fx.write(format!("f{i}"), new).write(format!("f{i}.c"), new);
    }
    fx
}

#[test]
fn word_diff_matches_git() {
    let mut fx = fixture();
    let mut failures = Vec::new();
    let runs: &[&[&str]] = &[
        &["diff", "--word-diff"],
        &["diff", "--word-diff=plain", "--color"],
        &["diff", "--word-diff=porcelain"],
        &["diff", "--word-diff=color"],
        &["diff", "--color-words"],
        &["diff", "--color-words=[a-z]+|[^[:space:]]"],
        &["diff", "--word-diff-regex=."],
        &[
            "diff",
            "--word-diff=porcelain",
            "--word-diff-regex=[^[:space:]]",
        ],
        &["-c", "diff.wordRegex=.", "diff", "--word-diff"],
        &["-c", "diff.cee.wordRegex=[a-z]", "diff", "--word-diff"],
        &[
            "-c",
            "diff.cee.wordRegex=[a-z]",
            "diff",
            "--word-diff-regex=.",
        ],
        &["diff", "--word-diff=color", "--no-color"],
        &["diff", "--no-color", "--word-diff=color"],
        &["diff", "--color-words", "--word-diff=none"],
        &["diff", "--word-diff=bogus"],
        &["diff", "--word-diff-regex=("],
    ];
    for argv in runs {
        if let Err(m) = fx.compare(*argv).checks(Check::OUTPUT).try_run() {
            failures.push(format!("{argv:?}\n{}", m.report()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// The built-in word regexes of all diff drivers (`diff=<name>`), compared
/// on text with variables, operators, numbers and punctuation (issue #749:
/// the `php` regex took `$var` apart). Generated inputs for every driver
/// are in `diff_userdiff_generated.rs`.
#[test]
fn builtin_driver_word_regexes_match_git() {
    const DRIVERS: &[&str] = &[
        "ada", "bash", "bibtex", "cpp", "csharp", "css", "dts", "elixir", "fortran", "fountain",
        "golang", "html", "ini", "java", "kotlin", "markdown", "matlab", "objc", "pascal", "perl",
        "php", "python", "r", "ruby", "rust", "scheme", "swift", "tex",
    ];
    let old = "$var $var\n<?= \"Hello World!\" ?>\n1 -1e10 0xabcdef 'x'\n[a] a->b a.b\n\
               !a ~a a++ a-- a*b a&b\na<<b a>>b a<b a<=b a>b a>=b\na==b a!=b a&&b a||b\n\
               a?b:z a=b a+=b a-=b a<<=b a>>=b a::b a<=>b\nf(x, y) {z}\n\\section{Name}\n";
    let new = "($var) $ var\n<?=\"Hello World?\"?>\n(1) (-1e10) (0xabcdef) 'y'\n[x] x->y x.y\n\
               !x ~x x++ x-- x*y x&y\nx<<y x>>y x<y x<=y x>y x>=y\nx==y x!=y x&&y x||y\n\
               x?y:z x=y x+=y x-=y x<<=y x>>=y x::y x<=>y\nf(x,y) {zz}\n\\section{Names}\n";
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"]);
    let mut attrs = String::new();
    for d in DRIVERS {
        attrs.push_str(&format!("{d}.txt diff={d}\n"));
        fx = fx.write(format!("{d}.txt"), old);
    }
    fx = fx.write(".gitattributes", attrs);
    fx = fx.git(["add", "."]).git(["commit", "-q", "-m", "first"]);
    for d in DRIVERS {
        fx = fx.write(format!("{d}.txt"), new);
    }
    let mut failures = Vec::new();
    for argv in [
        &["diff", "--color-words"][..],
        &["diff", "--word-diff=plain"],
        &["diff", "--word-diff=porcelain"],
    ] {
        if let Err(m) = fx.compare(argv).checks(Check::OUTPUT).try_run() {
            failures.push(format!("{argv:?}\n{}", m.report()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// A word pattern matches like POSIX `regexec`: of the matches at the
/// leftmost position the longest one, not the first alternative.
#[test]
fn word_regex_takes_the_longest_alternative() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("f", "ab x\nfoobar 12\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .write("f", "ac x\nfoobaz 13\n");
    for re in [
        "a|ab|c",
        "foo|foobar|[a-z]|[0-9]|[0-9][0-9]",
        "(a|ab)(c|bcd)?",
    ] {
        fx.compare([
            "diff",
            "--word-diff=plain",
            &format!("--word-diff-regex={re}"),
        ])
        .checks(Check::OUTPUT)
        .run();
    }
}
