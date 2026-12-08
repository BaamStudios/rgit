// SPDX-License-Identifier: MIT
//! Differential tests of plumbing diff forms against the reference git:
//! `diff-files -0`..`-3`, `-s` clearing every format, `--check` finding
//! leftover conflict markers, missing blobs in patches and pathspecs
//! naming a submodule with a trailing slash.

use rgit_difftest::{Check, Fixture};

fn rgit_fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
}

fn compare_all(fx: &mut Fixture, cases: &[&[&str]]) {
    let mut failures = Vec::new();
    for argv in cases {
        if let Err(m) = fx.compare(*argv).checks(Check::OUTPUT).try_run() {
            failures.push(format!("{argv:?}\n{}", m.report()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn diff_files_stages() {
    let mut fx = rgit_fixture()
        .write("b1", "1\n")
        .write("b2", "2\n")
        .write("b3", "3\n");
    if fx.is_skipped() {
        return;
    }
    let blob = |fx: &Fixture, f: &str| {
        String::from_utf8(fx.git_stdout(["hash-object", "-w", f]))
            .unwrap()
            .trim()
            .to_owned()
    };
    let (b1, b2, b3) = (blob(&fx, "b1"), blob(&fx, "b2"), blob(&fx, "b3"));
    let info = format!(
        "100644 {b1} 1\tall\n100644 {b2} 2\tall\n100644 {b3} 3\tall\n\
         100644 {b2} 2\tours\n100644 {b3} 3\tours\n100644 {b1} 1\tbase\n"
    );
    fx.compare(["update-index", "--index-info"])
        .stdin(info)
        .run();
    fx = fx.write("all", "").write("ours", "").write("base", "x\n");
    compare_all(
        &mut fx,
        &[
            &["diff-files"],
            &["diff-files", "-0"],
            &["diff-files", "-1"],
            &["diff-files", "-2"],
            &["diff-files", "-3"],
            &["diff-files", "--base"],
            &["diff-files", "--ours"],
            &["diff-files", "--theirs"],
            &["diff-files", "-3", "-p"],
            &["diff-files", "-1", "--stat"],
        ],
    );
}

#[test]
fn no_patch_clears_every_format() {
    let mut fx = rgit_fixture()
        .write("d/a", "a\nb\n")
        .write("c", "c \n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .write("d/a", "a\nc\n")
        .write("c", "c\n<<<<<<< x\n");
    if fx.is_skipped() {
        return;
    }
    let mut cases: Vec<Vec<&str>> = Vec::new();
    for format in [
        "--dirstat",
        "--cumulative",
        "--dirstat-by-file",
        "--check",
        "--compact-summary",
        "--stat",
        "--raw",
    ] {
        cases.push(vec!["diff-files", format, "-s", "-p"]);
        cases.push(vec!["diff", format, "-s"]);
    }
    let cases: Vec<&[&str]> = cases.iter().map(Vec::as_slice).collect();
    compare_all(&mut fx, &cases);
}

#[test]
fn check_finds_conflict_markers() {
    let mut lines = String::from("x\n");
    for m in ["<<<<<<<", "=======", ">>>>>>>", "|||||||"] {
        for suffix in ["", " ", "\t", "x", " y", "\ty", "\r"] {
            lines.push_str(m);
            lines.push_str(suffix);
            lines.push('\n');
        }
    }
    lines.push_str("<<<<<<<<\n ========\n<<<\n<<< a\n=== x\n");
    let mut fx = rgit_fixture()
        .write("f", "x\n")
        .write("g", "x\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .write("f", &lines)
        .write("g", &lines)
        .write(".gitattributes", "g conflict-marker-size=3\n");
    if fx.is_skipped() {
        return;
    }
    compare_all(
        &mut fx,
        &[
            &["diff", "--check"],
            &["diff-files", "--check"],
            &["-c", "core.whitespace=-trailing-space", "diff", "--check"],
            &["diff", "--check", "--", "g"],
        ],
    );
    fx = fx.git(["add", "f"]);
    compare_all(
        &mut fx,
        &[
            &["diff", "--cached", "--check"],
            &["diff-index", "--cached", "--check", "HEAD"],
        ],
    );
}

#[test]
fn patch_of_a_missing_blob_fails() {
    let zero = [0u8; 20];
    let mut tree = b"100644 foo\0".to_vec();
    tree.extend_from_slice(&zero);
    let mut fx = rgit_fixture()
        .write("bogus", tree)
        .write("foo", "bar\n")
        .git(["add", "foo"]);
    if fx.is_skipped() {
        return;
    }
    let bogus = String::from_utf8(fx.git_stdout([
        "hash-object",
        "--literally",
        "-w",
        "-t",
        "tree",
        "bogus",
    ]))
    .unwrap()
    .trim()
    .to_owned();
    let good = String::from_utf8(fx.git_stdout(["write-tree"]))
        .unwrap()
        .trim()
        .to_owned();
    let empty = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
    let cases: Vec<Vec<&str>> = vec![
        vec!["diff-tree", empty, &bogus],
        vec!["diff-tree", "-p", empty, &bogus],
        vec!["diff-tree", "-p", &bogus, empty],
        vec!["diff-tree", "-p", &good, &bogus],
        vec!["diff-tree", "-R", "-p", &good, &bogus],
        vec!["diff-tree", "--stat", &good, &bogus],
        vec!["diff-index", "--cached", "-p", &bogus],
        vec!["diff-index", "--cached", &bogus],
    ];
    let cases: Vec<&[&str]> = cases.iter().map(Vec::as_slice).collect();
    compare_all(&mut fx, &cases);
}

#[test]
fn submodule_pathspec_with_trailing_slash() {
    let mut fx = rgit_fixture()
        .git(["init", "-q", "sub"])
        .write("sub/a", "a\n")
        .git(["-C", "sub", "add", "a"])
        .git(["-C", "sub", "commit", "-q", "-m", "first"])
        .git(["add", "sub"])
        .git(["commit", "-q", "-m", "first"])
        .tick()
        .write("sub/a", "b\n")
        .git(["-C", "sub", "commit", "-q", "-a", "-m", "second"])
        .git(["add", "sub"])
        .git(["commit", "-q", "-m", "second"]);
    compare_all(
        &mut fx,
        &[
            &["diff", "--name-only", "HEAD^", "HEAD", "sub/"],
            &["diff", "--name-only", "HEAD^", "HEAD", "--", "sub/whatever"],
            &["diff", "--name-only", "HEAD^", "sub/"],
            &["diff-tree", "--name-only", "HEAD^", "HEAD", "sub/"],
            &["diff-index", "--name-only", "HEAD^", "sub/"],
        ],
    );
}

/// `--quiet` stops at the first change: the programs of the pairs after
/// it do not run (each one tells its path and its place on stderr).
#[test]
fn quiet_stops_at_the_first_change() {
    let fx = rgit_fixture()
        .write(".gitattributes", "*.ext diff=prog\n*.up diff=up\n")
        .write("a.txt", "one\n")
        .write("b.ext", "one\n")
        .write("c.ext", "one\n")
        .write("u.up", "abc\n")
        .write("y/g.txt", "one\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .git(["config", "diff.prog.trustExitCode", "true"])
        .git(["config", "diff.up.textconv", "tr a-z A-Z <"])
        .write("a.txt", "two\n")
        .write("b.ext", "two\n")
        .write("c.ext", "two\n")
        .write("u.up", "ABC\n")
        .write("y/g.txt", "two\n")
        .git(["add", "."]);
    if fx.is_skipped() {
        return;
    }
    let tell = |code: u8| {
        format!(
            "diff.prog.command=sh -c 'echo \"$1 $GIT_DIFF_PATH_COUNTER/$GIT_DIFF_PATH_TOTAL\" >&2; \
             exit {code}' -"
        )
    };
    let (differs, same) = (tell(1), tell(0));
    let staged: &[&[&str]] = &[
        &["diff", "--cached", "--quiet"],
        &["diff", "--cached", "--quiet", "--", "b.ext", "c.ext", "y"],
        &["diff", "--cached", "--quiet", "--", "b.ext", "c.ext"],
        &["diff", "--cached", "--quiet", "--", "u.up", "c.ext", "y"],
        &["diff", "--cached", "--quiet", "--", "u.up"],
        &["diff", "--cached", "--quiet", "-R"],
        &["diff", "--cached", "--quiet", "--stat"],
        &[
            "diff",
            "--cached",
            "--quiet",
            "--no-ext-diff",
            "--",
            "b.ext",
        ],
        &["diff", "--quiet", "HEAD", "--", "b.ext", "c.ext", "y"],
        &["diff", "--quiet", "HEAD"],
        &["diff", "--quiet", "-w", "HEAD", "--", "b.ext", "c.ext", "y"],
        &[
            "diff-index",
            "--cached",
            "--quiet",
            "--ext-diff",
            "HEAD",
            "--",
            "b.ext",
            "c.ext",
            "y",
        ],
        &["diff-index", "--cached", "--quiet", "HEAD"],
    ];
    let committed: &[&[&str]] = &[
        &["diff", "--quiet", "HEAD^", "HEAD"],
        &["diff", "--quiet", "HEAD^", "HEAD", "--", "c.ext", "y"],
        &[
            "diff", "--quiet", "-R", "HEAD^", "HEAD", "--", "b.ext", "c.ext",
        ],
        &[
            "diff-tree",
            "--quiet",
            "--ext-diff",
            "HEAD^",
            "HEAD",
            "--",
            "b.ext",
            "c.ext",
        ],
        &["diff-tree", "-r", "--quiet", "HEAD^", "HEAD"],
    ];
    let mut fx = fx;
    let mut failures = Vec::new();
    let mut run = |fx: &mut Fixture, cases: &[&[&str]]| {
        for command in [&differs, &same] {
            for case in cases {
                let argv: Vec<&str> = ["-c", command.as_str()]
                    .into_iter()
                    .chain(case.iter().copied())
                    .collect();
                if let Err(m) = fx.compare(argv.as_slice()).try_run() {
                    failures.push(format!("{argv:?}\n{}", m.report()));
                }
            }
        }
    };
    run(&mut fx, staged);
    let mut fx = fx.git(["commit", "-q", "-m", "two"]);
    run(&mut fx, committed);
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn compare_fully(fx: &mut Fixture, cases: &[&[&str]]) {
    let mut failures = Vec::new();
    for argv in cases {
        if let Err(m) = fx.compare(*argv).try_run() {
            failures.push(format!("{argv:?}\n{}", m.report()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

/// Intent-to-add entries are empty files in the index for `diff-index`,
/// unless `--ita-invisible-in-index` hides them (also with `--cached`).
#[test]
fn diff_index_intent_to_add() {
    let mut fx = rgit_fixture()
        .write("a", "a\n")
        .git(["add", "a"])
        .git(["commit", "-q", "-m", "one"])
        .write("new", "new\n")
        .write("empty", "")
        .git(["add", "-N", "new", "empty"]);
    if fx.is_skipped() {
        return;
    }
    compare_fully(
        &mut fx,
        &[
            &["diff-index", "--cached", "HEAD"],
            &["diff-index", "--cached", "--ita-invisible-in-index", "HEAD"],
            &["diff-index", "--cached", "--ita-visible-in-index", "HEAD"],
            &["diff-index", "--ita-invisible-in-index", "HEAD"],
            &["diff-index", "--ita-visible-in-index", "HEAD"],
            &["diff-index", "HEAD"],
            &[
                "diff-index",
                "--cached",
                "--quiet",
                "--ita-invisible-in-index",
                "HEAD",
            ],
            &["diff-index", "--cached", "--quiet", "HEAD"],
            &["diff", "--cached", "--raw"],
            &["diff", "--cached", "--ita-visible-in-index", "--raw"],
            &["diff", "HEAD", "--raw"],
        ],
    );
}

/// `--quiet` decides by the ids; the contents count only where external
/// programs are allowed and a textconv filter may make the two sides
/// equal or such a program tells.
#[test]
fn quiet_reads_contents_only_for_drivers() {
    let fx = rgit_fixture()
        .write(".gitattributes", "*.bin diff=up\n*.ext diff=prog\n")
        .write("e.ext", "e\n")
        .write("x.bin", "abc\n")
        .write("a.txt", "one\n")
        .write("same.txt", "one\n")
        .write("keep.txt", "keep\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .git(["config", "diff.up.textconv", "tr a-z A-Z <"])
        .write("x.bin", "ABC\n")
        .git(["add", "x.bin"]);
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx;
    // Only the file the filter makes equal is staged.
    compare_fully(
        &mut fx,
        &[
            &["diff", "--cached", "--quiet"],
            &["diff", "--cached", "--quiet", "--no-textconv"],
            &[
                "diff",
                "--cached",
                "--exit-code",
                "--name-only",
                "--no-textconv",
            ],
            &["diff", "--quiet", "HEAD"],
            &["diff-index", "--quiet", "--cached", "HEAD"],
            &["diff-index", "--quiet", "HEAD"],
            // Drivers are asked only where external programs are allowed.
            &["diff", "--cached", "--quiet", "--no-ext-diff"],
            &["diff", "--quiet", "--no-ext-diff", "HEAD"],
            &["diff-index", "--quiet", "--cached", "--textconv", "HEAD"],
            &["diff-index", "--quiet", "--cached", "--ext-diff", "HEAD"],
            &[
                "diff-index",
                "--quiet",
                "--cached",
                "--ext-diff",
                "--textconv",
                "HEAD",
            ],
            // Two blobs, the same one and another one.
            &[
                "diff",
                "--quiet",
                "--no-ext-diff",
                "HEAD:a.txt",
                "HEAD:same.txt",
            ],
            &["diff", "--quiet", "HEAD:a.txt", "HEAD:same.txt"],
            &["diff", "--quiet", "HEAD:a.txt", "HEAD:keep.txt"],
            &["diff", "--quiet", "HEAD:a.txt", "same.txt"],
            &["diff", "--quiet", "HEAD", "HEAD"],
        ],
    );
    let mut fx =
        fx.write("a.txt", "two\n")
            .git(["add", "a.txt"])
            .git(["mv", "keep.txt", "moved.txt"]);
    compare_fully(
        &mut fx,
        &[
            &["diff", "--cached", "--quiet"],
            &["diff", "--cached", "--quiet", "--", "x.bin"],
            &["diff", "--cached", "--quiet", "--", "a.txt"],
            &["diff", "--cached", "--quiet", "-M"],
            &["diff", "--cached", "--quiet", "-M", "--", "moved.txt"],
            &["diff", "--cached", "--quiet", "-w"],
            &["diff", "--quiet", "HEAD", "--", "keep.txt"],
            &["diff", "--quiet", "HEAD", "--", "x.bin"],
            &["diff", "--quiet"],
            &["diff", "--cached", "--stat"],
            &["diff", "--cached"],
        ],
    );
    // External programs: of a driver and for every path, trusted or not.
    let mut fx = fx
        .git(["reset", "-q", "--hard"])
        .write("e.ext", "E2\n")
        .git(["add", "e.ext"]);
    let mut failures = Vec::new();
    for program in ["true", "false"] {
        for trust in ["true", "false"] {
            let command = format!("diff.prog.command={program}");
            let trusted = format!("diff.prog.trustExitCode={trust}");
            let global = format!("diff.external={program}");
            let global_trusted = format!("diff.trustExitCode={trust}");
            let cases: &[&[&str]] = &[
                &[
                    "-c", &command, "-c", &trusted, "diff", "--cached", "--quiet",
                ],
                &[
                    "-c",
                    &command,
                    "-c",
                    &trusted,
                    "diff",
                    "--cached",
                    "--quiet",
                    "--no-ext-diff",
                ],
                &["-c", &command, "-c", &trusted, "diff", "--quiet", "HEAD"],
                &[
                    "-c",
                    &command,
                    "-c",
                    &trusted,
                    "diff-index",
                    "--quiet",
                    "--cached",
                    "HEAD",
                ],
                &[
                    "-c",
                    &command,
                    "-c",
                    &trusted,
                    "diff-index",
                    "--quiet",
                    "--ext-diff",
                    "--cached",
                    "HEAD",
                ],
                &[
                    "-c",
                    &global,
                    "-c",
                    &global_trusted,
                    "diff",
                    "--cached",
                    "--quiet",
                ],
                &[
                    "-c",
                    &global,
                    "-c",
                    &global_trusted,
                    "diff",
                    "--cached",
                    "--quiet",
                    "--",
                    "keep.txt",
                ],
            ];
            for argv in cases {
                if let Err(m) = fx.compare(*argv).try_run() {
                    failures.push(format!("{argv:?}\n{}", m.report()));
                }
            }
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
