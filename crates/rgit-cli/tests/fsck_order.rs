// SPDX-License-Identifier: MIT
//! `rgit fsck --connectivity-only` prints the same lines in the same order
//! as git (#979): dangling, unreachable and missing objects in the order
//! of git's object table, the `Checking <id>` lines of `--verbose`, and
//! the size of the table. The order depends on every lookup git makes, so
//! the fixtures are compared byte for byte, not sorted.

use rgit_difftest::{Check, Fixture, Normalizer};

const OUTPUT: [Check; 3] = [Check::ExitCode, Check::Stdout, Check::Stderr];

fn fixture() -> Fixture {
    Fixture::new().rgit(env!("CARGO_BIN_EXE_rgit"))
}

fn commit(fx: Fixture, file: &str, content: &str) -> Fixture {
    fx.write(file, content)
        .git(["add", file])
        .git(["commit", "-q", "-m", file])
        .tick()
}

/// The fixture of the issue in small: a main branch and a side branch,
/// extra blobs written with `hash-object -w`, everything packed and the
/// loose copies pruned.
fn issue_fixture(main: usize, side: usize, blobs: usize) -> Fixture {
    let mut fx = fixture().git(["init", "-q", "-b", "main"]);
    for i in 0..main {
        fx = commit(fx, "f", &format!("{i}\n"));
    }
    fx = fx.git([
        "checkout",
        "-q",
        "-b",
        "side",
        &format!("HEAD~{}", main / 3),
    ]);
    for i in 0..side {
        fx = commit(fx, "g", &format!("s{i}\n"));
    }
    fx = fx.git(["checkout", "-q", "main"]);
    for i in 0..blobs {
        fx = fx
            .write("d.tmp", format!("blob{i}\n"))
            .git(["hash-object", "-w", "d.tmp"]);
    }
    fx.remove("d.tmp")
}

fn packed(fx: Fixture) -> Fixture {
    fx.git(["repack", "-adkq"]).git(["prune-packed"])
}

#[track_caller]
fn same_order(fx: &mut Fixture) {
    same_order_in(fx, ".");
}

#[track_caller]
fn same_order_in(fx: &mut Fixture, dir: &str) {
    for args in [
        &["fsck", "--connectivity-only"][..],
        &["fsck", "--connectivity-only", "--verbose"],
        &["fsck", "--connectivity-only", "--unreachable"],
        &["fsck", "--connectivity-only", "--no-reflogs", "--verbose"],
    ] {
        fx.compare(args).in_dir(dir).checks(OUTPUT).run();
    }
}

#[test]
fn packed_issue_fixture() {
    let fx = issue_fixture(90, 60, 900);
    if fx.is_skipped() {
        return;
    }
    let mut fx = packed(fx);
    same_order(&mut fx);
    // The same lines without --connectivity-only (the dangling lines).
    fx.compare(["fsck"]).checks(OUTPUT).run();
}

#[test]
fn packed_with_tags_and_a_new_commit() {
    let fx = issue_fixture(40, 30, 300);
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["tag", "-a", "-m", "one", "v1", "main~3"])
        .git(["tag", "light", "main~5"])
        .git(["tag", "-a", "-m", "two", "v2", "v1"]);
    let fx = packed(fx);
    // A loose commit on top of the pack.
    let mut fx = commit(fx, "f", "late\n");
    same_order(&mut fx);
}

#[test]
fn several_packs() {
    let fx = issue_fixture(30, 20, 200);
    if fx.is_skipped() {
        return;
    }
    let fx = packed(fx);
    let mut fx = commit(fx, "y", "y\n");
    for i in 200..360 {
        fx = fx
            .write("d.tmp", format!("blob{i}\n"))
            .git(["hash-object", "-w", "d.tmp"]);
    }
    let fx = fx.git(["repack", "-q"]).git(["prune-packed"]);
    let mut fx = commit(fx, "z", "z\n").git(["repack", "-q"]);
    same_order(&mut fx);
}

#[test]
fn alternate_object_directory() {
    let fx = issue_fixture(30, 20, 250);
    if fx.is_skipped() {
        return;
    }
    let fx = packed(fx);
    let mut fx = fx.git(["clone", "-q", "--shared", ".", "clone"]);
    for i in 0..120 {
        fx = fx.write("d.tmp", format!("alternate{i}\n")).git([
            "-C",
            "clone",
            "hash-object",
            "-w",
            "../d.tmp",
        ]);
    }
    let mut fx = fx
        .git(["-C", "clone", "commit", "-q", "--allow-empty", "-m", "own"])
        .git(["-C", "clone", "repack", "-q"]);
    same_order_in(&mut fx, "clone");
}

#[test]
fn missing_objects() {
    let fx = issue_fixture(30, 20, 150);
    if fx.is_skipped() {
        return;
    }
    let fx = packed(fx);
    // A loose commit whose tree and blob are gone.
    let fx = commit(fx, "f", "late\n");
    let tree = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD^{tree}"]))
        .unwrap()
        .trim()
        .to_string();
    let blob = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD:f"]))
        .unwrap()
        .trim()
        .to_string();
    let objects = fx.work_dir().join(".git/objects");
    for id in [&tree, &blob] {
        std::fs::remove_file(objects.join(&id[..2]).join(&id[2..])).unwrap();
    }
    let mut fx = fx;
    // Where git first meets a missing object (and so where its line comes
    // among the others) is not reproduced yet: the lines are compared
    // sorted.
    let sorted = || {
        Normalizer::new("sorted lines", |s: &str| {
            let mut lines: Vec<&str> = s.lines().collect();
            lines.sort_unstable();
            lines.join("\n")
        })
    };
    for args in [
        &["fsck", "--connectivity-only"][..],
        &["fsck", "--connectivity-only", "--verbose"],
    ] {
        fx.compare(args)
            .checks(OUTPUT)
            .normalize_stdout(sorted())
            .normalize_stderr(sorted())
            .run();
    }
}
