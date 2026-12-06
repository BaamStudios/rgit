// SPDX-License-Identifier: MIT
//! `git am` ([`Repository::am`] with continue, skip and abort) and the
//! apply back end of rebase ([`RebaseOptions::apply_backend`]) against
//! the reference `git` (#587). Author, committer and dates are the same
//! on both sides, so the commits must have the same ids.

use std::path::{Path, PathBuf};

use rgit::{
    AmOptions, AmOutcome, MapEnv, OpenOptions, Operation, RebaseOptions, RebaseOutcome, Repository,
    SequenceOutcome,
};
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
        &["log", "-g", "--format=%H %gs", "HEAD"],
    ] {
        let [lib, git] = both(fx, args);
        assert_eq!(lib, git, "git {args:?}");
    }
    let git = fx.work_dir();
    for f in state_files {
        assert_eq!(read(lib, f), read(&git, f), "{f}");
    }
}

/// `main` and `topic` fork from `base`; `topic` has two commits, the
/// second of which conflicts with `main` when `conflict`.
fn chain(conflict: bool) -> Fixture {
    let second = if conflict {
        "1\n2\n3 topic\n"
    } else {
        "1\n2\n3\n"
    };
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
        .git(["commit", "-q", "-m", "topic one", "-m", "With a body."])
        .tick()
        .write("a.txt", second)
        .write("f1.txt", "two\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "topic two"])
        .tick()
        .write("f2.txt", "three\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "topic three"])
        .tick()
}

/// The topic commits as an mbox, with `main` checked out on both sides.
fn mailbox(conflict: bool) -> Option<(Fixture, PathBuf, Vec<u8>)> {
    let fx = chain(conflict);
    if fx.is_skipped() {
        return None;
    }
    let mbox = fx.git_stdout(["format-patch", "--stdout", "main..topic"]);
    let fx = fx.git(["switch", "-q", "main"]).tick();
    let lib = copy(&fx);
    Some((fx, lib, mbox))
}

/// Runs git, which may stop (a conflict).
fn may_fail(fx: Fixture, args: &[&str]) -> Fixture {
    let _ = fx.git_output(args.to_vec());
    fx
}

fn git_am(fx: Fixture, args: &[&str], mbox: &[u8]) -> Fixture {
    let path = fx.work_dir().parent().unwrap().join("series.mbox");
    std::fs::write(&path, mbox).unwrap();
    let mut all = vec!["am", "-q"];
    all.extend_from_slice(args);
    let p = path.to_string_lossy().into_owned();
    all.push(&p);
    let _ = fx.git_output(all.clone());
    fx
}

#[test]
fn am_applies_a_mailbox_like_git() {
    let Some((fx, lib, mbox)) = mailbox(false) else {
        return;
    };
    let repo = open(&fx, &lib);
    let outcome = repo.am(&mbox, &AmOptions::new().signoff(true)).unwrap();
    assert!(matches!(outcome, AmOutcome::Applied { .. }), "{outcome:?}");
    assert_eq!(repo.operation(), None);
    let fx = git_am(fx, &["--signoff"], &mbox);
    assert_same(&fx, &lib, &["a.txt", "f0.txt", "f1.txt", "f2.txt"]);
    let [l, g] = both(&fx, &["log", "--format=%an %ae %ad %s%n%b", "-3"]);
    assert_eq!(l, g);
}

#[test]
fn am_three_way_conflict_continue_like_git() {
    let Some((fx, lib, mbox)) = mailbox(true) else {
        return;
    };
    let repo = open(&fx, &lib);
    let outcome = repo.am(&mbox, &AmOptions::new().three_way(true)).unwrap();
    let AmOutcome::Conflicts {
        patch,
        subject,
        conflicts,
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_eq!((patch, subject.as_str()), (2, "topic two"));
    assert_eq!(conflicts.len(), 1);
    assert_eq!(repo.operation(), Some(Operation::Am));
    let fx = git_am(fx, &["-3"], &mbox);
    assert_same(
        &fx,
        &lib,
        &[
            "a.txt",
            "f1.txt",
            ".git/rebase-apply/next",
            ".git/rebase-apply/last",
            ".git/rebase-apply/final-commit",
            ".git/rebase-apply/author-script",
            ".git/rebase-apply/threeway",
        ],
    );

    // Resolved on both sides, then continued.
    let fx = fx.write("a.txt", "1\n2\n3 both\n");
    std::fs::write(lib.join("a.txt"), "1\n2\n3 both\n").unwrap();
    in_lib(&fx, &["add", "a.txt"]);
    let fx = fx.git(["add", "a.txt"]);
    let outcome = repo.am_continue(&AmOptions::new()).unwrap();
    assert!(matches!(outcome, AmOutcome::Applied { .. }), "{outcome:?}");
    let fx = fx.git(["am", "-q", "--continue"]);
    assert_same(&fx, &lib, &["a.txt", "f1.txt", "f2.txt"]);
}

#[test]
fn am_skip_and_abort_like_git() {
    let Some((fx, lib, mbox)) = mailbox(true) else {
        return;
    };
    let repo = open(&fx, &lib);
    // Without -3 the second patch does not apply.
    let outcome = repo.am(&mbox, &AmOptions::new()).unwrap();
    assert!(
        matches!(outcome, AmOutcome::Failed { patch: 2, .. }),
        "{outcome:?}"
    );
    let fx = git_am(fx, &[], &mbox);
    assert_same(&fx, &lib, &["a.txt", ".git/rebase-apply/next"]);

    let outcome = repo.am_skip(&AmOptions::new()).unwrap();
    assert!(matches!(outcome, AmOutcome::Applied { .. }), "{outcome:?}");
    let fx = fx.git(["am", "-q", "--skip"]);
    assert_same(&fx, &lib, &["a.txt", "f1.txt", "f2.txt"]);

    // A new session, stopped and aborted: back to where it started.
    let fx = fx.tick();
    let repo = open(&fx, &lib);
    in_lib(&fx, &["reset", "-q", "--hard", "main@{1}"]);
    let fx = fx.git(["reset", "-q", "--hard", "main@{1}"]);
    let outcome = repo.am(&mbox, &AmOptions::new()).unwrap();
    assert!(matches!(outcome, AmOutcome::Failed { .. }), "{outcome:?}");
    repo.abort_operation().unwrap();
    assert_eq!(repo.operation(), None);
    let fx = git_am(fx, &[], &mbox).git(["am", "--abort"]);
    assert_same(&fx, &lib, &["a.txt", "f0.txt", "f1.txt"]);
}

#[test]
fn am_refuses_a_dirty_index_and_an_unknown_format() {
    let Some((fx, lib, mbox)) = mailbox(false) else {
        return;
    };
    let repo = open(&fx, &lib);
    assert!(matches!(
        repo.am(b"not a mail\n", &AmOptions::new()),
        Err(rgit::Error::InvalidArgument { .. })
    ));
    std::fs::write(lib.join("a.txt"), "staged\n").unwrap();
    in_lib(&fx, &["add", "a.txt"]);
    match repo.am(&mbox, &AmOptions::new()) {
        Err(rgit::Error::Conflict { paths, .. }) => assert_eq!(paths, ["a.txt"]),
        other => panic!("{other:?}"),
    }
    assert_eq!(repo.operation(), None);
}

#[test]
fn rebase_apply_backend_like_git() {
    let fx = chain(false);
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let outcome = repo
        .rebase(&RebaseOptions::new("main").apply_backend(true))
        .unwrap();
    assert!(
        matches!(outcome, RebaseOutcome::Rebased { .. }),
        "{outcome:?}"
    );
    let fx = fx.git(["rebase", "-q", "--apply", "main"]);
    assert_same(&fx, &lib, &["a.txt", "f0.txt", "f1.txt", "f2.txt"]);
    let [l, g] = both(&fx, &["log", "--format=%an %ad %cn %cd %s%n%b", "-4"]);
    assert_eq!(l, g);
}

#[test]
fn rebase_apply_backend_stop_continue_like_git() {
    let fx = chain(true);
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let outcome = repo
        .rebase(&RebaseOptions::new("main").apply_backend(true))
        .unwrap();
    let RebaseOutcome::Conflicts { commit, conflicts } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(commit, repo.rev_parse("topic~1").unwrap());
    assert_eq!(repo.operation(), Some(Operation::Rebase));
    let fx = may_fail(fx, &["rebase", "-q", "--apply", "main"]);
    assert_same(
        &fx,
        &lib,
        &[
            "a.txt",
            ".git/rebase-apply/head-name",
            ".git/rebase-apply/onto",
            ".git/rebase-apply/orig-head",
            ".git/rebase-apply/original-commit",
            ".git/rebase-apply/rewritten",
            ".git/rebase-apply/next",
            ".git/rebase-apply/rebasing",
        ],
    );

    let fx = fx.write("a.txt", "1\n2\n3 both\n");
    std::fs::write(lib.join("a.txt"), "1\n2\n3 both\n").unwrap();
    in_lib(&fx, &["add", "a.txt"]);
    let fx = fx.git(["add", "a.txt"]);
    let outcome = repo.continue_operation().unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let fx = fx.git(["rebase", "--continue"]);
    assert_same(&fx, &lib, &["a.txt", "f1.txt", "f2.txt"]);
}

#[test]
fn rebase_apply_backend_skip_and_abort_like_git() {
    let fx = chain(true);
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    repo.rebase(&RebaseOptions::new("main").apply_backend(true))
        .unwrap();
    let outcome = repo.skip_operation().unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    let fx = may_fail(fx, &["rebase", "-q", "--apply", "main"]).git(["rebase", "--skip"]);
    assert_same(&fx, &lib, &["a.txt", "f1.txt", "f2.txt"]);

    // Again from the old topic, aborted.
    let fx = fx.tick();
    let repo = open(&fx, &lib);
    in_lib(&fx, &["reset", "-q", "--hard", "topic@{1}"]);
    let fx = fx.git(["reset", "-q", "--hard", "topic@{1}"]);
    repo.rebase(&RebaseOptions::new("main").apply_backend(true))
        .unwrap();
    repo.abort_operation().unwrap();
    let fx = may_fail(fx, &["rebase", "-q", "--apply", "main"]).git(["rebase", "--abort"]);
    assert_same(&fx, &lib, &["a.txt", "f1.txt"]);
}

#[test]
fn rebase_apply_backend_refuses_a_todo_list() {
    let fx = chain(false);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx, &fx.work_dir());
    assert!(matches!(
        repo.rebase(
            &RebaseOptions::new("main")
                .apply_backend(true)
                .autosquash(true)
        ),
        Err(rgit::Error::InvalidArgument { .. })
    ));
}
