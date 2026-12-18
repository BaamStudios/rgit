// SPDX-License-Identifier: MIT
//! Differential tests of the parallel fetch of several remotes (`--all`,
//! `--multiple`, groups with `-j <n>` or `fetch.parallel`, #599): the output
//! order (children that end early wait for the first one), the exit code
//! when a child fails, and the content and order of `FETCH_HEAD`.
#![cfg(unix)]

use rgit_difftest::{Check, Fixture};

mod common;
use common::servers::server_path;

const CHECKS: [Check; 6] = [
    Check::ExitCode,
    Check::Stdout,
    Check::Stderr,
    Check::Refs,
    Check::Reflogs,
    Check::GitFiles,
];

fn commit(fx: Fixture, dir: &str, msg: &str) -> Fixture {
    fx.git(["-C", dir, "commit", "-q", "--allow-empty", "-m", msg])
        .tick()
}

/// `c` with the remotes `origin` (slowest), `two`, `three` (fast) and
/// `bad`; the upload-pack of each waits as long as its remote is slow.
fn fixture() -> Fixture {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main", "one"]);
    let fx = commit(fx, "one", "one").git(["clone", "-q", "one", "two"]);
    let fx = commit(fx, "two", "two").git(["clone", "-q", "two", "three"]);
    let fx = commit(fx, "three", "three")
        .git(["clone", "-q", "one", "c"])
        .write(
            "slow.sh",
            "#!/bin/sh\nd=$1; shift\nsleep \"$d\"\nexec git upload-pack \"$@\"\n",
        )
        .git(["-C", "c", "remote", "add", "two", "../two"])
        .git(["-C", "c", "remote", "add", "three", "../three"])
        .git(["-C", "c", "remote", "add", "bad", "../nonexistent"])
        .git([
            "-C",
            "c",
            "config",
            "remote.origin.uploadpack",
            "sh ../slow.sh 1",
        ])
        .git([
            "-C",
            "c",
            "config",
            "remote.two.uploadpack",
            "sh ../slow.sh 0.2",
        ])
        .git([
            "-C",
            "c",
            "config",
            "remote.three.uploadpack",
            "sh ../slow.sh 0.5",
        ])
        .git(["-C", "c", "config", "remotes.grp", "origin two three"])
        .git([
            "-C",
            "c",
            "config",
            "remotes.grpbad",
            "origin bad two three",
        ]);
    commit(fx, "one", "four")
}

#[test]
fn parallel_fetch_same_as_git() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let cases: &[&[&str]] = &[
        &["fetch", "-j", "1", "grp"],
        &["fetch", "-j", "2", "grp"],
        &["fetch", "-j", "4", "grp"],
        &["fetch", "-j", "2", "--all"],
        &["fetch", "-j", "4", "-v", "--all"],
        &["fetch", "-j", "3", "grpbad"],
        &["fetch", "-j", "2", "grpbad"],
        &["fetch", "-j", "1", "grpbad"],
        &[
            "fetch",
            "-j",
            "3",
            "--multiple",
            "bad",
            "origin",
            "three",
            "two",
        ],
        &["fetch", "-j", "2", "--no-write-fetch-head", "grp"],
        &["fetch", "-j", "2", "--porcelain", "--all"],
        &["fetch", "-j", "2", "-q", "grpbad"],
        &["-c", "fetch.parallel=3", "fetch", "--all"],
        &["-c", "fetch.parallel=0", "fetch", "grp"],
        &["fetch", "-j", "4", "origin"],
    ];
    for argv in cases {
        let path = server_path(&fx);
        fx.compare(*argv)
            .in_dir("c")
            .repo("c")
            .env("PATH", path)
            .checks(CHECKS)
            .git_file("FETCH_HEAD")
            .run();
    }
}
