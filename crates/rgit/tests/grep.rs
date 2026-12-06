// SPDX-License-Identifier: MIT
//! `Repository::grep` (#728) against the reference `git grep`: the
//! result is rendered in git's output format and compared byte for byte.

use rgit::{Cancel, Error, GrepOptions, GrepSource, OpenOptions, PatternSyntax, Repository};
use rgit_difftest::Fixture;

fn open(fx: &Fixture) -> Repository {
    OpenOptions::isolated()
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

/// What `git grep <args>` prints (empty when nothing matched).
fn git(fx: &Fixture, args: &[&str]) -> String {
    let out = fx.git_output(std::iter::once("grep").chain(args.iter().copied()));
    assert!(
        out.status.code().is_some_and(|c| c <= 1),
        "git grep {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).expect("UTF-8 output")
}

/// How to print the result: `label` is git's `<rev>:` prefix, `mode`
/// one of `-n`, `-l`, `-c`, or `-C` (with context: `--` between groups).
fn render(repo: &Repository, opts: GrepOptions, label: &str, mode: &str) -> String {
    let context = mode == "-C";
    let mut out = String::new();
    let mut printed_any = false;
    for file in repo.grep(opts).expect("grep") {
        let file = file.expect("file");
        let name = format!("{label}{}", file.path());
        match mode {
            "-l" => out.push_str(&format!("{name}\n")),
            "-c" => out.push_str(&format!("{name}:{}\n", file.match_count())),
            _ if file.is_binary() => {
                out.push_str(&format!("Binary file {name} matches\n"));
                printed_any = true;
            }
            _ => {
                let mut last = None;
                for line in file.lines() {
                    let sep = if line.is_context() { '-' } else { ':' };
                    let gap = match last {
                        None => printed_any,
                        Some(l) => line.number() > l + 1,
                    };
                    if context && gap {
                        out.push_str("--\n");
                    }
                    out.push_str(&format!(
                        "{name}{sep}{}{sep}{}\n",
                        line.number(),
                        line.text()
                    ));
                    last = Some(line.number());
                    printed_any = true;
                }
            }
        }
    }
    out
}

fn fixture() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write(
            "a.txt",
            "foo one\nbar two\nfoo_bar three\nFOO four\n\nfive\nsix foo\n",
        )
        .write("src/lib.rs", "fn main() {\n    let foo = 1;\n}\n// bar\n")
        .write("src/deep/x.c", "int foo;\nint bar;\n")
        .write("bin.dat", b"foo\0binary\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .tick()
        .write(
            "a.txt",
            "foo one\nbar two\nfoo_bar three\nFOO four\nnew foo\n",
        )
        .git(["commit", "-q", "-am", "second"])
        // Changed in the work tree only, and an untracked file.
        .write(
            "src/lib.rs",
            "fn main() {\n    let foo = 2;\n    foo();\n}\n",
        )
        .write("untracked.txt", "foo\n")
}

#[test]
fn sources() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let p = || GrepOptions::new().pattern("foo");
    assert_eq!(render(&repo, p(), "", "-n"), git(&fx, &["-n", "foo"]));
    assert_eq!(
        render(&repo, p().source(GrepSource::Index), "", "-n"),
        git(&fx, &["-n", "--cached", "foo"])
    );
    assert_eq!(
        render(
            &repo,
            p().source(GrepSource::Tree("HEAD~1".into())),
            "HEAD~1:",
            "-n"
        ),
        git(&fx, &["-n", "foo", "HEAD~1"])
    );
    assert_eq!(
        render(&repo, p().path("src"), "", "-n"),
        git(&fx, &["-n", "foo", "--", "src"])
    );
    assert_eq!(
        render(&repo, p().path(":(exclude)src/deep"), "", "-n"),
        git(&fx, &["-n", "foo", "--", ":(exclude)src/deep"])
    );
}

#[test]
fn patterns_and_expressions() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let cases: Vec<(GrepOptions, Vec<&str>)> = vec![
        (
            GrepOptions::new()
                .pattern("foo|bar")
                .syntax(PatternSyntax::Extended),
            vec!["-E", "foo|bar"],
        ),
        (
            GrepOptions::new()
                .pattern("o.")
                .syntax(PatternSyntax::Fixed),
            vec!["-F", "o."],
        ),
        (
            GrepOptions::new().pattern("foo").ignore_case(true),
            vec!["-i", "foo"],
        ),
        (
            GrepOptions::new().pattern("foo").word(true),
            vec!["-w", "foo"],
        ),
        (
            GrepOptions::new().pattern("o").invert(true),
            vec!["-v", "o"],
        ),
        (
            GrepOptions::new()
                .pattern("foo")
                .and()
                .negate()
                .pattern("bar"),
            vec!["-e", "foo", "--and", "--not", "-e", "bar"],
        ),
        (
            GrepOptions::new()
                .group_start()
                .pattern("one")
                .or()
                .pattern("four")
                .group_end()
                .and()
                .pattern("o"),
            vec![
                "(", "-e", "one", "--or", "-e", "four", ")", "--and", "-e", "o",
            ],
        ),
        (
            GrepOptions::new()
                .pattern("foo")
                .pattern("bar")
                .all_match(true),
            vec!["--all-match", "-e", "foo", "-e", "bar"],
        ),
        (GrepOptions::new().pattern("^$"), vec!["^$"]),
        (
            GrepOptions::new().pattern("foo").max_count(1),
            vec!["-m", "1", "foo"],
        ),
        (
            GrepOptions::new().pattern("foo").text(true),
            vec!["-a", "foo"],
        ),
    ];
    for (opts, args) in cases {
        let mut full = vec!["-n"];
        full.extend(&args);
        assert_eq!(render(&repo, opts, "", "-n"), git(&fx, &full), "{args:?}");
    }
}

#[test]
fn context_and_modes() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let p = || GrepOptions::new().pattern("foo");
    assert_eq!(
        render(&repo, p().context(1), "", "-C"),
        git(&fx, &["-n", "-C1", "foo"])
    );
    assert_eq!(
        render(&repo, p().before_context(2), "", "-C"),
        git(&fx, &["-n", "-B2", "foo"])
    );
    assert_eq!(
        render(&repo, p().after_context(1).max_count(1), "", "-C"),
        git(&fx, &["-n", "-A1", "-m1", "foo"])
    );
    assert_eq!(
        render(&repo, p().files_with_matches(true), "", "-l"),
        git(&fx, &["-l", "foo"])
    );
    assert_eq!(render(&repo, p(), "", "-c"), git(&fx, &["-c", "foo"]));

    // Columns: the first match of any pattern.
    let file = repo
        .grep(
            GrepOptions::new()
                .pattern("bar")
                .pattern("two")
                .path("a.txt"),
        )
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    let columns: Vec<_> = file.lines().map(|l| l.column()).collect();
    let expected: Vec<_> = git(&fx, &["--column", "-e", "bar", "-e", "two", "--", "a.txt"])
        .lines()
        .map(|l| l.split(':').nth(1).and_then(|c| c.parse().ok()))
        .collect();
    assert_eq!(columns, expected);
}

#[test]
fn errors_and_cancel() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let message = |opts: GrepOptions| match repo.grep(opts) {
        Err(Error::InvalidArgument { message, .. }) => message,
        other => panic!("{other:?}"),
    };
    let fatal = |args: &[&str]| {
        let out = fx.git_output(std::iter::once("grep").chain(args.iter().copied()));
        assert_eq!(out.status.code(), Some(128));
        String::from_utf8(out.stderr)
            .unwrap()
            .trim_end()
            .strip_prefix("fatal: ")
            .unwrap()
            .to_string()
    };
    assert_eq!(
        message(GrepOptions::new().pattern("foo").and()),
        fatal(&["-e", "foo", "--and"])
    );
    assert_eq!(
        message(
            GrepOptions::new()
                .pattern("a\\{1")
                .syntax(PatternSyntax::Basic)
        ),
        fatal(&["a\\{1"])
    );
    assert_eq!(message(GrepOptions::new()), "no pattern given");

    let cancel = Cancel::new();
    cancel.cancel();
    let mut it = repo
        .grep(GrepOptions::new().pattern("foo").cancel(cancel))
        .unwrap();
    assert!(matches!(it.next(), Some(Err(Error::Cancelled))));
    assert!(it.next().is_none());
}
