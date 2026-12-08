// SPDX-License-Identifier: MIT
//! Submodules (#732): status, init and update against the reference
//! `git` in a twin superproject.

use rgit::{OpenOptions, SubmoduleState, SubmoduleUpdateOptions};
use rgit_difftest::Fixture;

/// [`OpenOptions::isolated`] with the `PATH` of the process (and
/// `SYSTEMROOT` on Windows): the local transport runs `git-upload-pack` and
/// `git-receive-pack` from it. A POSIX shell finds them in its default
/// search path when there is no `PATH`; the shell of Git for Windows does
/// not.
fn isolated() -> OpenOptions {
    let mut options = OpenOptions::isolated();
    for name in ["PATH", "SYSTEMROOT"] {
        if let Some(value) = std::env::var_os(name) {
            options = options.env_var(name, value);
        }
    }
    options
}

/// [`isolated`] with `protocol.file.allow=always`: the submodules of
/// these tests are cloned from local repositories, which a URL from
/// `.gitmodules` may not name otherwise (git's tests set the same).
fn file_allowed() -> OpenOptions {
    isolated().config_override("protocol.file.allow", Some("always"))
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("git output is UTF-8 in these tests")
}

fn status(fx: &Fixture, dir: &str) -> String {
    text(fx.git_stdout(["-C", dir, "submodule", "status"]))
}

fn config(fx: &Fixture, dir: &str) -> String {
    text(
        fx.git_output([
            "-C",
            dir,
            "config",
            "--local",
            "--get-regexp",
            "^submodule\\.",
        ])
        .stdout,
    )
}

#[test]
fn submodules_like_git() {
    let fx = Fixture::new();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let sub = root.join("sub").display().to_string();
    let fx = fx
        .git(["init", "-q", "-b", "main", "sub"])
        .write("sub/s.txt", "one\n")
        .git(["-C", "sub", "add", "."])
        .git(["-C", "sub", "commit", "-q", "-m", "s1"])
        .tick()
        .write("sub/s.txt", "two\n")
        .git(["-C", "sub", "commit", "-q", "-am", "s2"])
        .git(["init", "-q", "-b", "main", "super"])
        .write("super/a.txt", "a\n")
        .git(["-C", "super", "add", "."])
        .git([
            "-C",
            "super",
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub,
            "lib/sub",
        ])
        .git(["-C", "super/lib/sub", "checkout", "-q", "HEAD~1"])
        .git(["-C", "super", "add", "lib/sub"])
        .git(["-C", "super", "commit", "-q", "-m", "with sub"])
        .git(["clone", "-q", "super", "twin"])
        .git(["clone", "-q", "super", "ours"]);

    let repo = isolated().open(root.join("ours")).unwrap();
    let before = repo.submodules().unwrap();
    assert_eq!(before.len(), 1);
    assert_eq!(before[0].path, "lib/sub");
    assert_eq!(before[0].name.as_deref(), Some("lib/sub"));
    assert_eq!(before[0].state, SubmoduleState::Uninitialized);
    assert!(!before[0].active);
    assert_eq!(status(&fx, "ours"), status(&fx, "twin"));

    // init
    let fx = fx.git(["-C", "twin", "submodule", "init", "-q"]);
    repo.submodule_init(&[]).unwrap();
    assert_eq!(config(&fx, "ours"), config(&fx, "twin"));
    assert!(repo.submodules().unwrap()[0].active);

    // update
    let fx = fx.git([
        "-C",
        "twin",
        "-c",
        "protocol.file.allow=always",
        "submodule",
        "update",
        "-q",
    ]);
    let after = repo
        .submodule_update(SubmoduleUpdateOptions::new().open_options(file_allowed()))
        .unwrap();
    assert_eq!(after[0].state, SubmoduleState::Current);
    assert_eq!(after[0].checked_out, after[0].recorded);
    assert_eq!(status(&fx, "ours"), status(&fx, "twin"));
    assert_eq!(config(&fx, "ours"), config(&fx, "twin"));
    assert_eq!(
        std::fs::read(root.join("ours/lib/sub/.git")).unwrap(),
        std::fs::read(root.join("twin/lib/sub/.git")).unwrap()
    );
    assert_eq!(
        std::fs::read(root.join("ours/lib/sub/s.txt")).unwrap(),
        b"one\n"
    );
    assert!(
        fx.git_stdout(["-C", "ours/lib/sub", "status", "--porcelain"])
            .is_empty()
    );
    assert_eq!(
        text(fx.git_stdout(["-C", "ours/lib/sub", "config", "core.worktree"])),
        text(fx.git_stdout(["-C", "twin/lib/sub", "config", "core.worktree"]))
    );

    // Another commit checked out: `+`, and update brings it back.
    let fx = fx.git(["-C", "ours/lib/sub", "checkout", "-q", "main"]);
    let moved = repo.submodules().unwrap();
    assert_eq!(moved[0].state, SubmoduleState::Modified);
    let back = repo
        .submodule_update(SubmoduleUpdateOptions::new().open_options(file_allowed()))
        .unwrap();
    assert_eq!(back[0].state, SubmoduleState::Current);
    assert_eq!(status(&fx, "ours"), status(&fx, "twin"));
}

#[test]
fn update_with_init_clones() {
    let fx = Fixture::new();
    if fx.is_skipped() {
        return;
    }
    let root = fx.work_dir();
    let sub = root.join("sub").display().to_string();
    let fx = fx
        .git(["init", "-q", "-b", "main", "sub"])
        .write("sub/s.txt", "one\n")
        .git(["-C", "sub", "add", "."])
        .git(["-C", "sub", "commit", "-q", "-m", "s1"])
        .git(["init", "-q", "-b", "main", "super"])
        .git([
            "-C",
            "super",
            "-c",
            "protocol.file.allow=always",
            "submodule",
            "add",
            "-q",
            &sub,
            "s",
        ])
        .git(["-C", "super", "commit", "-q", "-m", "with sub"])
        .git(["clone", "-q", "super", "ours"]);
    // The new repository's initial branch is the remote's: HEAD is set
    // apart from the branch.
    let open = isolated().config_override("init.defaultbranch", Some("main"));
    let repo = open.open(root.join("ours")).unwrap();
    // A URL from `.gitmodules` is not the user's: like `git submodule`,
    // the update refuses a protocol with the policy `user` (the default
    // of `file`) and clones nothing.
    let refused = repo
        .submodule_update(
            SubmoduleUpdateOptions::new()
                .init(true)
                .open_options(open.clone()),
        )
        .unwrap_err();
    assert!(
        refused.to_string().contains("transport 'file' not allowed"),
        "{refused}"
    );
    assert!(!root.join("ours/.git/modules/s/HEAD").exists());
    assert!(!root.join("ours/s/s.txt").exists());
    let open = open.config_override("protocol.file.allow", Some("always"));
    let after = repo
        .submodule_update(SubmoduleUpdateOptions::new().init(true).open_options(open))
        .unwrap();
    assert_eq!(after[0].state, SubmoduleState::Current);
    assert!(root.join("ours/.git/modules/s/HEAD").is_file());
    assert_eq!(std::fs::read(root.join("ours/s/s.txt")).unwrap(), b"one\n");
    assert_eq!(
        text(fx.git_stdout(["-C", "ours", "submodule", "status"]))
            .chars()
            .next(),
        Some(' ')
    );
}
