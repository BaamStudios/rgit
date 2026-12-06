// SPDX-License-Identifier: MIT
//! The index and commit API (`add`, `remove`, `commit`, `reset`,
//! `restore`, the index handle) against the reference `git`.
//!
//! Most tests build the same repository twice: git runs the command in
//! one, the library does the same in the other, and then git is asked
//! about both (`ls-files --stage`, `status --porcelain`, `rev-parse`,
//! the reflog). The library sees the identity and the clock of the
//! fixture through a `MapEnv`, so its commits get the same ids as git's.

use rgit::{
    AddOptions, CommitOptions, EntryMode, Error, MapEnv, MoveOptions, OpenOptions, RemoveOptions,
    Repository, ResetMode, RestoreOptions,
};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

/// The repository of `fx`, with the identity, clock and home of the
/// fixture.
fn open(fx: &Fixture) -> Repository {
    open_with(fx, &[])
}

/// [`open`] with more environment variables.
fn open_with(fx: &Fixture, extra: &[(&str, &str)]) -> Repository {
    let date = format!("{} +0000", fx.time());
    let home = fx.home_dir();
    let mut vars = vec![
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
    ];
    vars.extend_from_slice(extra);
    OpenOptions::new()
        .environment(MapEnv::new(vars))
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("git output is UTF-8 in these tests")
}

/// What git says about the state of a repository.
fn state(fx: &Fixture) -> String {
    let mut out = String::new();
    for args in [
        &["rev-parse", "HEAD"][..],
        &["ls-files", "--stage"],
        &["status", "--porcelain", "--untracked-files=all"],
        &["log", "-g", "--format=%gs", "-3"],
    ] {
        out.push_str(&format!("$ git {}\n", args.join(" ")));
        out.push_str(&text(fx.git_output(args).stdout));
    }
    out
}

/// A repository with two commits and a work tree with changes of every
/// kind: modified, deleted, new, new and ignored.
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
        .remove("dir/c.txt")
        .write("dir/new.txt", "new\n")
        .write("top.txt", "top\n")
        .write("debug.log", "ignored\n")
}

#[test]
fn add_stages_like_git() {
    let (git, lib) = (changed(), changed());
    if git.is_skipped() {
        return;
    }
    let git = git.git(["add", "dir", "a.txt"]);
    let done = open(&lib).add(["dir", "a.txt"], AddOptions::new()).unwrap();
    assert_eq!(state(&lib), state(&git));
    assert_eq!(done.added, ["a.txt", "dir/new.txt"]);
    assert_eq!(done.removed, ["dir/c.txt"]);
    assert!(done.ignored.is_empty());

    // Everything (`git add -A`), and `-u`.
    let (git, lib) = (changed().git(["add", "-A"]), changed());
    open(&lib).add([] as [&str; 0], AddOptions::new()).unwrap();
    assert_eq!(state(&lib), state(&git));
    let (git, lib) = (changed().git(["add", "-u"]), changed());
    open(&lib)
        .add([] as [&str; 0], AddOptions::new().update(true))
        .unwrap();
    assert_eq!(state(&lib), state(&git));

    // Intent to add.
    let (git, lib) = (changed().git(["add", "-N", "top.txt"]), changed());
    open(&lib)
        .add(["top.txt"], AddOptions::new().intent_to_add(true))
        .unwrap();
    assert_eq!(state(&lib), state(&git));
}

/// Files above `core.bigFileThreshold` are streamed into a pack of their
/// own, as `git add` does; the index is the same.
#[test]
fn add_streams_large_files() {
    let big = "x".repeat(4096);
    let fixture = || {
        Fixture::new()
            .git(["init", "-q"])
            .git(["config", "core.bigFileThreshold", "1k"])
            .write("big.bin", &big)
            .write("small.txt", "small\n")
    };
    let (git, lib) = (fixture(), fixture());
    if git.is_skipped() {
        return;
    }
    let git = git.git(["add", "."]);
    open(&lib).add(["."], AddOptions::new()).unwrap();
    assert_eq!(state(&lib), state(&git));
    // The large blob is not a loose object.
    let id = text(lib.git_output(["rev-parse", ":big.bin"]).stdout);
    let id = id.trim();
    let loose = lib
        .work_dir()
        .join(".git/objects")
        .join(&id[..2])
        .join(&id[2..]);
    assert!(!loose.exists());
    assert_eq!(text(lib.git_output(["cat-file", "-p", id]).stdout), big);
}

#[test]
fn add_reports_ignored_and_unmatched_paths() {
    let fx = changed();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let before = state(&fx);
    let done = repo
        .add(["debug.log", "top.txt"], AddOptions::new().dry_run(true))
        .unwrap();
    assert_eq!(done.added, ["top.txt"]);
    assert_eq!(done.ignored, ["debug.log"]);
    assert_eq!(state(&fx), before, "a dry run changes nothing");

    let done = repo
        .add(["debug.log"], AddOptions::new().force(true))
        .unwrap();
    assert_eq!(done.added, ["debug.log"]);

    let err = repo.add(["nothing-here"], AddOptions::new()).unwrap_err();
    assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
    let git = fx.git_output(["add", "nothing-here"]);
    assert_eq!(format!("fatal: {err}\n"), text(git.stderr));
}

#[test]
fn remove_like_git() {
    let (git, lib) = (changed(), changed());
    if git.is_skipped() {
        return;
    }
    let git = git
        .git(["rm", "-q", "dir/b.txt"])
        .git(["rm", "-q", "--cached", "a.txt", "--force"]);
    let repo = open(&lib);
    assert_eq!(
        repo.remove(["dir/b.txt"], RemoveOptions::new()).unwrap(),
        ["dir/b.txt"]
    );
    repo.remove(["a.txt"], RemoveOptions::new().cached(true).force(true))
        .unwrap();
    assert_eq!(state(&lib), state(&git));
    assert!(!lib.work_dir().join("dir/b.txt").exists());
}

#[test]
fn remove_refuses_what_git_refuses() {
    let fx = changed();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    for (args, options) in [
        (vec!["rm", "a.txt"], RemoveOptions::new()),
        (vec!["rm", "dir"], RemoveOptions::new()),
        (vec!["rm", "nothing-here"], RemoveOptions::new()),
    ] {
        let err = repo.remove([args[1]], options).unwrap_err();
        let git = text(fx.git_output(&args).stderr);
        let mut ours = String::new();
        for d in err.diagnostics() {
            ours.push_str(&format!("{d}\n"));
        }
        match &err {
            // git prints the list as an error and exits with 1.
            Error::Conflict { paths, .. } => {
                assert_eq!(paths, &["a.txt"]);
                ours.push_str(&format!("error: {err}\n"));
            }
            _ => ours.push_str(&format!("fatal: {err}\n")),
        }
        assert_eq!(ours, git, "git {args:?}");
    }
}

#[test]
fn commit_makes_the_commit_git_makes() {
    let (git, lib) = (changed(), changed());
    if git.is_skipped() {
        return;
    }
    let git = git
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "third\n\n  with a body  \n\n"]);
    let repo = open(&lib);
    repo.add([] as [&str; 0], AddOptions::new()).unwrap();
    let id = repo
        .commit(CommitOptions::new().message("third\n\n  with a body  \n\n"))
        .unwrap();
    assert_eq!(
        id.to_string(),
        text(git.git_stdout(["rev-parse", "HEAD"])).trim()
    );
    assert_eq!(state(&lib), state(&git));

    // Amend, with a sign-off.
    let git = git
        .tick()
        .git(["commit", "-q", "--amend", "-s", "-m", "third, amended"]);
    let lib = lib.tick();
    let id = open(&lib)
        .commit(
            CommitOptions::new()
                .amend(true)
                .signoff(true)
                .message("third, amended"),
        )
        .unwrap();
    assert_eq!(
        id.to_string(),
        text(git.git_stdout(["rev-parse", "HEAD"])).trim()
    );
    assert_eq!(state(&lib), state(&git));
}

/// A commit during a cherry-pick concludes it as `git commit` does:
/// the reflog says so and `CHERRY_PICK_HEAD` goes.
#[test]
fn commit_concludes_a_cherry_pick() {
    let fixture = || {
        let fx = Fixture::new()
            .git(["init", "-q", "-b", "main"])
            .write("a.txt", "base\n")
            .git(["add", "."])
            .git(["commit", "-q", "-m", "base"])
            .tick()
            .git(["checkout", "-q", "-b", "side"])
            .write("a.txt", "side\n")
            .git(["commit", "-q", "-am", "side"])
            .tick()
            .git(["checkout", "-q", "main"])
            .write("a.txt", "main\n")
            .git(["commit", "-q", "-am", "main"])
            .tick();
        // Conflicts: git exits with 1.
        let _ = fx.git_output(["cherry-pick", "side"]);
        fx.write("a.txt", "both\n").git(["add", "a.txt"])
    };
    let (git, lib) = (fixture(), fixture());
    if git.is_skipped() {
        return;
    }
    let git = git.git(["commit", "-q", "-m", "picked"]);
    open(&lib)
        .commit(CommitOptions::new().message("picked"))
        .unwrap();
    // The commit keeps the author of the picked commit, as git's does.
    assert_eq!(state(&lib), state(&git));
    assert!(!lib.work_dir().join(".git/CHERRY_PICK_HEAD").exists());
}

#[test]
fn commit_on_an_unborn_branch_and_nothing_to_commit() {
    let make = || {
        Fixture::new()
            .git(["init", "-q"])
            .write("a.txt", "a\n")
            .git(["add", "a.txt"])
    };
    let (git, lib) = (make(), make());
    if git.is_skipped() {
        return;
    }
    let git = git.git(["commit", "-q", "-m", "root"]);
    let repo = open(&lib);
    repo.commit(CommitOptions::new().message("root")).unwrap();
    assert_eq!(state(&lib), state(&git));

    let err = repo
        .commit(CommitOptions::new().message("again"))
        .unwrap_err();
    assert!(matches!(err, Error::NothingToCommit), "{err:?}");
    assert_eq!(err.exit_code(), 1);
    let git = git.git_output(["commit", "-q", "-m", "again"]);
    assert_eq!(git.status.code(), Some(1));

    // --allow-empty makes it anyway.
    let git = make().git(["commit", "-q", "-m", "root"]).git([
        "commit",
        "-q",
        "--allow-empty",
        "-m",
        "empty",
    ]);
    repo.commit(CommitOptions::new().allow_empty(true).message("empty"))
        .unwrap();
    assert_eq!(state(&lib), state(&git));
}

#[cfg(unix)]
#[test]
fn commit_runs_hooks_only_when_asked() {
    let fx = changed();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write_executable(
            ".git/hooks/pre-commit",
            "#!/bin/sh\necho refused by pre-commit >&2\nexit 3\n",
        )
        .write_executable(
            ".git/hooks/commit-msg",
            "#!/bin/sh\necho 'Hooked: yes' >>\"$1\"\n",
        )
        .git(["add", "-A"]);
    let repo = open(&fx);
    let err = repo
        .commit(CommitOptions::new().message("hooked").run_hooks(true))
        .unwrap_err();
    match &err {
        Error::HookFailed { hook, code, output } => {
            assert_eq!(hook, "pre-commit");
            assert_eq!(*code, 3);
            assert_eq!(output, "refused by pre-commit\n");
        }
        other => panic!("{other:?}"),
    }
    assert_eq!(err.exit_code(), 1);

    // Without hooks the commit is made; with a passing pre-commit the
    // commit-msg hook edits the message.
    std::fs::remove_file(fx.work_dir().join(".git/hooks/pre-commit")).unwrap();
    let id = repo
        .commit(CommitOptions::new().message("hooked").run_hooks(true))
        .unwrap();
    let message = repo.find_commit(&id).unwrap().message;
    assert_eq!(message, "hooked\nHooked: yes\n");
    let id = repo
        .commit(CommitOptions::new().message("plain").allow_empty(true))
        .unwrap();
    assert_eq!(repo.find_commit(&id).unwrap().message, "plain\n");
}

#[test]
fn reset_like_git() {
    for (flag, mode) in [
        ("--soft", ResetMode::Soft),
        ("--mixed", ResetMode::Mixed),
        ("--hard", ResetMode::Hard),
    ] {
        let make = || changed().git(["add", "-A"]);
        let (git, lib) = (make(), make());
        if git.is_skipped() {
            return;
        }
        let git = git.git(["reset", "-q", flag, "HEAD~1"]);
        open(&lib).reset("HEAD~1", mode, [] as [&str; 0]).unwrap();
        assert_eq!(state(&lib), state(&git), "reset {flag}");
        assert_eq!(
            git.git_stdout(["rev-parse", "ORIG_HEAD"]),
            lib.git_stdout(["rev-parse", "ORIG_HEAD"])
        );
    }

    // With paths: only the index entries.
    let make = || changed().git(["add", "-A"]);
    let (git, lib) = (make(), make());
    let git = git.git(["reset", "-q", "HEAD", "--", "dir"]);
    let repo = open(&lib);
    repo.reset("HEAD", ResetMode::Mixed, ["dir"]).unwrap();
    assert_eq!(state(&lib), state(&git));
    let err = repo.reset("HEAD", ResetMode::Hard, ["dir"]).unwrap_err();
    let out = git.git_output(["reset", "--hard", "HEAD", "--", "dir"]);
    assert_eq!(format!("fatal: {err}\n"), text(out.stderr));
}

#[test]
fn restore_like_git() {
    let make = || changed().git(["add", "dir/new.txt"]);
    let (git, lib) = (make(), make());
    if git.is_skipped() {
        return;
    }
    let repo = open(&lib);

    // The work tree from the index, then the index from HEAD.
    let git =
        git.git(["restore", "a.txt", "dir/c.txt"])
            .git(["restore", "--staged", "dir/new.txt"]);
    repo.restore(RestoreOptions::new(["a.txt", "dir/c.txt"]))
        .unwrap();
    repo.restore(
        RestoreOptions::new(["dir/new.txt"])
            .staged(true)
            .worktree(false),
    )
    .unwrap();
    assert_eq!(state(&lib), state(&git));
    assert_eq!(
        std::fs::read(lib.work_dir().join("a.txt")).unwrap(),
        b"one\ntwo\n"
    );

    // Both from an older commit.
    let git = git.git([
        "restore",
        "--source=HEAD~1",
        "--staged",
        "--worktree",
        "a.txt",
    ]);
    repo.restore(RestoreOptions::new(["a.txt"]).source("HEAD~1").staged(true))
        .unwrap();
    assert_eq!(state(&lib), state(&git));

    let err = repo
        .restore(RestoreOptions::new(["nothing-here"]))
        .unwrap_err();
    let out = git.git_output(["restore", "nothing-here"]);
    assert_eq!(format!("error: {err}\n"), text(out.stderr));
}

#[test]
fn index_snapshot_and_editor() {
    let fx = changed();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let listed: String = repo
        .index()
        .unwrap()
        .entries()
        .map(|e| {
            format!(
                "{:o} {} {}\t{}\n",
                e.mode().bits(),
                e.id(),
                e.stage(),
                e.path()
            )
        })
        .collect();
    assert_eq!(listed, text(fx.git_stdout(["ls-files", "--stage"])));

    let blob = repo.write_blob(b"generated\n").unwrap();
    let mut editor = repo.index_editor().unwrap();
    // A second writer is locked out.
    assert!(matches!(repo.index_editor(), Err(Error::Locked { .. })));
    assert!(matches!(
        repo.add(["top.txt"], AddOptions::new()),
        Err(Error::Locked { .. })
    ));
    editor
        .add_entry("gen/data.txt", EntryMode::BLOB, blob)
        .unwrap();
    assert!(editor.remove("dir/b.txt"));
    assert!(!editor.remove("dir/missing.txt"));
    let staged = editor.add_path("top.txt").unwrap();
    editor.write().unwrap();

    let git = text(fx.git_stdout(["ls-files", "--stage", "gen", "top.txt", "dir/b.txt"]));
    assert_eq!(
        git,
        format!(
            "100644 {blob} 0\tgen/data.txt\n100644 {} 0\ttop.txt\n",
            staged.unwrap()
        )
    );
    // The editor dropped without writing changes nothing.
    let before = state(&fx);
    let mut editor = repo.index_editor().unwrap();
    editor.remove("a.txt");
    drop(editor);
    assert_eq!(state(&fx), before);
}

#[test]
fn rename_like_git() {
    let make = || {
        changed()
            .git(["add", "-A"])
            .write("dest/keep.txt", "keep\n")
            .git(["add", "dest/keep.txt"])
    };
    let (git, lib) = (make(), make());
    if git.is_skipped() {
        return;
    }
    let repo = open(&lib);

    // A file to a new name, a file into a directory, a whole directory.
    let git = git
        .git(["mv", "a.txt", "renamed.txt"])
        .git(["mv", "top.txt", "dest"])
        .git(["mv", "dir", "moved"]);
    let moved = repo
        .rename("a.txt", "renamed.txt", MoveOptions::new())
        .unwrap();
    assert_eq!(moved, vec![("a.txt".into(), "renamed.txt".into())]);
    repo.rename("top.txt", "dest", MoveOptions::new()).unwrap();
    let moved = repo.rename("dir/", "moved", MoveOptions::new()).unwrap();
    assert_eq!(moved[0], ("dir".into(), "moved".into()));
    assert!(moved.contains(&("dir/b.txt".into(), "moved/b.txt".into())));
    assert_eq!(state(&lib), state(&git));
    assert!(lib.work_dir().join("moved/b.txt").exists());

    // The checks git makes, with its texts.
    for (src, dst, args) in [
        ("nothing", "x", ["mv", "nothing", "x"]),
        (
            "renamed.txt",
            "dest/keep.txt",
            ["mv", "renamed.txt", "dest/keep.txt"],
        ),
        ("debug.log", "y", ["mv", "debug.log", "y"]),
    ] {
        let err = repo.rename(src, dst, MoveOptions::new()).unwrap_err();
        assert!(matches!(err, Error::Refused { .. }), "{err:?}");
        let out = git.git_output(args);
        assert_eq!(
            format!("fatal: {err}\n"),
            text(out.stderr),
            "mv {src} {dst}"
        );
    }

    // -f overwrites, -n changes nothing.
    let git = git.git(["mv", "-f", "renamed.txt", "dest/keep.txt"]);
    repo.rename(
        "dest/top.txt",
        "elsewhere.txt",
        MoveOptions::new().dry_run(true),
    )
    .unwrap();
    repo.rename(
        "renamed.txt",
        "dest/keep.txt",
        MoveOptions::new().force(true),
    )
    .unwrap();
    assert_eq!(state(&lib), state(&git));
}

#[test]
fn commit_signs_through_the_callback() {
    let fx = changed().git(["add", "-A"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let keep = std::sync::Arc::clone(&seen);
    let id =
        repo.commit(CommitOptions::new().message("signed").sign(Box::new(
            move |payload: &[u8]| {
                keep.lock().unwrap().extend_from_slice(payload);
                Ok(b"-----BEGIN SIG-----\nabc\n-----END SIG-----\n".to_vec())
            },
        )))
        .unwrap();
    // The signed payload is the commit without the signature header.
    let raw = text(fx.git_stdout(["cat-file", "commit", &id.to_string()]));
    assert!(raw.contains("gpgsig -----BEGIN SIG-----\n abc\n -----END SIG-----\n"));
    let payload = String::from_utf8(seen.lock().unwrap().clone()).unwrap();
    let without: String = raw
        .split_inclusive('\n')
        .filter(|l| !l.starts_with("gpgsig ") && !l.starts_with(' '))
        .collect();
    assert_eq!(payload, without);

    // A failing signer makes no commit.
    let before = fx.git_stdout(["rev-parse", "HEAD"]);
    let err = repo
        .commit(
            CommitOptions::new()
                .message("unsigned")
                .allow_empty(true)
                .sign(Box::new(|_: &[u8]| Err("no key".to_string()))),
        )
        .unwrap_err();
    assert_eq!(err.to_string(), "failed to write commit object");
    assert_eq!(fx.git_stdout(["rev-parse", "HEAD"]), before);
}

#[test]
fn amend_copies_notes_and_runs_post_rewrite_like_git() {
    let make = || {
        changed()
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", "third"])
            .git(["notes", "add", "-m", "a note", "HEAD"])
            .git(["config", "notes.rewriteRef", "refs/notes/commits"])
            .write_executable(
                ".git/hooks/post-rewrite",
                "#!/bin/sh\n{ echo \"$1\"; cat; } >.git/rewritten\n",
            )
            .tick()
    };
    let (git, lib) = (make(), make());
    if git.is_skipped() {
        return;
    }
    let git = git.git(["commit", "-q", "--amend", "-m", "amended"]);
    open(&lib)
        .commit(
            CommitOptions::new()
                .message("amended")
                .amend(true)
                .run_hooks(true),
        )
        .unwrap();
    assert_eq!(state(&lib), state(&git));
    for fx in [&git, &lib] {
        assert_eq!(text(fx.git_stdout(["notes", "show", "HEAD"])), "a note\n");
    }
    assert_eq!(
        git.git_stdout(["rev-parse", "refs/notes/commits"]),
        lib.git_stdout(["rev-parse", "refs/notes/commits"])
    );
    let rewritten =
        |fx: &Fixture| std::fs::read_to_string(fx.work_dir().join(".git/rewritten")).unwrap();
    assert_eq!(rewritten(&lib), rewritten(&git));
}

#[test]
fn amend_rewrites_notes_from_the_environment_like_git() {
    let make = || {
        changed()
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", "third"])
            .git(["notes", "add", "-m", "a note", "HEAD"])
            .git(["notes", "--ref", "other", "add", "-m", "other note", "HEAD"])
            .git(["config", "notes.rewriteRef", "refs/notes/commits"])
            .tick()
    };
    let missing = "notes ref refs/notes/nothing is invalid";
    for (mode, said) in [
        ("overwrite", &[missing][..]),
        (
            "bogus",
            &["Bad GIT_NOTES_REWRITE_MODE value: 'bogus'", missing],
        ),
    ] {
        let (git, lib) = (make(), make());
        if git.is_skipped() {
            return;
        }
        let vars = [
            (
                "GIT_NOTES_REWRITE_REF",
                "refs/notes/other:refs/notes/nothing",
            ),
            ("GIT_NOTES_REWRITE_MODE", mode),
        ];
        let git = vars
            .iter()
            .fold(git, |fx, (k, v)| fx.env(k, v))
            .git(["commit", "-q", "--amend", "-m", "amended"]);
        let repo = open_with(&lib, &vars);
        repo.commit(CommitOptions::new().message("amended").amend(true))
            .unwrap();
        let texts: Vec<String> = repo
            .take_diagnostics()
            .into_iter()
            .map(|d| d.text)
            .collect();
        assert_eq!(texts, said);
        assert_eq!(state(&lib), state(&git));
        for name in [
            "refs/notes/commits",
            "refs/notes/other",
            "refs/notes/nothing",
        ] {
            assert_eq!(
                git.git_output(["rev-parse", "--verify", "-q", name]).stdout,
                lib.git_output(["rev-parse", "--verify", "-q", name]).stdout,
                "{mode} {name}"
            );
        }
    }
}
