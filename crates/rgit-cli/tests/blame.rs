// SPDX-License-Identifier: MIT
//! Differential tests of `rgit blame` and `rgit annotate` against the
//! reference git: a history with a rename, merges (also one whose result
//! equals the second parent), several authors, an empty file, a file
//! without final newline, and work tree changes.

use rgit_difftest::{Check, Fixture, Normalizer};

fn commit(fx: Fixture, author: &str, msg: &str) -> Fixture {
    fx.tick()
        .env("GIT_AUTHOR_NAME", author)
        .git(["commit", "-q", "-a", "-m", msg])
}

fn history() -> Fixture {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return fx;
    }
    fx = fx
        .write("f", "a+b\naab\nx\ny\nz\n1\n2\n3\n4\n5\n6\n")
        .write("ten", "1\n2\n3\n4\n5\n6\n7\n8\n9\na\n")
        .write("empty", "")
        .write("nonl", "no\nnewline")
        .write(
            "h.c",
            "int main(void)\n{\n\treturn 0;\n}\nstatic int foo(int x)\n{\n\treturn x;\n}\n",
        )
        .git(["add", "."]);
    fx = commit(fx, "A U Thor", "subject line\nsecond line\n\nbody");
    fx = fx
        .git(["mv", "f", "g"])
        .write("g", "a+b\naab\nx\ny\nz\n1\n2\n3\n4\n5\n6\nz\n");
    fx = commit(fx, "Ren", "rename");
    fx = fx
        .git(["checkout", "-q", "-b", "side"])
        .write("g", "a+b\naab\nx\ny\nz\n1\n2\n3\n4\n5\n6\nz\nside\n");
    fx = fx.write("ten", "1\n2\nthree\n4\n5\n6\n7\n8\n9\na\n");
    fx = commit(fx, "Side", "side");
    fx = fx
        .git(["checkout", "-q", "main"])
        .write("g", "top\na+b\naab\nx\ny\nz\n1\n2\n3\n4\n5\n6\nz\n");
    fx = fx.write("ten", "1\n2\n3\n4\n5\n6\nseven\n8\n9\na\n");
    fx = commit(fx, "M\u{e4}in \u{dc}", "main");
    fx = fx.tick().git(["merge", "-q", "--no-edit", "side"]);
    fx = fx.write(
        "h.c",
        "int main(void)\n{\n\treturn 0;\n}\nstatic int foo(int x)\n{\n\treturn x + 1;\n}\n",
    );
    fx = commit(fx, "H", "h");
    // A merge whose result is the second parent's version.
    fx = fx
        .git(["checkout", "-q", "-b", "p2"])
        .write("ten", "1\n2\nthree\n4\n5\n6\nseven\n8\n9\na\np2\n");
    fx = commit(fx, "P2", "p2");
    fx = fx
        .git(["checkout", "-q", "main"])
        .write("ten", "one\n2\nthree\n4\n5\n6\nseven\n8\n9\na\n");
    fx = commit(fx, "P1", "p1");
    fx = fx
        .tick()
        .git(["merge", "-q", "--no-edit", "-s", "ours", "p2"])
        .git(["checkout", "-q", "p2", "--", "ten"])
        .git(["commit", "-q", "--amend", "--no-edit"])
        .git(["tag", "t1", "HEAD~2"]);
    fx
}

fn compare(fx: &mut Fixture, cmd: &str, args: &[&str]) {
    let mut argv = vec![cmd];
    argv.extend_from_slice(args);
    fx.compare(&argv).checks(Check::OUTPUT).run();
}

#[test]
fn blame_formats_and_options() {
    let mut fx = history();
    if fx.is_skipped() {
        return;
    }
    let cases: &[&[&str]] = &[
        &["g"],
        &["ten"],
        &["h.c"],
        &["empty"],
        &["nonl"],
        &["-p", "g"],
        &["--line-porcelain", "g"],
        &["-p", "ten"],
        &["--incremental", "g"],
        &["--incremental", "ten"],
        &["--show-stats", "g"],
        &["--show-stats", "ten"],
        &["--score-debug", "g"],
        &["--score-debug", "ten"],
        &["--score-debug", "-f", "-n", "-b", "g"],
        &["--score-debug", "-c", "g"],
        &["--score-debug", "-p", "g"],
        &["-c", "g"],
        &["-n", "-f", "g"],
        &["-s", "g"],
        &["-s", "-n", "ten"],
        &["-e", "g"],
        &["-t", "g"],
        &["-l", "g"],
        &["-b", "g"],
        &["--root", "g"],
        &["--abbrev=4", "g"],
        &["--abbrev=12", "g"],
        &["--no-abbrev", "g"],
        &["--abbrev=40", "t1..", "--", "g"],
        &["--abbrev=41", "t1..", "--", "g"],
        &["--abbrev=9000", "^HEAD", "--", "g"],
        &["-c", "--abbrev=9000", "t1..", "--", "g"],
        &["--minimal", "--diff-algorithm", "myers", "g"],
        &["--diff-algorithm=myers", "--minimal", "g"],
        &["--minimal", "--diff-algorithm=patience", "g"],
        &["--date=short", "g"],
        &["--date=relative", "g"],
        &["--date=default", "g"],
        &["--color-lines", "ten"],
        &["--color-by-age", "ten"],
        &["-w", "g"],
        &["--diff-algorithm=patience", "g"],
        &["--first-parent", "ten"],
        &["-p", "--first-parent", "ten"],
        &["HEAD~1", "--", "g"],
        &["g", "HEAD~1"],
        &["HEAD~1", "g"],
        &["t1..", "--", "g"],
        &["HEAD~3..HEAD~1", "--", "g"],
        &["^HEAD~2", "--", "ten"],
        &["nope"],
        &["HEAD", "nope"],
        &["HEAD", "HEAD", "--", "g"],
        &["--bogus", "g"],
        &["--diff-algorithm=foo", "g"],
        &["--progress", "-p", "g"],
        &[],
        &["-h"],
    ];
    for args in cases {
        compare(&mut fx, "blame", args);
    }
    for args in [&["g"][..], &["ten"], &["-h"]] {
        compare(&mut fx, "annotate", args);
    }
}

#[test]
fn blame_line_ranges() {
    let mut fx = history();
    if fx.is_skipped() {
        return;
    }
    let cases: &[&[&str]] = &[
        &["-L", "2,4", "g"],
        &["-L", "4,2", "g"],
        &["-L", "/x/,+2", "g"],
        &["-L", "/a+b/,+1", "g"],
        &["-L", "3,-2", "g"],
        &["-L", ",3", "g"],
        &["-L", "12", "g"],
        &["-L", "1,99", "g"],
        &["-L", ":main", "h.c"],
        &["-L", ":foo", "h.c"],
        &["-L", "1,2", "-L", "9,10", "ten"],
        &["-L", "9,10", "-L", "1,2", "ten"],
        &["-L", "2,3", "-L", "3,5", "ten"],
        &["-L", "3,3", "-L", "/[0-9]/", "ten"],
        &["-L", "3,3", "-L", "^/[0-9]/,+1", "ten"],
        &["-L", "X", "g"],
        &["-L", "1,Y", "g"],
        &["-L", "1,+", "g"],
        &["-L", "0", "g"],
        &["-L", ",0", "g"],
        &["-L", "1,+0", "g"],
        &["-L", "99", "g"],
        &["-L", "/nomatch/", "g"],
        &["-L", "1,/nomatch/", "g"],
        &["-L", ":nomatch", "h.c"],
        &["-L", "1", "empty"],
    ];
    for args in cases {
        compare(&mut fx, "blame", args);
    }
}

#[test]
fn blame_work_tree() {
    let mut fx = history();
    if fx.is_skipped() {
        return;
    }
    fx = fx
        .write(
            "g",
            "top\na+b\nchanged\nx\ny\nz\n1\n2\n3\n4\n5\n6\nz\nside\nnew\n",
        )
        .write("added", "new\nfile\n")
        .git(["add", "added"])
        .git(["mv", "h.c", "moved.c"])
        .write("contents", "top\nother\n");
    let times = Normalizer::drop_lines("^(author|committer)-(time|tz) ");
    for args in [
        &["-s", "g"][..],
        &["-s", "added"],
        &["-s", "-f", "moved.c"],
        &["-s", "--contents", "contents", "g"],
        &["-s", "--contents", "contents", "HEAD~1", "--", "g"],
        &["-s", "untracked"],
        &["-s", "HEAD", "--", "g"],
    ] {
        compare(&mut fx, "blame", args);
    }
    for args in [&["-p", "g"][..], &["-p", "--contents", "contents", "g"]] {
        let mut argv = vec!["blame"];
        argv.extend_from_slice(args);
        fx.compare(&argv)
            .checks(Check::OUTPUT)
            .normalize_stdout(times.clone())
            .run();
    }
    fx = fx.remove("g");
    compare(&mut fx, "blame", &["g"]);
}

/// `-M` and `-C`: blocks moved within a file and copied from other files
/// (changed in the same commit, any file of the commit creating the file,
/// any file), with thresholds.
#[test]
fn blame_moves_and_copies() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    fx = fx
        .write("one", "alpha line one\nalpha line two\nalpha line three\n")
        .write("two", "beta first\nbeta second\nbeta third\nbeta fourth\n")
        .write("keep", "kept 1\nkept 2\nkept 3\n")
        .write("m", "head\nab\ncd\nmiddle\ntail end\n")
        .git(["add", "."]);
    fx = commit(fx, "Initial", "initial");
    fx = fx
        .write("m", "head\nmiddle\ntail end\nab\ncd\n")
        .write("two", "beta first\nbeta fourth\n")
        .write(
            "three",
            "new\nbeta second\nbeta third\nalpha line two\nkept 2\n",
        )
        .write(
            "one",
            "alpha line one\nalpha line two\nalpha line three\nmore\n",
        )
        .git(["add", "."]);
    fx = commit(fx, "Second", "second");
    fx = fx
        .write(
            "one",
            "alpha line one\nalpha line two\nalpha line three\nmore\nkept 1\nkept 2\n",
        )
        .git(["mv", "two", "renamed"]);
    fx = commit(fx, "Third", "third");
    let cases: &[&[&str]] = &[
        &["-M", "m"],
        &["-M4", "m"],
        &["-M5", "m"],
        &["-Mx", "-s", "m"],
        &["-M4", "-C", "m"],
        &["-C", "-n", "-f", "three"],
        &["-C", "-C", "-n", "-f", "three"],
        &["-C", "-C", "-C", "-n", "-f", "three"],
        &["-C1", "-C", "-p", "three"],
        &["-C", "-C", "-C1", "--line-porcelain", "three"],
        &["-C", "-C", "-C", "one"],
        &["-C", "-C", "renamed"],
        &["-w", "-C", "-C", "-C1", "three"],
    ];
    for args in cases {
        compare(&mut fx, "blame", args);
    }
}

/// `--ignore-rev`, `--ignore-revs-file`, `blame.ignoreRevsFile` and the
/// marks of ignored and unblamable lines.
#[test]
fn blame_ignore_revs() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    fx = fx
        .write("f", "int a = 1;\nint b = 2;\nreturn a;\n")
        .git(["add", "."]);
    fx = commit(fx, "One", "one");
    fx = fx.write("f", "int a = 1;\nint b = 2;\nint c = 3;\nreturn a + b;\n");
    fx = commit(fx, "Two", "two");
    // A formatting commit: reindented, a line split, an unrelated line.
    fx = fx.write(
        "f",
        "    int a = 1;\n    int b =\n        2;\n    int c = 3;\nxyzzy\n    return a + b;\n",
    );
    fx = commit(fx, "Fmt", "format");
    fx = fx.git(["tag", "fmt"]).write(
        "f",
        "    int a = 1;\n    int b =\n        2;\n    int c = 4;\nxyzzy\n    return a + b;\n",
    );
    fx = commit(fx, "Four", "four");
    fx = fx.write("revs", "# formatting\n\n").write("bad", "nope\n");
    let fmt = String::from_utf8_lossy(&fx.git_stdout(["rev-parse", "fmt"])).into_owned();
    fx = fx.write("revs", format!("# formatting\n{}  # fmt\n", fmt.trim()));
    let marks = [
        "-c",
        "blame.markIgnoredLines",
        "-c",
        "blame.markUnblamableLines",
    ];
    let cases: &[&[&str]] = &[
        &["blame", "--ignore-rev", "fmt", "f"],
        &["blame", "--ignore-rev", "fmt", "-p", "f"],
        &["blame", "--ignore-revs-file", "revs", "-s", "f"],
        &[
            "blame",
            "--ignore-revs-file",
            "revs",
            "--ignore-revs-file",
            "",
            "-s",
            "f",
        ],
        &["-c", "blame.ignoreRevsFile=revs", "blame", "-s", "f"],
        &["blame", "--ignore-rev", "nope", "f"],
        &["blame", "--ignore-rev", "fmt^{tree}", "f"],
        &["blame", "--ignore-revs-file", "missing", "f"],
        &["blame", "--ignore-revs-file", "bad", "f"],
        &[
            "blame",
            "--ignore-rev",
            "fmt",
            "--ignore-rev",
            "HEAD",
            "-M",
            "f",
        ],
    ];
    for args in cases {
        fx.compare(args.iter()).checks(Check::OUTPUT).run();
        let mut with: Vec<&str> = marks.to_vec();
        with.extend_from_slice(args);
        fx.compare(&with).checks(Check::OUTPUT).run();
    }
    for f in ["-b", "-c", "--root", "--line-porcelain", "--abbrev=41"] {
        let mut with: Vec<&str> = marks.to_vec();
        with.extend_from_slice(&[
            "blame",
            f,
            "--ignore-rev",
            "fmt",
            "--ignore-rev",
            "HEAD",
            "f",
        ]);
        fx.compare(&with).checks(Check::OUTPUT).run();
    }
}

/// `--reverse` (with merges and `--first-parent`), `-S <revs-file>` and
/// `info/grafts`.
#[test]
fn blame_reverse_and_grafts() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    fx = fx.write("f", "l1\nl2\nl3\nl4\nl5\nl6\n").git(["add", "."]);
    fx = commit(fx, "A0", "A0").git(["tag", "A0"]);
    fx = commit(fx.write("f", "l1\nl2\nl3\nl4\nl5\nl6\nA1\n"), "A1", "A1").git(["tag", "A1"]);
    fx = fx.git(["checkout", "-q", "-b", "side", "A0"]);
    fx = commit(fx.write("f", "l1\nB2\nl3\nl4\nl5\nl6\n"), "B1", "B1");
    fx = commit(fx.write("f", "l1\nB2\nl3\nl4b\nl5\nl6\n"), "B2", "B2");
    fx = fx
        .git(["checkout", "-q", "main"])
        .tick()
        .git(["merge", "-q", "--no-edit", "side"])
        .git(["tag", "A2"]);
    fx = fx.git(["checkout", "-q", "-b", "c", "A1"]);
    fx = commit(fx.write("f", "l1\nl2\nl3\nl4\nl5\nC6\nA1\n"), "C1", "C1").git(["tag", "C1"]);
    fx = fx
        .git(["checkout", "-q", "main"])
        .tick()
        .git(["merge", "-q", "--no-edit", "c"])
        .git(["tag", "A3"]);
    let a3 = String::from_utf8_lossy(&fx.git_stdout(["rev-parse", "A3"]))
        .trim()
        .to_owned();
    let c1 = String::from_utf8_lossy(&fx.git_stdout(["rev-parse", "C1"]))
        .trim()
        .to_owned();
    fx = fx.write("revs", format!("{a3} {c1}\n{c1}\n"));
    let cases: &[&[&str]] = &[
        &["--reverse", "A0..A3", "--", "f"],
        &["--reverse", "A0..A2", "-p", "--", "f"],
        &["--reverse", "--first-parent", "A0..A3", "--", "f"],
        &["--reverse", "A1", "--", "f"],
        &["--reverse", "A1..A0", "--", "f"],
        &["--reverse", "^A0", "C1", "--", "f"],
        &["--reverse", "A2..A2", "--", "f"],
        &["--reverse", "--", "f"],
        &["--reverse", "--contents", "f", "A0..", "--", "f"],
        &["--incremental", "--reverse", "A0..A3", "--", "f"],
        &["-s", "-S", "revs", "f"],
        &["-s", "-S", "revs", "A1", "--", "f"],
        &["-S", "missing", "f"],
    ];
    for args in cases {
        compare(&mut fx, "blame", args);
    }
    fx = fx.write(".git/info/grafts", format!("{a3} {c1}\n"));
    // (git also prints the advice graftFileDeprecated, not implemented.)
    let args = [
        "-c",
        "advice.graftFileDeprecated=false",
        "blame",
        "-s",
        "A3",
        "--",
        "f",
    ];
    fx.compare(args).checks(Check::OUTPUT).run();
}

/// Lines moved around a file or copied from another one are blamed to their
/// origin (`-M`, `-C`). The order of `--incremental` batches with `-M`/`-C`
/// still differs from git in some cases (rgit #579).
#[test]
fn blame_incremental_moves() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    let words = |ids: &[u32]| -> String {
        ids.iter()
            .map(|i| format!("word{i} alpha beta gamma delta {i}\n"))
            .collect()
    };
    fx = fx
        .write("a", words(&(0..25).collect::<Vec<_>>()))
        .write("b", words(&(30..55).collect::<Vec<_>>()))
        .git(["add", "."]);
    fx = commit(fx, "One", "one");
    // Lines 3..8 of a moved to the end, some new ones, a copy from b.
    let mut ids: Vec<u32> = (0..25).collect();
    let blk: Vec<u32> = ids.drain(3..8).collect();
    ids.extend(blk);
    ids.insert(10, 100);
    ids.insert(12, 101);
    ids.splice(5..5, [31, 32, 33]);
    fx = fx.write("a", words(&ids));
    fx = commit(fx, "Two", "two");
    let mut ids2 = ids.clone();
    ids2.swap(2, 20);
    ids2.insert(7, 102);
    ids2.remove(15);
    fx = fx.write("a", words(&ids2));
    fx = commit(fx, "Three", "three");
    for opts in [
        &["-M"][..],
        &["-C"],
        &["-C", "-C"],
        &["-C", "-C", "-C"],
        &["-M", "-C"],
    ] {
        for extra in [&["-s"][..], &["-p"]] {
            let mut args = vec!["blame"];
            args.extend_from_slice(extra);
            args.extend_from_slice(opts);
            args.push("a");
            fx.compare(&args).checks(Check::OUTPUT).run();
        }
    }
}

/// A paragraph added before a long common tail: blame diffs the whole
/// files (no common tail is cut off), so the added block slides to end
/// with its blank line, as in git.
#[test]
fn blame_added_paragraph_before_long_tail() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    let head = "F:\tdrivers/a.c\nF:\tinclude/a.h\n\n";
    let added = "VME\nM:\tone\nF:\tinclude/linux/vme*\n\n";
    let mut tail = format!("W\n{}\n", "p".repeat(430));
    for i in 0..60 {
        tail.push_str(&format!("V{i}\nM:\tq\n\n"));
    }
    fx = fx.write("m", format!("{head}{tail}")).git(["add", "."]);
    fx = commit(fx, "First", "first");
    fx = fx.write("m", format!("{head}{added}{tail}"));
    fx = commit(fx, "Second", "second");
    compare(&mut fx, "blame", &["m"]);
    compare(&mut fx, "blame", &["--porcelain", "m"]);
}

/// Versions that differ in several places (changed, inserted and deleted
/// runs, repeated blank lines, a last line without newline that gains one
/// and loses it again): line ids and splitting are taken over from the
/// version compared with, which must not misalign anything.
#[test]
fn blame_versions_with_several_changed_places() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    let entry = |i: usize| format!("E{i}\nM:\tmaint {i}\nF:\tdir/{i}.c\n\n");
    let mut text: Vec<String> = (0..80).map(entry).collect();
    fx = fx.write("m", text.concat()).git(["add", "."]);
    fx = commit(fx, "First", "first");
    // Changes in three places.
    text[5] = "E5\nM:\tchanged\nF:\tdir/5.c\n\n".into();
    text[40] = String::new();
    text.insert(60, "NEW\nM:\tnew\n\n\n\nF:\tnew.c\n\n".into());
    fx = fx.write("m", text.concat());
    fx = commit(fx, "Second", "second");
    // A long deleted run, an insertion, and the last line without newline.
    text.drain(10..45);
    text.insert(3, "X\n\n\n\nY\n".into());
    let mut last = text.concat();
    last.pop();
    fx = fx.write("m", last);
    fx = commit(fx, "Third", "third");
    // Whitespace changes in several places and the newline back.
    let spaced = text
        .concat()
        .replace("M:\t", "M: ")
        .replacen("dir", "dir ", 3);
    fx = fx.write("m", spaced);
    fx = commit(fx, "Fourth", "fourth");
    // Everything moves up: a block copied from the end to the front.
    let mut moved = text.clone();
    let tail = moved.split_off(moved.len() - 6);
    moved.splice(0..0, tail);
    fx = fx.write("m", moved.concat());
    fx = commit(fx, "Fifth", "fifth");
    compare(&mut fx, "blame", &["m"]);
    compare(&mut fx, "blame", &["-w", "m"]);
    compare(&mut fx, "blame", &["-M", "m"]);
    compare(&mut fx, "blame", &["--porcelain", "m"]);
}
