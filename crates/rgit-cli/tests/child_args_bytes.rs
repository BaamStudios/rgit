// SPDX-License-Identifier: MIT
//! Arguments that are not UTF-8 reach the child processes rgit starts
//! (an alias run as a child, hooks, `rebase`), and four small
//! fixes found while doing so (#767), against the reference git.
#![cfg(unix)]

use std::ffi::OsString;
use std::os::unix::ffi::OsStringExt;

use rgit_difftest::{Check, Fixture};

const CHECKS: [Check; 4] = [Check::ExitCode, Check::Stdout, Check::Stderr, Check::Refs];

fn args(list: &[&[u8]]) -> Vec<OsString> {
    list.iter()
        .map(|a| OsString::from_vec(a.to_vec()))
        .collect()
}

fn run_cases(fx: &mut Fixture, cases: &[&[&[u8]]]) {
    for case in cases {
        fx.compare(args(case)).checks(CHECKS).run();
    }
}

fn fixture() -> Option<Fixture> {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .git(["commit", "-q", "--allow-empty", "-m", "caf\u{e9}"])
        .git(args(&[
            b"commit",
            b"-q",
            b"--allow-empty",
            b"-m",
            b"na\xefve",
        ]))
        .git(["config", "alias.l", "log --format=%s"])
        .git([
            "config",
            "alias.sh",
            "!f() { printf '%s\\n' \"$@\" | od -An -c; }; f",
        ])
        .write_executable(
            ".git/hooks/test-hook",
            "#!/bin/sh\nprintf '%s\\n' \"$@\" | od -An -c\n",
        );
    (!fx.is_skipped()).then_some(fx)
}

#[test]
fn alias_children() {
    let Some(mut fx) = fixture() else { return };
    run_cases(
        &mut fx,
        &[
            &[b"l", b"--grep=na\xefve"],
            &[b"l", b"--grep=na\xefve", b"--", b"x\xe9"],
            &[b"sh", b"a\xe9", b"b"],
            &[
                b"hook",
                b"run",
                b"--allow-unknown-hook-name",
                b"test-hook",
                b"--",
                b"a\xe9",
                b"b\xff",
            ],
        ],
    );
}

#[test]
fn rebase_children() {
    let Some(fx) = fixture() else { return };
    let mut fx = fx.write("f", "x\n");
    run_cases(
        &mut fx,
        &[
            &[b"add", b"f"],
            &[b"stash", b"push", b"-m", b"wip"],
            &[b"stash", b"list"],
            &[b"rebase", b"--exec", b"true \xe9", b"--root"],
            &[b"rebase", b"--apply", b"-C0", b"--root"],
        ],
    );
}

/// `rebase --abort` after the apply back end stopped on an empty patch
/// puts the branch back on its original commit, also when the branch was
/// moved in between.
#[test]
fn apply_abort_resets_branch() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .git(["commit", "-q", "--allow-empty", "-m", "one"])
        .git(["checkout", "-q", "-b", "side"])
        .git(["commit", "-q", "--allow-empty", "-m", "two"])
        .git(["checkout", "-q", "main"])
        .write("g", "x\n")
        .git(["add", "g"])
        .git(["commit", "-q", "-m", "up"])
        .git(["checkout", "-q", "side"]);
    if fx.is_skipped() {
        return;
    }
    run_cases(
        &mut fx,
        &[
            &[b"rebase", b"--apply", b"main"],
            &[b"update-ref", b"refs/heads/side", b"main"],
            &[b"rebase", b"--abort"],
            &[b"rev-parse", b"side", b"HEAD"],
            &[b"status", b"-sb"],
        ],
    );
}

/// `FETCH_HEAD` names a remote path `b.git` as it is given, and a fetch
/// of an empty bare repository with an unborn `master` writes the branch
/// configuration.
#[test]
fn fetch_head_and_empty_clone() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main", "b.git"])
        .git(["-C", "b.git", "commit", "-q", "--allow-empty", "-m", "x"])
        .git(["init", "-q", "--bare", "-b", "master", "e.git"])
        .git(["init", "-q", "-b", "main", "a"]);
    if fx.is_skipped() {
        return;
    }
    for case in [
        &["fetch", "../b.git", "main"][..],
        &["fetch", "../b.git"],
        &["fetch", "../b.git/", "main"],
    ] {
        fx.compare(case.iter().copied())
            .in_dir("a")
            .repo("a")
            .checks([
                Check::ExitCode,
                Check::Stdout,
                Check::Stderr,
                Check::GitFiles,
            ])
            .git_file("FETCH_HEAD")
            .run();
    }
    fx.compare(["clone", "-q", "e.git", "c"])
        .repo("c")
        .checks([
            Check::ExitCode,
            Check::Stdout,
            Check::Stderr,
            Check::GitFiles,
        ])
        .git_file("config")
        .normalize_state(rgit_difftest::Normalizer::regex(r"url = .*", "url = X"))
        .run();
}

/// A dangling symbolic reference is announced as often as git does.
#[test]
fn dangling_symref_log() {
    let Some(mut fx) = fixture() else { return };
    run_cases(
        &mut fx,
        &[
            &[b"symbolic-ref", b"refs/heads/dang", b"refs/heads/nothere"],
            &[b"log", b"dang"],
            &[b"log", b"dang", b"--"],
            &[b"rev-list", b"dang"],
            &[b"log", b"--branches"],
        ],
    );
}
