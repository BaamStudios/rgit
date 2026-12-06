// SPDX-License-Identifier: MIT
//! Bisecting with the library against the reference `git`: the same
//! history is bisected with `git bisect` in one copy and with the library
//! in the other; the commits to test, the result, the log and the refs
//! must be the same.

use std::path::{Path, PathBuf};

use rgit::{BisectMark, BisectOptions, BisectStep, Error, ObjectId, Repository};
use rgit_difftest::Fixture;

/// A copy of the fixture's work tree next to it (`../lib`).
fn copy(fx: &Fixture) -> PathBuf {
    fn walk(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let target = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), &target);
            } else if e.file_name().to_string_lossy().ends_with(".lock") {
                // A lock of git's detached auto maintenance, still running.
            } else if let Err(err) = std::fs::copy(e.path(), &target) {
                // The maintenance may also remove a file between listing
                // and copying it (seen on macOS).
                assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
            }
        }
    }
    let to = fx.work_dir().parent().unwrap().join("lib");
    let _ = std::fs::remove_dir_all(&to);
    walk(&fx.work_dir(), &to);
    to
}

fn open(fx: &Fixture, dir: &Path) -> Repository {
    let home = fx.home_dir();
    let env = rgit::MapEnv::new([
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("HOME", home.to_str().unwrap()),
    ]);
    rgit::OpenOptions::new().environment(env).open(dir).unwrap()
}

/// Twelve commits on `main`; `f` says `bad` from the eighth on, and a
/// side branch merged at the tenth.
fn history() -> Fixture {
    let mut fx = Fixture::new().git(["init", "-q", "-b", "main"]);
    for i in 0..12 {
        let state = if i >= 7 { "bad" } else { "good" };
        fx = fx
            .write("f", format!("{state}\n"))
            .write(format!("n{i}"), format!("{i}\n"))
            .git(["add", "."])
            .git(["commit", "-q", "-m", &format!("commit {i}")])
            .tick();
        if i == 4 {
            fx = fx.git(["branch", "side"]);
        }
    }
    fx.git(["switch", "-q", "side"])
        .write("s", "side\n")
        .git(["add", "s"])
        .git(["commit", "-q", "-m", "side"])
        .tick()
        .git(["switch", "-q", "main"])
        .git(["merge", "-q", "--no-edit", "side"])
        .tick()
}

fn rev(fx: &Fixture, name: &str) -> String {
    String::from_utf8(fx.git_stdout(["rev-parse", name]))
        .unwrap()
        .trim()
        .to_owned()
}

fn read(dir: &Path, rel: &str) -> String {
    std::fs::read_to_string(dir.join(rel)).unwrap_or_default()
}

/// Whether commit `id` is bad (in git's repository).
fn is_bad(fx: &Fixture, id: &str) -> bool {
    String::from_utf8(fx.git_stdout(["show", &format!("{id}:f")]))
        .unwrap()
        .starts_with("bad")
}

fn commit_of(step: &BisectStep) -> Option<ObjectId> {
    match step {
        BisectStep::Test { commit, .. } | BisectStep::MergeBase { commit } => Some(*commit),
        _ => None,
    }
}

#[test]
fn bisect_without_checkout_like_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let first = rev(&fx, "main~11");
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let mut fx = fx.git(["bisect", "start", "--no-checkout", "HEAD", &first]);
    let mut step = repo
        .bisect_start(&BisectOptions::new().bad("HEAD").good(&first))
        .unwrap();
    let mut rounds = 0;
    while let Some(c) = commit_of(&step) {
        let expected = read(&fx.work_dir(), ".git/BISECT_HEAD");
        assert_eq!(format!("{c}\n"), expected, "round {rounds}");
        let hex = c.to_hex();
        let bad = is_bad(&fx, &hex);
        fx = fx.git(["bisect", if bad { "bad" } else { "good" }, &hex]);
        let mark = if bad {
            BisectMark::New
        } else {
            BisectMark::Old
        };
        step = repo.bisect_mark(mark, &[&hex]).unwrap();
        rounds += 1;
        assert!(rounds < 10);
    }
    let BisectStep::Found { commit } = step else {
        panic!("{step:?}");
    };
    assert_eq!(commit.to_hex(), rev(&fx, "main~5"));
    for f in [".git/BISECT_LOG", ".git/BISECT_START", ".git/BISECT_TERMS"] {
        assert_eq!(read(&lib, f), read(&fx.work_dir(), f), "{f}");
    }
    let refs = |fx: &Fixture, dir: &str| fx.git_stdout(["-C", dir, "for-each-ref", "refs/bisect/"]);
    assert_eq!(refs(&fx, "../lib"), refs(&fx, "."));
    assert_eq!(
        repo.bisect_terms(),
        Some(("bad".to_owned(), "good".to_owned()))
    );

    // Reset removes the state on both sides.
    let fx = fx.git(["bisect", "reset"]);
    repo.bisect_reset().unwrap();
    assert!(!lib.join(".git/BISECT_LOG").exists());
    assert_eq!(refs(&fx, "../lib"), refs(&fx, "."));
    assert_eq!(repo.bisect_terms(), None);
}

#[test]
fn bisect_terms_skip_and_waiting_like_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let first = rev(&fx, "main~11");
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git([
        "bisect",
        "start",
        "--no-checkout",
        "--term-new=broken",
        "--term-old=fine",
    ]);
    let step = repo
        .bisect_start(&BisectOptions::new().terms("broken", "fine"))
        .unwrap();
    assert!(
        matches!(&step, BisectStep::Waiting { status } if status.contains("'fine' and 'broken'")),
        "{step:?}"
    );
    let fx = fx.git(["bisect", "broken", "HEAD"]);
    let step = repo.bisect_mark(BisectMark::New, &["HEAD"]).unwrap();
    assert!(matches!(step, BisectStep::Waiting { .. }), "{step:?}");
    let mut fx = fx.git(["bisect", "fine", &first]);
    let mut step = repo.bisect_mark(BisectMark::Old, &[&first]).unwrap();
    // Skip the first commit offered, then go on.
    let c = commit_of(&step).unwrap();
    assert_eq!(format!("{c}\n"), read(&fx.work_dir(), ".git/BISECT_HEAD"));
    fx = fx.git(["bisect", "skip", &c.to_hex()]);
    step = repo.bisect_mark(BisectMark::Skip, &[c.to_hex()]).unwrap();
    let c = commit_of(&step).unwrap();
    assert_eq!(format!("{c}\n"), read(&fx.work_dir(), ".git/BISECT_HEAD"));
    for f in [".git/BISECT_LOG", ".git/BISECT_TERMS"] {
        assert_eq!(read(&lib, f), read(&fx.work_dir(), f), "{f}");
    }

    // git continues the library's bisection.
    let out = fx.git_output(["-C", "../lib", "bisect", "log"]);
    assert!(out.status.success());
    assert_eq!(out.stdout, read(&lib, ".git/BISECT_LOG").into_bytes());
}

#[test]
fn bisect_with_checkout_like_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let first = rev(&fx, "main~11");
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["bisect", "start", "HEAD", &first]);
    let step = repo
        .bisect_start(&BisectOptions::new().bad("HEAD").good(&first).checkout(true))
        .unwrap();
    let c = commit_of(&step).unwrap();
    assert_eq!(c.to_hex(), rev(&fx, "HEAD"));
    assert_eq!(repo.head().unwrap().id(), Some(c));
    let both = |fx: &Fixture, args: &[&str]| {
        let mut lib = vec!["-C", "../lib"];
        lib.extend_from_slice(args);
        (fx.git_stdout(lib), fx.git_stdout(args.to_vec()))
    };
    let (a, b) = both(&fx, &["status", "--porcelain"]);
    assert_eq!(a, b);
    assert_eq!(
        read(&lib, ".git/BISECT_LOG"),
        read(&fx.work_dir(), ".git/BISECT_LOG")
    );

    let fx = fx.git(["bisect", "reset"]);
    repo.bisect_reset().unwrap();
    for args in [&["symbolic-ref", "HEAD"][..], &["status", "--porcelain"]] {
        let (a, b) = both(&fx, args);
        assert_eq!(a, b, "{args:?}");
    }
}

#[test]
fn bisect_errors() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    // No bisection yet.
    let err = repo.bisect_mark(BisectMark::New, &["HEAD"]).unwrap_err();
    assert!(matches!(err, Error::Refused { .. }), "{err:?}");
    // A commit both new and old.
    repo.bisect_start(&BisectOptions::new()).unwrap();
    repo.bisect_mark(BisectMark::New, &["HEAD"]).unwrap();
    let err = repo.bisect_mark(BisectMark::Old, &["HEAD"]).unwrap_err();
    assert!(
        matches!(&err, Error::Refused { message, .. } if message.contains("was both")),
        "{err:?}"
    );
    // Terms git refuses.
    let err = repo
        .bisect_start(&BisectOptions::new().terms("skip", "old"))
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
}

/// `git bisect visualize --format=%H` lists what `bisect_visualize`
/// yields, at every stage of a bisection limited to paths and not.
#[test]
fn visualize_lists_the_commits_still_in_question() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx, &fx.work_dir());
    let ours = |options: &rgit::LogOptions| -> String {
        repo.bisect_visualize(options)
            .unwrap()
            .map(|c| format!("{}\n", c.unwrap().id))
            .collect()
    };
    let git = |args: &[&str]| -> String {
        let mut a = vec!["bisect", "visualize", "--format=%H"];
        a.extend_from_slice(args);
        String::from_utf8(fx.git_stdout(a)).unwrap()
    };
    assert!(matches!(
        repo.bisect_visualize(&rgit::LogOptions::new()),
        Err(Error::Refused { .. })
    ));
    let check = |label: &str| {
        assert_eq!(ours(&rgit::LogOptions::new()), git(&[]), "{label}");
        assert_eq!(
            ours(&rgit::LogOptions::new().max_count(3)),
            git(&["-n", "3"]),
            "{label} -n 3"
        );
    };
    // git shows nothing and exits with 1 until both kinds are marked.
    let waiting = |label: &str| {
        let git = fx.git_output(["bisect", "visualize", "--format=%H"]);
        assert_eq!(git.status.code(), Some(1), "{label}");
        assert!(git.stdout.is_empty(), "{label}");
        assert!(
            matches!(
                repo.bisect_visualize(&rgit::LogOptions::new()),
                Err(Error::Refused { .. })
            ),
            "{label}"
        );
    };
    let _ = fx.git_output(["bisect", "start"]);
    waiting("started");
    let _ = fx.git_output(["bisect", "bad", "main"]);
    waiting("bad");
    let _ = fx.git_output(["bisect", "good", "main~9"]);
    check("bad and good");
    let _ = fx.git_output(["bisect", "good"]);
    check("two good");
    let _ = fx.git_output(["bisect", "reset"]);
    let _ = fx.git_output(["bisect", "start", "main", "main~9", "--", "n8", "s"]);
    check("paths");
    // (`git bisect visualize -- s` would take `--bisect` as a path.)
    assert_eq!(
        ours(&rgit::LogOptions::new().path("s")),
        String::from_utf8(fx.git_stdout(["log", "--format=%H", "--bisect", "--", "s"])).unwrap(),
        "extra path"
    );
}

/// Limited to a path that changes only on the side branch merged at the
/// end: the commits history simplification hides stay in the search
/// without counting, as in git (the commit to test, the log with the
/// possible first bad commits when only skipped ones are left).
#[test]
fn paths_changed_only_on_a_merged_branch_like_git() {
    for skip_first in [false, true] {
        let fx = history();
        if fx.is_skipped() {
            return;
        }
        let good = rev(&fx, "main^1~9");
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let fx = fx.git(["bisect", "start", "--no-checkout", "HEAD", &good, "--", "s"]);
        let mut step = repo
            .bisect_start(&BisectOptions::new().bad("HEAD").good(&good).paths(["s"]))
            .unwrap();
        let mut rounds = 0;
        while let Some(c) = commit_of(&step) {
            let expected = read(&fx.work_dir(), ".git/BISECT_HEAD");
            assert_eq!(format!("{c}\n"), expected, "round {rounds}");
            let hex = c.to_hex();
            let (word, mark) = if skip_first && rounds == 0 {
                ("skip", BisectMark::Skip)
            } else {
                ("bad", BisectMark::New)
            };
            // (git exits with 2 when only skipped commits are left.)
            let _ = fx.git_output(["bisect", word, &hex]);
            step = repo.bisect_mark(mark, &[&hex]).unwrap();
            rounds += 1;
            assert!(rounds < 10);
        }
        assert!(rounds > 0);
        for f in [".git/BISECT_LOG", ".git/BISECT_NAMES"] {
            assert_eq!(
                read(&lib, f),
                read(&fx.work_dir(), f),
                "{f} skip={skip_first}"
            );
        }
    }
}
