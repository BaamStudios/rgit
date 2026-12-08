// SPDX-License-Identifier: MIT
//! Differential tests of the work tree without `core.fileMode` and
//! `core.symlinks` (what `git init` records on Windows) against the
//! reference git: the executable bit comes from the index, symbolic links
//! are plain files holding the target (#683).

use rgit_difftest::{Check, Fixture};

const STATE: [Check; 6] = [
    Check::ExitCode,
    Check::Stdout,
    Check::Stderr,
    Check::Refs,
    Check::Index,
    Check::Objects,
];

fn fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .git(["config", "core.filemode", "false"])
        .git(["config", "core.symlinks", "false"])
        .write("a", "a\n")
        .write("b", "b\n")
        .git(["add", "a", "b"])
        .git(["commit", "-q", "-m", "init"])
        .tick()
}

#[test]
fn chmod_is_taken_from_the_index() {
    for args in [
        &["update-index", "--chmod=+x", "a"][..],
        &["add", "--chmod=+x", "a"],
        &["add", "--chmod=-x", "b"],
        &["update-index", "--chmod=bogus", "a"],
    ] {
        let mut fx = fixture();
        fx.compare(args).checks(STATE).run();
    }
}

#[test]
fn no_mode_changes_in_diffs_and_status() {
    let mut fx = fixture()
        .git(["update-index", "--chmod=+x", "a"])
        .git(["commit", "-q", "-m", "x"])
        .tick()
        .write("a", "a2\n");
    for args in [
        &["status", "--short"][..],
        &["diff", "--summary"],
        &["diff", "--stat"],
        &["diff-files", "--raw"],
        &["add", "-A"],
    ] {
        fx.compare(args).checks(STATE).run();
    }
}

/// A partial commit takes the executable bit of the path from HEAD, not
/// from the index.
#[test]
fn commit_of_a_path_keeps_the_mode_of_head() {
    let mut fx = fixture()
        .git(["update-index", "--chmod=+x", "a"])
        .write("a", "a2\n");
    fx.compare(["commit", "-q", "-m", "two", "a"])
        .checks(STATE)
        .run();
    fx.compare(["ls-files", "-s"]).checks(STATE).run();
}

#[test]
fn links_are_plain_files() {
    let fx = fixture().write("t", "target");
    let blob = String::from_utf8(fx.git_stdout(["hash-object", "-w", "t"])).unwrap();
    let blob = blob.trim().to_string();
    let mut fx = fx.git([
        "update-index",
        "--add",
        "--cacheinfo",
        &format!("120000,{blob},ln"),
    ]);
    fx.compare(["checkout-index", "-f", "ln"])
        .checks([
            Check::ExitCode,
            Check::Stderr,
            Check::Index,
            Check::Worktree,
        ])
        .run();
    for args in [
        &["status", "--short"][..],
        &["diff"],
        &["diff", "--cached"],
        &["add", "ln"],
        &["ls-files", "-s"],
    ] {
        fx.compare(args).checks(STATE).run();
    }
    // An edited stand-in is a changed link.
    let mut fx = fx.write("ln", "other");
    for args in [&["status", "--short"][..], &["diff"], &["add", "ln"]] {
        fx.compare(args).checks(STATE).run();
    }
}
