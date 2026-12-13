// SPDX-License-Identifier: MIT
//! Differential tests of merges where a renamed file meets a file the
//! other side has of its own at the new path (rename/rename and
//! rename/delete targets, files of another type), and of the order in
//! which identical files are paired: the files of directories only one
//! side changed come after those of the directories both changed.

use rgit_difftest::{Check, Fixture};

fn body(tag: &str) -> String {
    (0..10).map(|i| format!("{tag} line {i}\n")).collect()
}

/// A file of a tree: `Some(tag)` a regular file of that content, a tag
/// starting with `->` a symbolic link.
type Tree<'a> = &'a [(&'a str, &'a str)];

fn put(fx: Fixture, name: &str, tag: &str) -> Fixture {
    match tag.strip_prefix("->") {
        Some(target) => fx.symlink(target, name),
        None => fx.write(name, body(tag)),
    }
}

/// `merge-tree` of `ours` and `theirs`, both ways, against a base.
fn merge(base: Tree, ours: Tree, theirs: Tree) {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "base"]);
    if fx.is_skipped() {
        return;
    }
    for (name, tag) in base {
        fx = put(fx, name, tag);
    }
    fx = fx
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "base"])
        .tick();
    for (branch, tree) in [("ours", ours), ("theirs", theirs)] {
        fx = fx.git(["checkout", "-q", "-b", branch, "base"]);
        for (name, _) in base {
            fx = fx.remove_if_present(name);
        }
        for (name, tag) in tree {
            fx = put(fx, name, tag);
        }
        fx = fx
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", branch])
            .tick();
    }
    for (x, y) in [("ours", "theirs"), ("theirs", "ours")] {
        fx.compare(["merge-tree", "--write-tree", "--messages", x, y])
            .checks(Check::OUTPUT)
            .run();
    }
}

/// Both sides rename the file, and one side has its own file at the other
/// side's target: the file stays in the index there.
#[test]
fn rename_rename_where_a_side_has_its_own_file_at_a_target() {
    merge(
        &[("e/d/l.h", "x"), ("d/hx", "h")],
        &[("d/i.c", "x"), ("e/c/f.c", "x")],
        &[("e/c/f.c", "x")],
    );
}

/// Renamed on one side, deleted on the other, which has its own file at
/// the new path.
#[test]
fn rename_delete_where_the_deleting_side_has_its_own_file_at_the_target() {
    merge(
        &[("e/i.h", "i"), ("d/lx", "l")],
        &[("d/b/k.c", "other")],
        &[("d/b/k.c", "i"), ("d/lx", "l2")],
    );
}

/// The renamed link meets a regular file of the other side that turned
/// the source into a regular file: distinct types at the new path.
#[test]
fn a_renamed_link_meets_a_regular_file_of_the_other_side() {
    merge(
        &[("a/a/b/g", "->target")],
        &[("c/b/a/h", "->target")],
        &[("a/a/b/g", "regular"), ("c/b/a/h", "other")],
    );
    merge(
        &[("e/m.c", "->target")],
        &[("e/m.c", "regular"), ("d/m.c", "other")],
        &[("d/m.c", "->target")],
    );
}

/// A directory only one side changed (here one new on theirs) comes after
/// the files of the directories both sides changed and after the top
/// level files: of two destinations of the same content `k` is paired
/// first, not `a/b/m`.
#[test]
fn identical_destinations_in_directories_one_side_changed_come_last() {
    merge(
        &[("c/d/a/b/m", "x"), ("a/c/c/d/g", "g"), ("a/l.h", "l")],
        &[
            ("d/e/b/m", "x"),
            ("a/c/c/d/g", "g"),
            ("a/l.h", "l"),
            ("a/a/e/f.c", "f"),
        ],
        &[
            ("a/b/m", "x"),
            ("k", "x"),
            ("a/c/c/d/g", "g"),
            ("a/l.h", "l"),
        ],
    );
}

/// Files a directory rename moves into a directory the other side filled
/// itself: git keeps only the moved files there, unless the file goes
/// back to a path the renaming side has too.
#[test]
fn directories_the_moved_files_land_in() {
    merge(
        &[("e/j.h", "j")],
        &[
            ("c/e/d/k.h", "k"),
            ("e/e/f.c", "f"),
            ("e/i", "i"),
            ("e/j.h", "j"),
        ],
        &[("c/j.h", "j")],
    );
    merge(
        &[("c/e/f.c", "f"), ("e/j.h", "j")],
        &[("c/e/d/k.h", "k"), ("e/e/f.c", "f"), ("e/i", "i")],
        &[("c/e/f.c", "f"), ("c/j.h", "j")],
    );
}

/// Many paths in the directories only one side changed: the collection is
/// redone with the renames found so far, and a rename of a file nobody
/// needs is not found the second time (git behaves so).
#[test]
fn the_collection_is_redone_when_the_deferred_directories_add_many_paths() {
    merge(
        &[
            ("a/c/e/a/g.c", "g"),
            ("c/a/k.c", "k"),
            ("e/a/b/b/l.c", "l"),
            ("e/c/d/d/m.c", "m"),
        ],
        &[("a/c/e/a/g.c", "g"), ("c/b/a/m.h", "k")],
        &[("c/a/g.c", "g"), ("e/a/b/b/l.c", "l"), ("e/c/d/d/m.c", "m")],
    );
}
