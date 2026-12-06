// SPDX-License-Identifier: MIT
//! Merge, cherry-pick, revert and rebase of the library against the
//! reference `git`: each test builds a repository with git, copies it,
//! runs the operation with git in one copy and with the library in the
//! other, and compares the commits, the index, the files and the state
//! files. Author, committer and dates are the same on both sides, so the
//! commits must have the same ids.

use std::path::{Path, PathBuf};

use rgit::{
    Error, FastForward, FixupMessage, MapEnv, MergeOptions, MergeOutcome, OpenOptions, Operation,
    PickEmpty, PickOptions, RebaseCallbacks, RebaseCommand, RebaseOptions, RebaseOutcome,
    RebaseTodo, Repository, SequenceOutcome,
};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

/// A copy of the fixture's work tree next to it (`../lib`), for the
/// library to work on.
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

/// git's output in the library's copy.
fn in_lib(fx: &Fixture, args: &[&str]) -> String {
    let mut all = vec!["-C", "../lib"];
    all.extend_from_slice(args);
    String::from_utf8(fx.git_stdout(all)).unwrap()
}

/// git's output in its own repository.
fn in_git(fx: &Fixture, args: &[&str]) -> String {
    String::from_utf8(fx.git_stdout(args.to_vec())).unwrap()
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

/// Runs git where a failure is expected (a merge that stops).
fn git_fails(fx: &Fixture, args: &[&str]) {
    let out = fx.git_output(args.to_vec());
    assert!(!out.status.success(), "git {args:?} succeeded");
}

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read(dir.join(rel))
        .ok()
        .map(|d| String::from_utf8(d).unwrap())
}

/// The same commits, index, files and state on both sides.
fn assert_same(fx: &Fixture, lib: &Path, state_files: &[&str]) {
    for args in [
        &["log", "--all", "--format=%H %P %s"][..],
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

/// Two branches from a common base: `main` changes `a.txt` at the end,
/// `topic` at the start (clean merge) and adds `t.txt`; `clash` changes
/// the end of `a.txt` differently (conflict).
fn branches() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write("a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .git(["branch", "topic"])
        .git(["branch", "clash"])
        .write("a.txt", "1\n2\n3\n4\n5\n6\n7\n8 main\n")
        .git(["commit", "-q", "-am", "main change"])
        .tick()
        .git(["switch", "-q", "topic"])
        .write("a.txt", "1 topic\n2\n3\n4\n5\n6\n7\n8\n")
        .git(["commit", "-q", "-am", "topic change"])
        .tick()
        .write("t.txt", "topic file\n")
        .git(["add", "t.txt"])
        .git(["commit", "-q", "-m", "topic file"])
        .tick()
        .git(["switch", "-q", "clash"])
        .write("a.txt", "1\n2\n3\n4\n5\n6\n7\n8 clash\n")
        .git(["commit", "-q", "-am", "clash change"])
        .tick()
        .git(["switch", "-q", "main"])
}

#[test]
fn merge_trees_matches_merge_tree() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx, &fx.work_dir());
    let id = |r: &str| repo.rev_parse(r).unwrap();
    let base = id("main~1");

    let clean = repo
        .merge_trees(base, id("main"), id("topic"), &MergeOptions::new())
        .unwrap();
    assert!(clean.is_clean());
    let git = in_git(&fx, &["merge-tree", "--write-tree", "main", "topic"]);
    assert_eq!(clean.tree.to_string(), git.trim());

    let options = MergeOptions::new().labels("main~1", "main", "clash");
    let merged = repo
        .merge_trees(base, id("main"), id("clash"), &options)
        .unwrap();
    assert_eq!(merged.conflicts.len(), 1);
    assert_eq!(merged.conflicts[0].path, "a.txt");
    assert!(merged.conflicts[0].base.is_some());
    let out = fx.git_output(["merge-tree", "--write-tree", "--name-only", "main", "clash"]);
    let git = String::from_utf8(out.stdout).unwrap();
    assert_eq!(merged.tree.to_string(), git.lines().next().unwrap());
    assert!(
        merged
            .messages
            .iter()
            .any(|m| m == "CONFLICT (content): Merge conflict in a.txt")
    );
    // Nothing else changed.
    assert_eq!(repo.operation(), None);
    assert!(repo.status(rgit::StatusOptions::new()).unwrap().is_clean());
}

#[test]
fn merge_fast_forward_and_commit_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);

    // A true merge with git's default message.
    let fx = fx.git(["merge", "-q", "--no-edit", "topic"]);
    let outcome = repo.merge("topic", &MergeOptions::new()).unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Merged { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["ORIG_HEAD", "a.txt", "t.txt"]);
    assert_eq!(
        in_lib(&fx, &["reflog", "-1", "--format=%gs"]),
        in_git(&fx, &["reflog", "-1", "--format=%gs"])
    );

    // Merging it again: already up to date.
    assert_eq!(
        repo.merge("topic", &MergeOptions::new()).unwrap(),
        MergeOutcome::UpToDate
    );

    // A fast-forward of a new branch.
    let fx = fx.git(["switch", "-q", "-c", "behind", "HEAD~1"]);
    in_lib(&fx, &["switch", "-q", "-c", "behind", "HEAD~1"]);
    let fx = fx.git(["merge", "-q", "main"]);
    let outcome = repo.merge("main", &MergeOptions::new()).unwrap();
    assert!(
        matches!(outcome, MergeOutcome::FastForward { from: Some(_), .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["ORIG_HEAD", "t.txt"]);
    assert_eq!(
        in_lib(&fx, &["reflog", "-1", "--format=%gs"]),
        in_git(&fx, &["reflog", "-1", "--format=%gs"])
    );
}

#[test]
fn merge_options_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);

    // --ff-only refuses a true merge and changes nothing.
    let err = repo
        .merge(
            "topic",
            &MergeOptions::new().fast_forward(FastForward::Only),
        )
        .unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }), "{err:?}");
    assert_eq!(err.to_string(), "Not possible to fast-forward, aborting.");

    // --no-commit stops before the commit; continuing commits.
    let fx = fx.git(["merge", "-q", "--no-commit", "topic"]);
    let outcome = repo
        .merge("topic", &MergeOptions::new().commit(false))
        .unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Staged { .. }),
        "{outcome:?}"
    );
    assert_eq!(repo.operation(), Some(Operation::Merge));
    assert_same(
        &fx,
        &lib,
        &[
            ".git/MERGE_HEAD",
            ".git/MERGE_MSG",
            ".git/MERGE_MODE",
            ".git/AUTO_MERGE",
        ],
    );
    let fx = fx.git(["merge", "--continue"]);
    let outcome = repo.continue_operation().unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &[".git/MERGE_HEAD", ".git/MERGE_MSG"]);
    assert_eq!(repo.operation(), None);

    // --no-ff with a message.
    let fx = fx.git(["switch", "-q", "-c", "two", "main~1"]).git([
        "merge",
        "-q",
        "--no-ff",
        "-m",
        "Join main",
        "main",
    ]);
    in_lib(&fx, &["switch", "-q", "-c", "two", "main~1"]);
    let outcome = repo
        .merge(
            "main",
            &MergeOptions::new()
                .fast_forward(FastForward::Never)
                .message("Join main"),
        )
        .unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Merged { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &[]);
}

#[test]
fn merge_conflicts_continue_and_abort_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);

    git_fails(&fx, &["merge", "-q", "clash"]);
    let outcome = repo.merge("clash", &MergeOptions::new()).unwrap();
    let MergeOutcome::Conflicts { conflicts } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, "a.txt");
    assert_eq!(repo.operation(), Some(Operation::Merge));
    let state = [
        "a.txt",
        ".git/MERGE_HEAD",
        ".git/MERGE_MSG",
        ".git/MERGE_MODE",
        ".git/AUTO_MERGE",
        ".git/ORIG_HEAD",
    ];
    assert_same(&fx, &lib, &state);

    // Not twice, and not past the conflicts.
    let err = repo.merge("topic", &MergeOptions::new()).unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }), "{err:?}");
    let err = repo.continue_operation().unwrap_err();
    assert!(
        matches!(err, Error::Conflict { ref paths, .. } if paths == &["a.txt"]),
        "{err:?}"
    );

    // Abort goes back.
    let fx = fx.git(["merge", "--abort"]);
    repo.abort_operation().unwrap();
    assert_same(&fx, &lib, &state);
    assert_eq!(repo.operation(), None);

    // Again, resolved this time.
    git_fails(&fx, &["merge", "-q", "clash"]);
    let fx = fx
        .write("a.txt", "resolved\n")
        .git(["add", "a.txt"])
        .git(["merge", "--continue"]);
    repo.merge("clash", &MergeOptions::new()).unwrap();
    std::fs::write(lib.join("a.txt"), "resolved\n").unwrap();
    in_lib(&fx, &["add", "a.txt"]);
    let outcome = repo.continue_operation().unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &state);
    assert_eq!(
        in_lib(&fx, &["log", "-1", "--format=%B"]),
        in_git(&fx, &["log", "-1", "--format=%B"])
    );
}

#[test]
fn merge_refuses_to_overwrite_local_changes() {
    let fx = branches().write("a.txt", "local\n");
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx, &fx.work_dir());
    let err = repo.merge("topic", &MergeOptions::new()).unwrap_err();
    let Error::Conflict { paths, .. } = &err else {
        panic!("{err:?}");
    };
    assert_eq!(paths, &["a.txt"]);
    assert_eq!(read(&fx.work_dir(), "a.txt").unwrap(), "local\n");
    assert_eq!(repo.operation(), None);
}

#[test]
fn cherry_pick_and_revert_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let id = |r: &str| repo.rev_parse(r).unwrap();

    // One commit.
    let fx = fx.git(["cherry-pick", "topic~1"]);
    let outcome = repo
        .cherry_pick(&[id("topic~1")], &PickOptions::new())
        .unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["a.txt"]);

    // With -x.
    let fx = fx.git(["cherry-pick", "-x", "topic"]);
    repo.cherry_pick(&[id("topic")], &PickOptions::new().record_origin(true))
        .unwrap();
    assert_same(&fx, &lib, &["t.txt"]);
    assert_eq!(
        in_lib(&fx, &["log", "-1", "--format=%B"]),
        in_git(&fx, &["log", "-1", "--format=%B"])
    );

    // A revert.
    let fx = fx.git(["revert", "--no-edit", "HEAD~1"]);
    repo.revert(&[id("HEAD~1")], &PickOptions::new()).unwrap();
    assert_same(&fx, &lib, &["a.txt"]);
    assert_eq!(
        in_lib(&fx, &["reflog", "-1", "--format=%gs"]),
        in_git(&fx, &["reflog", "-1", "--format=%gs"])
    );
}

/// The last commit message on both sides.
fn same_message(fx: &Fixture) {
    assert_eq!(
        in_lib(fx, &["log", "-1", "--format=%B"]),
        in_git(fx, &["log", "-1", "--format=%B"])
    );
}

#[test]
fn revert_mainline_and_reference_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["merge", "-q", "--no-ff", "-m", "merge topic", "topic"])
        .tick();
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let id = |r: &str| repo.rev_parse(r).unwrap();

    // A merge needs -m.
    git_fails(&fx, &["revert", "--no-edit", "HEAD"]);
    let err = repo.revert(&[id("HEAD")], &PickOptions::new()).unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }), "{err:?}");
    assert!(err.to_string().contains("no -m option"), "{err}");
    let err = repo
        .revert(&[id("HEAD")], &PickOptions::new().mainline(3))
        .unwrap_err();
    assert!(err.to_string().contains("does not have parent 3"), "{err}");

    // -m 1.
    let fx = fx.git(["revert", "--no-edit", "-m", "1", "HEAD"]);
    let outcome = repo
        .revert(&[id("HEAD")], &PickOptions::new().mainline(1))
        .unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["a.txt", "t.txt"]);
    same_message(&fx);

    // --reference and -s.
    let fx = fx.git(["revert", "--no-edit", "--reference", "-s", "HEAD~2"]);
    repo.revert(
        &[id("HEAD~2")],
        &PickOptions::new().reference(true).signoff(true),
    )
    .unwrap();
    assert_same(&fx, &lib, &["a.txt"]);
    same_message(&fx);
}

#[test]
fn cherry_pick_options_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["switch", "-q", "-c", "ahead"])
        .write("b.txt", "b\n")
        .git(["add", "b.txt"])
        .git(["commit", "-q", "-m", "ahead"])
        .tick()
        .git(["switch", "-q", "topic"])
        .write("u.txt", "u\n")
        .git(["add", "u.txt"])
        .git([
            "commit",
            "-q",
            "-m",
            "with trailer\n\nReviewed-by: R <r@example.com>",
        ])
        .tick()
        .git(["switch", "-q", "main"]);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let id = |r: &str| repo.rev_parse(r).unwrap();

    // --ff moves HEAD to the commit.
    let fx = fx.git(["cherry-pick", "--ff", "ahead"]);
    repo.cherry_pick(&[id("ahead")], &PickOptions::new().fast_forward(true))
        .unwrap();
    assert_same(&fx, &lib, &["b.txt"]);
    assert_eq!(id("HEAD"), id("ahead"));
    assert_eq!(
        in_lib(&fx, &["reflog", "-1", "--format=%gs"]),
        in_git(&fx, &["reflog", "-1", "--format=%gs"])
    );

    // -x after a trailer block, with -s.
    let fx = fx.git(["cherry-pick", "-x", "-s", "topic"]);
    repo.cherry_pick(
        &[id("topic")],
        &PickOptions::new().record_origin(true).signoff(true),
    )
    .unwrap();
    assert_same(&fx, &lib, &["u.txt"]);
    same_message(&fx);

    // --no-commit: index and work tree only, MERGE_MSG for the commit.
    let fx = fx.git(["cherry-pick", "-n", "topic~2"]);
    let outcome = repo
        .cherry_pick(&[id("topic~2")], &PickOptions::new().commit(false))
        .unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(
        &fx,
        &lib,
        &["a.txt", ".git/MERGE_MSG", ".git/CHERRY_PICK_HEAD"],
    );
    let fx = fx.git(["commit", "-q", "--no-edit"]);
    in_lib(&fx, &["commit", "-q", "--no-edit"]);
    assert_same(&fx, &lib, &[]);

    // The same change again: it is empty. git stops by default ...
    let state = [".git/CHERRY_PICK_HEAD", ".git/MERGE_MSG"];
    git_fails(&fx, &["cherry-pick", "topic~2"]);
    let outcome = repo
        .cherry_pick(&[id("topic~2")], &PickOptions::new())
        .unwrap();
    assert_eq!(
        outcome,
        SequenceOutcome::Empty {
            commit: id("topic~2")
        }
    );
    assert_same(&fx, &lib, &state);
    let fx = fx.git(["cherry-pick", "--skip"]);
    repo.skip_operation().unwrap();
    assert_same(&fx, &lib, &state);

    // ... drops it with --empty=drop ...
    let fx = fx.git(["cherry-pick", "--empty=drop", "topic~2"]);
    repo.cherry_pick(&[id("topic~2")], &PickOptions::new().empty(PickEmpty::Drop))
        .unwrap();
    assert_same(&fx, &lib, &state);

    // ... and commits it with --empty=keep.
    let fx = fx.git(["cherry-pick", "--empty=keep", "topic~2"]);
    repo.cherry_pick(&[id("topic~2")], &PickOptions::new().empty(PickEmpty::Keep))
        .unwrap();
    assert_same(&fx, &lib, &state);
    same_message(&fx);
}

#[test]
fn cherry_pick_sequence_stops_continues_and_aborts_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let id = |r: &str| repo.rev_parse(r).unwrap();
    let commits = [id("clash"), id("topic")];
    let state = [
        "a.txt",
        ".git/CHERRY_PICK_HEAD",
        ".git/MERGE_MSG",
        ".git/sequencer/todo",
        ".git/sequencer/head",
        ".git/sequencer/abort-safety",
    ];

    // The first one conflicts.
    git_fails(&fx, &["cherry-pick", "clash", "topic"]);
    let outcome = repo.cherry_pick(&commits, &PickOptions::new()).unwrap();
    let SequenceOutcome::Conflicts { commit, conflicts } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(commit, commits[0]);
    assert_eq!(conflicts[0].path, "a.txt");
    assert_eq!(repo.operation(), Some(Operation::CherryPick));
    assert_same(&fx, &lib, &state);

    // Abort.
    let fx = fx.git(["cherry-pick", "--abort"]);
    repo.abort_operation().unwrap();
    assert_same(&fx, &lib, &state);
    assert_eq!(repo.operation(), None);

    // Again; resolve and continue.
    git_fails(&fx, &["cherry-pick", "clash", "topic"]);
    let fx = fx
        .write("a.txt", "resolved\n")
        .git(["add", "a.txt"])
        .git(["cherry-pick", "--continue"]);
    repo.cherry_pick(&commits, &PickOptions::new()).unwrap();
    std::fs::write(lib.join("a.txt"), "resolved\n").unwrap();
    in_lib(&fx, &["add", "a.txt"]);
    let outcome = repo.continue_operation().unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &state);
}

#[test]
fn rebase_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);

    // Up to date.
    assert_eq!(
        repo.rebase(&RebaseOptions::new("main~1")).unwrap(),
        RebaseOutcome::UpToDate
    );

    // topic onto main: clean.
    let fx = fx
        .git(["switch", "-q", "topic"])
        .git(["rebase", "-q", "main"]);
    in_lib(&fx, &["switch", "-q", "topic"]);
    let outcome = repo.rebase(&RebaseOptions::new("main")).unwrap();
    assert!(
        matches!(outcome, RebaseOutcome::Rebased { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["a.txt", "t.txt", ".git/ORIG_HEAD"]);
    assert_eq!(
        in_lib(&fx, &["reflog", "-4", "--format=%gs"]),
        in_git(&fx, &["reflog", "-4", "--format=%gs"])
    );
    assert_eq!(
        in_lib(&fx, &["reflog", "-1", "--format=%gs", "topic"]),
        in_git(&fx, &["reflog", "-1", "--format=%gs", "topic"])
    );

    // A fast-forward: main is behind topic now.
    let fx = fx
        .git(["switch", "-q", "main"])
        .git(["rebase", "-q", "topic"]);
    in_lib(&fx, &["switch", "-q", "main"]);
    let outcome = repo.rebase(&RebaseOptions::new("topic")).unwrap();
    assert!(
        matches!(outcome, RebaseOutcome::FastForwarded { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["a.txt"]);
}

#[test]
fn rebase_conflicts_continue_skip_and_abort_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let state = [
        "a.txt",
        ".git/REBASE_HEAD",
        ".git/MERGE_MSG",
        ".git/rebase-merge/head-name",
        ".git/rebase-merge/onto",
        ".git/rebase-merge/orig-head",
        ".git/rebase-merge/git-rebase-todo",
        ".git/rebase-merge/done",
        ".git/rebase-merge/msgnum",
        ".git/rebase-merge/end",
        ".git/rebase-merge/message",
        ".git/rebase-merge/author-script",
        ".git/rebase-merge/stopped-sha",
    ];

    let fx = fx.git(["switch", "-q", "clash"]);
    in_lib(&fx, &["switch", "-q", "clash"]);
    git_fails(&fx, &["rebase", "main"]);
    let outcome = repo.rebase(&RebaseOptions::new("main")).unwrap();
    let RebaseOutcome::Conflicts { commit, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(commit, repo.rev_parse("clash").unwrap());
    assert_eq!(repo.operation(), Some(Operation::Rebase));
    assert_same(&fx, &lib, &state);

    // Abort.
    let fx = fx.git(["rebase", "--abort"]);
    repo.abort_operation().unwrap();
    assert_same(&fx, &lib, &state);

    // Skip the commit.
    git_fails(&fx, &["rebase", "main"]);
    let fx = fx.git(["rebase", "--skip"]);
    repo.rebase(&RebaseOptions::new("main")).unwrap();
    let outcome = repo.skip_operation().unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &state);

    // Resolve and continue.
    let fx = fx.git(["reset", "-q", "--hard", "ORIG_HEAD"]);
    in_lib(&fx, &["reset", "-q", "--hard", "ORIG_HEAD"]);
    git_fails(&fx, &["rebase", "main"]);
    let fx = fx
        .write("a.txt", "resolved\n")
        .git(["add", "a.txt"])
        .git(["rebase", "--continue"]);
    repo.rebase(&RebaseOptions::new("main")).unwrap();
    std::fs::write(lib.join("a.txt"), "resolved\n").unwrap();
    in_lib(&fx, &["add", "a.txt"]);
    let outcome = repo.continue_operation().unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &state);
}

#[test]
fn rebase_skips_commits_already_upstream_like_git() {
    // `main` got the change of "topic file" by a cherry-pick.
    let fx = branches()
        .git(["cherry-pick", "topic"])
        .tick()
        .git(["switch", "-q", "topic"]);
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let picked = repo.rev_parse("topic").unwrap();
    let todo = repo.rebase_todo(&RebaseOptions::new("main")).unwrap();
    assert_eq!(todo.skipped(), [picked]);
    assert_eq!(
        todo.commands(),
        [RebaseCommand::Pick(repo.rev_parse("topic~1").unwrap())]
    );

    let fx = fx.git(["rebase", "-q", "main"]);
    let outcome = repo.rebase(&RebaseOptions::new("main")).unwrap();
    assert!(
        matches!(outcome, RebaseOutcome::Rebased { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["a.txt", "t.txt"]);

    // With --reapply-cherry-picks nothing is left out.
    let todo = repo
        .rebase_todo(&RebaseOptions::new("main~1").reapply_cherry_picks(true))
        .unwrap();
    assert!(todo.skipped().is_empty());
}

#[test]
fn rebase_todo_edit_and_break_like_git() {
    let fx = branches().git(["switch", "-q", "topic"]);
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let state = [
        "a.txt",
        "t.txt",
        ".git/REBASE_HEAD",
        ".git/rebase-merge/head-name",
        ".git/rebase-merge/onto",
        ".git/rebase-merge/orig-head",
        ".git/rebase-merge/git-rebase-todo",
        ".git/rebase-merge/done",
        ".git/rebase-merge/msgnum",
        ".git/rebase-merge/end",
        ".git/rebase-merge/message",
        ".git/rebase-merge/author-script",
        ".git/rebase-merge/stopped-sha",
        ".git/rebase-merge/amend",
        ".git/rebase-merge/rewritten-list",
    ];
    let first = repo.rev_parse("topic~1").unwrap();
    let second = repo.rev_parse("topic").unwrap();
    let options = RebaseOptions::new("main");
    let mut todo = repo.rebase_todo(&options).unwrap();
    assert_eq!(
        todo.commands(),
        [RebaseCommand::Pick(first), RebaseCommand::Pick(second)]
    );
    todo.commands_mut()[0] = RebaseCommand::Edit(first);
    todo.commands_mut().insert(1, RebaseCommand::Break);

    // The library stops after the edited commit.
    let outcome = repo.rebase(&options.clone().todo(todo)).unwrap();
    let RebaseOutcome::Stopped { commit, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(commit, Some(first));
    assert_eq!(repo.operation(), Some(Operation::Rebase));

    // git works through the same list.
    let list = fx.work_dir().parent().unwrap().join("todo");
    std::fs::copy(lib.join(".git/rebase-merge/git-rebase-todo.backup"), &list).unwrap();
    let editor = format!("sequence.editor=cp {}", shell_path(&list));
    let fx = fx.git(["-c", editor.as_str(), "rebase", "-q", "-i", "main"]);
    assert_same(&fx, &lib, &state);

    // Amend with a staged change, then stop at the break.
    let fx = fx
        .write("e.txt", "edited\n")
        .git(["add", "e.txt"])
        .git(["rebase", "--continue"]);
    std::fs::write(lib.join("e.txt"), "edited\n").unwrap();
    in_lib(&fx, &["add", "e.txt"]);
    let outcome = repo.continue_operation().unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Stopped { commit: None, .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &state);

    // The rest.
    let fx = fx.git(["rebase", "--continue"]);
    let outcome = repo.continue_operation().unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &state);
}

#[test]
fn library_state_is_continued_by_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);

    // A conflicted rebase started by the library, continued by git.
    let fx = fx.git(["switch", "-q", "clash"]);
    in_lib(&fx, &["switch", "-q", "clash"]);
    git_fails(&fx, &["rebase", "main"]);
    repo.rebase(&RebaseOptions::new("main")).unwrap();
    let fx = fx
        .write("a.txt", "resolved\n")
        .git(["add", "a.txt"])
        .git(["rebase", "--continue"]);
    std::fs::write(lib.join("a.txt"), "resolved\n").unwrap();
    in_lib(&fx, &["add", "a.txt"]);
    in_lib(&fx, &["rebase", "--continue"]);
    assert_same(&fx, &lib, &["a.txt"]);
}

#[test]
fn bare_repositories_and_no_operation() {
    let fx = branches().git(["clone", "-q", "--bare", ".", "../bare.git"]);
    if fx.is_skipped() {
        return;
    }
    let bare = open(&fx, &fx.work_dir().parent().unwrap().join("bare.git"));
    let err = bare.merge("topic", &MergeOptions::new()).unwrap_err();
    assert!(matches!(err, Error::BareRepository), "{err:?}");

    let repo = open(&fx, &fx.work_dir());
    let err = repo.continue_operation().unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }), "{err:?}");
    let err = repo.abort_operation().unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }), "{err:?}");
    let err = repo
        .merge("no-such-branch", &MergeOptions::new())
        .unwrap_err();
    assert!(matches!(err, Error::RevisionNotFound { .. }), "{err:?}");
    let err = repo
        .merge("topic", &MergeOptions::new().strategy_option("bogus"))
        .unwrap_err();
    assert!(matches!(err, Error::Unsupported { .. }), "{err:?}");
}

/// An editor for git that does what [`upper_topic`] does for the library.
fn editor(fx: &Fixture) -> String {
    let path = fx.work_dir().parent().unwrap().join("editor.sh");
    // No `sed -i`: BSD sed reads the next argument as the backup suffix.
    std::fs::write(
        &path,
        "#!/bin/sh\nsed 's/topic/TOPIC/g' \"$1\" >\"$1.tmp\" && mv \"$1.tmp\" \"$1\"\n",
    )
    .unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    shell_path(&path)
}

/// `path` for a shell command line: the shell of Git for Windows reads a
/// backslash as an escape, so it gets forward slashes there.
fn shell_path(path: &Path) -> String {
    rgit_fs::path::to_slash(path.to_path_buf())
        .display()
        .to_string()
}

/// The message callback of the tests: `topic` becomes `TOPIC`.
fn upper_topic() -> RebaseCallbacks {
    RebaseCallbacks::new().message(|request| {
        let text = String::from_utf8_lossy(request.message).replace("topic", "TOPIC");
        Some(text.into_bytes())
    })
}

/// `main` with one commit after the base, `topic` with `n` commits that
/// each add a file (`messages` names them).
fn chain(messages: &[&str]) -> Fixture {
    let mut fx = Fixture::new()
        .git(["init", "-q"])
        .write("a.txt", "1\n2\n3\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .git(["branch", "topic"])
        .write("a.txt", "1\n2\n3 main\n")
        .git(["commit", "-q", "-am", "main change"])
        .tick()
        .git(["switch", "-q", "topic"]);
    for (i, m) in messages.iter().enumerate() {
        fx = fx
            .write(format!("f{i}.txt"), format!("{m}\n"))
            .git(["add", "."])
            .git(["commit", "-q", "-m", m])
            .tick();
    }
    fx
}

#[test]
fn rebase_squash_fixup_and_reword_like_git() {
    let fx = chain(&[
        "topic one",
        "topic two\n\nbody two",
        "topic three",
        "topic four",
        "topic five",
        "topic six",
        "topic seven",
    ]);
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let c: Vec<_> = (0..7)
        .map(|i| repo.rev_parse(format!("topic~{}", 6 - i)).unwrap())
        .collect();
    let options = RebaseOptions::new("main").callbacks(upper_topic());
    let todo = RebaseTodo::new()
        .push(RebaseCommand::Pick(c[0]))
        .push(RebaseCommand::Squash(c[1]))
        .push(RebaseCommand::Fixup {
            commit: c[2],
            message: FixupMessage::Use,
        })
        .push(RebaseCommand::Pick(c[3]))
        .push(RebaseCommand::Fixup {
            commit: c[4],
            message: FixupMessage::Edit,
        })
        .push(RebaseCommand::Reword(c[5]))
        .push(RebaseCommand::Fixup {
            commit: c[6],
            message: FixupMessage::Discard,
        });
    let outcome = repo.rebase(&options.todo(todo)).unwrap();
    assert!(
        matches!(outcome, RebaseOutcome::Rebased { .. }),
        "{outcome:?}"
    );

    // git with the same list and an editor doing what the callback does.
    let hex: Vec<String> = c.iter().map(|id| id.to_hex()).collect();
    let text = format!(
        "pick {}\nsquash {}\nfixup -C {}\npick {}\nfixup -c {}\nreword {}\nfixup {}\n",
        hex[0], hex[1], hex[2], hex[3], hex[4], hex[5], hex[6]
    );
    let fx = git_todo(fx, &text, &["rebase", "-q", "-i", "main"]);
    assert_same(&fx, &lib, &["f0.txt", "f6.txt"]);
    assert_eq!(
        in_lib(&fx, &["reflog", "-12", "--format=%gs"]),
        in_git(&fx, &["reflog", "-12", "--format=%gs"])
    );
}

/// Runs git with `text` as the todo list and the editor of [`editor`].
fn git_todo(fx: Fixture, text: &str, args: &[&str]) -> Fixture {
    let list = fx.work_dir().parent().unwrap().join("todo");
    std::fs::write(&list, text).unwrap();
    let sequence = format!("sequence.editor=cp {}", shell_path(&list));
    let edit = editor(&fx);
    let mut all = vec!["-c", sequence.as_str()];
    all.extend_from_slice(args);
    fx.env("GIT_EDITOR", &edit)
        .git(all)
        .env("GIT_EDITOR", "true")
}

#[test]
fn rebase_autosquash_like_git() {
    let fx = chain(&[
        "topic one",
        "topic two",
        "fixup! topic one",
        "squash! topic two",
        "amend! topic one\n\ntopic one amended",
    ]);
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let options = RebaseOptions::new("main")
        .autosquash(true)
        .callbacks(upper_topic());
    let todo = repo.rebase_todo(&options).unwrap();
    let c = |n: usize| repo.rev_parse(format!("topic~{}", 4 - n)).unwrap();
    assert_eq!(
        todo.commands(),
        [
            RebaseCommand::Pick(c(0)),
            RebaseCommand::Fixup {
                commit: c(2),
                message: FixupMessage::Discard,
            },
            RebaseCommand::Fixup {
                commit: c(4),
                message: FixupMessage::Use,
            },
            RebaseCommand::Pick(c(1)),
            RebaseCommand::Squash(c(3)),
        ]
    );
    let outcome = repo.rebase(&options).unwrap();
    assert!(
        matches!(outcome, RebaseOutcome::Rebased { .. }),
        "{outcome:?}"
    );
    let edit = editor(&fx);
    let fx = fx
        .env("GIT_EDITOR", &edit)
        .git(["rebase", "-q", "--autosquash", "main"])
        .env("GIT_EDITOR", "true");
    assert_same(&fx, &lib, &["f0.txt", "f4.txt"]);
}

#[test]
fn rebase_merges_like_git() {
    let fx = chain(&["topic one"])
        .git(["switch", "-q", "-c", "side"])
        .write("s.txt", "side\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "side one"])
        .tick()
        .git(["switch", "-q", "topic"])
        .write("u.txt", "topic\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "topic two"])
        .tick()
        .git(["merge", "-q", "--no-ff", "-m", "Merge side", "side"])
        .tick()
        .write("v.txt", "after\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "topic after merge"])
        .tick();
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
            RebaseCommand::Merge {
                commit: Some(_),
                ..
            }
        )),
        "{todo:?}"
    );
    assert!(
        todo.commands()
            .contains(&RebaseCommand::Label("onto".into()))
    );
    let outcome = repo.rebase(&options).unwrap();
    assert!(
        matches!(outcome, RebaseOutcome::Rebased { .. }),
        "{outcome:?}"
    );
    let fx = fx.git(["rebase", "-q", "--rebase-merges", "main"]);
    assert_same(&fx, &lib, &["s.txt", "v.txt"]);
    assert_eq!(
        in_lib(&fx, &["for-each-ref", "refs/rewritten/"]),
        String::new()
    );
}

#[test]
fn rebase_exec_needs_a_callback_and_stops_like_git() {
    let fx = chain(&["topic one", "topic two"]);
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let first = repo.rev_parse("topic~1").unwrap();
    let second = repo.rev_parse("topic").unwrap();
    let todo = RebaseTodo::new()
        .push(RebaseCommand::Pick(first))
        .push(RebaseCommand::Exec("exit 1".into()))
        .push(RebaseCommand::Pick(second));
    let options = RebaseOptions::new("main").todo(todo);

    // Without the exec callback nothing runs.
    let err = repo.rebase(&options).unwrap_err();
    assert!(matches!(err, Error::Unsupported { .. }), "{err:?}");
    assert_eq!(repo.operation(), None);

    let callbacks = RebaseCallbacks::new().exec(|command, dir| {
        std::process::Command::new("sh")
            .arg("-c")
            .arg(command)
            .current_dir(dir)
            .status()
            .is_ok_and(|s| s.success())
    });
    let outcome = repo
        .rebase(&options.clone().callbacks(callbacks.clone()))
        .unwrap();
    let RebaseOutcome::ExecFailed { command, .. } = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(command, "exit 1");
    let text = format!(
        "pick {} # topic one\nexec exit 1\npick {} # topic two\n",
        first.to_hex(),
        second.to_hex()
    );
    let list = fx.work_dir().parent().unwrap().join("todo");
    std::fs::write(&list, text).unwrap();
    let sequence = format!("sequence.editor=cp {}", shell_path(&list));
    git_fails(
        &fx,
        &["-c", sequence.as_str(), "rebase", "-q", "-i", "main"],
    );
    assert_same(
        &fx,
        &lib,
        &[
            ".git/rebase-merge/git-rebase-todo",
            ".git/rebase-merge/done",
        ],
    );

    let fx = fx.git(["rebase", "--continue"]);
    let outcome = repo.continue_operation_with(&callbacks).unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["f1.txt"]);
}

#[test]
fn rebase_conflicted_squash_continues_like_git() {
    // `topic two` changes the line `main` changes too: squashing it
    // stops with a conflict.
    let fx = chain(&["topic one"])
        .write("a.txt", "1\n2\n3 topic\n")
        .git(["commit", "-q", "-am", "topic two"])
        .tick();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let first = repo.rev_parse("topic~1").unwrap();
    let second = repo.rev_parse("topic").unwrap();
    let todo = RebaseTodo::new()
        .push(RebaseCommand::Pick(first))
        .push(RebaseCommand::Squash(second));
    let options = RebaseOptions::new("main")
        .todo(todo)
        .callbacks(upper_topic());
    let outcome = repo.rebase(&options).unwrap();
    assert!(
        matches!(outcome, RebaseOutcome::Conflicts { .. }),
        "{outcome:?}"
    );
    let text = format!(
        "pick {} # topic one\nsquash {} # topic two\n",
        first.to_hex(),
        second.to_hex()
    );
    let list = fx.work_dir().parent().unwrap().join("todo");
    std::fs::write(&list, text).unwrap();
    let sequence = format!("sequence.editor=cp {}", shell_path(&list));
    git_fails(
        &fx,
        &["-c", sequence.as_str(), "rebase", "-q", "-i", "main"],
    );
    let state = [
        "a.txt",
        ".git/rebase-merge/message",
        ".git/rebase-merge/message-squash",
        ".git/rebase-merge/done",
    ];
    assert_same(&fx, &lib, &state);

    let edit = editor(&fx);
    let fx = fx
        .write("a.txt", "resolved\n")
        .git(["add", "a.txt"])
        .env("GIT_EDITOR", &edit)
        .git(["rebase", "--continue"])
        .env("GIT_EDITOR", "true");
    std::fs::write(lib.join("a.txt"), "resolved\n").unwrap();
    in_lib(&fx, &["add", "a.txt"]);
    let outcome = repo.continue_operation_with(&upper_topic()).unwrap();
    assert!(
        matches!(outcome, SequenceOutcome::Completed { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["a.txt"]);
}

#[test]
fn rebase_update_ref_like_git() {
    let fx = chain(&["topic one", "topic two"]).git(["branch", "mid", "topic~1"]);
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let first = repo.rev_parse("topic~1").unwrap();
    let second = repo.rev_parse("topic").unwrap();
    let todo = RebaseTodo::new()
        .push(RebaseCommand::Pick(first))
        .push(RebaseCommand::UpdateRef("refs/heads/mid".into()))
        .push(RebaseCommand::Pick(second));
    let outcome = repo.rebase(&RebaseOptions::new("main").todo(todo)).unwrap();
    assert!(
        matches!(outcome, RebaseOutcome::Rebased { .. }),
        "{outcome:?}"
    );
    let text = format!(
        "pick {} # topic one\nupdate-ref refs/heads/mid\npick {} # topic two\n",
        first.to_hex(),
        second.to_hex()
    );
    let fx = git_todo(fx, &text, &["rebase", "-q", "-i", "main"]);
    assert_same(&fx, &lib, &[]);
    assert_eq!(
        in_lib(&fx, &["reflog", "-1", "--format=%gs", "mid"]),
        in_git(&fx, &["reflog", "-1", "--format=%gs", "mid"])
    );
}
