// SPDX-License-Identifier: MIT
//! The stash API (`stash_push`, `stashes`, `stash_apply`, `stash_pop`,
//! `stash_drop`) against the reference `git`: git runs `git stash` in
//! one repository, the library does the same in a copy, and git is asked
//! about both. The library sees the identity and clock of the fixture,
//! so the stash commits get git's ids.

use rgit::{Error, MapEnv, OpenOptions, Repository, StashApplyOptions, StashOptions, StashOutcome};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

fn open(fx: &Fixture) -> Repository {
    let date = format!("{} +0000", fx.time());
    let home = fx.home_dir();
    let env = MapEnv::new([
        ("HOME", home.to_str().unwrap()),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("GIT_AUTHOR_NAME", AUTHOR_NAME),
        ("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL),
        ("GIT_AUTHOR_DATE", &date),
        ("GIT_COMMITTER_NAME", COMMITTER_NAME),
        ("GIT_COMMITTER_EMAIL", COMMITTER_EMAIL),
        ("GIT_COMMITTER_DATE", &date),
        ("TZ", "UTC"),
    ]);
    OpenOptions::new()
        .environment(env)
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("git output is UTF-8 in these tests")
}

/// The index, the work tree and the stash as git sees them.
fn state(fx: &Fixture) -> String {
    let mut out = String::new();
    for args in [
        &["ls-files", "--stage"][..],
        &["status", "--porcelain", "--untracked-files=all"],
        &["diff"],
        &["stash", "list", "--format=%H %gs"],
    ] {
        out.push_str(&format!("$ git {}\n", args.join(" ")));
        out.push_str(&text(fx.git_output(args).stdout));
    }
    out
}

/// Two commits, then a staged change, an unstaged one, a deletion, a
/// new staged file and an untracked one.
fn changed() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write(".gitignore", "*.log\n")
        .write("a.txt", "one\n")
        .write("dir/b.txt", "bee\n")
        .write("dir/c.txt", "sea\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .tick()
        .write("a.txt", "one\ntwo\n")
        .git(["commit", "-q", "-am", "second"])
        .tick()
        .write("a.txt", "one\ntwo\nthree\n")
        .git(["add", "a.txt"])
        .write("a.txt", "one\ntwo\nthree\nfour\n")
        .write("dir/b.txt", "bee\nbuzz\n")
        .remove("dir/c.txt")
        .write("added.txt", "added\n")
        .git(["add", "added.txt"])
        .write("new/top.txt", "top\n")
        .write("debug.log", "ignored\n")
}

#[test]
fn push_list_and_pop_like_git() {
    let (git, lib) = (changed(), changed());
    if git.is_skipped() {
        return;
    }
    let repo = open(&lib);
    let git = git.git(["stash", "push", "-q"]);
    let id = repo.stash_push(StashOptions::new()).unwrap().unwrap();
    assert_eq!(state(&lib), state(&git));
    assert_eq!(
        id.to_hex(),
        text(git.git_stdout(["rev-parse", "stash"])).trim()
    );
    assert_eq!(
        std::fs::read_to_string(lib.work_dir().join("a.txt")).unwrap(),
        "one\ntwo\n"
    );

    let stashes = repo.stashes().unwrap();
    assert_eq!(stashes.len(), 1);
    assert_eq!(stashes[0].id, id);
    let short = text(git.git_stdout(["rev-parse", "--short", "HEAD"]));
    assert_eq!(
        stashes[0].message,
        format!("WIP on main: {} second", short.trim())
    );

    // Nothing left to save.
    assert_eq!(repo.stash_push(StashOptions::new()).unwrap(), None);

    let git = git.git(["stash", "pop", "-q"]);
    assert_eq!(
        repo.stash_pop(0, StashApplyOptions::new()).unwrap(),
        StashOutcome::Applied
    );
    assert_eq!(state(&lib), state(&git));
    assert!(repo.stashes().unwrap().is_empty());
    let err = repo.stash_drop(0).unwrap_err();
    assert!(matches!(err, Error::Refused { .. }), "{err:?}");
    assert_eq!(err.to_string(), "No stash entries found.");
}

#[test]
fn push_options_like_git() {
    type Case = (&'static [&'static str], fn(StashOptions) -> StashOptions);
    let cases: [Case; 5] = [
        (&["stash", "push", "-q", "--keep-index"], |o| {
            o.keep_index(true)
        }),
        (&["stash", "push", "-q", "--include-untracked"], |o| {
            o.include_untracked(true)
        }),
        (&["stash", "push", "-q", "--staged"], |o| o.staged(true)),
        (
            &["stash", "push", "-q", "-m", "only dir", "--", "dir"],
            |o| o.message("only dir").paths(["dir"]),
        ),
        (&["stash", "push", "-q", "-m", "msg"], |o| o.message("msg")),
    ];
    for (args, options) in cases {
        // --staged needs paths with only staged changes.
        let make = || {
            let fx = changed();
            if args.contains(&"--staged") {
                fx.git(["add", "a.txt"])
            } else {
                fx
            }
        };
        let (git, lib) = (make(), make());
        if git.is_skipped() {
            return;
        }
        let git = git.git(args);
        let id = open(&lib).stash_push(options(StashOptions::new())).unwrap();
        assert!(id.is_some(), "{args:?}");
        assert_eq!(state(&lib), state(&git), "{args:?}");

        // And back, restoring the index (which git may refuse).
        let ok = git
            .git_output(["stash", "pop", "-q", "--index"])
            .status
            .success();
        let out = open(&lib).stash_pop(0, StashApplyOptions::new().index(true));
        assert_eq!(
            ok,
            matches!(out, Ok(StashOutcome::Applied)),
            "{args:?}: {out:?}"
        );
        assert_eq!(state(&lib), state(&git), "{args:?} pop --index");
    }
}

#[test]
fn apply_with_conflicts_keeps_the_entry_like_git() {
    let make = || {
        Fixture::new()
            .git(["init", "-q"])
            .write("a.txt", "one\n")
            .git(["add", "."])
            .git(["commit", "-q", "-m", "first"])
            .tick()
            .write("a.txt", "stashed\n")
            .git(["stash", "-q"])
            .tick()
            .write("a.txt", "committed\n")
            .git(["commit", "-q", "-am", "second"])
            .tick()
    };
    let (git, lib) = (make(), make());
    if git.is_skipped() {
        return;
    }
    let repo = open(&lib);
    let _ = git.git_output(["stash", "pop", "-q"]);
    let out = repo.stash_pop(0, StashApplyOptions::new()).unwrap();
    let StashOutcome::Conflicts { conflicts } = out else {
        panic!("{out:?}");
    };
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].path, "a.txt");
    assert_eq!(state(&lib), state(&git));
    assert_eq!(
        std::fs::read_to_string(lib.work_dir().join("a.txt")).unwrap(),
        std::fs::read_to_string(git.work_dir().join("a.txt")).unwrap()
    );
    assert_eq!(repo.stashes().unwrap().len(), 1);

    // An unmerged index refuses another application.
    let err = repo.stash_apply(0, StashApplyOptions::new()).unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }), "{err:?}");
}

#[test]
fn drop_the_middle_entry_like_git() {
    let make = || {
        let mut fx = Fixture::new()
            .git(["init", "-q"])
            .write("a.txt", "one\n")
            .git(["add", "."])
            .git(["commit", "-q", "-m", "first"]);
        for n in 0..3 {
            fx = fx
                .tick()
                .write("a.txt", format!("change {n}\n"))
                .git(["stash", "-q"]);
        }
        fx
    };
    let (git, lib) = (make(), make());
    if git.is_skipped() {
        return;
    }
    let repo = open(&lib);
    let middle = repo.stashes().unwrap()[1].id;
    let git = git.git(["stash", "drop", "-q", "stash@{1}"]);
    assert_eq!(repo.stash_drop(1).unwrap(), middle);
    assert_eq!(state(&lib), state(&git));
    assert_eq!(
        text(lib.git_stdout(["reflog", "show", "--format=%H %gs", "refs/stash"])),
        text(git.git_stdout(["reflog", "show", "--format=%H %gs", "refs/stash"]))
    );
    let err = repo.stash_drop(5).unwrap_err();
    assert!(matches!(err, Error::RevisionNotFound { .. }), "{err:?}");
}
