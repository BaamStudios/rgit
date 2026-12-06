// SPDX-License-Identifier: MIT
//! Applying patches with the library against the reference `git`: the
//! repository is copied, `git apply` runs in one copy and
//! [`Repository::apply`] in the other; the files, the index and the
//! outcome must agree.

use std::path::{Path, PathBuf};

use rgit::{
    ApplyOptions, ApplyTarget, Error, FileResult, MapEnv, OpenOptions, Repository, WhitespaceAction,
};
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
fn apply_to_the_work_tree_like_git() {
    let (fx, patch) = repo_and_patch();
    if fx.is_skipped() {
        return;
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    std::fs::write(fx.work_dir().join("../p.diff"), &patch).unwrap();
    let fx = fx.git(["apply", "../p.diff"]);
    let outcome = repo.apply(&patch, &ApplyOptions::new()).unwrap();
    assert!(outcome.is_clean(), "{outcome:?}");
    assert_eq!(outcome.files.len(), 4);
    assert_same(
        &fx,
        &lib,
        &["a.txt", "new.txt", "gone.txt", "dir/c.txt", "dir/moved.txt"],
    );
}

#[test]
fn apply_to_the_index_and_both_like_git() {
    for (target, flag) in [
        (ApplyTarget::Index, "--cached"),
        (ApplyTarget::Both, "--index"),
    ] {
        let (fx, patch) = repo_and_patch();
        if fx.is_skipped() {
            return;
        }
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        std::fs::write(fx.work_dir().join("../p.diff"), &patch).unwrap();
        let fx = fx.git(["apply", flag, "../p.diff"]);
        repo.apply(&patch, &ApplyOptions::new().target(target))
            .unwrap();
        assert_same(
            &fx,
            &lib,
            &["a.txt", "new.txt", "gone.txt", "dir/moved.txt"],
        );
    }
}

#[test]
fn reverse_like_git() {
    let (fx, patch) = repo_and_patch();
    if fx.is_skipped() {
        return;
    }
    std::fs::write(fx.work_dir().join("../p.diff"), &patch).unwrap();
    let fx = fx.git(["apply", "--index", "../p.diff"]);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let fx = fx.git(["apply", "-R", "--index", "../p.diff"]);
    repo.apply(
        &patch,
        &ApplyOptions::new().target(ApplyTarget::Both).reverse(true),
    )
    .unwrap();
    assert_same(&fx, &lib, &["a.txt", "new.txt", "gone.txt", "dir/c.txt"]);
}

#[test]
fn failing_patch_changes_nothing_and_reject_reports_hunks() {
    let (fx, patch) = repo_and_patch();
    if fx.is_skipped() {
        return;
    }
    // The second hunk of a.txt no longer applies.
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
    let out = fx.git_output(["apply", "../p.diff"]);
    assert!(!out.status.success());
    let err = repo.apply(&patch, &ApplyOptions::new()).unwrap_err();
    let Error::Conflict {
        message,
        paths,
        diagnostics,
    } = &err
    else {
        panic!("{err:?}");
    };
    assert_eq!(message, "a.txt: patch does not apply");
    assert_eq!(paths, &["a.txt"]);
    let stderr = String::from_utf8_lossy(&out.stderr);
    for d in diagnostics {
        assert!(stderr.contains(&d.text), "{d:?} in {stderr}");
    }
    assert!(stderr.contains(message.as_str()));
    assert_same(&fx, &lib, &["a.txt", "new.txt", "gone.txt"]);

    // With rejects the rest applies; git writes a.txt.rej.
    let _ = fx.git_output(["apply", "--reject", "../p.diff"]);
    let outcome = repo
        .apply(&patch, &ApplyOptions::new().reject(true))
        .unwrap();
    assert!(!outcome.is_clean());
    let rej = std::fs::read(fx.work_dir().join("a.txt.rej")).unwrap();
    let FileResult::Rejected { hunks } = &outcome.files[0].result else {
        panic!("{outcome:?}");
    };
    assert_eq!(hunks.len(), 1);
    assert_eq!(hunks[0].number, 2);
    assert!(rej.ends_with(&hunks[0].text));
    std::fs::remove_file(fx.work_dir().join("a.txt.rej")).unwrap();
    assert_same(
        &fx,
        &lib,
        &["a.txt", "new.txt", "gone.txt", "dir/moved.txt"],
    );
}

#[test]
fn three_way_like_git() {
    // A committed change in the context of the patch's first hunk: the
    // patch no longer applies directly, the three-way merge is clean.
    // Then one that conflicts with it.
    for (line, conflicted) in [("line 6\n", false), ("line 3\n", true)] {
        let (fx, patch) = repo_and_patch();
        if fx.is_skipped() {
            return;
        }
        let lines: String = (1..=20).map(|i| format!("line {i}\n")).collect();
        let fx = fx
            .write("a.txt", lines.replace(line, "changed here\n"))
            .git(["commit", "-q", "-am", "nearby"])
            .tick();
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        std::fs::write(fx.work_dir().join("../p.diff"), &patch).unwrap();
        let out = fx.git_output(["apply", "--3way", "../p.diff"]);
        assert_eq!(
            out.status.success(),
            !conflicted,
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let outcome = repo
            .apply(&patch, &ApplyOptions::new().three_way(true))
            .unwrap();
        let expected = if conflicted {
            FileResult::Conflicted
        } else {
            FileResult::Merged
        };
        assert_eq!(outcome.files[0].result, expected, "{outcome:?}");
        assert_same(&fx, &lib, &["a.txt", "new.txt", "dir/moved.txt"]);
    }
}

#[test]
fn whitespace_like_git() {
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("w.txt", "one\ntwo\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .write("w.txt", "one  \ntwo\nthree\t\n\n");
    if fx.is_skipped() {
        return;
    }
    let patch = fx.git_stdout(["diff"]);
    let fx = fx.git(["checkout", "-q", "--", "w.txt"]);
    std::fs::write(fx.work_dir().join("../p.diff"), &patch).unwrap();

    // error: refused, nothing written.
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let out = fx.git_output(["apply", "--whitespace=error-all", "../p.diff"]);
    assert!(!out.status.success());
    let err = repo
        .apply(
            &patch,
            &ApplyOptions::new().whitespace(WhitespaceAction::Error),
        )
        .unwrap_err();
    let Error::Refused {
        message,
        diagnostics,
    } = &err
    else {
        panic!("{err:?}");
    };
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains(message.as_str()), "{message} in {stderr}");
    for d in diagnostics {
        let text = d.text.replace("<stdin>", "../p.diff");
        assert!(stderr.contains(&text), "{d:?} in {stderr}");
    }
    assert_same(&fx, &lib, &["w.txt"]);

    // fix: the same file as git's.
    let fx = fx.git(["apply", "--whitespace=fix", "../p.diff"]);
    let outcome = repo
        .apply(
            &patch,
            &ApplyOptions::new().whitespace(WhitespaceAction::Fix),
        )
        .unwrap();
    assert_eq!(outcome.whitespace_fixed, 2);
    assert_same(&fx, &lib, &["w.txt"]);
}

#[test]
fn bad_input() {
    let fx = Fixture::new().git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx, &fx.work_dir());
    let err = repo
        .apply(b"no patch here\n", &ApplyOptions::new())
        .unwrap_err();
    assert!(
        matches!(&err, Error::InvalidArgument { message, .. } if message.starts_with("No valid patches")),
        "{err:?}"
    );
    let outcome = repo
        .apply(b"", &ApplyOptions::new().allow_empty(true))
        .unwrap();
    assert!(outcome.files.is_empty());
    let err = repo
        .apply(b"", &ApplyOptions::new().three_way(true).reject(true))
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
}
