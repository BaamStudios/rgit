// SPDX-License-Identifier: MIT
//! Differential tests of merges where one side changed many directories the
//! other did not touch: the rename detection reads only the directories
//! both sides changed unless a rename could matter (a file the other side
//! changed was moved, files were added to a directory that moved away).
//! The results must be those of the full detection, as in git.

use rgit_difftest::{Check, Fixture};

fn lines(tag: &str) -> String {
    (1..=12).map(|i| format!("{tag} {i}\n")).collect()
}

/// `main` renames and removes things in many directories; the branches
/// `*` each change little, in one way the rename detection must notice
/// or can ignore.
fn fixture() -> Fixture {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "base"]);
    for d in ["a", "b", "c", "d", "e", "f"] {
        for n in ["x", "y", "z"] {
            fx = fx.write(format!("{d}/sub/{n}"), lines(&format!("{d}{n}")));
            fx = fx.write(format!("{d}/{n}"), lines(&format!("top{d}{n}")));
        }
    }
    fx = fx
        .write("lone", lines("lone"))
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .tick();
    // main: renames in a (a file), b (the directory), c (removed), more
    // files added in d, a file deleted in e.
    fx = fx
        .git(["checkout", "-q", "-b", "main"])
        .git(["mv", "a/x", "a/sub/moved"])
        .git(["mv", "b", "b2"])
        .git(["rm", "-q", "-r", "c"])
        .write("d/new", lines("new"))
        .write("d/deep/er/new", lines("deeper"))
        .git(["rm", "-q", "e/y"])
        .git(["mv", "lone", "f/lone"])
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "main"])
        .tick();
    // Branches off base.
    let branch = |fx: Fixture, name: &str, f: &dyn Fn(Fixture) -> Fixture| -> Fixture {
        let fx = fx.git(["checkout", "-q", "-b", name, "base"]);
        f(fx)
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", name])
            .tick()
    };
    // Nothing a rename needs.
    fx = branch(fx, "unrelated", &|fx| fx.write("d/y", lines("changed")));
    // A file main moved is changed.
    fx = branch(fx, "edit-moved", &|fx| {
        fx.write("a/x", lines("topax").replace("topax 3", "edit"))
    });
    fx = branch(fx, "edit-lone", &|fx| {
        fx.write("lone", lines("lone").replace("lone 2", "e"))
    });
    // A file in a directory main renamed is changed, or one is added to it.
    fx = branch(fx, "edit-in-renamed", &|fx| {
        fx.write("b/sub/y", lines("bsy").replace("bsy 1", "edit"))
    });
    fx = branch(fx, "add-to-renamed", &|fx| {
        fx.write("b/added", lines("added"))
    });
    fx = branch(fx, "add-deep-to-renamed", &|fx| {
        fx.write("b/sub/more/added", lines("added"))
    });
    // Files added to a directory main removed.
    fx = branch(fx, "add-to-removed", &|fx| {
        fx.write("c/added", lines("added"))
    });
    fx = branch(fx, "add-deep-to-removed", &|fx| {
        fx.write("c/sub/added", lines("added"))
    });
    fx = branch(fx, "edit-in-removed", &|fx| {
        fx.write("c/sub/x", lines("csx").replace("csx 4", "edit"))
    });
    // main deleted e/y: changing it is a modify/delete.
    fx = branch(fx, "edit-deleted", &|fx| {
        fx.write("e/y", lines("tope").replace("tope", "tops"))
    });
    // Changes both sides made to the same directory.
    fx = branch(fx, "same-dir", &|fx| {
        fx.write("d/other", lines("other"))
            .write("d/sub/x", lines("changed"))
    });
    // A file replaced by a directory and a symbolic link.
    fx = branch(fx, "typechange", &|fx| {
        fx.remove("f/x").symlink("target", "f/x")
    });
    // The branches rename too: both sides move the same file.
    fx = branch(fx, "rename-same", &|fx| {
        fx.git(["mv", "a/x", "a/sub/moved"])
    });
    fx = branch(fx, "rename-other", &|fx| fx.git(["mv", "a/x", "d/x2"]));
    fx.git(["checkout", "-q", "main"])
}

const BRANCHES: &[&str] = &[
    "unrelated",
    "edit-moved",
    "edit-lone",
    "edit-in-renamed",
    "add-to-renamed",
    "add-deep-to-renamed",
    "add-to-removed",
    "add-deep-to-removed",
    "edit-in-removed",
    "edit-deleted",
    "same-dir",
    "typechange",
    "rename-same",
    "rename-other",
];

#[test]
fn merge_tree_prunes_unrelated_directories() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for b in BRANCHES {
        for (x, y) in [("main", *b), (*b, "main")] {
            fx.compare(["merge-tree", "--write-tree", "--messages", x, y])
                .checks(Check::OUTPUT)
                .run();
        }
        fx.compare([
            "-c",
            "merge.directoryRenames=conflict",
            "merge-tree",
            "--write-tree",
            "main",
            b,
        ])
        .checks(Check::OUTPUT)
        .run();
    }
}

#[test]
fn cherry_pick_prunes_unrelated_directories() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let checks: Vec<Check> = Check::ALL
        .into_iter()
        .filter(|c| *c != Check::Objects)
        .collect();
    for b in BRANCHES {
        // Each pick starts from main (the work directory is cleaned up
        // after a conflict).
        fx = fx
            .git(["cherry-pick", "--quit"])
            .git(["checkout", "-q", "-f", "-B", "work", "main"])
            .git(["clean", "-q", "-f", "-d"]);
        fx.compare(["cherry-pick", b]).checks(checks.clone()).run();
    }
}
