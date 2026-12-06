// SPDX-License-Identifier: MIT
//! Sparse checkout (cone and non-cone) and the sparse index against the
//! reference `git`: status, diff, add, reset, restore, switch and merge
//! in a repository whose work tree holds only part of the files.
//!
//! Each test builds the same repository twice: git runs the command in
//! one, the library does the same in the other, then git is asked about
//! both (`ls-files --stage -t`, `ls-files --sparse`, `status`, the files
//! in the work tree).

use rgit::{
    AddOptions, DiffOptions, MapEnv, MergeOptions, OpenOptions, Repository, ResetMode,
    RestoreOptions, SwitchOptions,
};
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

/// How the checkout is sparse.
#[derive(Clone, Copy, Debug)]
enum Mode {
    /// Cone mode, full index.
    Cone,
    /// Cone mode with the sparse index.
    SparseIndex,
    /// Non-cone patterns.
    NonCone,
}

const MODES: [Mode; 3] = [Mode::Cone, Mode::SparseIndex, Mode::NonCone];

/// `main` with `a.txt`, `in/` and `out/`; branch `other` changes a file
/// in each; the checkout holds only the top and `in/`.
fn fixture(mode: Mode) -> Fixture {
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "a\n")
        .write("in/x.txt", "x\n")
        .write("in/sub/w.txt", "w\n")
        .write("out/y.txt", "y\n")
        .write("out/deep/z.txt", "z\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .tick()
        .git(["switch", "-q", "-c", "other"])
        .write("in/x.txt", "x\nother\n")
        .write("out/y.txt", "y\nother\n")
        .git(["commit", "-q", "-am", "other"])
        .tick()
        .git(["switch", "-q", "main"])
        .write("a.txt", "a\nmain\n")
        .git(["commit", "-q", "-am", "main"])
        .tick();
    match mode {
        Mode::Cone => fx.git(["sparse-checkout", "set", "--cone", "in"]),
        Mode::SparseIndex => fx
            .git(["sparse-checkout", "init", "--cone", "--sparse-index"])
            .git(["sparse-checkout", "set", "in"]),
        Mode::NonCone => fx.git(["sparse-checkout", "set", "--no-cone", "/*.txt", "/in/"]),
    }
}

/// What git says about a repository, and which files the work tree has.
fn state(fx: &Fixture) -> String {
    let mut out = String::new();
    for args in [
        &["rev-parse", "HEAD^{tree}"][..],
        &["ls-files", "--stage", "-t"],
        &["ls-files", "--sparse", "--stage"],
        &["status", "--porcelain", "--untracked-files=all"],
    ] {
        out.push_str(&format!("$ git {}\n", args.join(" ")));
        out.push_str(&text(fx.git_output(args).stdout));
    }
    let mut files = Vec::new();
    for rel in [
        "a.txt",
        "in/x.txt",
        "in/new.txt",
        "out/y.txt",
        "out/new.txt",
        "out/deep/z.txt",
    ] {
        if fx.work_dir().join(rel).exists() {
            files.push(rel);
        }
    }
    out.push_str(&format!("files: {files:?}\n"));
    out
}

fn assert_same(what: &str, git: &Fixture, ours: &Fixture) {
    rgit_difftest::assert_same_text(what, &state(git), &state(ours));
}

#[test]
fn status_honours_the_sparse_checkout() {
    for mode in MODES {
        let fx = fixture(mode)
            .write("in/x.txt", "changed\n")
            .write("in/new.txt", "new\n");
        if fx.is_skipped() {
            return;
        }
        let repo = open(&fx);
        let mut ours = Vec::new();
        for e in repo
            .status(rgit::StatusOptions::new())
            .expect("status")
            .entries
        {
            ours.push(format!("{} {}", String::from_utf8_lossy(&e.code()), e.path));
        }
        let git: Vec<String> = text(fx.git_stdout(["status", "--porcelain", "-z"]))
            .split_terminator('\0')
            .map(str::to_string)
            .collect();
        assert_eq!(git, ours, "{mode:?}");
    }
}

#[test]
fn diff_of_a_sparse_index_matches_git() {
    for mode in MODES {
        let fx = fixture(mode).write("in/x.txt", "changed\n");
        if fx.is_skipped() {
            return;
        }
        let repo = open(&fx);
        for (options, args) in [
            (DiffOptions::index_to_work_tree(), vec!["diff"]),
            (
                DiffOptions::tree_to_index(repo.rev_parse("other^{tree}").unwrap()),
                vec!["diff", "--cached", "other"],
            ),
        ] {
            let diff = repo.diff(options).expect("diff");
            let mut out = Vec::new();
            diff.write_patch(&mut out).expect("write the patch");
            let git = text(fx.git_stdout(&args));
            rgit_difftest::assert_same_text(&format!("{mode:?} {args:?}"), &git, &text(out));
        }
    }
}

#[test]
fn add_leaves_paths_outside_alone_and_keeps_the_index_sparse() {
    for mode in MODES {
        let setup = |fx: Fixture| {
            fx.write("in/x.txt", "changed\n")
                .write("in/new.txt", "new\n")
                .write("out/new.txt", "outside\n")
        };
        let git = setup(fixture(mode));
        if git.is_skipped() {
            return;
        }
        let ours = setup(fixture(mode));
        // The new file outside is named and left out (git exits 1).
        let out = git.git_output(["add", "."]);
        assert_eq!(out.status.code(), Some(1), "{mode:?}");
        let repo = open(&ours);
        let done = repo.add(["."], AddOptions::new()).expect("add");
        assert_eq!(done.outside_sparse, ["out/new.txt"], "{mode:?}");
        assert_same(&format!("{mode:?} add ."), &git, &ours);

        // A pathspec that matches only a path outside: the same.
        let out = git.git_output(["add", "out/new.txt"]);
        assert_eq!(out.status.code(), Some(1), "{mode:?}");
        let done = repo.add(["out/new.txt"], AddOptions::new()).expect("add");
        assert_eq!(done.outside_sparse, ["out/new.txt"], "{mode:?}");
        assert_same(&format!("{mode:?} add out/new.txt"), &git, &ours);

        // --sparse adds it.
        let git = git.git(["add", "--sparse", "out/new.txt"]);
        let done = repo
            .add(["out/new.txt"], AddOptions::new().sparse(true))
            .expect("add --sparse");
        assert!(done.outside_sparse.is_empty());
        assert_same(&format!("{mode:?} add --sparse"), &git, &ours);
    }
}

#[test]
fn switch_updates_only_the_checked_out_part() {
    for mode in MODES {
        let git = fixture(mode);
        if git.is_skipped() {
            return;
        }
        let ours = fixture(mode);
        let git = git.git(["switch", "-q", "other"]);
        open(&ours)
            .switch(SwitchOptions::branch("other"))
            .expect("switch");
        assert_same(&format!("{mode:?} switch"), &git, &ours);
    }
}

#[test]
fn merge_in_a_sparse_checkout_matches_git() {
    for mode in MODES {
        let git = fixture(mode);
        if git.is_skipped() {
            return;
        }
        let ours = fixture(mode);
        let git = git.git(["merge", "-q", "--no-edit", "other"]);
        open(&ours)
            .merge("other", &MergeOptions::new())
            .unwrap_or_else(|e| panic!("{mode:?}: {e:?}"));
        assert_same(&format!("{mode:?} merge"), &git, &ours);
    }
}

#[test]
fn reset_and_restore_keep_files_outside_absent() {
    for mode in MODES {
        let git = fixture(mode).write("in/x.txt", "changed\n");
        if git.is_skipped() {
            return;
        }
        let ours = fixture(mode).write("in/x.txt", "changed\n");
        let repo = open(&ours);

        let git = git.git(["reset", "-q", "other"]);
        repo.reset("other", ResetMode::Mixed, Vec::<&str>::new())
            .expect("reset");
        assert_same(&format!("{mode:?} reset"), &git, &ours);

        let git = git.git(["restore", "--source=main", "--staged", "--worktree", "."]);
        repo.restore(
            RestoreOptions::new(["."])
                .source("main")
                .staged(true)
                .worktree(true),
        )
        .expect("restore");
        assert_same(&format!("{mode:?} restore"), &git, &ours);

        let git = git.git(["reset", "-q", "--hard", "other"]);
        repo.reset("other", ResetMode::Hard, Vec::<&str>::new())
            .expect("reset --hard");
        assert_same(&format!("{mode:?} reset --hard"), &git, &ours);
    }
}
