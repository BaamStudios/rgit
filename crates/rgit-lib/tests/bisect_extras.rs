// SPDX-License-Identifier: MIT
//! Bisecting with pathspecs, `bisect_run` (a test callback),
//! `bisect_replay` and `--reset-when-found` against the reference `git`
//! (#587).

use std::path::{Path, PathBuf};

use rgit::{
    BisectMark, BisectOptions, BisectStep, BisectVerdict, ObjectId, Repository, ResetWhenFound,
};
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

fn same_state(fx: &Fixture, lib: &Path) {
    for f in [
        ".git/BISECT_LOG",
        ".git/BISECT_START",
        ".git/BISECT_TERMS",
        ".git/BISECT_NAMES",
        ".git/BISECT_HEAD",
    ] {
        assert_eq!(read(lib, f), read(&fx.work_dir(), f), "{f}");
    }
    let refs = |dir: &str| fx.git_stdout(["-C", dir, "for-each-ref", "refs/bisect/"]);
    assert_eq!(refs("../lib"), refs("."));
    let head = |dir: &str| fx.git_output(["-C", dir, "rev-parse", "HEAD"]).stdout;
    assert_eq!(head("../lib"), head("."));
}

/// Whether `f` says `bad` in `commit` (read with the library).
fn lib_is_bad(repo: &Repository, commit: ObjectId) -> bool {
    let blob = repo.rev_parse(format!("{commit}:f")).unwrap();
    let mut text = String::new();
    std::io::Read::read_to_string(&mut repo.blob_reader(&blob).unwrap(), &mut text).unwrap();
    text.starts_with("bad")
}

#[test]
fn paths_like_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let first = rev(&fx, "main~11");
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let paths = ["f", "n2", "n6", "n8", "n9"];
    let mut args = vec![
        "bisect",
        "start",
        "--no-checkout",
        "HEAD",
        first.as_str(),
        "--",
    ];
    args.extend(paths);
    let mut fx = fx.git(args);
    let mut step = repo
        .bisect_start(&BisectOptions::new().bad("HEAD").good(&first).paths(paths))
        .unwrap();
    same_state(&fx, &lib);
    let mut rounds = 0;
    while let BisectStep::Test { commit, .. } | BisectStep::MergeBase { commit } = step {
        let hex = commit.to_hex();
        let bad = lib_is_bad(&repo, commit);
        fx = fx.git(["bisect", if bad { "bad" } else { "good" }, &hex]);
        let mark = if bad {
            BisectMark::New
        } else {
            BisectMark::Old
        };
        step = repo.bisect_mark(mark, &[&hex]).unwrap();
        same_state(&fx, &lib);
        rounds += 1;
        assert!(rounds < 10);
    }
    assert!(matches!(step, BisectStep::Found { .. }), "{step:?}");
}

#[test]
fn run_like_git() {
    if cfg!(windows) {
        return;
    }
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let first = rev(&fx, "main~11");
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["bisect", "start", "HEAD", &first]).git([
        "bisect",
        "run",
        "sh",
        "-c",
        "grep -q good f",
    ]);
    repo.bisect_start(&BisectOptions::new().bad("HEAD").good(&first).checkout(true))
        .unwrap();
    let mut tested = Vec::new();
    let step = repo
        .bisect_run(|commit, dir| {
            tested.push(commit);
            let text = std::fs::read_to_string(dir.join("f")).unwrap();
            if text.starts_with("good") {
                BisectVerdict::Old
            } else {
                BisectVerdict::New
            }
        })
        .unwrap();
    assert!(
        matches!(step, BisectStep::Found { commit } if commit.to_hex() == rev(&fx, "main~5")),
        "{step:?}"
    );
    assert!(!tested.is_empty());
    same_state(&fx, &lib);
}

#[test]
fn reset_when_found_like_git() {
    if cfg!(windows) {
        return;
    }
    for (place, flag) in [
        (ResetWhenFound::Original, "--reset-when-found"),
        (ResetWhenFound::Found, "--reset-when-found=found"),
    ] {
        let fx = history();
        if fx.is_skipped() {
            return;
        }
        let first = rev(&fx, "main~11");
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let fx = fx.git(["bisect", "start", flag, "HEAD", &first]).git([
            "bisect",
            "run",
            "sh",
            "-c",
            "grep -q good f",
        ]);
        repo.bisect_start(
            &BisectOptions::new()
                .bad("HEAD")
                .good(&first)
                .checkout(true)
                .reset_when_found(place),
        )
        .unwrap();
        let step = repo
            .bisect_run(|c, _| {
                if lib_is_bad(&repo, c) {
                    BisectVerdict::New
                } else {
                    BisectVerdict::Old
                }
            })
            .unwrap();
        assert!(matches!(step, BisectStep::Found { .. }), "{step:?}");
        let reflog = |dir: &str| fx.git_output(["-C", dir, "reflog", "-1"]).stdout;
        assert_eq!(reflog("../lib"), reflog("."), "{flag}");
        same_state(&fx, &lib);
        let sym = |dir: &str| {
            fx.git_output(["-C", dir, "symbolic-ref", "-q", "HEAD"])
                .stdout
        };
        assert_eq!(sym("../lib"), sym("."), "{flag}");
    }
    // Only with a checkout.
    let fx = history();
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let err = repo
        .bisect_start(&BisectOptions::new().reset_when_found(ResetWhenFound::Found))
        .unwrap_err();
    assert!(
        matches!(err, rgit::Error::InvalidArgument { .. }),
        "{err:?}"
    );
}

#[test]
fn replay_like_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let first = rev(&fx, "main~11");
    let mid = rev(&fx, "main~3");
    // A log of two marks, made by git.
    let fx = fx
        .git(["bisect", "start", "--no-checkout", "HEAD", &first])
        .git(["bisect", "bad", &mid])
        .git(["bisect", "skip", "HEAD~1"]);
    let log = std::fs::read(fx.work_dir().join(".git/BISECT_LOG")).unwrap();
    let fx = fx.git(["bisect", "reset"]);
    let logfile = fx.home_dir().join("bisect.log");
    std::fs::write(&logfile, &log).unwrap();
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["bisect", "replay", logfile.to_str().unwrap()]);
    let step = repo.bisect_replay(&log).unwrap();
    assert!(matches!(step, BisectStep::Test { .. }), "{step:?}");
    same_state(&fx, &lib);

    let err = repo
        .bisect_replay(b"git bisect frobnicate HEAD\n")
        .unwrap_err();
    assert!(
        matches!(err, rgit::Error::InvalidArgument { .. }),
        "{err:?}"
    );
}
