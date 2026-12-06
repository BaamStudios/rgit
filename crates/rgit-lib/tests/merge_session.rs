// SPDX-License-Identifier: MIT
//! The merge session shared with the command line
//! (`rgit_porcelain::merge::session`) through the library, against the
//! reference `git`: several strategies in turn, `--squash` with
//! conflicts, the message of an annotated tag and `commit.cleanup`.

use std::path::{Path, PathBuf};

use rgit::{MapEnv, MergeOptions, MergeOutcome, OpenOptions, Repository};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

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

fn read(dir: &Path, rel: &str) -> Option<Vec<u8>> {
    std::fs::read(dir.join(rel)).ok()
}

/// The same commits, index, files and state files on both sides.
fn assert_same(fx: &Fixture, lib: &Path, files: &[&str]) {
    for args in [
        &["log", "--all", "--format=%H %P %B"][..],
        &["ls-files", "-s"],
        &["status", "--porcelain"],
        &["reflog", "-1", "--format=%gs"],
    ] {
        let mut l = vec!["-C", "../lib"];
        l.extend_from_slice(args);
        assert_eq!(
            fx.git_stdout(l),
            fx.git_stdout(args.to_vec()),
            "git {args:?}"
        );
    }
    let git = fx.work_dir();
    for f in files {
        assert_eq!(read(lib, f), read(&git, f), "{f}");
    }
}

/// `main` and `topic` change different lines of `a.txt`; `clash` the same
/// line as `main`; `v1` is an annotated tag on `topic`.
fn branches() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write("a.txt", "1\n2\n3\n4\n5\n6\n7\n8\n")
        .write("b.txt", "b\n")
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
        .git(["tag", "-a", "-m", "Version one\n\nWith a body.", "v1"])
        .tick()
        .git(["switch", "-q", "clash"])
        .write("a.txt", "1\n2\n3\n4\n5\n6\n7\n8 clash\n")
        .git(["commit", "-q", "-am", "clash change"])
        .tick()
        .git(["switch", "-q", "main"])
}

#[test]
fn several_strategies_in_turn_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    // resolve first: the trivial merge needs file-level merging, then
    // resolve merges the file; git and the library end the same way.
    let fx = fx.git(["config", "pull.twohead", "resolve ort"]);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["merge", "-q", "--no-edit", "topic"]);
    let outcome = repo.merge("topic", &MergeOptions::new()).unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Merged { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["a.txt", ".git/ORIG_HEAD"]);
}

#[test]
fn squash_with_conflicts_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let out = fx.git_output(["merge", "-q", "--squash", "clash"]);
    assert!(!out.status.success());
    let outcome = repo
        .merge("clash", &MergeOptions::new().squash(true))
        .unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Conflicts { .. }),
        "{outcome:?}"
    );
    assert_same(
        &fx,
        &lib,
        &[
            "a.txt",
            ".git/SQUASH_MSG",
            ".git/MERGE_MSG",
            ".git/AUTO_MERGE",
        ],
    );
    assert!(!lib.join(".git/MERGE_HEAD").exists());
}

#[test]
fn annotated_tag_message_and_cleanup_like_git() {
    let fx = branches();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .git(["config", "commit.cleanup", "strip"])
        .git(["config", "merge.log", "true"]);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["merge", "-q", "--no-edit", "v1"]);
    let outcome = repo.merge("v1", &MergeOptions::new()).unwrap();
    assert!(
        matches!(outcome, MergeOutcome::Merged { .. }),
        "{outcome:?}"
    );
    assert_same(&fx, &lib, &["a.txt"]);
}
