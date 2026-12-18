// SPDX-License-Identifier: MIT
//! Differential tests of path-limited `rev-list` and `log` against the
//! reference git: the example history of the "History Simplification"
//! section of Documentation/rev-list-options.adoc in every mode,
//! `--follow`, and telling paths from revisions.

use rgit_difftest::{Check, Fixture};

fn merge(fx: Fixture, branch: &str) -> Fixture {
    fx.git([
        "merge",
        "-q",
        "--no-ff",
        "--no-commit",
        "-s",
        "ours",
        "--allow-unrelated-histories",
        branch,
    ])
}

fn commit(fx: Fixture, msg: &str) -> Fixture {
    fx.git(["add", "-A"])
        .git(["commit", "-q", "--allow-empty", "-m", msg])
        .git(["tag", msg])
        .tick()
}

/// ```text
///   .-A---M---N---O---P---Q
///  /     /   /   /   /   /
/// I     B   C   D   E   Y
///  \   /   /   /   /   /
///   `-------------'   X
/// ```
/// `foo` is the path of interest.
fn example() -> Fixture {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .write("foo", "asdf\n")
        .write("quux", "quux\n");
    fx = commit(fx, "I");
    for (branch, file, content) in [
        ("b", "foo", "foo\n"),
        ("c", "other", "c\n"),
        ("d", "foo", "baz\n"),
        ("e", "quux", "xyzzy\n"),
    ] {
        fx = fx
            .git(["checkout", "-q", "-b", branch, "I"])
            .write(file, content);
        fx = commit(fx, &branch.to_uppercase());
    }
    fx = fx
        .git(["checkout", "-q", "--orphan", "x"])
        .git(["rm", "-rfq", "."])
        .write("side", "side\n");
    fx = commit(fx, "X");
    fx = fx.write("side", "side 2\n");
    fx = commit(fx, "Y");
    fx = fx.git(["checkout", "-q", "main"]).write("foo", "foo\n");
    fx = commit(fx, "A");
    fx = merge(fx, "B");
    fx = commit(fx, "M");
    fx = merge(fx, "C").write("foo", "foobar\n");
    fx = commit(fx, "N");
    let fx = merge(fx, "D");
    let fx = fx.write("foo", "foobarbaz\n");
    let fx = commit(fx, "O");
    let fx = merge(fx, "E").write("quux", "xyzzy\n");
    let fx = commit(fx, "P");
    let fx = merge(fx, "Y").write("side", "side 2\n");
    commit(fx, "Q")
}

fn same(fx: &mut Fixture, args: &[&str]) {
    fx.compare(args).checks(Check::OUTPUT).run();
}

#[test]
fn documentation_example_in_every_mode() {
    let mut fx = example();
    let modes: &[&[&str]] = &[
        &[],
        &["--full-history"],
        &["--full-history", "--parents"],
        &["--simplify-merges"],
        &["--dense"],
        &["--sparse"],
        &["--full-history", "--sparse"],
        &["--show-pulls"],
        &["--simplify-merges", "--show-pulls"],
        &["--first-parent"],
        &["--remove-empty"],
        &["--ancestry-path", "B..Q"],
        &["--ancestry-path", "--simplify-merges", "B..Q"],
        &["--topo-order", "--parents"],
        &["--date-order", "--full-history", "--parents"],
        &["--children", "--full-history"],
        &["--boundary", "A..Q"],
        &["--reverse", "--parents"],
        &["-n", "2", "--parents"],
        &["--simplify-by-decoration"],
        &["--bisect-all", "I..Q"],
    ];
    for mode in modes {
        let mut args = vec!["log", "--format=%s %p"];
        args.extend_from_slice(mode);
        if !mode.iter().any(|a| a.contains("..")) {
            args.push("Q");
        }
        if mode.contains(&"--bisect-all") {
            args[0] = "rev-list";
            args.remove(1);
        }
        args.extend(["--", "foo"]);
        same(&mut fx, &args);
    }
    same(
        &mut fx,
        &["rev-list", "--parents", "Q", "--", "foo", "side"],
    );
    same(&mut fx, &["rev-list", "--parents", "--all", "--", "nope"]);
    same(&mut fx, &["log", "-p", "--format=%s", "Q", "--", "foo"]);
    same(
        &mut fx,
        &[
            "log",
            "--stat",
            "--full-diff",
            "--format=%s",
            "Q",
            "--",
            "foo",
        ],
    );
    same(&mut fx, &["rev-list", "--objects", "Q", "--", "foo"]);
    same(&mut fx, &["rev-list", "--no-walk", "A", "C", "--", "foo"]);
    same(
        &mut fx,
        &["log", "--format=%s", "--simplify-by-decoration", "--all"],
    );
}

#[test]
fn paths_without_dashdash() {
    let mut fx = example();
    for args in [
        &["log", "--format=%s", "foo"][..],
        &["log", "--format=%s", "Q", "foo", "quux"],
        &["log", "--format=%s", "foo", "Q"],
        &["log", "--format=%s", "*oo"],
        &["log", "--format=%s", ":/foo"],
        &["log", "--format=%s", "nope"],
        &["log", "--format=%s", "nope", "--", "foo"],
        &["rev-list", "foo"],
        &["rev-list", "HEAD", "foo"],
        &["log", "--format=%s", "-n1", "foo"],
    ] {
        fx.compare(args).run();
    }
    // A tag named like a file is ambiguous without `--`.
    let mut fx = fx.git(["tag", "foo", "A"]);
    fx.compare(["log", "--format=%s", "foo"]).run();
    fx.compare(["log", "--format=%s", "foo", "--"]).run();
}

#[test]
fn follow_renames_and_copies() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .write("f", "l1\nl2\nl3\nl4\nl5\n");
    fx = commit(fx, "base");
    fx = fx
        .git(["checkout", "-q", "-b", "side"])
        .write("f", "l1\nl2\nl3 side\nl4\nl5\n");
    fx = commit(fx, "S");
    fx = fx.git(["checkout", "-q", "main"]).write("g", "g\n");
    fx = commit(fx, "G");
    fx = fx
        .git(["merge", "-q", "-s", "ours", "-m", "M", "side"])
        .tick();
    fx = fx.git(["mv", "f", "h"]);
    fx = commit(fx, "R");
    fx = fx.write("h", "l1\nl2\nl3\nl4\nl5 changed\n");
    fx = commit(fx, "C");
    fx = fx.write("k", "l1\nl2\nl3\nl4\nl5 changed\n");
    fx = commit(fx, "K");
    for args in [
        &["log", "--format=%s", "--follow", "h"][..],
        &["log", "--format=%s", "--follow", "--", "k"],
        &["log", "--format=%s", "--follow", "--first-parent", "h"],
        &["log", "--format=%s", "--follow", "--reverse", "h"],
        &["log", "--format=%s", "--follow", "-n", "2", "h"],
        &["log", "--format=%s", "--follow", "--no-follow", "h"],
        &["log", "--format=%s", "--follow", "*"],
        &["log", "--format=%s", "--follow"],
        &["log", "--format=%s", "--follow", "h", "k"],
        &["-c", "log.follow=true", "log", "--format=%s", "h"],
        &["-c", "log.follow=true", "log", "--format=%s", "h", "k"],
        // The diffs show the followed file with its source.
        &["log", "--format=%s", "--follow", "--name-status", "h"],
        &["log", "--format=%s", "--follow", "--name-status", "k"],
        &["log", "--format=%s", "--follow", "--stat", "-p", "k"],
        &[
            "log",
            "--format=%s",
            "--follow",
            "--raw",
            "--no-renames",
            "h",
        ],
        &["log", "--format=%s", "--follow", "--full-diff", "h"],
    ] {
        fx.compare(args).run();
    }
}

#[test]
fn log_merge_shows_commits_touching_conflicts() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .write("a", "0\n")
        .write("b", "0\n")
        .write("c", "0\n");
    fx = commit(fx, "base");
    fx = fx.git(["checkout", "-q", "-b", "side"]).write("a", "s\n");
    fx = commit(fx, "s1");
    fx = fx.write("b", "s\n");
    fx = commit(fx, "s2");
    fx = fx.write("c", "s\n");
    fx = commit(fx, "s3");
    fx = fx.git(["checkout", "-q", "main"]).write("a", "m\n");
    fx = commit(fx, "m1");
    fx = fx.write("c", "m\n");
    fx = commit(fx, "m2");
    fx = fx.write("d", "m\n");
    fx = commit(fx, "m3");
    let merge_args = [
        &["log", "--merge", "--format=%s"][..],
        &[
            "log",
            "--merge",
            "--format=%s",
            "--left-right",
            "--boundary",
        ],
        &["log", "--merge", "--format=%s", "--", "b"],
        &["log", "--merge", "--format=%s", "--", "a", "b"],
        &["log", "--merge", "--format=%s", "-p"],
        &["rev-list", "--merge", "HEAD"],
    ];
    for args in merge_args {
        fx.compare(args).run();
    }
    // Conflicts in a and c.
    assert!(!fx.git_output(["merge", "-q", "side"]).status.success());
    for args in merge_args {
        fx.compare(args).run();
    }
    fx = fx.git(["add", "a"]);
    fx.compare(["log", "--merge", "--format=%s"]).run();
}

/// Rare combinations: `--bisect*` when path limiting leaves no commit,
/// `--bisect-all --parents`, `--remove-empty --boundary` (also with
/// `--first-parent` across a merge that adds the path).
#[test]
fn bisect_and_remove_empty_edge_cases() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    for (file, content) in [("a", "1"), ("b", "1"), ("f", "1"), ("a", "2")] {
        fx = commit(fx.write(file, content), &format!("{file}{content}"));
    }
    fx = fx.git(["checkout", "-q", "-b", "side"]);
    for content in ["1", "2"] {
        fx = commit(fx.write("s", content), &format!("s{content}"));
    }
    fx = fx.git(["checkout", "-q", "main"]);
    for (file, content) in [("b", "2"), ("f", "2"), ("a", "3")] {
        fx = commit(fx.write(file, content), &format!("{file}{content}"));
    }
    fx = fx.git(["merge", "-q", "--no-ff", "-m", "m", "side"]).tick();
    fx = commit(fx.write("a", "4"), "a4");
    for args in [
        &["rev-list", "--bisect-vars", "HEAD", "--", "zz"][..],
        &[
            "rev-list",
            "--bisect-vars",
            "--bisect-all",
            "HEAD",
            "--",
            "zz",
        ],
        &["rev-list", "--bisect-vars", "HEAD~2..HEAD", "--", "f"],
        &["rev-list", "--bisect-vars", "HEAD", "^side", "--", "s"],
        &[
            "rev-list",
            "--full-history",
            "--bisect-vars",
            "HEAD",
            "--",
            "s",
        ],
        &[
            "rev-list",
            "--full-history",
            "--bisect-all",
            "HEAD",
            "--",
            "a",
        ],
        &["rev-list", "--sparse", "--bisect-all", "HEAD", "--", "s"],
        &[
            "rev-list",
            "--remove-empty",
            "--bisect-vars",
            "HEAD",
            "--",
            "a",
        ],
        &["rev-list", "--bisect", "--count", "HEAD", "--", "zz"],
        &["rev-list", "--bisect-vars", "HEAD..HEAD"],
        &["rev-list", "--bisect-all", "--parents", "HEAD", "--", "f"],
        &[
            "rev-list",
            "--bisect-all",
            "--full-history",
            "--parents",
            "HEAD",
            "--",
            "f",
        ],
        &[
            "rev-list",
            "--remove-empty",
            "--boundary",
            "HEAD",
            "--",
            "f",
        ],
        &[
            "rev-list",
            "--remove-empty",
            "--boundary",
            "HEAD",
            "--",
            "b",
        ],
        &[
            "rev-list",
            "--remove-empty",
            "--boundary",
            "--parents",
            "HEAD",
            "--",
            "f",
        ],
        &[
            "rev-list",
            "--remove-empty",
            "--boundary",
            "--full-history",
            "HEAD",
            "--",
            "s",
        ],
        &[
            "rev-list",
            "--remove-empty",
            "--boundary",
            "--first-parent",
            "HEAD",
            "--",
            "s",
        ],
        &[
            "rev-list",
            "--remove-empty",
            "--first-parent",
            "HEAD",
            "--",
            "s",
        ],
    ] {
        same(&mut fx, args);
    }
}

/// Random merge histories (fixed seeds), compared on the combinations the
/// fuzzer found to differ: `--sparse --bisect-*` (a TREESAME root is not
/// counted), `--remove-empty --boundary [--parents]` (the cut parents and
/// excluded parents), and merges whose parents are all excluded.
#[test]
fn random_histories_bisect_and_remove_empty() {
    let mut state = 0x2545_f491_4f6c_dd1du64;
    let mut next = move |n: usize| {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        (state % n as u64) as usize
    };
    for _ in 0..6 {
        let mut fx = Fixture::new()
            .rgit(env!("CARGO_BIN_EXE_rgit"))
            .git(["init", "-q", "-b", "main"]);
        let count = 9 + next(5);
        for i in 0..count {
            if i > 0 {
                let p = i - 1 - next(i.min(4));
                fx = fx.git(["checkout", "-q", "-f", "--detach", &format!("c{p}")]);
                if next(3) == 0 {
                    let q = next(i);
                    if q != p {
                        fx = fx.git([
                            "merge",
                            "-q",
                            "--no-ff",
                            "--no-commit",
                            "-s",
                            "ours",
                            &format!("c{q}"),
                        ]);
                    }
                }
            }
            for file in ["a", "b", "c"] {
                match next(8) {
                    0..=2 => fx = fx.write(file, format!("{}\n", next(3))),
                    3 => fx = fx.git(["rm", "-q", "-f", "--ignore-unmatch", file]),
                    _ => {}
                }
            }
            fx = fx
                .git(["add", "-A"])
                .git(["commit", "-q", "--allow-empty", "-m", &format!("c{i}")])
                .git(["tag", &format!("c{i}")])
                .tick();
        }
        let tip = format!("c{}", count - 1);
        let side = format!("c{}", 1 + next(count / 2));
        for path in ["a", "b", "c", "zz"] {
            for flags in [
                &["--sparse", "--bisect-all"][..],
                &["--sparse", "--bisect-vars"],
                &["--bisect-vars"],
                &["--remove-empty", "--boundary"],
                &["--remove-empty", "--boundary", "--parents"],
                // The parents of a path-less parent of a merge are cut.
                &["--sparse", "--remove-empty", "--parents"],
                &["--sparse", "--remove-empty", "--boundary", "--parents"],
                &["--sparse", "--remove-empty", "--bisect"],
                &["--full-history", "--sparse", "--bisect-all"],
                &["--full-history", "--sparse", "--bisect-vars"],
                &["--full-history", "--sparse", "--bisect"],
                &["--simplify-merges", "--parents"],
                &["--simplify-merges", "--bisect-vars"],
                &["--bisect-all", "--boundary"],
            ] {
                for exclude in [None, Some(&side)] {
                    let mut args: Vec<String> = vec!["rev-list".into()];
                    args.extend(flags.iter().map(|f| (*f).to_string()));
                    args.push(tip.clone());
                    if let Some(e) = exclude {
                        args.push(format!("^{e}"));
                    }
                    args.push("--".into());
                    args.push(path.into());
                    fx.compare(args).run();
                }
            }
        }
    }
}

/// `--first-parent` with a path: a merge whose first parent is excluded
/// only through another tip counts as TREESAME to it when the walk reaches
/// the merge first (the other tip is older), not when it reaches the other
/// tip first (#560).
#[test]
fn first_parent_merge_with_parent_excluded_through_another_tip() {
    for sib_older in [true, false] {
        let mut fx = Fixture::new()
            .rgit(env!("CARGO_BIN_EXE_rgit"))
            .git(["init", "-q", "-b", "main"])
            .git(["commit", "-q", "--allow-empty", "-m", "root"])
            .tick()
            .git(["checkout", "-q", "--orphan", "other"])
            .git(["commit", "-q", "--allow-empty", "-m", "other"])
            .tick()
            .git(["checkout", "-q", "main"])
            .write("g", "x\n")
            .git(["add", "g"])
            .git(["commit", "-q", "-m", "x"])
            .tick();
        let sibling = |fx: Fixture| {
            fx.git(["checkout", "-q", "-b", "sib", "x"])
                .git(["commit", "-q", "--allow-empty", "-m", "sib"])
                .tick()
                .git(["checkout", "-q", "main"])
        };
        let merged = |fx: Fixture| {
            merge(fx, "other")
                .write("g", "new\n")
                .git(["add", "g"])
                .git(["commit", "-q", "-m", "merge"])
                .git(["tag", "mm"])
                .tick()
        };
        fx = fx.git(["tag", "x"]);
        fx = if sib_older {
            merged(sibling(fx))
        } else {
            sibling(merged(fx))
        };
        for opts in [
            &["--first-parent"][..],
            &["--first-parent", "--sparse"],
            &["--first-parent", "--full-history"],
            &["--first-parent", "--parents"],
            &[],
        ] {
            for paths in [&["--", "g"][..], &[]] {
                let mut args = vec!["rev-list"];
                args.extend_from_slice(opts);
                args.extend_from_slice(&["mm", "^sib"]);
                args.extend_from_slice(paths);
                fx.compare(&args).run();
            }
        }
    }
}

/// `--full-history --parents`: a hidden merge whose parents are all
/// excluded (none of them a tip) stays as the parent of the commit above it
/// instead of being rewritten to one of its parents (#560).
#[test]
fn full_history_parent_rewriting_stops_at_merge_of_excluded_parents() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .git(["commit", "-q", "--allow-empty", "-m", "p"])
        .git(["tag", "tp"])
        .tick()
        .git(["checkout", "-q", "--orphan", "q"])
        .git(["commit", "-q", "--allow-empty", "-m", "q"])
        .git(["tag", "tq"])
        .tick();
    fx = merge(fx, "tp")
        .git(["commit", "-q", "-m", "e"])
        .git(["tag", "e"])
        .tick();
    fx = fx.git(["checkout", "-q", "-b", "side", "tq"]);
    fx = merge(fx, "tp")
        .git(["commit", "-q", "-m", "M"])
        .git(["tag", "M"])
        .tick();
    fx = fx
        .write("a", "1\n")
        .git(["add", "a"])
        .git(["commit", "-q", "-m", "T"])
        .git(["tag", "T"])
        .tick()
        .write("a", "2\n")
        .git(["add", "a"])
        .git(["commit", "-q", "-m", "U"])
        .git(["tag", "U"]);
    for opts in [
        &["--full-history", "--parents"][..],
        &["--full-history", "--parents", "--sparse"],
        &["--parents"],
        &["--simplify-merges", "--parents"],
    ] {
        for paths in [&["--", "a"][..], &["--", "nothing"], &[]] {
            let mut args = vec!["rev-list"];
            args.extend_from_slice(opts);
            args.extend_from_slice(&["U", "^e"]);
            args.extend_from_slice(paths);
            fx.compare(&args).run();
        }
    }
}

/// A commit of a tiny scripted history: on top of the first parent (a root
/// when there is none), merged with the others without taking their
/// changes, then `files` written. Tagged with its name.
fn node(fx: Fixture, name: &str, parents: &[&str], files: &[(&str, &str)]) -> Fixture {
    let mut fx = match parents.split_first() {
        None => fx.git(["checkout", "-q", "--orphan", name]).git([
            "rm",
            "-rfq",
            "--ignore-unmatch",
            ".",
        ]),
        Some((first, others)) => {
            let mut fx = fx.git(["checkout", "-q", "-f", "--detach", first]);
            for other in others {
                fx = merge(fx, other);
            }
            fx
        }
    };
    for (file, text) in files {
        fx = fx.write(file, format!("{text}\n"));
    }
    fx.git(["add", "-A"])
        .git(["commit", "-q", "--allow-empty", "-m", name])
        .git(["tag", name])
        .tick()
}

fn tiny() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
}

fn compare_all(fx: &mut Fixture, optsets: &[&[&str]], revs: &[&str], paths: &[&[&str]]) {
    for opts in optsets {
        for path in paths {
            let mut args = vec!["rev-list"];
            args.extend_from_slice(opts);
            args.extend_from_slice(revs);
            args.extend_from_slice(path);
            fx.compare(&args).run();
        }
    }
}

/// `--simplify-merges --parents`: a hidden merge whose parent is excluded
/// is replaced by that parent when the other (interesting, hidden) parent
/// is an ancestor of it (#560).
#[test]
fn simplify_merges_hidden_merge_with_excluded_first_parent() {
    let mut fx = tiny();
    fx = node(fx, "R", &[], &[("a", "1"), ("b", "0")]);
    fx = node(fx, "X", &["R"], &[("b", "1")]);
    fx = node(fx, "Y", &["R"], &[("b", "3")]);
    fx = node(fx, "G", &["X"], &[("b", "2")]);
    fx = node(fx, "M", &["X", "Y"], &[]);
    fx = node(fx, "T", &["M"], &[("a", "2")]);
    compare_all(
        &mut fx,
        &[
            &["--simplify-merges", "--parents"],
            &["--simplify-merges"],
            &["--full-history", "--parents"],
            &["--parents"],
        ],
        &["T", "^G"],
        &[&["--", "a"], &["--", "b"], &[]],
    );
}

/// A hidden merge whose parents all end up excluded stays hidden, but a
/// shown commit above it names it as its parent, and `--bisect-vars` still
/// has it in the list, uncounted (#560).
#[test]
fn simplify_merges_hidden_merge_of_excluded_parents() {
    let mut fx = tiny();
    fx = node(fx, "A", &[], &[("a", "1")]);
    fx = node(fx, "X1", &["A"], &[("b", "1")]);
    fx = node(fx, "X2", &["A"], &[("b", "2")]);
    fx = node(fx, "G", &["X1", "X2"], &[]);
    fx = node(fx, "Y1", &["X1"], &[("b", "3")]);
    fx = node(fx, "Y2", &["X2"], &[("b", "4")]);
    fx = node(fx, "T", &["Y1", "Y2"], &[("b", "5")]);
    fx = node(fx, "T3", &["T"], &[("a", "9")]);
    compare_all(
        &mut fx,
        &[
            &["--simplify-merges", "--parents"],
            &["--simplify-merges", "--bisect-vars"],
            &["--simplify-merges", "--bisect-all"],
            &["--simplify-by-decoration", "--bisect-vars"],
        ],
        &["T3", "^G"],
        &[&["--", "a"], &[]],
    );
    compare_all(
        &mut fx,
        &[
            &["--simplify-merges", "--parents"],
            &["--simplify-merges", "--bisect-vars"],
        ],
        &["T", "^G"],
        &[&["--", "a"]],
    );
}

/// `--simplify-merges`: which parents of a merge count is decided by the
/// parents as they were read, not by what parent rewriting made of them.
#[test]
fn simplify_merges_relevance_of_rewritten_parents() {
    let mut fx = tiny();
    fx = node(fx, "R", &[], &[]);
    fx = node(fx, "E", &["R"], &[("p", "e")]);
    fx = node(fx, "C4", &["R"], &[("p", "x")]);
    fx = node(fx, "G", &["E"], &[("q", "1")]);
    fx = node(fx, "C3", &["E"], &[("q", "2")]);
    fx = node(fx, "C7", &["C4", "C3"], &[]);
    fx = node(fx, "C9", &["C4", "C7"], &[("p", "y")]);
    compare_all(
        &mut fx,
        &[
            &["--simplify-merges", "--parents"],
            &["--full-history", "--parents"],
            &["--simplify-merges"],
        ],
        &["C9", "^G"],
        &[&["--", "p"], &[]],
    );
}

/// `--full-history --sparse` with `--bisect*`: a merge TREESAME to its
/// interesting parent counts when its other parent was not yet excluded as
/// the walk reached the merge (the parents of the excluded tip are excluded
/// from the start, deeper ones only when the walk gets there).
#[test]
fn bisect_full_history_sparse_counts_merges_by_walk_time() {
    // The excluded parent is a direct parent of the excluded tip.
    let mut fx = tiny();
    fx = node(fx, "R", &[], &[("b", "0")]);
    fx = node(fx, "C1", &["R"], &[("b", "1")]);
    fx = node(fx, "C2", &["R"], &[("a", "1")]);
    fx = node(fx, "G", &["C1"], &[("b", "2")]);
    fx = node(fx, "C8", &["C2", "C1"], &[]);
    fx = node(fx, "C12", &["C8"], &[("b", "5")]);
    fx = node(fx, "C17", &["C12"], &[("b", "6")]);
    let modes: &[&[&str]] = &[
        &["--bisect-all", "--full-history", "--sparse"],
        &["--bisect-vars", "--full-history", "--sparse"],
        &["--bisect", "--full-history", "--sparse"],
        &["--bisect-all", "--full-history"],
    ];
    compare_all(
        &mut fx,
        modes,
        &["C17", "^G"],
        &[&["--", "a"], &["--", "b"]],
    );
    // The excluded parent is deeper in the excluded history.
    let mut fx = tiny();
    fx = node(fx, "R", &[], &[("b", "0")]);
    fx = node(fx, "F", &["R"], &[("a", "2")]);
    fx = node(fx, "P", &["F"], &[("b", "1")]);
    fx = node(fx, "G", &["P"], &[("b", "2")]);
    fx = node(fx, "C2", &["R"], &[("a", "1")]);
    fx = node(fx, "C8", &["C2", "F"], &[]);
    fx = node(fx, "C12", &["C8"], &[("b", "5")]);
    fx = node(fx, "C17", &["C12"], &[("b", "6")]);
    compare_all(
        &mut fx,
        modes,
        &["C17", "^G"],
        &[&["--", "a"], &["--", "b"]],
    );
}

/// `--boundary` with `--bisect-all`: the boundary commits come in a
/// topological order, a commit before its parents.
#[test]
fn bisect_boundary_is_ordered_topologically() {
    let mut fx = tiny();
    fx = node(fx, "R", &[], &[("a", "0")]);
    fx = node(fx, "C", &["R"], &[("a", "1")]);
    fx = node(fx, "G", &["C"], &[("b", "1")]);
    fx = node(fx, "D", &["C"], &[("b", "2")]);
    fx = node(fx, "E", &["D"], &[("a", "3")]);
    fx = node(fx, "M", &["E", "G"], &[("a", "4")]);
    let modes: &[&[&str]] = &[
        &["--bisect-all", "--boundary"],
        &["--bisect", "--boundary"],
        &["--bisect-vars", "--boundary"],
    ];
    compare_all(
        &mut fx,
        modes,
        &["M", "^G"],
        &[&[], &["--", "a"], &["--", "b"]],
    );
    let mut fx = tiny();
    fx = node(fx, "R", &[], &[]);
    fx = node(fx, "C1", &["R"], &[("b", "1")]);
    fx = node(fx, "C2", &["R", "C1"], &[("b", "2")]);
    fx = node(fx, "C4", &["C1", "R"], &[("a", "1")]);
    fx = node(fx, "G", &["C2"], &[("b", "3")]);
    fx = node(fx, "C5", &["C4"], &[("a", "2")]);
    fx = node(fx, "C6", &["C5", "C1"], &[("a", "3")]);
    fx = node(fx, "C7", &["C6", "G"], &[("b", "4")]);
    compare_all(&mut fx, modes, &["C7", "^G"], &[&[], &["--", "a"]]);
}

/// `--boundary` with `--bisect-all` on paths: the list of boundary commits
/// (parents of the commits shown that are not shown) is sorted
/// topologically, a commit before its parents, the last one made ready
/// first. A history the random fuzzer found.
#[test]
fn bisect_boundary_order_after_path_limiting() {
    let mut fx = tiny();
    fx = node(fx, "c0", &[], &[("c", "v")]);
    fx = node(fx, "c1", &["c0"], &[("b", "B1")]);
    fx = node(fx, "c2", &["c1"], &[("b", "B2")]);
    fx = node(fx, "c3", &["c2", "c0"], &[("b", "B3")]);
    fx = node(fx, "c5", &["c0"], &[]);
    fx = node(fx, "c6", &["c3"], &[("a", "A1")]);
    fx = node(fx, "c8", &["c6"], &[("a", "A2")]);
    fx = node(fx, "c11", &["c8"], &[("a", "A3")]);
    fx = node(fx, "c12", &["c11", "c5"], &[("b", "B4")]);
    fx = node(fx, "c14", &["c12", "c6"], &[("c", "C2")]);
    compare_all(
        &mut fx,
        &[
            &["--bisect-all", "--remove-empty", "--boundary"],
            &["--bisect-all", "--boundary"],
            &["--bisect", "--boundary"],
        ],
        &["c14", "^c1"],
        &[&["--", "b", "c"], &["--", "a"], &[]],
    );
}
