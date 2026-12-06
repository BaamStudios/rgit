// SPDX-License-Identifier: MIT
//! Custom merge strategies, the merge hooks and `--autostash` of the
//! library against the reference `git` (#587): each test builds a
//! repository with git, copies it, merges with git in one copy and with
//! the library in the other, and compares commits, index, files, state
//! and the stash list.

use std::path::{Path, PathBuf};

use rgit::{Error, MapEnv, MergeOptions, MergeOutcome, OpenOptions, Repository, StrategyResult};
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

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read(dir.join(rel))
        .ok()
        .map(|d| String::from_utf8_lossy(&d).into_owned())
}

/// The same commits, index, files and state on both sides.
fn assert_same(fx: &Fixture, lib: &Path, files: &[&str]) {
    for args in [
        &["log", "--all", "--format=%H %P %s"][..],
        &["log", "-1", "--format=%B"],
        &["rev-parse", "HEAD"],
        &["ls-files", "-s"],
        &["status", "--porcelain"],
        &["reflog", "-1", "--format=%gs"],
        &["stash", "list", "--format=%H %gs"],
    ] {
        let [lib, git] = both(fx, args);
        assert_eq!(
            String::from_utf8_lossy(&lib.1),
            String::from_utf8_lossy(&git.1),
            "git {args:?}"
        );
        assert_eq!(lib.0, git.0, "git {args:?}");
    }
    let git = fx.work_dir();
    for f in files {
        assert_eq!(read(lib, f), read(&git, f), "{f}");
    }
}

/// `main` and three topics from a common base, each changing its own
/// file; `clash` changes `a.txt` against `main`.
fn topics() -> Fixture {
    let mut fx = Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n")
        .write("b.txt", "b\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .tick();
    for (t, f) in [("t1", "x.txt"), ("t2", "y.txt"), ("t3", "z.txt")] {
        fx = fx
            .git(["switch", "-q", "-c", t, "main"])
            .write(f, format!("{t}\n"))
            .git(["add", f])
            .git(["commit", "-q", "-m", &format!("{t} adds {f}")])
            .tick()
            .write(f, format!("{t}\nmore\n"))
            .git(["commit", "-q", "-am", &format!("{t} extends {f}")])
            .tick();
    }
    fx.git(["switch", "-q", "-c", "clash", "main"])
        .write("a.txt", "1\n2\n3\n4\n5\n6\n7\n8 clash\n")
        .git(["commit", "-q", "-am", "clash change"])
        .tick()
        .git(["switch", "-q", "main"])
        .write("a.txt", "1\n2\n3\n4\n5\n6\n7\n8 main\n")
        .git(["commit", "-q", "-am", "main change"])
        .tick()
}

/// `main` and `topic`, each changing its own file.
fn fixture() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "a\n")
        .write("b.txt", "b\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .git(["switch", "-q", "-c", "topic"])
        .write("t.txt", "t\n")
        .git(["add", "t.txt"])
        .git(["commit", "-q", "-m", "topic adds t"])
        .tick()
        .git(["switch", "-q", "main"])
        .write("a.txt", "a main\n")
        .git(["commit", "-q", "-am", "main changes a"])
        .tick()
}

#[test]
fn custom_strategy_like_git() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    // A `git-merge-keep` program that keeps the index (the tree of HEAD).
    let bin = fx.home_dir().join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let program = bin.join("git-merge-keep");
    std::fs::write(&program, "#!/bin/sh\nexit 0\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    #[cfg(not(unix))]
    return;
    let path = format!(
        "{}:{}",
        bin.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx
        .env("PATH", &path)
        .git(["merge", "-q", "--no-edit", "-s", "keep", "topic"]);
    let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let record = std::sync::Arc::clone(&seen);
    let options = MergeOptions::new().custom_strategy("keep", move |request| {
        record.lock().unwrap().push(request.program_args());
        StrategyResult::Clean
    });
    let outcome = repo.merge("topic", &options).unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Merged { .. }),
        "{outcome:?}"
    );
    let args = seen.lock().unwrap().clone();
    assert_eq!(args.len(), 1);
    assert_eq!(args[0][1], "--");
    assert_eq!(args[0][2], "HEAD");
    assert_same(&fx, &lib, &["a.txt", "t.txt"]);
}

#[test]
fn custom_strategy_that_fails() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let options = MergeOptions::new().custom_strategy("nope", |_| StrategyResult::Failed);
    let err = repo.merge("topic", &options).unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }), "{err:?}");
    assert_eq!(
        repo.head().unwrap().id(),
        Some(repo.rev_parse("main").unwrap())
    );
}

#[test]
fn hooks_like_git() {
    let fx = fixture()
        .write_executable(
            ".git/hooks/prepare-commit-msg",
            "#!/bin/sh\n{ echo \"prepared ($2)\"; cat \"$1\"; } > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
        )
        .write_executable(
            ".git/hooks/commit-msg",
            "#!/bin/sh\n{ echo checked; cat \"$1\"; } > \"$1.new\" && mv \"$1.new\" \"$1\"\n",
        )
        .write_executable(".git/hooks/post-merge", "#!/bin/sh\necho \"post $1\" > post.out\n");
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["merge", "-q", "--no-edit", "topic"]);
    let outcome = repo
        .merge("topic", &MergeOptions::new().run_hooks(true))
        .unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Merged { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["post.out", "t.txt"]);
}

#[test]
fn failing_pre_merge_commit_hook_like_git() {
    let fx = fixture().write_executable(
        ".git/hooks/pre-merge-commit",
        "#!/bin/sh\necho refused\nexit 3\n",
    );
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let out = fx.git_output(["merge", "-q", "--no-edit", "topic"]);
    assert!(!out.status.success());
    // Without run_hooks the hook does not run.
    let err = repo
        .merge("topic", &MergeOptions::new().run_hooks(true))
        .unwrap_err();
    match err {
        Error::HookFailed { hook, code, output } => {
            assert_eq!(hook, "pre-merge-commit");
            assert_eq!(code, 3);
            assert_eq!(output, "refused\n");
        }
        other => panic!("{other:?}"),
    }
    assert_same(
        &fx,
        &lib,
        &[
            ".git/MERGE_HEAD",
            ".git/MERGE_MSG",
            ".git/MERGE_MODE",
            "t.txt",
        ],
    );
}

#[test]
fn autostash_like_git() {
    let fx = fixture().write("b.txt", "b local\n");
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["merge", "-q", "--no-edit", "--autostash", "topic"]);
    let outcome = repo
        .merge("topic", &MergeOptions::new().autostash(true))
        .unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Merged { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["b.txt", "t.txt", ".git/MERGE_AUTOSTASH"]);
}

#[test]
fn autostash_with_a_stopped_merge_like_git() {
    // `merge.autoStash` and a conflict: the stash waits for the end.
    let fx = fixture()
        .git(["switch", "-q", "topic"])
        .write("a.txt", "a topic\n")
        .git(["commit", "-q", "-am", "topic changes a"])
        .tick()
        .git(["switch", "-q", "main"])
        .git(["config", "merge.autoStash", "true"])
        .write("b.txt", "b local\n");
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let out = fx.git_output(["merge", "-q", "--no-edit", "topic"]);
    assert!(!out.status.success());
    let outcome = repo.merge("topic", &MergeOptions::new()).unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Conflicts { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["b.txt", ".git/MERGE_AUTOSTASH"]);
    // Abort: the local change comes back.
    let fx = fx.git(["merge", "--abort"]);
    repo.abort_operation().unwrap();
    assert_same(&fx, &lib, &["a.txt", "b.txt", ".git/MERGE_AUTOSTASH"]);
}
