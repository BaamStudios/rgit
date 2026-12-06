// SPDX-License-Identifier: MIT
//! `attr:` pathspec magic, submodules in `remove` and `rename`, and
//! `remove` in a sparse checkout, against the reference `git`: the same
//! repository is built twice, git runs the command in one and the
//! library in the other, then git describes both.

use rgit::{AddOptions, Error, MapEnv, MoveOptions, OpenOptions, RemoveOptions, Repository};
use rgit::{ResetMode, RestoreOptions};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

fn open(fx: &Fixture) -> Repository {
    let date = format!("{} +0000", fx.time());
    let home = fx.home_dir();
    OpenOptions::new()
        .environment(MapEnv::new([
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
        ]))
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

/// What git says about a repository.
fn state(fx: &Fixture) -> String {
    let mut out = String::new();
    for args in [
        &["ls-files", "--stage"][..],
        &["status", "--porcelain", "--untracked-files=all"],
    ] {
        out.push_str(&format!("$ git {}\n", args.join(" ")));
        out.push_str(&String::from_utf8(fx.git_output(args).stdout).unwrap());
    }
    out
}

/// `a.txt` and `c.txt` carry the attribute `foo`; every file is changed.
fn attributed() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write(".gitattributes", "a.txt foo\nc.txt foo\n")
        .write("a.txt", "a\n")
        .write("b.txt", "b\n")
        .write("c.txt", "c\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .write("a.txt", "a2\n")
        .write("b.txt", "b2\n")
        .write("c.txt", "c2\n")
}

#[test]
fn add_with_attr_magic() {
    let git = attributed().git(["add", ":(attr:foo)"]);
    let lib = attributed();
    open(&lib).add([":(attr:foo)"], AddOptions::new()).unwrap();
    assert_eq!(state(&lib), state(&git));
}

#[test]
fn remove_with_attr_magic() {
    let git = attributed().git(["rm", "-q", "-r", "--cached", ":(attr:foo)"]);
    let lib = attributed();
    let removed = open(&lib)
        .remove(
            [":(attr:foo)"],
            RemoveOptions::new().cached(true).recursive(true),
        )
        .unwrap();
    assert_eq!(removed, ["a.txt", "c.txt"]);
    assert_eq!(state(&lib), state(&git));
}

#[test]
fn restore_and_reset_with_attr_magic() {
    let git = attributed()
        .git(["add", "."])
        .git(["reset", "-q", "--", ":(attr:foo)"])
        .git(["restore", ":(exclude,attr:foo)*.txt"]);
    let lib = attributed().git(["add", "."]);
    let repo = open(&lib);
    repo.reset("HEAD", ResetMode::Mixed, [":(attr:foo)"])
        .unwrap();
    repo.restore(RestoreOptions::new([":(exclude,attr:foo)*.txt"]))
        .unwrap();
    assert_eq!(state(&lib), state(&git));
}

/// A superproject with the submodule `lib` (git directory embedded or
/// absorbed as `git submodule add` leaves it).
fn with_submodule() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "upstream"])
        .write("upstream/u.txt", "u\n")
        .git(["-C", "upstream", "add", "."])
        .git(["-C", "upstream", "commit", "-q", "-m", "u"])
        .git(["init", "-q"])
        .write("top.txt", "t\n")
        .git([
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            "./upstream",
            "lib",
        ])
        .git(["add", "top.txt"])
        .git(["commit", "-q", "-m", "with lib"])
}

/// `lib` with its git directory inside its work tree, as a clone made
/// there by hand would have it.
fn with_embedded_submodule() -> Fixture {
    let fx = with_submodule();
    let lib = fx.work_dir().join("lib");
    let modules = fx.work_dir().join(".git/modules/lib");
    std::fs::remove_file(lib.join(".git")).unwrap();
    std::fs::rename(&modules, lib.join(".git")).unwrap();
    fx.git([
        "config",
        "--file",
        "lib/.git/config",
        "--unset",
        "core.worktree",
    ])
}

fn tree(fx: &Fixture) -> String {
    let mut out = state(fx);
    out.push_str("$ cat .gitmodules\n");
    out.push_str(&std::fs::read_to_string(fx.work_dir().join(".gitmodules")).unwrap_or_default());
    out.push_str(&format!(
        "lib exists: {}, modules/lib: {}\n",
        fx.work_dir().join("lib").exists(),
        fx.work_dir().join(".git/modules/lib").is_dir()
    ));
    out
}

#[test]
fn remove_absorbs_an_embedded_submodule() {
    let git = with_embedded_submodule().git(["rm", "-q", "lib"]);
    let lib = with_embedded_submodule();
    let removed = open(&lib).remove(["lib"], RemoveOptions::new()).unwrap();
    assert_eq!(removed, ["lib"]);
    assert_eq!(tree(&lib), tree(&git));
    assert!(lib.work_dir().join(".git/modules/lib/HEAD").is_file());
}

#[test]
fn rename_moves_a_submodule() {
    let git = with_submodule().git(["mv", "lib", "lib2"]);
    let lib = with_submodule();
    let moved = open(&lib)
        .rename("lib", "lib2", MoveOptions::new())
        .unwrap();
    assert_eq!(moved, [("lib".into(), "lib2".into())]);
    let show = |fx: &Fixture| {
        let mut out = tree(fx);
        out.push_str(&std::fs::read_to_string(fx.work_dir().join("lib2/.git")).unwrap());
        out.push_str(
            &String::from_utf8(fx.git_stdout(["-C", "lib2", "status", "--porcelain"])).unwrap(),
        );
        out
    };
    assert_eq!(show(&lib), show(&git));
}

fn sparse() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write("a/f", "1\n")
        .write("b/f", "2\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "i"])
        .git(["sparse-checkout", "set", "a"])
}

#[test]
fn remove_refuses_paths_outside_the_sparse_checkout() {
    let git = sparse();
    let out = git.git_output(["rm", "-q", "b/f", "a/f"]);
    assert_eq!(out.status.code(), Some(1));
    let lib = sparse();
    let err = open(&lib)
        .remove(["b/f", "a/f"], RemoveOptions::new())
        .unwrap_err();
    let Error::OutsideSparse { paths, done } = &err else {
        panic!("unexpected {err:?}");
    };
    assert_eq!(paths, &["b/f"]);
    assert_eq!(done, &["a/f"]);
    assert_eq!(err.exit_code(), 1);
    assert!(String::from_utf8_lossy(&out.stderr).contains(&err.to_string()));
    assert_eq!(state(&lib), state(&git));

    // With `sparse(true)` (`git rm --sparse`) the path goes.
    let git = sparse().git(["rm", "-q", "--sparse", "--cached", "b/f"]);
    let lib = sparse();
    open(&lib)
        .remove(["b/f"], RemoveOptions::new().cached(true).sparse(true))
        .unwrap();
    assert_eq!(state(&lib), state(&git));
}
