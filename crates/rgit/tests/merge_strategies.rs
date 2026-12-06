// SPDX-License-Identifier: MIT
//! Merge strategies, several heads, the default message (tag messages,
//! `merge.log`) and merge attributes of the library against the
//! reference `git`: each test builds a repository with git, copies it,
//! merges with git in one copy and with the library in the other, and
//! compares the commits (same ids: same author, committer, dates and
//! messages), the index, the files and the state files.

use std::path::{Path, PathBuf};

use rgit::{Error, MapEnv, MergeOptions, MergeOutcome, MergeStrategy, OpenOptions, Repository};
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

#[test]
fn octopus_like_git() {
    let fx = topics();
    if fx.is_skipped() {
        return;
    }
    let fx = fx.git(["config", "merge.log", "true"]);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["merge", "-q", "--no-edit", "t1", "t2", "t3"]);
    let outcome = repo
        .merge_heads(&["t1", "t2", "t3"], &MergeOptions::new())
        .unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Merged { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["x.txt", "y.txt", "z.txt", "ORIG_HEAD"]);
}

#[test]
fn octopus_conflict_at_the_last_head_like_git() {
    let fx = topics();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let out = fx.git_output(["merge", "-q", "--no-edit", "t1", "clash"]);
    assert!(!out.status.success());
    let outcome = repo
        .merge_heads(&["t1", "clash"], &MergeOptions::new())
        .unwrap();
    assert!(
        matches!(&outcome, MergeOutcome::Conflicts { conflicts } if conflicts.len() == 1),
        "{outcome:?}"
    );
    assert_same(
        &fx,
        &lib,
        // git labels the markers of a.txt with temporary file names.
        &[
            "x.txt",
            ".git/MERGE_HEAD",
            ".git/MERGE_MSG",
            ".git/MERGE_MODE",
        ],
    );

    // A conflict before the last head: the octopus fails.
    let fx2 = topics();
    let lib2 = copy(&fx2);
    let repo2 = open(&fx2, &lib2);
    let err = repo2
        .merge_heads(&["clash", "t1"], &MergeOptions::new())
        .unwrap_err();
    assert!(matches!(err, Error::Conflict { .. }), "{err:?}");
}

#[test]
fn strategies_ours_resolve_subtree_like_git() {
    for (strategy, name) in [
        (MergeStrategy::Ours, "ours"),
        (MergeStrategy::Resolve, "resolve"),
        (MergeStrategy::Subtree, "subtree"),
        (MergeStrategy::Recursive, "recursive"),
    ] {
        let fx = topics();
        if fx.is_skipped() {
            return;
        }
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let fx = fx.git(["merge", "-q", "--no-edit", "-s", name, "t1"]);
        let outcome = repo
            .merge("t1", &MergeOptions::new().strategy(strategy))
            .unwrap();
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "{name}: {outcome:?}"
        );
        assert_same(&fx, &lib, &["x.txt", "a.txt"]);

        // Several heads with ours.
        if strategy == MergeStrategy::Ours {
            let fx = fx.tick();
            let repo = open(&fx, &lib);
            let fx = fx.git(["merge", "-q", "--no-edit", "-s", "ours", "t2", "t3"]);
            repo.merge_heads(&["t2", "t3"], &MergeOptions::new().strategy(strategy))
                .unwrap();
            assert_same(&fx, &lib, &["y.txt"]);
        }
    }
}

#[test]
fn resolve_conflict_like_git() {
    let fx = topics();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let out = fx.git_output(["merge", "-q", "--no-edit", "-s", "resolve", "clash"]);
    assert!(!out.status.success());
    let outcome = repo
        .merge(
            "clash",
            &MergeOptions::new().strategy(MergeStrategy::Resolve),
        )
        .unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Conflicts { .. }),
        "{outcome:?}"
    );
    // The conflict markers carry temporary file names: compare the index
    // and the state, not the file.
    assert_same(&fx, &lib, &[".git/MERGE_HEAD", ".git/MERGE_MSG"]);
}

#[test]
fn tag_message_and_log_in_the_default_message_like_git() {
    let fx = topics();
    if fx.is_skipped() {
        return;
    }
    let fx = fx.git(["tag", "-a", "-m", "Release one\n\nwith notes", "v1", "t1"]);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["merge", "-q", "--no-edit", "--log=1", "v1"]);
    repo.merge("v1", &MergeOptions::new().log(1)).unwrap();
    assert_same(&fx, &lib, &["x.txt"]);
}

#[test]
fn merge_attributes_like_git() {
    let fx = topics();
    if fx.is_skipped() {
        return;
    }
    // a.txt merges with the union driver: no conflict.
    let fx = fx
        .write(".gitattributes", "a.txt merge=union\n")
        .git(["add", ".gitattributes"])
        .git(["commit", "-q", "-m", "attributes"])
        .tick();
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["merge", "-q", "--no-edit", "clash"]);
    let outcome = repo.merge("clash", &MergeOptions::new()).unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Merged { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["a.txt"]);
}
