// SPDX-License-Identifier: MIT
//! Differential tests of the picks of a sequence when something changes
//! the work tree between them (`rebase -x`, hooks): only the files a pick
//! moves are looked at, and local changes there must still be found.

use rgit_difftest::{Check, Fixture};

/// `main` has a, b, d; `topic` (checked out) changes b, then c, then b
/// and a again.
fn fixture() -> Fixture {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .tick()
        .write("a", "a\n")
        .write("b", "1\n2\n3\n4\n5\n6\n7\n8\n")
        .write("d", "d\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "A"])
        .git(["checkout", "-q", "-b", "topic"]);
    for (i, (file, text)) in [
        ("b", "1\n2\n3\nB\n5\n6\n7\n8\n"),
        ("c", "c\n"),
        ("b", "1\n2\n3\nB\n5\n6\n7\nB2\n"),
        ("a", "a2\n"),
    ]
    .into_iter()
    .enumerate()
    {
        fx = fx.tick().write(file, text).git(["add", file]).git([
            "commit",
            "-q",
            "-m",
            &format!("T{i}"),
        ]);
    }
    fx.git(["checkout", "-q", "main"])
        .tick()
        .write("d", "d2\n")
        .git(["commit", "-q", "-a", "-m", "D"])
        .git(["checkout", "-q", "topic"])
}

fn run(args: &[&str]) {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let checks: Vec<Check> = Check::ALL
        .into_iter()
        .filter(|c| *c != Check::Objects)
        .collect();
    fx.compare(args.iter().copied()).checks(checks).run();
}

#[test]
fn exec_touches_a_file_a_later_pick_changes() {
    run(&["rebase", "-x", "touch b", "main"]);
}

#[test]
fn exec_rewrites_a_file_with_the_same_content() {
    run(&[
        "rebase",
        "-x",
        "cp b b.tmp && cp b.tmp b && rm b.tmp",
        "main",
    ]);
}

#[test]
fn exec_changes_a_file_a_later_pick_changes() {
    run(&["rebase", "-x", "echo local >> b", "main"]);
}

#[test]
fn exec_changes_an_unrelated_file() {
    run(&["rebase", "-x", "echo local >> d", "main"]);
}

#[test]
fn exec_adds_an_untracked_file_a_later_pick_adds() {
    run(&["rebase", "-x", "echo mine > c", "main"]);
}

#[test]
fn cherry_pick_range_over_dirty_files() {
    let mut fx = fixture()
        .git(["checkout", "-q", "main"])
        .write("b", "local\n");
    if fx.is_skipped() {
        return;
    }
    fx.compare(["cherry-pick", "topic~3..topic"]).run();
}
