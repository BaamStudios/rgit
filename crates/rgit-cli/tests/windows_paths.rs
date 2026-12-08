// SPDX-License-Identifier: MIT
//! Differential tests of path forms Windows has (#681): drive letters,
//! network paths, `\\?\` prefixes, backslash separators in clone sources.
//! The expected text is what Git for Windows prints; the file only exists
//! on Windows.
#![cfg(windows)]

use rgit_difftest::{Check, Fixture};

const OUTPUT_AND_TREE: [Check; 4] = [
    Check::ExitCode,
    Check::Stdout,
    Check::Stderr,
    Check::Worktree,
];

fn fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("a", "a\n")
        .write("sub/f", "f\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
}

#[test]
fn clone_of_a_missing_drive_path_is_a_transport_error() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for source in [
        r"C:\rgit-681-no-such-dir\x",
        "C:/rgit-681-no-such-dir/x",
        "C:rgit-681-no-such-dir",
        "Z:",
        "no-such-dir",
        r".\no-such-dir",
    ] {
        fx.compare(["clone", "-q", source, "dest"])
            .checks(OUTPUT_AND_TREE)
            .run();
    }
}

#[test]
fn clone_names_the_directory_after_the_last_backslash_component() {
    let mut fx = fixture().git(["init", "-q", "src/repo"]).git([
        "-C",
        "src/repo",
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "x",
    ]);
    if fx.is_skipped() {
        return;
    }
    for source in [r"src\repo", r"src\repo\.git", r".\src\repo\"] {
        fx.compare(["clone", "-q", source])
            .checks(OUTPUT_AND_TREE)
            .run();
        fx = fx.remove_if_present("repo");
    }
}

#[test]
fn git_path_appends_what_it_is_given() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for path in [
        r"C:\x",
        "C:/x",
        r"C:x",
        r"\x",
        r"info\exclude",
        "info/exclude",
    ] {
        fx.compare(["rev-parse", "--git-path", path])
            .checks(Check::OUTPUT)
            .run();
    }
}

#[test]
fn network_and_device_pathspecs_are_outside_the_repository() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for path in [
        r"\\localhost\C$",
        r"\\localhost\C$\x",
        r"\\localhost\C$\x\y",
        r"\\?\C:",
        r"\\?\C:\x",
        r"\\?\UNC\localhost\C$\x",
        r"\\.\C:\x",
        r"\\?\",
        "D:x",
    ] {
        fx.compare(["ls-files", "-s", "--", path])
            .checks(Check::OUTPUT)
            .run();
    }
}

#[test]
fn the_git_directory_is_never_added_in_any_case() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for path in [".GIT/config", r".Git\config", ".git/config", ".GIT"] {
        fx.compare(["add", "-n", path])
            .checks([Check::ExitCode, Check::Stdout, Check::Stderr, Check::Index])
            .run();
    }
}
