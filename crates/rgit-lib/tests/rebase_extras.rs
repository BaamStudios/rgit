// SPDX-License-Identifier: MIT
//! Rebase with `--root`, `--fork-point`, `--update-refs`, the `patch`
//! file of a stopped pick and octopus `merge` commands in the todo list,
//! against the reference `git` (#587). Author, committer and dates are
//! the same on both sides, so the commits must have the same ids.

use std::path::{Path, PathBuf};

use rgit::{MapEnv, OpenOptions, RebaseOptions, RebaseOutcome, Repository};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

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
                assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
            }
        }
    }
    let to = fx.work_dir().parent().unwrap().join("lib");
    let _ = std::fs::remove_dir_all(&to);
    walk(&fx.work_dir(), &to);
    to
}

/// The library on `dir`, with the identities and the clock of the
/// fixture.
fn open(fx: &Fixture, dir: &Path) -> Repository {
    let date = format!("{} +0000", fx.time());
    let home = fx.home_dir();
    let env = MapEnv::new([
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("HOME", home.to_str().unwrap()),
        ("GIT_AUTHOR_NAME", AUTHOR_NAME),
        ("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL),
        ("GIT_AUTHOR_DATE", &date),
        ("GIT_COMMITTER_NAME", COMMITTER_NAME),
        ("GIT_COMMITTER_EMAIL", COMMITTER_EMAIL),
        ("GIT_COMMITTER_DATE", &date),
        ("TZ", "UTC"),
    ]);
    OpenOptions::new().environment(env).open(dir).unwrap()
}

/// What git prints (and whether it succeeds) on both sides.
fn both(fx: &Fixture, args: &[&str]) -> [(bool, Vec<u8>); 2] {
    let mut lib = vec!["-C", "../lib"];
    lib.extend_from_slice(args);
    let a = fx.git_output(lib);
    let b = fx.git_output(args.to_vec());
    [
        (a.status.success(), a.stdout),
        (b.status.success(), b.stdout),
    ]
}

fn in_lib(fx: &Fixture, args: &[&str]) {
    let mut all = vec!["-C", "../lib"];
    all.extend_from_slice(args);
    let out = fx.git_output(all);
    assert!(out.status.success(), "git {args:?}");
}

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read(dir.join(rel))
        .ok()
        .map(|d| String::from_utf8(d).unwrap())
}

/// The same commits, refs, index, files and state on both sides.
fn assert_same(fx: &Fixture, lib: &Path, state_files: &[&str]) {
    for args in [
        &["log", "--all", "--format=%H %P %s"][..],
        &["for-each-ref", "--format=%(refname) %(objectname)"],
        &["rev-parse", "HEAD"],
        &["ls-files", "-s"],
        &["status", "--porcelain"],
        &["symbolic-ref", "-q", "HEAD"],
    ] {
        let [lib, git] = both(fx, args);
        assert_eq!(lib, git, "git {args:?}");
    }
    let git = fx.work_dir();
    for f in state_files {
        assert_eq!(read(lib, f), read(&git, f), "{f}");
    }
}

/// `main` and `topic` fork from `base`; `topic` has two commits.
fn chain() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "1\n2\n3\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .git(["branch", "topic"])
        .write("a.txt", "1\n2\n3 main\n")
        .git(["commit", "-q", "-am", "main change"])
        .tick()
        .git(["switch", "-q", "topic"])
        .write("f0.txt", "one\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "topic one"])
        .tick()
        .git(["branch", "mid"])
        .write("f1.txt", "two\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "topic two"])
        .tick()
}

fn rebased(outcome: &RebaseOutcome) {
    assert!(
        matches!(outcome, RebaseOutcome::Rebased { .. }),
        "{outcome:?}"
    );
}

#[test]
fn rebase_root_like_git() {
    let fx = chain();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);

    // --root --onto main: base is already in main, the topic commits
    // are not.
    let outcome = repo
        .rebase(&RebaseOptions::upstream_branch().root(true).onto("main"))
        .unwrap();
    rebased(&outcome);
    let fx = fx.git(["rebase", "-q", "--root", "--onto", "main"]);
    assert_same(&fx, &lib, &["f0.txt", "f1.txt"]);

    // --root alone: everything replayed from a new root.
    let fx = fx.tick();
    let repo = open(&fx, &lib);
    let outcome = repo
        .rebase(&RebaseOptions::upstream_branch().root(true))
        .unwrap();
    rebased(&outcome);
    let fx = fx.git(["rebase", "-q", "--root"]);
    assert_same(&fx, &lib, &["a.txt", "f0.txt"]);
}

#[test]
fn rebase_fork_point_like_git() {
    // main had "dropped" when topic forked; it was rewritten away.
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "1\n2\n3\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .write("d.txt", "dropped\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "dropped"])
        .tick()
        .git(["switch", "-q", "-c", "topic"])
        .write("t.txt", "topic\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "topic"])
        .tick()
        .git(["switch", "-q", "main"])
        .git(["reset", "-q", "--hard", "HEAD~1"])
        .write("a.txt", "1\n2\n3 main\n")
        .git(["commit", "-q", "-am", "main change"])
        .tick()
        .git(["switch", "-q", "topic"])
        .git(["config", "branch.topic.remote", "."])
        .git(["config", "branch.topic.merge", "refs/heads/main"]);
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);

    // An explicit upstream with --fork-point: "dropped" stays dropped.
    let outcome = repo
        .rebase(&RebaseOptions::new("main").fork_point(true))
        .unwrap();
    rebased(&outcome);
    let fx = fx.git(["rebase", "-q", "--fork-point", "main"]);
    assert_same(&fx, &lib, &["d.txt", "t.txt"]);
    assert!(!lib.join("d.txt").exists());

    // Back, then the configured upstream (fork point by default).
    let fx = fx.git(["reset", "-q", "--hard", "topic@{2}"]).tick();
    in_lib(&fx, &["reset", "-q", "--hard", "topic@{2}"]);
    let repo = open(&fx, &lib);
    let outcome = repo.rebase(&RebaseOptions::upstream_branch()).unwrap();
    rebased(&outcome);
    let fx = fx.git(["rebase", "-q"]);
    assert_same(&fx, &lib, &["d.txt", "t.txt"]);

    // --no-fork-point replays "dropped" again.
    let fx = fx.git(["reset", "-q", "--hard", "topic@{4}"]).tick();
    in_lib(&fx, &["reset", "-q", "--hard", "topic@{4}"]);
    let repo = open(&fx, &lib);
    let outcome = repo
        .rebase(&RebaseOptions::upstream_branch().fork_point(false))
        .unwrap();
    rebased(&outcome);
    let fx = fx.git(["rebase", "-q", "--no-fork-point"]);
    assert_same(&fx, &lib, &["d.txt", "t.txt"]);
    assert!(lib.join("d.txt").exists());
}

#[test]
fn rebase_update_refs_like_git() {
    let fx = chain();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let options = RebaseOptions::new("main").update_refs(true);
    let todo = repo.rebase_todo(&options).unwrap();
    assert!(
        todo.commands()
            .contains(&rgit::RebaseCommand::UpdateRef("refs/heads/mid".into())),
        "{todo:?}"
    );
    rebased(&repo.rebase(&options).unwrap());
    let fx = fx.git(["rebase", "-q", "--update-refs", "main"]);
    assert_same(&fx, &lib, &[]);
    let [lib_log, git_log] = both(&fx, &["reflog", "-1", "--format=%gs", "mid"]);
    assert_eq!(lib_log, git_log);
}

#[test]
fn rebase_writes_the_patch_of_a_stop_like_git() {
    let fx = chain()
        .git(["switch", "-q", "-c", "clash", "main~1"])
        .write("a.txt", "1\n2\n3 clash\n")
        .git(["commit", "-q", "-am", "clash change"])
        .tick();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let outcome = repo.rebase(&RebaseOptions::new("main")).unwrap();
    assert!(
        matches!(outcome, RebaseOutcome::Conflicts { .. }),
        "{outcome:?}"
    );
    let out = fx.git_output(["rebase", "main"]);
    assert!(!out.status.success());
    assert_same(
        &fx,
        &lib,
        &[".git/rebase-merge/patch", ".git/rebase-merge/stopped-sha"],
    );
    assert!(read(&lib, ".git/rebase-merge/patch").is_some());
}

#[test]
fn rebase_octopus_merge_like_git() {
    let fx = chain()
        .git(["switch", "-q", "-c", "b1", "topic"])
        .write("b1.txt", "b1\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "b1"])
        .tick()
        .git(["switch", "-q", "-c", "b2", "topic"])
        .write("b2.txt", "b2\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "b2"])
        .tick()
        .git(["switch", "-q", "topic"])
        .write("f2.txt", "three\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "topic three"])
        .tick()
        .git(["merge", "-q", "-m", "octopus", "b1", "b2"])
        .tick()
        .git(["branch", "-D", "b1", "b2"]);
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let options = RebaseOptions::new("main").rebase_merges(false);
    let todo = repo.rebase_todo(&options).unwrap();
    assert!(
        todo.commands().iter().any(|c| matches!(
            c,
            rgit::RebaseCommand::Merge { heads, .. } if heads.len() == 2
        )),
        "{todo:?}"
    );
    rebased(&repo.rebase(&options).unwrap());
    let fx = fx.git(["rebase", "-q", "--rebase-merges", "main"]);
    assert_same(&fx, &lib, &["b1.txt", "b2.txt"]);
}
