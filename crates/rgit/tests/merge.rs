// SPDX-License-Identifier: MIT
//! Merge, cherry-pick, revert and rebase of the library against the
//! reference `git`: each test builds a repository with git, copies it,
//! runs the operation with git in one copy and with the library in the
//! other, and compares the commits, the index, the files and the state
//! files. Author, committer and dates are the same on both sides, so the
//! commits must have the same ids.

use std::path::{Path, PathBuf};

use rgit::{
    Error, FastForward, MapEnv, MergeOptions, MergeOutcome, OpenOptions, Operation, PickOptions,
    RebaseCommand, RebaseOptions, RebaseOutcome, Repository, SequenceOutcome,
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
            } else {
                std::fs::copy(e.path(), &target).unwrap();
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
    let editor = format!("sequence.editor=cp {}", list.display());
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
