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

/// The id of the blob `x\n`.
const BLOB_X: &str = "587be6b4c3f93f93c489c0111bba5596147a26cb";

/// Git for Windows opens a path whose bytes are not UTF-8 under the name
/// it makes of them (`E9` is U+00E9, a continuation byte `80`..`9F` its two
/// hexadecimal digits, encoded surrogates stay lone surrogates, which the
/// system reports back as U+FFFD).
#[test]
fn names_that_are_not_utf8_are_mapped_as_git_for_windows_does() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("blob", "x\n")
        .git(["hash-object", "-w", "blob"])
        .remove("blob");
    if fx.is_skipped() {
        return;
    }
    let names: [&[u8]; 9] = [
        b"a\xe9b",
        b"a\xc3b",
        b"a\xe2\x82b",
        b"a\x80b",
        b"a\x9fb",
        b"a\xff\xfeb",
        b"a\xf0\x9f\x98b",
        b"a\xed\xa0\x80b",
        b"a\xc3\xa9b",
    ];
    let mut stdin = Vec::new();
    for name in names {
        stdin.extend_from_slice(format!("100644 {BLOB_X}\t").as_bytes());
        stdin.extend_from_slice(name);
        stdin.push(b'\n');
    }
    fx.compare(["update-index", "--index-info"])
        .checks([Check::ExitCode, Check::Stdout, Check::Stderr, Check::Index])
        .stdin(stdin)
        .run();
    fx.compare(["checkout-index", "-a", "-f"])
        .checks(OUTPUT_AND_TREE)
        .run();
    for args in [
        ["status", "--short"].as_slice(),
        ["ls-files", "-o"].as_slice(),
        ["ls-files", "-d"].as_slice(),
    ] {
        fx.compare(args.iter().copied())
            .checks(OUTPUT_AND_TREE)
            .run();
    }
}
