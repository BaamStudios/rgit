// SPDX-License-Identifier: MIT
//! Differential tests of diff behaviour the conformance scripts need once
//! the plain diff front ends run through rgit: pickaxe option errors and
//! textconv, `diff.suppressBlankEmpty`, `--attr-source`, symbolic links
//! and diff drivers, the implicit `HEAD` next to a file named `HEAD`,
//! aliases over `whatchanged`.

use rgit_difftest::{Check, Fixture};

fn compare_all(fx: &mut Fixture, cases: &[&[&str]]) {
    let mut failures = Vec::new();
    for argv in cases {
        if let Err(m) = fx.compare(*argv).checks(Check::OUTPUT).try_run() {
            failures.push(format!("{argv:?}\n{}", m.report()));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

fn rgit_fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
}

#[test]
fn pickaxe_usage_and_textconv() {
    let mut fx = rgit_fixture()
        .write("f", "Picked\n")
        .write("b", "a\0b\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        .write("f", "other\n")
        .write("b", "x\0a\n")
        .git(["commit", "-q", "-a", "-m", "two"]);
    compare_all(
        &mut fx,
        &[
            &["log", "-Gregex", "-Sstring"],
            &["log", "-Gregex", "--find-object=HEAD"],
            &["log", "--pickaxe-all", "--find-object=HEAD"],
            &["log", "-Gregex", "--pickaxe-regex"],
            &["log", "-S", ""],
            &["log", "-G", ""],
            &["log", "--format=%s", "-i", "-Gpicked"],
            &["log", "--format=%s", "--regexp-ignore-case", "-SPICKED"],
            &["log", "--format=%s", "-i", "-SPICK", "--pickaxe-regex"],
            &["log", "--format=%s", "-Ga"],
            &["diff", "-Gregex", "-Sstring", "HEAD~1", "HEAD"],
        ],
    );
    let mut fx = fx.write(".gitattributes", "b diff=bin\n");
    compare_all(
        &mut fx,
        &[
            &["-c", "diff.bin.textconv=cat", "log", "--format=%s", "-Ga"],
            &["-c", "diff.bin.textconv=false", "log", "-Ga"],
            &[
                "-c",
                "diff.bin.textconv=false",
                "log",
                "--no-textconv",
                "-Ga",
            ],
        ],
    );
}

#[test]
fn suppress_blank_empty_and_symlinks() {
    let mut fx = rgit_fixture()
        .write("f", "\nx\n\n")
        .git(["add", "f"])
        .git(["commit", "-q", "-m", "one"])
        .write("f", "\ny\n\n")
        .write("file.bin", "x\n")
        .symlink("file.bin", "link.bin")
        .git(["add", "-N", "file.bin", "link.bin"])
        .write(".gitattributes", "*.bin diff=bin\n");
    compare_all(
        &mut fx,
        &[
            &["-c", "diff.suppressBlankEmpty=true", "diff", "--", "f"],
            &[
                "-c",
                "diff.suppressBlankEmpty=true",
                "diff",
                "--color",
                "--",
                "f",
            ],
            &["-c", "diff.suppressBlankEmpty=false", "diff", "--", "f"],
            &["-c", "diff.bin.binary=true", "diff", "file.bin", "link.bin"],
        ],
    );
}

#[test]
fn attr_source_selects_the_driver() {
    let lines: String = (1..=30).map(|i| format!("line {i}\n")).collect();
    let moved: String = (1..=30)
        .map(|i| format!("line {}\n", if i % 7 == 0 { 31 - i } else { i }))
        .collect();
    let mut fx = rgit_fixture()
        .write("file1", &lines)
        .write("file2", &moved)
        .write(".gitattributes", "file* diff=driverA\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .git(["branch", "branchA"])
        .git(["clone", "-q", "--bare", ".", "bare.git"]);
    compare_all(
        &mut fx,
        &[
            &[
                "-C",
                "bare.git",
                "--attr-source=branchA",
                "-c",
                "diff.driverA.algorithm=patience",
                "diff",
                "HEAD:file1",
                "HEAD:file2",
            ],
            &[
                "-C",
                "bare.git",
                "--attr-source=invalid-branch",
                "diff",
                "HEAD:file1",
                "HEAD:file2",
            ],
        ],
    );
}

#[test]
fn file_named_head_and_deprecated_aliases() {
    let mut fx = rgit_fixture().write("HEAD", "").git(["add", "HEAD"]).git([
        "commit",
        "-q",
        "-m",
        "head file",
    ]);
    compare_all(
        &mut fx,
        &[
            &["show", "-s", "--pretty=format:%s"],
            &["log", "--oneline"],
            &["-c", "alias.whatchanged=status", "whatchanged", "-h"],
            &["diff-tree", "--graph", "HEAD", "--"],
        ],
    );
}

#[test]
fn show_blob_with_textconv() {
    let mut fx = rgit_fixture()
        .write(".gitattributes", "f diff=up\n")
        .write("f", "hello\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "x"])
        .git(["config", "diff.up.textconv", "tr a-z A-Z <"]);
    compare_all(
        &mut fx,
        &[
            &["show", "HEAD:f"],
            &["show", "--textconv", "HEAD:f"],
            &["show", "--no-textconv", "HEAD:f"],
        ],
    );
}

/// `:(icase)` pathspecs find directories whose case differs in tree
/// diffs (t6131).
#[test]
fn icase_pathspec_in_tree_diff() {
    // git's t6131 needs the CASE_INSENSITIVE_FS prerequisite off: the three
    // paths are one file on NTFS.
    if cfg!(windows) {
        return;
    }
    // The paths differ only in case, which a case-insensitive file system
    // (macOS) cannot hold side by side: the blobs go into the index
    // directly, without work-tree files, and `core.ignorecase` is off so
    // that git keeps the case of every path as given.
    let mut fx = rgit_fixture();
    if fx.is_skipped() {
        return;
    }
    for p in ["foo/bar", "FOO/bar", "FOO/BAR"] {
        fx = fx.write("blob", p);
        let oid = String::from_utf8(fx.git_stdout(["hash-object", "-w", "blob"])).unwrap();
        let entry = format!("100644,{},{p}", oid.trim());
        fx = fx
            .git([
                "-c",
                "core.ignorecase=false",
                "update-index",
                "--add",
                "--cacheinfo",
                &entry,
            ])
            .git(["-c", "core.ignorecase=false", "commit", "-q", "-m", p]);
    }
    fx = fx.remove("blob");
    compare_all(
        &mut fx,
        &[
            &[
                "diff",
                "--name-only",
                "HEAD^",
                "HEAD",
                "--",
                ":(icase)foo/bar",
            ],
            &[
                "diff",
                "--name-only",
                "HEAD~2",
                "HEAD",
                "--",
                ":(icase)foo/bar",
            ],
            &[
                "diff-tree",
                "-r",
                "--name-only",
                "HEAD~2",
                "HEAD",
                "--",
                ":(icase)foo/BAR",
            ],
            &[
                "diff-tree",
                "--name-only",
                "HEAD~2",
                "HEAD",
                "--",
                ":(icase)foo/bar",
            ],
            &["log", "--format=%s", "--", ":(icase)fOO/bar"],
        ],
    );
}
