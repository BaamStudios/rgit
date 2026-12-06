// SPDX-License-Identifier: MIT
//! The per-input loop of `git apply` shared with the command line
//! (`rgit_porcelain::apply::session`) through [`Repository::apply`],
//! against the reference `git`: `--check`, `--stat`, `--numstat`,
//! `--summary`, `--include`/`--exclude`, `--intent-to-add`, `.rej` files
//! and `--3way` with a file both sides added.

use std::path::{Path, PathBuf};

use rgit::{ApplyOptions, ApplyTarget, Error, FileResult, MapEnv, OpenOptions, Repository};
use rgit_difftest::Fixture;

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
    // The copies have new stat data.
    for dir in [".", "../lib"] {
        let _ = fx.git_output(["-C", dir, "update-index", "-q", "--refresh"]);
    }
    to
}

fn open(fx: &Fixture, dir: &Path) -> Repository {
    let home = fx.home_dir();
    let env = MapEnv::new([
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("HOME", home.to_str().unwrap()),
    ]);
    OpenOptions::new().environment(env).open(dir).unwrap()
}

/// What git says about both copies.
fn assert_same(fx: &Fixture, lib: &Path, files: &[&str]) {
    for args in [&["ls-files", "-s"][..], &["status", "--porcelain"]] {
        let mut l = vec!["-C", "../lib"];
        l.extend_from_slice(args);
        assert_eq!(
            String::from_utf8_lossy(&fx.git_stdout(l)),
            String::from_utf8_lossy(&fx.git_stdout(args.to_vec())),
            "git {args:?}"
        );
    }
    for f in files {
        assert_eq!(
            std::fs::read(lib.join(f)).ok(),
            std::fs::read(fx.work_dir().join(f)).ok(),
            "{f}"
        );
    }
}

/// A repository with a few files and a patch that modifies, creates,
/// deletes and renames them (made with git, then the changes undone).
fn repo_and_patch() -> (Fixture, Vec<u8>) {
    let lines: String = (1..=20).map(|i| format!("line {i}\n")).collect();
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", &lines)
        .write("b.txt", "bee\n")
        .write("dir/c.txt", "see\nsee\nsee\n")
        .write("gone.txt", "bye\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .tick();
    let changed = lines
        .replace("line 3\n", "line three\n")
        .replace("line 18\n", "line eighteen\n");
    let fx = fx
        .write("a.txt", changed)
        .write("new.txt", "fresh\n")
        .git(["add", "new.txt"])
        .git(["rm", "-q", "gone.txt"])
        .git(["mv", "dir/c.txt", "dir/moved.txt"])
        .write("dir/moved.txt", "see\nsee\nsea\n");
    if fx.is_skipped() {
        return (fx, Vec::new());
    }
    let patch = fx.git_stdout(["diff", "-M", "HEAD"]);
    let fx = fx.git(["reset", "-q", "--hard"]).git(["clean", "-q", "-f"]);
    (fx, patch)
}

#[test]
fn check_and_descriptions_like_git() {
    let (fx, patch) = repo_and_patch();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    std::fs::write(fx.work_dir().join("../p.diff"), &patch).unwrap();
    for (flags, options) in [
        (&["--stat"][..], ApplyOptions::new().stat(true)),
        (&["--numstat"], ApplyOptions::new().numstat(true)),
        (&["--summary"], ApplyOptions::new().summary(true)),
        (
            &["--stat", "--numstat", "--summary"],
            ApplyOptions::new().stat(true).numstat(true).summary(true),
        ),
        (&["--check"], ApplyOptions::new().check(true)),
    ] {
        let mut args = vec!["apply"];
        args.extend_from_slice(flags);
        args.push("../p.diff");
        let expected = fx.git_stdout(args);
        let outcome = repo.apply(&patch, &options).unwrap();
        assert_eq!(
            String::from_utf8_lossy(&outcome.report),
            String::from_utf8_lossy(&expected),
            "{flags:?}"
        );
    }
    assert_same(&fx, &lib, &["a.txt", "new.txt", "gone.txt", "dir/c.txt"]);

    // --check of a patch that does not apply.
    std::fs::write(lib.join("a.txt"), "other\n").unwrap();
    std::fs::write(fx.work_dir().join("a.txt"), "other\n").unwrap();
    let out = fx.git_output(["apply", "--check", "../p.diff"]);
    assert!(!out.status.success());
    let err = repo
        .apply(&patch, &ApplyOptions::new().check(true))
        .unwrap_err();
    let Error::Conflict { message, paths, .. } = &err else {
        panic!("{err:?}");
    };
    assert!(String::from_utf8_lossy(&out.stderr).contains(message.as_str()));
    assert_eq!(paths, &["a.txt"]);
}

#[test]
fn include_and_exclude_like_git() {
    for (flags, options) in [
        (
            &["--include=dir/*"][..],
            ApplyOptions::new().include("dir/*"),
        ),
        (
            &["--exclude=a.txt", "--exclude=gone.txt"],
            ApplyOptions::new().exclude("a.txt").exclude("gone.txt"),
        ),
        (
            &["--exclude=new.txt", "--include=*"],
            ApplyOptions::new().exclude("new.txt").include("*"),
        ),
    ] {
        let (fx, patch) = repo_and_patch();
        if fx.is_skipped() {
            return;
        }
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        std::fs::write(fx.work_dir().join("../p.diff"), &patch).unwrap();
        let mut args = vec!["apply", "--index"];
        args.extend_from_slice(flags);
        args.push("../p.diff");
        let fx = fx.git(args);
        repo.apply(&patch, &options.target(ApplyTarget::Both))
            .unwrap();
        assert_same(
            &fx,
            &lib,
            &["a.txt", "new.txt", "gone.txt", "dir/c.txt", "dir/moved.txt"],
        );
    }
}

#[test]
fn intent_to_add_like_git() {
    let (fx, patch) = repo_and_patch();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    std::fs::write(fx.work_dir().join("../p.diff"), &patch).unwrap();
    let fx = fx.git(["apply", "--intent-to-add", "../p.diff"]);
    let outcome = repo
        .apply(&patch, &ApplyOptions::new().intent_to_add(true))
        .unwrap();
    assert!(outcome.is_clean());
    assert_same(&fx, &lib, &["a.txt", "new.txt", "dir/moved.txt"]);
    let staged = fx.git_stdout(["-C", "../lib", "ls-files", "new.txt"]);
    assert_eq!(staged, b"new.txt\n");
}

#[test]
fn reject_files_like_git() {
    let (fx, patch) = repo_and_patch();
    if fx.is_skipped() {
        return;
    }
    let lines: String = (1..=20)
        .map(|i| {
            if i == 18 {
                "other\n".to_owned()
            } else {
                format!("line {i}\n")
            }
        })
        .collect();
    let fx = fx.write("a.txt", &lines);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    std::fs::write(fx.work_dir().join("../p.diff"), &patch).unwrap();
    let out = fx.git_output(["apply", "--reject", "../p.diff"]);
    assert!(!out.status.success());
    let outcome = repo
        .apply(&patch, &ApplyOptions::new().reject(true).reject_files(true))
        .unwrap();
    assert!(matches!(
        outcome.files[0].result,
        FileResult::Rejected { .. }
    ));
    let stderr = String::from_utf8_lossy(&out.stderr);
    for d in repo.take_diagnostics() {
        assert!(stderr.contains(&d.text), "{d:?} in {stderr}");
    }
    assert_same(
        &fx,
        &lib,
        &["a.txt", "a.txt.rej", "new.txt", "gone.txt", "dir/moved.txt"],
    );
    assert!(lib.join("a.txt.rej").exists());
}

#[test]
fn three_way_add_add_like_git() {
    // The patch creates new.txt; the repository already has its own.
    let (fx, patch) = repo_and_patch();
    if fx.is_skipped() {
        return;
    }
    let fx = fx
        .write("new.txt", "mine\n")
        .git(["add", "new.txt"])
        .git(["commit", "-q", "-m", "own new.txt"])
        .tick();
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    std::fs::write(fx.work_dir().join("../p.diff"), &patch).unwrap();
    let out = fx.git_output(["apply", "--3way", "../p.diff"]);
    assert!(!out.status.success());
    let outcome = repo
        .apply(&patch, &ApplyOptions::new().three_way(true))
        .unwrap();
    let new = outcome
        .files
        .iter()
        .find(|f| f.path.as_ref().is_some_and(|p| p == "new.txt"))
        .unwrap();
    assert_eq!(new.result, FileResult::Conflicted, "{outcome:?}");
    assert_same(&fx, &lib, &["a.txt", "new.txt", "dir/moved.txt"]);
}
