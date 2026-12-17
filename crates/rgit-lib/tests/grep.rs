// SPDX-License-Identifier: MIT
//! `Repository::grep` (#728) against the reference `git grep`: the
//! result is rendered in git's output format and compared byte for byte.

use std::time::Duration;

use rgit::{
    Cancel, Error, GrepOptions, GrepSource, GrepStop, OpenOptions, PatternSyntax, Repository,
};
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
                    let sep = if line.is_function() {
                        '='
                    } else if line.is_context() {
                        '-'
                    } else {
                        ':'
                    };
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

#[test]
fn untracked_and_directory_searches() {
    let fx = fixture()
        .write(".gitignore", "ignored.txt\n")
        .write("ignored.txt", "foo ignored\n")
        .write("src/new.rs", "// foo new\n");
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let p = || GrepOptions::new().pattern("foo");
    assert_eq!(
        render(&repo, p().untracked(true), "", "-n"),
        git(&fx, &["-n", "--untracked", "foo"])
    );
    assert_eq!(
        render(&repo, p().untracked(true).exclude_standard(false), "", "-n"),
        git(&fx, &["-n", "--untracked", "--no-exclude-standard", "foo"])
    );
    assert_eq!(
        render(&repo, p().untracked(true).path("src"), "", "-n"),
        git(&fx, &["-n", "--untracked", "foo", "--", "src"])
    );
    let dir = || p().source(GrepSource::Directory(fx.work_dir().join("src")));
    let git_in_src = |args: &[&str]| {
        let mut all = vec!["-C", "src", "grep"];
        all.extend_from_slice(args);
        String::from_utf8(fx.git_output(all).stdout).unwrap()
    };
    assert_eq!(
        render(&repo, dir(), "", "-n"),
        git_in_src(&["-n", "--no-index", "foo"])
    );
    assert_eq!(
        render(&repo, dir().exclude_standard(true).path("deep"), "", "-n"),
        git_in_src(&[
            "-n",
            "--no-index",
            "--exclude-standard",
            "foo",
            "--",
            "deep"
        ])
    );
    let err = repo
        .grep(p().untracked(true).source(GrepSource::Index))
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
    assert!(err.to_string().contains("cannot be used together"), "{err}");
}

#[test]
fn textconv_function_context_depth_and_settings() {
    let fx = fixture()
        .write(".gitattributes", "*.txt diff=up\n")
        .git(["config", "diff.up.textconv", "tr a-z A-Z <"])
        .write(
            "src/funcs.c",
            "int one(void)\n{\n\treturn 1;\n}\n\n/* about two */\nint two(void)\n{\n\tint foo = 2;\n\treturn foo;\n}\n",
        );
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let p = || GrepOptions::new().pattern("foo");
    assert_eq!(
        render(
            &repo,
            GrepOptions::new().pattern("FOO").textconv(true),
            "",
            "-n"
        ),
        git(&fx, &["-n", "--textconv", "FOO"])
    );
    assert_eq!(
        render(&repo, p().show_function(true).path("src"), "", "-n"),
        git(&fx, &["-n", "-p", "foo", "--", "src"])
    );
    assert_eq!(
        render(&repo, p().function_context(true).path("src"), "", "-C"),
        git(&fx, &["-n", "-W", "foo", "--", "src"])
    );
    assert_eq!(
        render(&repo, p().max_depth(0), "", "-n"),
        git(&fx, &["-n", "--max-depth", "0", "foo"])
    );
    assert_eq!(
        render(&repo, p().max_depth(1).path("src"), "", "-n"),
        git(&fx, &["-n", "--max-depth", "1", "foo", "--", "src"])
    );
    // grep.patternType applies without an explicit syntax.
    let fx = fx.git(["config", "grep.patternType", "extended"]);
    let repo = open(&fx);
    assert_eq!(
        render(&repo, GrepOptions::new().pattern("fo+ (one|two)"), "", "-n"),
        git(&fx, &["-n", "fo+ (one|two)"])
    );
    assert_eq!(
        render(
            &repo,
            GrepOptions::new()
                .pattern("fo+ (one|two)")
                .syntax(PatternSyntax::Basic),
            "",
            "-n"
        ),
        git(&fx, &["-n", "-G", "fo+ (one|two)"])
    );
    // -O: the pager command.
    let cmd = repo
        .grep_open_files(
            Some("less"),
            &["a.txt".into(), "src/lib.rs".into()],
            Some("foo"),
        )
        .expect("a command");
    let args: Vec<_> = cmd
        .get_args()
        .map(|a| a.to_string_lossy().into_owned())
        .collect();
    assert!(args.iter().any(|a| a.contains("+/*foo")), "{args:?}");
    assert!(args.iter().any(|a| a.contains("src/lib.rs")), "{args:?}");
    assert!(
        repo.grep_open_files(Some("cat"), &["a.txt".into()], None)
            .is_none()
    );
}

#[test]
fn submodules_are_searched_on_request() {
    let fx = fixture()
        .git(["init", "-q", "sub"])
        .write("sub/inner.txt", "foo in the submodule\nother\n")
        .git(["-C", "sub", "add", "inner.txt"])
        .git(["-C", "sub", "commit", "-q", "-m", "sub"])
        .write(
            ".gitmodules",
            "[submodule \"sub\"]\n\tpath = sub\n\turl = ./sub\n",
        )
        .git(["add", "sub", ".gitmodules"])
        .git(["commit", "-q", "-m", "with a submodule"])
        .write("sub/inner.txt", "foo changed in the work tree\n");
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let p = || GrepOptions::new().pattern("foo").recurse_submodules(true);
    // Not active yet: not searched.
    assert_eq!(
        render(&repo, p(), "", "-n"),
        git(&fx, &["-n", "--recurse-submodules", "foo"])
    );
    let fx = fx.git(["config", "submodule.sub.url", "./sub"]);
    let repo = open(&fx);
    assert_eq!(
        render(&repo, p(), "", "-n"),
        git(&fx, &["-n", "--recurse-submodules", "foo"])
    );
    assert_eq!(
        render(&repo, p().source(GrepSource::Index), "", "-n"),
        git(&fx, &["-n", "--recurse-submodules", "--cached", "foo"])
    );
    assert_eq!(
        render(
            &repo,
            p().source(GrepSource::Tree("HEAD".into())),
            "HEAD:",
            "-n"
        ),
        git(&fx, &["-n", "--recurse-submodules", "foo", "HEAD"])
    );
    assert_eq!(
        render(&repo, p().path("sub"), "", "-n"),
        git(&fx, &["-n", "--recurse-submodules", "foo", "--", "sub"])
    );
    // Off by default.
    assert_eq!(
        render(&repo, GrepOptions::new().pattern("foo"), "", "-n"),
        git(&fx, &["-n", "foo"])
    );
    let err = repo.grep(p().untracked(true)).unwrap_err();
    assert!(err.to_string().contains("--recurse-submodules"), "{err}");
}

/// (path, matches) of every file of a search.
fn listing(repo: &Repository, opts: GrepOptions) -> Vec<(String, usize)> {
    repo.grep(opts)
        .expect("grep")
        .map(|f| {
            let f = f.expect("file");
            (f.path().to_string(), f.match_count())
        })
        .collect()
}

fn base(source: GrepSource) -> GrepOptions {
    GrepOptions::new()
        .pattern("foo")
        .source(source)
        .untracked(false)
}

#[test]
fn caps_and_resume_page_through_the_same_files() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    type Page = fn(GrepOptions) -> GrepOptions;
    let pages: [(&str, Page); 3] = [
        ("max_files", |o| o.max_files(1)),
        ("max_matches", |o| o.max_matches(1)),
        ("max_bytes", |o| o.max_bytes(1)),
    ];
    for source in [
        GrepSource::WorkTree,
        GrepSource::Index,
        GrepSource::Tree("HEAD".into()),
    ] {
        let full = listing(&repo, base(source.clone()));
        assert!(full.len() >= 3, "{source:?}: {full:?}");
        for (name, apply) in pages {
            let mut got = Vec::new();
            let mut cursor: Option<String> = None;
            let mut rounds = 0;
            loop {
                rounds += 1;
                assert!(rounds < 50, "{name}: no progress");
                let mut opts = apply(base(source.clone()));
                if let Some(c) = &cursor {
                    opts = opts.resume_after(c);
                }
                let mut it = repo.grep(opts).expect("grep");
                let mut page = Vec::new();
                for f in it.by_ref() {
                    let f = f.expect("file");
                    page.push((f.path().to_string(), f.match_count()));
                }
                got.extend(page);
                match it.stopped() {
                    Some(_) => cursor = Some(it.cursor().expect("cursor").to_string()),
                    None => break,
                }
            }
            assert_eq!(got, full, "{source:?} {name}");
        }
    }
}

#[test]
fn stop_reasons_and_cursor() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let full = listing(&repo, base(GrepSource::Index));

    let mut it = repo.grep(base(GrepSource::Index).max_files(2)).unwrap();
    assert_eq!(it.by_ref().count(), 2);
    assert_eq!(it.stopped(), Some(GrepStop::MaxFiles));
    assert!(it.cursor().is_some());

    let mut it = repo
        .grep(base(GrepSource::Index).time_budget(Duration::ZERO))
        .unwrap();
    assert_eq!(it.by_ref().count(), 0);
    assert_eq!(it.stopped(), Some(GrepStop::TimeBudget));
    assert!(it.cursor().is_none());

    // Without a cap the search ends complete, with the last path as cursor.
    let mut it = repo.grep(base(GrepSource::Index)).unwrap();
    assert_eq!(it.by_ref().count(), full.len());
    assert_eq!(it.stopped(), None);

    // A cursor past everything finds nothing and does not stop early.
    let mut it = repo
        .grep(base(GrepSource::Index).resume_after("zzz"))
        .unwrap();
    assert_eq!(it.by_ref().count(), 0);
    assert_eq!(it.stopped(), None);

    // The start path restricts the search.
    let src = listing(&repo, base(GrepSource::Index).path("src"));
    assert!(src.iter().all(|(p, _)| p.starts_with("src/")) && !src.is_empty());
}
