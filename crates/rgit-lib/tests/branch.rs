// SPDX-License-Identifier: MIT
//! Branches, tags, switch, reference transactions and worktrees of the
//! library against the reference `git` (ADR 0005, step 8, #730).

use rgit::{
    BranchFilter, BranchOptions, Error, Expected, Head, MapEnv, OpenOptions, Repository,
    SwitchOptions, TagOptions, Tracking, WorktreeAddOptions,
};
use rgit_difftest::Fixture;

/// The repository of `fx`, with the fixture's committer, so that reflog
/// entries and tags are made by the same person at the same time as
/// git's.
fn open(fx: &Fixture) -> Repository {
    OpenOptions::new()
        .environment(env(fx))
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

fn env(fx: &Fixture) -> MapEnv {
    let date = format!("{} +0000", fx.time());
    MapEnv::new([
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("GIT_COMMITTER_NAME", "Cy Committer"),
        ("GIT_COMMITTER_EMAIL", "cy@example.com"),
        ("GIT_COMMITTER_DATE", date.as_str()),
    ])
}

fn git(fx: &Fixture, args: &[&str]) -> String {
    String::from_utf8(fx.git_stdout(args)).expect("git output is UTF-8 in these tests")
}

fn rev(fx: &Fixture, spec: &str) -> String {
    git(fx, &["rev-parse", spec]).trim_end().to_owned()
}

/// `main` with two commits, `side` with a commit that changes `a.txt`
/// and adds `side.txt`, an annotated and a lightweight tag, and a
/// remote-tracking branch that `main` tracks.
fn fixture() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "one\n")
        .write("b.txt", "bee\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .tick()
        .write("b.txt", "bee\nbuzz\n")
        .git(["commit", "-q", "-am", "second"])
        .git(["tag", "-a", "-m", "release one", "v1"])
        .git(["tag", "light", "HEAD~1"])
        .git(["switch", "-q", "-c", "side"])
        .write("a.txt", "one\nside\n")
        .write("side.txt", "side\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "side work"])
        .git(["switch", "-q", "main"])
        .git(["config", "remote.origin.url", "/nowhere"])
        .git([
            "config",
            "remote.origin.fetch",
            "+refs/heads/*:refs/remotes/origin/*",
        ])
        .git(["update-ref", "refs/remotes/origin/main", "HEAD~1"])
        .git(["config", "branch.main.remote", "origin"])
        .git(["config", "branch.main.merge", "refs/heads/main"])
        .tick()
}

#[test]
fn branches_are_listed_like_for_each_ref() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let listed: Vec<String> = repo
        .branches(BranchFilter::All)
        .unwrap()
        .map(|b| {
            format!(
                "{} {} {}{}",
                b.name,
                b.id.unwrap(),
                b.upstream.map(|u| u.to_string()).unwrap_or_default(),
                if b.is_head { " *" } else { "" }
            )
        })
        .collect();
    let expected = git(
        &fx,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(upstream)%(if)%(HEAD)%(then) *%(end)",
            "refs/heads/",
            "refs/remotes/",
        ],
    );
    assert_eq!(listed, expected.lines().collect::<Vec<_>>());

    let local: Vec<String> = repo
        .branches(BranchFilter::Local)
        .unwrap()
        .map(|b| b.shorthand().to_string())
        .collect();
    assert_eq!(local, ["main", "side"]);
    let remote: Vec<String> = repo
        .branches(BranchFilter::Remote)
        .unwrap()
        .map(|b| b.shorthand().to_string())
        .collect();
    assert_eq!(remote, ["origin/main"]);

    // The references iterator streams the same list.
    let refs: Vec<String> = repo
        .references("refs/heads/")
        .unwrap()
        .map(|r| r.name.to_string())
        .collect();
    assert_eq!(refs, ["refs/heads/main", "refs/heads/side"]);
}

#[test]
fn branches_are_created_renamed_and_deleted() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);

    let id = repo.create_branch("topic", "HEAD~1", false).unwrap();
    assert_eq!(id.to_string(), rev(&fx, "main~1"));
    assert_eq!(rev(&fx, "topic"), id.to_string());
    assert_eq!(
        git(&fx, &["reflog", "show", "--format=%gs", "topic"]),
        "branch: Created from HEAD~1\n"
    );
    let err = repo.create_branch("topic", "HEAD", false).unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }), "{err:?}");
    assert_eq!(err.to_string(), "a branch named 'topic' already exists");
    let err = repo.create_branch("bad..name", "HEAD", false).unwrap_err();
    assert!(matches!(err, Error::InvalidRefName { .. }), "{err:?}");
    // The checked-out branch cannot be forced.
    let err = repo.create_branch("main", "HEAD~1", true).unwrap_err();
    assert!(
        err.to_string()
            .starts_with("cannot force update the branch 'main' used by worktree at"),
        "{err}"
    );

    // Rename: the reference, its reflog and its configuration move.
    fx.git_output(["config", "branch.topic.description", "about topic"]);
    repo.rename_branch("topic", "feature", false).unwrap();
    assert_eq!(rev(&fx, "feature"), id.to_string());
    assert!(
        fx.git_output(["rev-parse", "--verify", "-q", "topic"])
            .stdout
            .is_empty()
    );
    assert_eq!(
        git(&fx, &["reflog", "show", "--format=%gs", "feature"]),
        "Branch: renamed refs/heads/topic to refs/heads/feature\nbranch: Created from HEAD~1\n"
    );
    assert_eq!(
        git(&fx, &["config", "branch.feature.description"]),
        "about topic\n"
    );
    let err = repo.rename_branch("nope", "other", false).unwrap_err();
    assert!(matches!(err, Error::ReferenceNotFound { .. }), "{err:?}");
    assert_eq!(err.to_string(), "no branch named 'nope'");

    // Renaming the current branch moves `HEAD` along.
    repo.rename_branch("main", "trunk", false).unwrap();
    assert_eq!(git(&fx, &["symbolic-ref", "HEAD"]), "refs/heads/trunk\n");
    assert!(
        matches!(repo.head().unwrap(), Head::Branch { name, .. } if name == "refs/heads/trunk")
    );
    repo.rename_branch("trunk", "main", false).unwrap();

    // `side` is not merged into `main`.
    let err = repo.delete_branch("side", false).unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }), "{err:?}");
    assert_eq!(err.to_string(), "the branch 'side' is not fully merged");
    let side = rev(&fx, "side");
    assert_eq!(repo.delete_branch("side", true).unwrap().to_string(), side);
    // `feature` is merged; its section goes with it.
    repo.delete_branch("feature", false).unwrap();
    assert!(
        !fx.git_output(["config", "branch.feature.description"])
            .status
            .success()
    );
    let err = repo.delete_branch("feature", false).unwrap_err();
    assert!(matches!(err, Error::ReferenceNotFound { .. }), "{err:?}");
    assert_eq!(err.to_string(), "branch 'feature' not found");
    let err = repo.delete_branch("main", true).unwrap_err();
    assert!(
        err.to_string()
            .starts_with("cannot delete branch 'main' used by worktree at"),
        "{err}"
    );
    assert_eq!(
        git(&fx, &["for-each-ref", "--format=%(refname)", "refs/heads/"]),
        "refs/heads/main\n"
    );
}

#[test]
fn upstream_is_written_like_git() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    repo.set_upstream("side", Some("origin/main")).unwrap();
    assert_eq!(
        git(&fx, &["config", "--get-regexp", "^branch\\.side\\."]),
        "branch.side.remote origin\nbranch.side.merge refs/heads/main\n"
    );
    assert_eq!(
        git(
            &fx,
            &["rev-parse", "--symbolic-full-name", "side@{upstream}"]
        ),
        "refs/remotes/origin/main\n"
    );
    repo.set_upstream("side", Some("main")).unwrap();
    assert_eq!(
        git(&fx, &["config", "--get-regexp", "^branch\\.side\\."]),
        "branch.side.remote .\nbranch.side.merge refs/heads/main\n"
    );
    repo.set_upstream("side", None).unwrap();
    assert!(
        fx.git_output(["config", "--get-regexp", "^branch\\.side\\."])
            .stdout
            .is_empty()
    );
    let err = repo.set_upstream("side", Some("origin/nope")).unwrap_err();
    assert!(matches!(err, Error::RevisionNotFound { .. }), "{err:?}");
}

#[test]
fn tags_are_listed_created_and_deleted() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let listed: Vec<String> = repo
        .tags()
        .unwrap()
        .map(|t| {
            let peeled = if t.is_annotated() {
                t.target.to_string()
            } else {
                String::new()
            };
            format!("{} {} {peeled}", t.name, t.id)
        })
        .collect();
    let expected = git(
        &fx,
        &[
            "for-each-ref",
            "--format=%(refname) %(objectname) %(*objectname)",
            "refs/tags/",
        ],
    );
    assert_eq!(listed, expected.lines().collect::<Vec<_>>());

    // An annotated tag is the same object git makes.
    let fx = fx.git(["tag", "-a", "-m", "release two", "v2", "side"]);
    let ours = repo
        .create_tag("v3", "side", TagOptions::new().message("release two"))
        .unwrap();
    let theirs = git(&fx, &["cat-file", "tag", "v2"]);
    let made = git(&fx, &["cat-file", "tag", &ours.to_string()]);
    assert_eq!(made, theirs.replace("tag v2\n", "tag v3\n"));
    assert_eq!(rev(&fx, "v3^{}"), rev(&fx, "side"));

    // Lightweight, then refused and forced.
    let id = repo.create_tag("v4", "HEAD", TagOptions::new()).unwrap();
    assert_eq!(id.to_string(), rev(&fx, "HEAD"));
    let err = repo
        .create_tag("v4", "side", TagOptions::new())
        .unwrap_err();
    assert_eq!(err.to_string(), "tag 'v4' already exists");
    repo.create_tag("v4", "side", TagOptions::new().force(true))
        .unwrap();
    assert_eq!(rev(&fx, "v4"), rev(&fx, "side"));

    assert_eq!(repo.delete_tag("v4").unwrap().to_string(), rev(&fx, "side"));
    let err = repo.delete_tag("v4").unwrap_err();
    assert!(matches!(err, Error::ReferenceNotFound { .. }), "{err:?}");
    assert_eq!(err.to_string(), "tag 'v4' not found.");
}

#[test]
fn switch_keeps_local_changes_and_refuses_to_overwrite_them() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let work = fx.work_dir();

    // A change to a file both commits have alike goes along.
    std::fs::write(work.join("b.txt"), "bee\nbuzz\nlocal\n").unwrap();
    let outcome = repo.switch(SwitchOptions::branch("side")).unwrap();
    assert_eq!(outcome.previous.shorthand().unwrap(), "main");
    assert_eq!(outcome.head.shorthand().unwrap(), "side");
    assert_eq!(git(&fx, &["symbolic-ref", "HEAD"]), "refs/heads/side\n");
    assert_eq!(git(&fx, &["status", "--porcelain"]), " M b.txt\n");
    assert_eq!(std::fs::read(work.join("side.txt")).unwrap(), b"side\n");
    assert_eq!(std::fs::read(work.join("a.txt")).unwrap(), b"one\nside\n");
    assert_eq!(
        git(&fx, &["reflog", "-1", "--format=%gs", "HEAD"]),
        "checkout: moving from main to side\n"
    );

    // A change to a file that differs is not overwritten.
    std::fs::write(work.join("a.txt"), "mine\n").unwrap();
    let err = repo.switch(SwitchOptions::branch("main")).unwrap_err();
    let Error::Conflict {
        diagnostics, paths, ..
    } = &err
    else {
        panic!("{err:?}");
    };
    assert_eq!(err.to_string(), "Aborting");
    assert_eq!(paths, &["a.txt"]);
    assert_eq!(
        diagnostics
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>(),
        [
            "error: Your local changes to the following files would be overwritten by checkout:\n\ta.txt\nPlease commit your changes or stash them before you switch branches."
        ]
    );
    assert_eq!(git(&fx, &["symbolic-ref", "HEAD"]), "refs/heads/side\n");

    // Forced, local changes go.
    repo.switch(SwitchOptions::branch("main").force(true))
        .unwrap();
    assert_eq!(git(&fx, &["status", "--porcelain"]), "");
    assert!(!work.join("side.txt").exists());

    // Detached, then a new branch.
    let outcome = repo.switch(SwitchOptions::detach("v1")).unwrap();
    assert!(outcome.head.is_detached());
    assert_eq!(rev(&fx, "HEAD"), rev(&fx, "v1^{}"));
    assert_eq!(
        git(&fx, &["reflog", "-1", "--format=%gs", "HEAD"]),
        "checkout: moving from main to v1\n"
    );
    let outcome = repo
        .switch(SwitchOptions::create("fresh", Some(b"side")))
        .unwrap();
    assert!(outcome.created);
    assert_eq!(git(&fx, &["symbolic-ref", "HEAD"]), "refs/heads/fresh\n");
    assert_eq!(rev(&fx, "fresh"), rev(&fx, "side"));
    assert_eq!(git(&fx, &["status", "--porcelain"]), "");
    assert_eq!(
        git(&fx, &["reflog", "show", "--format=%gs", "fresh"]),
        "branch: Created from side\n"
    );

    let err = repo.switch(SwitchOptions::branch("nope")).unwrap_err();
    assert!(matches!(err, Error::ReferenceNotFound { .. }), "{err:?}");
    assert_eq!(err.to_string(), "invalid reference: nope");
}

#[test]
fn switch_refuses_during_a_merge() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let head = rev(&fx, "HEAD");
    std::fs::write(fx.work_dir().join(".git/MERGE_HEAD"), format!("{head}\n")).unwrap();
    let err = open(&fx).switch(SwitchOptions::branch("side")).unwrap_err();
    assert_eq!(
        err.to_string(),
        "cannot switch branch while merging\nConsider \"git merge --quit\" or \"git worktree add\"."
    );
}

#[test]
fn transactions_check_expected_values() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let main = repo.rev_parse("main").unwrap();
    let side = repo.rev_parse("side").unwrap();

    // One wrong expectation: nothing changes.
    let err = repo
        .transaction()
        .update("refs/heads/main", side, Expected::Value(main))
        .update("refs/heads/side", main, Expected::Value(main))
        .commit()
        .unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }), "{err:?}");
    assert_eq!(
        err.to_string(),
        format!("cannot lock ref 'refs/heads/side': is at {side} but expected {main}")
    );
    assert_eq!(rev(&fx, "main"), main.to_string());

    repo.transaction()
        .update("refs/heads/main", side, Expected::Value(main))
        .update("refs/heads/side", main, Expected::Value(side))
        .create("refs/heads/new", main)
        .delete("refs/tags/light", Expected::Any)
        .message("swap")
        .commit()
        .unwrap();
    assert_eq!(rev(&fx, "main"), side.to_string());
    assert_eq!(rev(&fx, "side"), main.to_string());
    assert_eq!(rev(&fx, "new"), main.to_string());
    assert_eq!(
        git(&fx, &["reflog", "-1", "--format=%gs", "main"]),
        "swap\n"
    );
    assert_eq!(git(&fx, &["tag", "-l", "light"]), "");

    let err = repo
        .transaction()
        .create("refs/heads/new", side)
        .commit()
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "cannot lock ref 'refs/heads/new': reference already exists"
    );

    // A lock someone else holds.
    std::fs::write(fx.work_dir().join(".git/refs/heads/new.lock"), "").unwrap();
    let err = repo
        .transaction()
        .update("refs/heads/new", side, Expected::Any)
        .commit()
        .unwrap_err();
    assert!(matches!(err, Error::Locked { .. }), "{err:?}");
}

#[test]
fn worktrees_are_added_listed_and_removed() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let place = fx.work_dir().parent().unwrap().join("linked");
    let wt = repo
        .add_worktree(
            &place,
            WorktreeAddOptions::new()
                .new_branch("hotfix")
                .commit("side"),
        )
        .unwrap();
    assert_eq!(wt.id.as_deref(), Some("linked"));
    assert_eq!(
        wt.branch.as_ref().map(ToString::to_string).as_deref(),
        Some("refs/heads/hotfix")
    );
    let place_s = place.to_str().unwrap();
    assert_eq!(
        git(&fx, &["-C", place_s, "symbolic-ref", "HEAD"]),
        "refs/heads/hotfix\n"
    );
    assert_eq!(git(&fx, &["-C", place_s, "status", "--porcelain"]), "");
    assert_eq!(std::fs::read(place.join("side.txt")).unwrap(), b"side\n");

    let listed: Vec<String> = repo
        .worktrees()
        .unwrap()
        .iter()
        .map(|w| {
            format!(
                "worktree {}\nHEAD {}\nbranch {}\n",
                w.path.display(),
                w.head.unwrap(),
                w.branch.as_ref().unwrap()
            )
        })
        .collect();
    assert_eq!(
        listed.join("\n"),
        git(&fx, &["worktree", "list", "--porcelain"])
            .trim_end_matches('\n')
            .to_owned()
            + "\n"
    );

    // The branch is in use there.
    let err = repo.switch(SwitchOptions::branch("hotfix")).unwrap_err();
    assert!(
        err.to_string()
            .starts_with("'hotfix' is already used by worktree at"),
        "{err}"
    );

    // Dirty: refused unless forced.
    std::fs::write(place.join("new.txt"), "x").unwrap();
    let err = repo.remove_worktree(&place, false).unwrap_err();
    assert!(
        err.to_string()
            .contains("contains modified or untracked files"),
        "{err}"
    );
    repo.remove_worktree(&place, true).unwrap();
    assert!(!place.exists());
    assert_eq!(
        git(&fx, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
}

#[test]
fn new_branches_track_like_git_branch() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    // A remote-tracking start point becomes the upstream
    // (`branch.autoSetupMerge` true by default), as with `git branch`.
    let fx = fx.git(["branch", "theirs", "origin/main"]);
    let made = repo
        .create_branch_with(
            "ours",
            Some(b"origin/main".as_slice()),
            BranchOptions::new(),
        )
        .unwrap();
    assert_eq!(made.upstreams, ["origin/main"]);
    let config = |b: &str| {
        git(
            &fx,
            &["config", "--get-regexp", &format!("^branch\\.{b}\\.")],
        )
    };
    assert_eq!(config("ours"), config("theirs").replace("theirs", "ours"));
    // A local start point only with `--track`.
    let made = repo
        .create_branch_with("plain", Some(b"side".as_slice()), BranchOptions::new())
        .unwrap();
    assert!(made.upstreams.is_empty());
    let made = repo
        .create_branch_with(
            "tracked",
            Some(b"side".as_slice()),
            BranchOptions::new().tracking(Tracking::Direct),
        )
        .unwrap();
    assert_eq!(made.upstreams, ["side"]);
    assert_eq!(
        config("tracked"),
        "branch.tracked.remote .\nbranch.tracked.merge refs/heads/side\n"
    );
    let err = repo
        .create_branch_with(
            "x",
            Some(b"v1".as_slice()),
            BranchOptions::new().tracking(Tracking::Direct),
        )
        .unwrap_err();
    assert_eq!(
        err.to_string(),
        "cannot set up tracking information; starting point 'v1' is not a branch"
    );
    let err = repo
        .create_branch_with("x", Some(b"nothing".as_slice()), BranchOptions::new())
        .unwrap_err();
    assert!(matches!(err, Error::RevisionNotFound { .. }), "{err:?}");
    // `<a>...<b>` is their merge base; no start point is `HEAD`.
    let id = repo.create_branch("base", "main...side", false).unwrap();
    assert_eq!(id.to_string(), rev(&fx, "main"));
    let made = repo
        .create_branch_with("here", None, BranchOptions::new())
        .unwrap();
    assert_eq!(made.id.to_string(), rev(&fx, "HEAD"));

    // A symbolic branch is deleted by itself.
    let fx = fx.git(["symbolic-ref", "refs/heads/alias", "refs/heads/side"]);
    let id = repo.delete_branch("alias", false).unwrap();
    assert_eq!(id.to_string(), rev(&fx, "side"));
    assert_eq!(
        git(
            &fx,
            &[
                "for-each-ref",
                "--format=%(refname)",
                "refs/heads/side",
                "refs/heads/alias"
            ]
        ),
        "refs/heads/side\n"
    );
}

#[test]
fn tag_reflog_and_cleanup_match_git() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let fx = fx.git([
        "tag",
        "--create-reflog",
        "-m",
        "  two\n\n# comment\n",
        "theirs",
        "side",
    ]);
    let ours = repo
        .create_tag(
            "ours",
            "side",
            TagOptions::new()
                .message("  two\n\n# comment\n")
                .create_reflog(true),
        )
        .unwrap();
    let theirs = git(&fx, &["cat-file", "tag", "theirs"]);
    let made = git(&fx, &["cat-file", "tag", &ours.to_string()]);
    assert_eq!(made, theirs.replace("tag theirs\n", "tag ours\n"));
    assert_eq!(
        git(&fx, &["reflog", "show", "--format=%gs", "refs/tags/ours"]),
        git(&fx, &["reflog", "show", "--format=%gs", "refs/tags/theirs"])
    );
}

#[cfg(unix)]
#[test]
fn hooks_run_only_when_asked() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let hooks = fx.work_dir().join(".git/hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    for (name, text) in [
        ("reference-transaction", "echo \"rt $1\"; cat"),
        ("post-checkout", "echo \"pc $3\""),
    ] {
        use std::os::unix::fs::PermissionsExt;
        let path = hooks.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{text}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let repo = open(&fx);
    let _ = repo.take_diagnostics();
    repo.create_branch("quiet", "HEAD", false).unwrap();
    assert!(repo.take_diagnostics().is_empty());

    let made = repo
        .create_branch_with(
            "loud",
            Some(b"HEAD".as_slice()),
            BranchOptions::new().run_hooks(true),
        )
        .unwrap();
    let lines: Vec<String> = repo
        .take_diagnostics()
        .into_iter()
        .filter(|d| d.level == rgit::Level::HookOutput)
        .map(|d| d.text)
        .collect();
    let null = "0".repeat(40);
    let update = format!("{null} {} refs/heads/loud", made.id);
    assert_eq!(
        lines,
        [
            "rt preparing".to_owned(),
            update.clone(),
            "rt prepared".to_owned(),
            update.clone(),
            "rt committed".to_owned(),
            update,
        ]
    );

    repo.switch(SwitchOptions::branch("side").run_hooks(true))
        .unwrap();
    let lines: Vec<String> = repo
        .take_diagnostics()
        .into_iter()
        .map(|d| d.text)
        .filter(|t| t.starts_with("pc") || t.starts_with("rt"))
        .collect();
    assert_eq!(
        lines,
        ["rt preparing", "rt prepared", "rt committed", "pc 1"]
    );
}

/// Moving `HEAD` and deleting the branch it pointed to in one
/// transaction (either order) works; `git update-ref --stdin` cannot
/// express it ("multiple updates for ..."), so the result is checked
/// with git's readers.
#[test]
fn transaction_moves_head_and_deletes_its_old_branch() {
    for delete_first in [false, true] {
        let fx = fixture();
        if fx.is_skipped() {
            return;
        }
        let repo = open(&fx);
        let log_before = git(&fx, &["reflog", "show", "--format=%gs", "HEAD"]);
        let tx = repo.transaction().message("moving");
        let tx = if delete_first {
            tx.delete("refs/heads/main", Expected::Any)
                .symbolic("HEAD", "refs/heads/side")
        } else {
            tx.symbolic("HEAD", "refs/heads/side")
                .delete("refs/heads/main", Expected::Any)
        };
        tx.commit().unwrap();
        assert_eq!(
            git(&fx, &["symbolic-ref", "HEAD"]).trim(),
            "refs/heads/side"
        );
        assert!(!git(&fx, &["branch", "--list", "main"]).contains("main"));
        assert!(git(&fx, &["fsck", "--no-dangling"]).is_empty());
        // The reflog of HEAD gained one entry: the move, as for a lone
        // `git symbolic-ref -m`, none for the deleted branch.
        assert_eq!(
            git(&fx, &["reflog", "show", "--format=%gs", "HEAD"]),
            format!("moving\n{log_before}")
        );
    }
}

/// Names that start with a dash: the branch and tag entry points refuse
/// them as `git branch`, `git switch -c`, `git worktree add -b` and
/// `git tag` do; reference transactions take them as `git update-ref`
/// does (it checks `refs/heads/-x`, which is a valid reference name).
#[test]
fn dash_names_are_refused_where_git_refuses_them() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let main = repo.rev_parse("main").unwrap();
    for name in ["-x", "-", "-x/y"] {
        let invalid = |r: Result<_, Error>, what: &str| {
            assert!(
                matches!(r, Err(Error::InvalidRefName { .. })),
                "{what} {name}: should be refused"
            );
        };
        invalid(
            repo.create_branch(name, "main", false).map(|_| ()),
            "create",
        );
        invalid(repo.rename_branch("side", name, false), "rename");
        invalid(
            repo.create_tag(name, "main", TagOptions::new()).map(|_| ()),
            "tag",
        );
        invalid(
            repo.switch(SwitchOptions::create(name, None)).map(|_| ()),
            "switch",
        );
        let wt = fx.work_dir().join("../wt-dash");
        invalid(
            repo.add_worktree(&wt, WorktreeAddOptions::new().new_branch(name))
                .map(|_| ()),
            "worktree",
        );
    }
    // git: `git update-ref refs/heads/-x <id>` works.
    repo.transaction()
        .create("refs/heads/-x", main)
        .commit()
        .unwrap();
    assert_eq!(rev(&fx, "refs/heads/-x"), main.to_string());
}
