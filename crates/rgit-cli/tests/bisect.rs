// SPDX-License-Identifier: MIT
//! Differential tests of `bisect` (#132) and the bisection helpers of
//! `rev-list`/`rev-parse` against the reference git: the commits visited
//! for the same answers, every message, the state files and refs.

use rgit_difftest::Fixture;

/// The state files compared after every step.
const STATE: &[&str] = &[
    "BISECT_START",
    "BISECT_TERMS",
    "BISECT_LOG",
    "BISECT_NAMES",
    "BISECT_EXPECTED_REV",
    "BISECT_ANCESTORS_OK",
    "BISECT_FIRST_PARENT",
    "BISECT_HEAD",
    "BISECT_RUN",
    "BISECT_RESET_WHEN_FOUND",
];

fn step(fx: &mut Fixture, args: &[&str]) {
    let mut c = fx.compare(args);
    for f in STATE {
        c = c.git_file(*f);
    }
    c.run();
}

fn steps(fx: &mut Fixture, list: &[&[&str]]) {
    for args in list {
        step(fx, args);
    }
}

/// `main`: t1..t12, one commit each (file `n` holds the number); `side`
/// forks at t4 with s5..s7 and is merged into `main` as `m` after t8;
/// `a` follows the merge.
fn fixture() -> Fixture {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    for i in 1..=8 {
        fx = fx
            .write("n", format!("{i}\n"))
            .git(["add", "n"])
            .git(["commit", "-q", "-m", &format!("c{i}")])
            .git(["tag", &format!("t{i}")])
            .tick();
    }
    fx = fx.git(["checkout", "-q", "-b", "side", "t4"]);
    for i in 5..=7 {
        fx = fx
            .write("s", format!("{i}\n"))
            .git(["add", "s"])
            .git(["commit", "-q", "-m", &format!("s{i}")])
            .git(["tag", &format!("s{i}")])
            .tick();
    }
    fx = fx
        .git(["checkout", "-q", "main"])
        .git(["merge", "-q", "--no-ff", "-m", "merge side", "side"])
        .git(["tag", "m"])
        .tick();
    for i in 9..=12 {
        fx = fx
            .write("n", format!("{i}\n"))
            .git(["add", "n"])
            .git(["commit", "-q", "-m", &format!("c{i}")])
            .git(["tag", &format!("t{i}")])
            .tick();
    }
    fx.git(["tag", "-m", "annotated", "ann", "t6"])
}

#[test]
fn rev_list_bisect_options() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let ranges: &[&[&str]] = &[
        &["t12", "^t1"],
        &["t12", "^t5"],
        &["t12", "^s6"],
        &["t12", "^t7", "^s5"],
        &["m", "^t2"],
        &["s7", "^t1"],
        &["t3", "^t3"],
        &["t12"],
    ];
    for range in ranges {
        for opts in [
            &["--bisect"][..],
            &["--bisect-vars"],
            &["--bisect-all"],
            &["--bisect", "--first-parent"],
            &["--bisect-vars", "--first-parent"],
            &["--bisect-all", "--first-parent"],
            &["--bisect-all", "--bisect-vars"],
            &["--bisect-all", "--oneline"],
            &["--bisect-all", "--reverse"],
            &["--bisect", "--parents"],
            &["--bisect", "-n", "1"],
        ] {
            let mut args = vec!["rev-list"];
            args.extend_from_slice(opts);
            args.extend_from_slice(range);
            fx.compare(&args).run();
        }
    }
    // --bisect uses refs/bisect/, --bisect-vars needs revisions.
    fx.compare(["rev-list", "--bisect"]).run();
    let mut fx = fx.git(["update-ref", "refs/bisect/bad", "t10"]).git([
        "update-ref",
        "refs/bisect/good-x",
        "t3",
    ]);
    for args in [
        &["rev-list", "--bisect"][..],
        &["rev-list", "--bisect", "t11"],
        &["rev-list", "--bisect-vars"],
        &["rev-list", "--bisect-all", "t12", "^t1"],
        &["rev-parse", "--bisect"],
    ] {
        fx.compare(args).run();
    }
}

/// `--bisect` takes the refs `refs/bisect/<new>*` and `^refs/bisect/<old>*`
/// by prefix, with the current terms (t1500 "rev-parse --bisect includes
/// bad, excludes good", "rev-parse --bisect works with alternate terms").
#[test]
fn bisect_refs_by_prefix_and_terms() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx
        .git(["update-ref", "refs/bisect/bad", "t10"])
        .git(["update-ref", "refs/bisect/bad-1", "t11"])
        .git(["update-ref", "refs/bisect/b", "t9"])
        .git(["update-ref", "refs/bisect/good-a", "t2"])
        .git(["update-ref", "refs/bisect/goodx", "t4"])
        .git(["update-ref", "refs/bisect/go", "t6"]);
    let cases: &[&[&str]] = &[
        &["rev-parse", "--bisect"],
        &["rev-parse", "--symbolic-full-name", "--bisect"],
        &["rev-parse", "--symbolic", "--bisect"],
        &["rev-parse", "--abbrev-ref", "--bisect"],
        &["rev-parse", "--bisect", "HEAD"],
        &["rev-list", "--bisect"],
        &["rev-list", "--bisect-all", "--bisect"],
        &["log", "--bisect", "--format=%s"],
    ];
    for args in cases {
        fx.compare(*args).run();
    }
    let mut fx = fx
        .git(["bisect", "start", "--term-old=aa", "--term-new=zz"])
        .git(["update-ref", "refs/bisect/zz-1", "t8"])
        .git(["update-ref", "refs/bisect/zz", "t7"])
        .git(["update-ref", "refs/bisect/aa-1", "t1"])
        .git(["update-ref", "refs/bisect/aab", "t3"]);
    for args in cases {
        fx.compare(*args).run();
    }
}

#[test]
fn session_good_bad_skip() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    steps(
        &mut fx,
        &[
            &["bisect", "start"],
            &["bisect", "bad", "t8"],
            &["bisect", "good", "t1"],
            &["bisect", "good"],
            &["bisect", "skip"],
            &["bisect", "bad"],
            &["bisect", "good"],
            &["bisect", "good"],
            &["bisect", "bad"],
            &["bisect", "next"],
            &["bisect", "log"],
            &["bisect", "terms"],
            &["bisect", "visualize", "--oneline"],
            &["status"],
            &["bisect", "reset"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn session_skips_and_ranges() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    steps(
        &mut fx,
        &[
            &["bisect", "start", "t8", "t1", "t2"],
            &["bisect", "skip", "t3..t5", "t6"],
            &["bisect", "good", "t4", "t5"],
            &["bisect", "skip"],
            &["bisect", "log"],
            &["bisect", "reset"],
            &["bisect", "start", "t8", "t1"],
            &["bisect", "skip"],
            &["bisect", "skip"],
            &["bisect", "skip"],
            &["bisect", "skip"],
            &["bisect", "skip"],
            &["bisect", "skip"],
            &["bisect", "log"],
            &["bisect", "reset"],
            // A commit both good and bad.
            &["bisect", "start", "t8", "t7"],
            &["bisect", "good", "t8"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn first_bad_commit_with_missing_subtree() {
    // t6030 "bisect: --no-checkout - target in breakage": the diffstat of
    // the first bad commit cannot be computed.
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .write("a", "a\n")
        .git(["add", "a"])
        .git(["commit", "-q", "-m", "one"])
        .git(["tag", "one"])
        .tick()
        .write("sub/x", "x\n")
        .git(["add", "sub/x"])
        .git(["commit", "-q", "-m", "two"])
        .git(["tag", "two"])
        .tick()
        .write("a", "b\n")
        .git(["commit", "-q", "-a", "-m", "three"])
        .git(["tag", "three"]);
    if fx.is_skipped() {
        return;
    }
    let sub = String::from_utf8(fx.git_stdout(["rev-parse", "two:sub"])).unwrap();
    let sub = sub.trim().to_owned();
    let mut fx = fx.remove(format!(".git/objects/{}/{}", &sub[..2], &sub[2..]));
    steps(
        &mut fx,
        &[
            &["bisect", "start", "three", "one", "--no-checkout"],
            &["bisect", "bad", "two"],
            &["bisect", "log"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn session_bad_commit_also_skipped() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    // Every candidate left, the bad one included, is skipped (t6030
    // "bisect skip: with commit both bad and skipped").
    steps(
        &mut fx,
        &[
            &["bisect", "start"],
            &["bisect", "skip", "t4"],
            &["bisect", "bad", "t4"],
            &["bisect", "good", "t1"],
            &["bisect", "skip"],
            &["bisect", "good"],
            &["bisect", "log"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn terms() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    steps(
        &mut fx,
        &[
            &["bisect", "terms"],
            &["bisect", "start", "--term-new=broken", "--term-old=fine"],
            &["bisect", "terms"],
            &["bisect", "terms", "--term-good"],
            &["bisect", "terms", "--term-bad"],
            &["bisect", "terms", "--term-old"],
            &["bisect", "terms", "--term-new"],
            &["bisect", "terms", "--foo"],
            &["bisect", "terms", "a", "b"],
            &["bisect", "bad"],
            &["bisect", "good"],
            &["bisect", "broken"],
            &["bisect", "fine", "t2"],
            &["bisect", "broken", "t5"],
            &["bisect", "fine", "t3"],
            &["bisect", "broken"],
            &["bisect", "log"],
            &["bisect", "reset"],
            &["bisect", "start"],
            &["bisect", "old", "t1"],
            &["bisect", "new", "t6"],
            &["bisect", "bad"],
            &["bisect", "new"],
            &["bisect", "new"],
            &["bisect", "reset"],
            &["bisect", "start", "--term-good"],
            &["bisect", "reset"],
            &["bisect", "start", "--term-good", "invalid..term"],
            &["bisect", "reset"],
            &["bisect", "start", "--term-old", "bad", "--term-new", "good"],
            &["bisect", "start", "--term-old=start", "--term-new=x"],
            &["bisect", "start", "--term-old=a", "--term-new=a"],
            &["bisect", "reset"],
            &[
                "bisect",
                "start",
                "--term-good",
                "one",
                "t6",
                "--term-good",
                "two",
                "--term-bad",
                "bad-term",
                "t1",
                "--",
            ],
            &["bisect", "terms"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn merge_bases() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    steps(
        &mut fx,
        &[
            // good and bad are siblings: the merge base comes first.
            &["bisect", "start", "t8", "s7"],
            &["bisect", "good"],
            &["bisect", "bad"],
            &["bisect", "reset"],
            &["bisect", "start", "t8", "s7"],
            &["bisect", "bad"],
            &["bisect", "reset"],
            &[
                "bisect",
                "start",
                "--term-new=new",
                "--term-old=old",
                "t8",
                "s7",
            ],
            &["bisect", "new"],
            &["bisect", "reset"],
            &[
                "bisect",
                "start",
                "--term-new=x1",
                "--term-old=y1",
                "t8",
                "s7",
            ],
            &["bisect", "x1"],
            &["bisect", "reset"],
            &["bisect", "start", "t8", "s7"],
            &["bisect", "skip"],
            &["bisect", "good"],
            &["bisect", "reset"],
            // Mistaken good and bad.
            &["bisect", "start", "t4", "s7"],
            &["bisect", "reset"],
            &["bisect", "start", "t3", "t7"],
            &["bisect", "reset"],
            &["bisect", "start", "t8", "t2"],
            &["bisect", "bad", "t1"],
            &["bisect", "reset"],
            // A good merge base needs no test.
            &["bisect", "start", "t8", "t6", "s7"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn first_parent_and_merges() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    steps(
        &mut fx,
        &[
            &["bisect", "start", "--first-parent", "t12", "t2"],
            &["bisect", "bad"],
            &["bisect", "bad"],
            &["bisect", "good"],
            &["bisect", "good"],
            &["bisect", "log"],
            &["bisect", "reset"],
            // The merge is the first bad commit.
            &["bisect", "start", "t9", "t8", "s7"],
            &["bisect", "bad", "m"],
            &["bisect", "reset"],
            &["bisect", "start", "t12", "t1"],
            &["bisect", "bad"],
            &["bisect", "good"],
            &["bisect", "bad"],
            &["bisect", "good"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn no_checkout_and_detached() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    steps(
        &mut fx,
        &[
            &["bisect", "start", "--no-checkout", "t8", "t1"],
            &["bisect", "bad"],
            &["bisect", "good", "BISECT_HEAD"],
            &["bisect", "log"],
            &["bisect", "reset"],
            &["checkout", "-q", "t7"],
            &["bisect", "start", "t7", "t1"],
            &["status"],
            &["bisect", "good"],
            &["bisect", "reset"],
            &["bisect", "start", "t8", "t1"],
            &["bisect", "reset", "t3"],
            &["checkout", "-q", "main"],
            &["bisect", "start"],
            &["bisect", "good", "t2"],
            &["bisect", "bad", "ann"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn start_arguments_and_errors() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    steps(
        &mut fx,
        &[
            &["bisect"],
            &["bisect", "-h"],
            &["bisect", "help"],
            &["bisect", "foo"],
            &["bisect", "log"],
            &["bisect", "next"],
            &["bisect", "skip"],
            &["bisect", "reset", "a", "b"],
            &["bisect", "next", "a"],
            &["bisect", "replay"],
            &["bisect", "run"],
            &["bisect", "start", "--foo"],
            &["bisect", "start", "t7", "foo", "--"],
            &["bisect", "start", "foo", "bar"],
            &["bisect", "good", "foo"],
            &["bisect", "bad", "t1", "t2"],
            &["bisect", "good", "t1", "bar"],
            &["bisect", "skip", "t1", "foo"],
            &["bisect", "log"],
            &["bisect", "reset"],
            &["bisect", "start", "t7", "t2", "foo"],
            &["bisect", "reset"],
            &["bisect", "start", "--", "n"],
            &["bisect", "reset"],
            &["bisect", "start", "t8", "t1"],
            &["bisect", "start", "t8", "t3"],
            &["bisect", "reset", "nonexist"],
            &["bisect", "reset"],
            &["bisect", "start"],
            &["bisect", "good", "t1"],
            &["bisect", "next"],
            &["bisect", "reset"],
            &["bisect", "start"],
            &["bisect", "bad", "t6"],
            &["bisect", "next"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn reset_when_found() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    steps(
        &mut fx,
        &[
            &["bisect", "start", "--reset-when-found=unknown", "t7", "t1"],
            &[
                "bisect",
                "start",
                "--reset-when-found",
                "--no-checkout",
                "t7",
                "t1",
            ],
            &["bisect", "reset"],
            &["bisect", "start", "--reset-when-found", "t7", "t5"],
            &["bisect", "bad"],
            &["bisect", "start", "--reset-when-found=found", "t7", "t5"],
            &["bisect", "bad"],
            &["checkout", "-q", "main"],
            &["bisect", "start", "t7", "t5"],
            &["bisect", "run", "--reset-when-found=foo", "true"],
            &["bisect", "run", "--reset-when-found=found", "false"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn run_on_generated_history() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx.git(["checkout", "-q", "-b", "long", "t1"]);
    for i in 1..=40 {
        fx = fx
            .write("v", format!("{i}\n"))
            .git(["add", "v"])
            .git(["commit", "-q", "-m", &format!("v{i}")])
            .tick();
    }
    let mut fx = fx.write_executable("../check.sh", "#!/bin/sh\ntest $(cat v) -lt 27\n");
    steps(
        &mut fx,
        &[
            &["bisect", "start", "long", "t1"],
            &["bisect", "run", "../check.sh"],
            &["bisect", "log"],
            &["bisect", "reset"],
            // Skips (exit 125) on the way.
            &["bisect", "start", "long", "t1"],
            &[
                "bisect",
                "run",
                "sh",
                "-c",
                "v=$(cat v); test $v -ge 20 && test $v -le 24 && exit 125; test $v -lt 27",
            ],
            &["bisect", "reset"],
            // Only skipped commits are left.
            &["bisect", "start", "long", "long~6"],
            &["bisect", "run", "sh", "-c", "exit 125"],
            &["bisect", "log"],
            &["bisect", "reset"],
            // Without checkout: the script looks at BISECT_HEAD.
            &["bisect", "start", "--no-checkout", "long", "t1"],
            &[
                "bisect",
                "run",
                "sh",
                "-c",
                "test $(git cat-file -p BISECT_HEAD:v) -lt 13",
            ],
            &["bisect", "reset"],
            // Exit codes that stop the run, and 126/127 checked on a good
            // commit.
            &["bisect", "start", "long", "t1"],
            &["bisect", "run", "sh", "-c", "exit 128"],
            &["bisect", "run", "sh", "-c", "exit 255"],
            &["bisect", "run", "./does-not-exist"],
            &["bisect", "run", "sh", "-c", "rm .git/BISECT_START"],
            &["bisect", "reset"],
            &[
                "bisect",
                "start",
                "--term-new=term1",
                "--term-old=term2",
                "long",
                "t1",
            ],
            &["bisect", "run", "false"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn replay() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    steps(
        &mut fx,
        &[
            &["bisect", "start", "t8", "t1"],
            &["bisect", "good"],
            &["bisect", "skip"],
            &["bisect", "bad"],
        ],
    );
    let log = fx.git_output(["bisect", "log"]).stdout;
    let crlf: Vec<u8> = log
        .split(|&b| b == b'\n')
        .flat_map(|l| l.iter().copied().chain(*b"\r\n"))
        .collect();
    let mut fx = fx
        .git(["bisect", "reset"])
        .write("../replay.log", log)
        .write("../replay-crlf.log", crlf)
        .write(
            "../odd.log",
            "garbage\ngit bisect start t7 t1\ngit bisect foo\n",
        )
        .write(
            "../unquoted.log",
            "git bisect start t7 t1\ngit bisect good t3\ngit bisect skip t4\ngit bisect bad t6\n",
        )
        .write(
            "../old-new.log",
            "git bisect start\ngit bisect old t1\ngit bisect new t8\ngit bisect new t5\n",
        );
    steps(
        &mut fx,
        &[
            &["bisect", "replay", "../replay.log"],
            &["bisect", "log"],
            &["bisect", "reset"],
            &["bisect", "replay", "../replay-crlf.log"],
            &["bisect", "reset"],
            &["bisect", "replay", "../nonexistent.log"],
            &["bisect", "replay", "../odd.log"],
            &["bisect", "reset"],
            &["bisect", "replay", "../unquoted.log"],
            &["bisect", "reset"],
            // The terms come from the first mark (t6030 "bisect replay with
            // old and new").
            &["bisect", "replay", "../old-new.log"],
            &["bisect", "terms"],
            &["bisect", "reset"],
        ],
    );
}

#[test]
fn linked_worktree() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx.git(["worktree", "add", "-q", "--detach", "../wt", "t10"]);
    let mut c = fx.compare(["-C", "../wt", "bisect", "start", "t10", "t2"]);
    for f in STATE {
        c = c.git_file(*f);
    }
    c.run();
    fx.compare(["-C", "../wt", "bisect", "bad"]).run();
    fx.compare(["-C", "../wt", "for-each-ref", "refs/bisect/"])
        .run();
    fx.compare(["for-each-ref", "refs/bisect/"]).run();
    fx.compare(["bisect", "log"]).run();
    fx.compare(["-C", "../wt", "bisect", "log"]).run();
    fx.compare(["-C", "../wt", "bisect", "reset"]).run();
}

/// `visualize` and `view`: nothing (exit 1) until both kinds of commits
/// are marked, then `log --bisect` with the arguments as given; the
/// paths of `start` do not limit it, and paths after `--` take
/// `--bisect` with them.
#[test]
fn visualize_states_and_arguments() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    steps(
        &mut fx,
        &[
            &["bisect", "visualize", "--oneline"],
            &["bisect", "start"],
            &["bisect", "visualize", "--oneline"],
            &["bisect", "bad", "t12"],
            &["bisect", "view", "--oneline"],
            &["bisect", "skip", "t10"],
            &["bisect", "visualize", "--oneline"],
            &["bisect", "good", "t2"],
            &["bisect", "visualize", "--oneline"],
            &["bisect", "view", "--format=%s", "--stat"],
            &["bisect", "visualize", "--oneline", "-n", "2"],
            &["bisect", "visualize", "--oneline", "--", "s"],
            &["bisect", "visualize", "--oneline", "s"],
            &["bisect", "reset"],
            &["bisect", "start", "t12", "t2", "--", "n"],
            &["bisect", "visualize", "--oneline"],
            &["bisect", "reset"],
        ],
    );
}

/// Path limiting to a file that changes only on a side branch merged
/// later: the commits history simplification hides (the merge, the
/// commits of `main`) stay in the search without counting.
#[test]
fn paths_changed_only_on_a_merged_branch() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    steps(
        &mut fx,
        &[
            &["bisect", "start", "t12", "t2", "--", "s"],
            &["bisect", "good"],
            &["bisect", "bad"],
            &["bisect", "log"],
            &["bisect", "reset"],
            &["bisect", "start", "t12", "t2", "--", "s"],
            &["bisect", "bad"],
            &["bisect", "skip"],
            &["bisect", "reset"],
            &["bisect", "start", "--first-parent", "t12", "t2", "--", "s"],
            &["bisect", "reset"],
            &["bisect", "start", "t12", "t2", "--", "n", "s"],
            &["bisect", "good"],
            &["bisect", "reset"],
        ],
    );
}

/// The stat of the first new commit detects renames like `diff.renames`
/// says (default on, off, copies).
#[test]
fn first_new_commit_stat_detects_renames() {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    let body: String = (1..=30).map(|i| format!("line {i}\n")).collect();
    fx = fx
        .write("c", body)
        .git(["add", "c"])
        .git(["commit", "-q", "-m", "base"])
        .git(["tag", "base"])
        .tick()
        .git(["mv", "c", "a"])
        .git(["commit", "-q", "-m", "rename"])
        .git(["tag", "renamed"])
        .tick();
    if fx.is_skipped() {
        return;
    }
    for cfg in [
        None,
        Some("diff.renames=false"),
        Some("diff.renames=copies"),
    ] {
        let start: Vec<&str> = match cfg {
            Some(c) => vec!["-c", c, "bisect", "start", "renamed", "base"],
            None => vec!["bisect", "start", "renamed", "base"],
        };
        step(&mut fx, &start);
        step(&mut fx, &["bisect", "reset"]);
    }
}

/// Sessions with skips (a fixed set of steps, as the random-session fuzzer
/// found them to matter): skipping the tested commit, other commits, and
/// the merge-base state.
#[test]
fn skip_sessions() {
    let mut fx = fixture();
    steps(
        &mut fx,
        &[
            &["start", "t12", "t1"],
            &["skip"],
            &["skip", "t6"],
            &["skip"],
            &["skip", "t7"],
            &["skip", "t9..t9"],
            &["good"],
            &["skip"],
            &["skip"],
            &["bad"],
            &["skip"],
            &["reset"],
        ],
    );
    steps(
        &mut fx,
        &[
            &["start", "t12", "s5"],
            &["bad"],
            &["skip", "t10"],
            &["skip"],
            &["reset"],
        ],
    );
}

/// `--sparse` and `--full-history` lists with path limiting count like the
/// reference (merges TREESAME to their parents stay in the graph but do
/// not count), and `--boundary` shows the parents of what was chosen after
/// the commits (#560).
#[test]
fn bisect_lists_with_sparse_full_history_and_boundary() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for range in [
        &["t12", "^t1"][..],
        &["t12", "^t5"],
        &["m", "^t2"],
        &["t12", "^s6"],
    ] {
        for simplify in [
            &["--sparse"][..],
            &["--full-history"],
            &["--full-history", "--sparse"],
            &["--full-history", "--parents"],
            &["--simplify-merges"],
            &["--boundary"],
            &["--remove-empty", "--boundary"],
            &["--boundary", "--first-parent"],
        ] {
            for bisect in ["--bisect", "--bisect-vars", "--bisect-all"] {
                for paths in [&[][..], &["--", "n"], &["--", "s"], &["--", "n", "s"]] {
                    let mut args = vec!["rev-list", bisect];
                    args.extend_from_slice(simplify);
                    args.extend_from_slice(range);
                    args.extend_from_slice(paths);
                    fx.compare(&args).run();
                }
            }
        }
    }
}

/// `skip <A>..<B>` carries the bottom into the next choice; a bottom that
/// reaches the new commit leaves nothing to test and ends with the "both"
/// error, like the reference (#560, #132).
#[test]
fn skip_range_with_bottom_reaching_the_new_commit() {
    let mut fx = fixture();
    steps(
        &mut fx,
        &[
            &["start", "t8", "t1"],
            &["skip", "t8..t4"],
            &["skip", "t12..t6"],
            &["skip", "t6..t6"],
            &["reset"],
            &["start", "t12", "t1"],
            &["skip", "t12..t6"],
            &["skip", "t10..t3"],
            &["skip", "t8..t2"],
            &["reset"],
        ],
    );
}

/// `rev-list --bisect* --boundary`: the order of the parents of the chosen
/// commit that follow it, with a parent that is the direct child of the
/// other, and with a direct child that is a root's only child, with and
/// without a path (#560).
#[test]
fn bisect_boundary_order_of_parents() {
    for mid in [false, true] {
        let mut fx = Fixture::new()
            .rgit(env!("CARGO_BIN_EXE_rgit"))
            .git(["init", "-q", "-b", "main"])
            .write("f", "1\n")
            .git(["add", "f"])
            .git(["commit", "-q", "-m", "root"])
            .git(["tag", "good"])
            .tick()
            .git(["checkout", "-q", "-b", "x"]);
        if mid {
            fx = fx
                .git(["commit", "-q", "--allow-empty", "-m", "mid"])
                .tick();
        }
        fx = fx
            .write("a", "1\n")
            .git(["add", "a"])
            .git(["commit", "-q", "-m", "side"])
            .tick()
            .git(["checkout", "-q", "main"])
            .git(["merge", "-q", "--no-ff", "-s", "ours", "-m", "merge", "x"])
            .tick();
        for n in 0..3 {
            fx = fx
                .write("a", format!("t{n}\n"))
                .git(["add", "a"])
                .git(["commit", "-q", "-m", &format!("t{n}")])
                .tick();
        }
        for mode in ["--bisect", "--bisect-all"] {
            for paths in [&[][..], &["--", "a"], &["--", "f"]] {
                let mut args = vec!["rev-list", mode, "--boundary", "main", "^good"];
                args.extend_from_slice(paths);
                fx.compare(&args).run();
                let mut args = vec![
                    "rev-list",
                    mode,
                    "--boundary",
                    "--remove-empty",
                    "main",
                    "^good",
                ];
                args.extend_from_slice(paths);
                fx.compare(&args).run();
            }
        }
    }
}
