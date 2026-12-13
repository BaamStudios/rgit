// SPDX-License-Identifier: MIT
//! Differential tests of merges where one side deleted a file and added
//! several files of the same content: which of them takes over the other
//! side's change to the deleted file. git picks by the directories (the
//! source's, the ones the other side changed) in an order that comes from
//! the hash of directory names; the results must match it.

use rgit_difftest::{Check, Fixture};

fn body() -> String {
    (0..10).map(|i| format!("line {i}\n")).collect()
}

/// One case: `src` is deleted by `ours`, which adds `dests` (same
/// content); `theirs` changes `src` and adds `adds`.
fn case(src: &str, dests: &[&str], adds: &[&str]) {
    case_with(src, dests, adds, false);
}

/// [`case`]; with `inexact` the added files differ a little from the
/// deleted one (a rename found by similarity).
fn case_with(src: &str, dests: &[&str], adds: &[&str], inexact: bool) {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "base"]);
    if fx.is_skipped() {
        return;
    }
    fx = fx
        .write(src, body())
        .write("zzz_other", "x\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .git(["checkout", "-q", "-b", "ours"])
        .git(["rm", "-q", src]);
    for d in dests {
        let text = if inexact {
            body().replace("line 3", "line three")
        } else {
            body()
        };
        fx = fx.write(*d, text);
    }
    fx = fx
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "ours"])
        .tick()
        .git(["checkout", "-q", "-b", "theirs", "base"])
        .write(src, body().replace("line 5", "LINE 5"));
    for a in adds {
        fx = fx.write(*a, format!("added {a}\n"));
    }
    fx = fx
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "theirs"])
        .tick();
    for (x, y) in [("ours", "theirs"), ("theirs", "ours")] {
        fx.compare(["merge-tree", "--write-tree", "--messages", x, y])
            .checks(Check::OUTPUT)
            .run();
    }
}

#[test]
fn same_directory_and_parents_come_first() {
    case("a/f", &["a/g", "a/h"], &[]);
    case("a/f", &["f", "a/b/f"], &[]);
    case("a/b/f", &["a/g", "g", "a/b/g"], &[]);
    case("a/a/f", &["f", "a/b/f", "a/a/a/f"], &[]);
}

#[test]
fn other_directories_by_the_hash_of_the_first_new_directory() {
    case("x/f", &["a/f", "c/f", "z/f"], &[]);
    case("x/f", &["c/a/f", "c/c/f", "a/a/f", "a/c/f"], &[]);
    case(
        "f",
        &["b/a/f", "b/b/b/f", "b/b/f", "b/f", "a/b/f", "a/f"],
        &[],
    );
    case(
        "a/b/f",
        &["a/d/f", "a/c/d/f", "a/c/f", "x/y/f", "c/a/f", "c/f", "b/f"],
        &[],
    );
    case(
        "a/b/f",
        &["a/c/f", "a/a/f", "a/x/f", "A/f", "z/f", "x/f", "c/f", "b/f"],
        &[],
    );
}

#[test]
fn directories_the_other_side_changed_count_as_shared() {
    let dests = ["a/e/i", "d/d/c/l.c"];
    for adds in [
        &["a/m.h"][..],
        &["a/x/q"],
        &["a/e/q"],
        &["d/q"],
        &["e/q"],
        &["q"],
        &["a/m.h", "d/m.h"],
    ] {
        case("c/d/a/e/j", &dests, adds);
    }
    case("c/d/a/e/j", &["e/i", "d/d/c/l.c"], &["d/q"]);
    case("c/d/a/e/j", &["x/e/i", "d/d/c/l.c"], &["d/q"]);
}

#[test]
fn directories_with_hashes_in_one_bucket_the_later_name_first() {
    // aa, eu and hn hash to the same bucket.
    case("zz", &["aa/n", "eu/n"], &[]);
    case("zz", &["aa/n", "eu/n", "hn/n"], &[]);
    case("zz", &["ev/n", "kd/n"], &[]);
}

#[test]
fn changed_directories_children_before_their_parent() {
    let dests = ["b/k", "c/k", "d/c/k", "e/k", "b/b/k", "c/d/k", "e/e/k"];
    let adds = ["b/q", "c/q", "d/c/q", "e/q", "b/b/q", "c/d/q", "e/e/q"];
    case("a/f", &dests, &adds);
    case("a/f", &["b/k", "d/c/k"], &["b/a/r", "b/b/q", "d/c/q"]);
    case("a/f", &["b/k", "d/c/k"], &["b/a/r"]);
}

#[test]
fn similar_files_of_the_same_content_in_the_same_order() {
    let dests = ["a/n", "b/n", "c/n", "d/n", "e/n", "a/a/n", "b/a/n", "e/e/n"];
    case_with("zz", &dests, &[], true);
    case_with("a/f", &["b/k", "d/c/k"], &["b/a/r", "b/b/q", "d/c/q"], true);
    case_with("zz", &["aa/n", "eu/n", "hn/n"], &[], true);
}

/// [`case`] where `theirs` also deletes (`del`) or changes (`mod`) the
/// files `others`, which `base` and `ours` have.
fn case_others(src: &str, dests: &[&str], del: &[&str], modified: &[&str]) {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "base"]);
    if fx.is_skipped() {
        return;
    }
    fx = fx.write(src, body()).write("zzz_other", "x\n");
    for o in del.iter().chain(modified) {
        fx = fx.write(*o, "other\n");
    }
    fx = fx
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .git(["checkout", "-q", "-b", "ours"])
        .git(["rm", "-q", src]);
    for d in dests {
        fx = fx.write(*d, body());
    }
    fx = fx
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "ours"])
        .tick()
        .git(["checkout", "-q", "-b", "theirs", "base"])
        .write(src, body().replace("line 5", "LINE 5"));
    for d in del {
        fx = fx.remove(*d);
    }
    for m in modified {
        fx = fx.write(*m, "changed\n");
    }
    fx = fx
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "theirs"])
        .tick();
    for (x, y) in [("ours", "theirs"), ("theirs", "ours")] {
        fx.compare(["merge-tree", "--write-tree", "--messages", x, y])
            .checks(Check::OUTPUT)
            .run();
    }
}

#[test]
fn under_directories_the_other_side_deleted_from_by_path_first() {
    let dests = ["c/k", "c/d/k", "c/d/e/k", "c/x/k", "e/k", "e/e/k", "d/k"];
    case_others("zz", &dests, &["c/q"], &[]);
    case_others("zz", &dests, &["c/d/q"], &[]);
    case_others(
        "zz",
        &["c/j", "c/m.c", "c/a.h", "c/zz", "c/d/j"],
        &["c/q"],
        &[],
    );
    case_others("d/d/c/h", &["c/b/f.c", "c/b/e/h"], &["c/b/a/h"], &["z/q"]);
}

#[test]
fn directories_the_other_side_changed_files_in_come_first() {
    let dests = ["c/k", "c/d/k", "c/d/e/k", "c/x/k", "e/k", "e/e/k", "d/k"];
    case_others("zz", &dests, &[], &["c/q"]);
    case_others("zz", &dests, &["e/q"], &["c/d/q"]);
}
