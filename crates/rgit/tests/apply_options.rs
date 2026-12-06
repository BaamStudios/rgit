// SPDX-License-Identifier: MIT
//! The less common options of [`Repository::apply`] against the
//! reference `git apply` (#587): `--build-fake-ancestor`, `--no-add`,
//! `-z`, `--inaccurate-eof`, `--verbose` and `--3way` with `--ours`/
//! `--theirs`/`--union`.

use std::path::{Path, PathBuf};

use rgit::{ApplyFavor, ApplyOptions, ApplyTarget, Level, MapEnv, OpenOptions, Repository};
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

const BASE: &str = "1\n2\n3\n4\n5\n";

/// A repository with `a.txt` (five lines) and `b.txt`, and a patch that
/// changes line 3 of `a.txt` and adds a line to `b.txt`.
fn setup() -> (Fixture, Vec<u8>) {
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", BASE)
        .write("b.txt", "b\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .write("a.txt", "1\n2\nthree\n4\n5\n")
        .write("b.txt", "b\nmore b\n");
    if fx.is_skipped() {
        return (fx, Vec::new());
    }
    let patch = fx.git_stdout(["diff"]);
    let fx = fx.git(["checkout", "--", "."]);
    (fx, patch)
}

fn write_patch(fx: &Fixture, patch: &[u8]) -> String {
    let path = fx.home_dir().join("p.diff");
    std::fs::write(&path, patch).unwrap();
    path.to_str().unwrap().to_owned()
}

#[test]
fn fake_ancestor_like_git() {
    let (fx, patch) = setup();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let file = write_patch(&fx, &patch);
    let git_index = fx.home_dir().join("git.index");
    let lib_index = fx.home_dir().join("lib.index");
    fx.git_stdout([
        "apply",
        &format!("--build-fake-ancestor={}", git_index.display()),
        &file,
    ]);
    let outcome = repo
        .apply(&patch, &ApplyOptions::new().build_fake_ancestor(&lib_index))
        .unwrap();
    assert!(outcome.is_clean());
    assert_eq!(
        std::fs::read(&lib_index).unwrap(),
        std::fs::read(&git_index).unwrap()
    );
    // Nothing was applied.
    assert_same(&fx, &lib, &["a.txt", "b.txt"]);
}

#[test]
fn no_add_like_git() {
    let (fx, patch) = setup();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let file = write_patch(&fx, &patch);
    fx.git_stdout(["apply", "--no-add", &file]);
    repo.apply(&patch, &ApplyOptions::new().no_add(true))
        .unwrap();
    assert_same(&fx, &lib, &["a.txt", "b.txt"]);
}

#[test]
fn numstat_z_like_git() {
    let (fx, patch) = setup();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let file = write_patch(&fx, &patch);
    let git = fx.git_stdout(["apply", "--numstat", "-z", &file]);
    let outcome = repo
        .apply(
            &patch,
            &ApplyOptions::new().numstat(true).nul_terminated(true),
        )
        .unwrap();
    assert_eq!(outcome.report, git);
}

#[test]
fn inaccurate_eof_like_git() {
    let (fx, _) = setup();
    if fx.is_skipped() {
        return;
    }
    // The file lacks its last line feed, the patch does not say so.
    let fx = fx.write("a.txt", "1\n2\n3\n4\n5");
    let patch = b"--- a/a.txt\n+++ b/a.txt\n@@ -3,3 +3,3 @@\n 3\n-4\n+four\n 5\n".to_vec();
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let file = write_patch(&fx, &patch);
    let out = fx.git_output(["apply", "--inaccurate-eof", &file]);
    assert!(out.status.success());
    repo.apply(&patch, &ApplyOptions::new().inaccurate_eof(true))
        .unwrap();
    assert_same(&fx, &lib, &["a.txt"]);
}

/// The file still has its last line feed (and a line after the hunk):
/// git matches the shortened last line and replaces it whole.
#[test]
fn inaccurate_eof_on_a_file_with_its_line_feed_like_git() {
    let patch = b"--- a/a.txt\n+++ b/a.txt\n@@ -3,3 +3,3 @@\n 3\n-4\n+four\n 5\n".to_vec();
    for content in ["1\n2\n3\n4\n5\n", "1\n2\n3\n4\n5\n6\n"] {
        let (fx, _) = setup();
        if fx.is_skipped() {
            return;
        }
        let fx = fx.write("a.txt", content);
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let file = write_patch(&fx, &patch);
        let out = fx.git_output(["apply", "--inaccurate-eof", &file]);
        assert!(out.status.success());
        repo.apply(&patch, &ApplyOptions::new().inaccurate_eof(true))
            .unwrap();
        assert_same(&fx, &lib, &["a.txt"]);
    }
}

#[test]
fn verbose_reports_the_files() {
    let (fx, patch) = setup();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let file = write_patch(&fx, &patch);
    let git = fx.git_output(["apply", "--verbose", &file]);
    repo.apply(&patch, &ApplyOptions::new().verbose(true))
        .unwrap();
    let lines: Vec<String> = repo
        .take_diagnostics()
        .into_iter()
        .filter(|d| d.level == Level::Warning)
        .map(|d| d.text)
        .collect();
    let expected: Vec<String> = String::from_utf8_lossy(&git.stderr)
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines, expected);
    assert_same(&fx, &lib, &["a.txt", "b.txt"]);
}

#[test]
fn three_way_favor_like_git() {
    for (favor, flag) in [
        (ApplyFavor::Ours, "--ours"),
        (ApplyFavor::Theirs, "--theirs"),
        (ApplyFavor::Union, "--union"),
    ] {
        let (fx, patch) = setup();
        if fx.is_skipped() {
            return;
        }
        // The index and the work tree change line 3 the other way.
        let fx = fx
            .write("a.txt", "1\n2\nTHREE\n4\n5\n")
            .git(["commit", "-q", "-am", "other"]);
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let file = write_patch(&fx, &patch);
        let _ = fx.git_output(["apply", "--3way", flag, &file]);
        let _ = repo.apply(
            &patch,
            &ApplyOptions::new()
                .target(ApplyTarget::Both)
                .three_way(true)
                .favor(favor),
        );
        assert_same(&fx, &lib, &["a.txt", "b.txt"]);
    }
}
