// SPDX-License-Identifier: MIT
//! `commit --dry-run` only shows the status: like git it needs no identity,
//! whether or not the environment names one (#183 follow-up). The fixture of
//! `rgit-difftest` always sets an identity, so the tests run both programs
//! themselves, in a home without any configuration.

use std::path::Path;
use std::process::{Command, Output};

fn run(program: &str, dir: &Path, home: &Path, env_identity: bool, args: &[&str]) -> Output {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .current_dir(dir)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CEILING_DIRECTORIES", home)
        .env("LC_ALL", "C");
    for key in [
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_AUTHOR_NAME",
        "GIT_AUTHOR_EMAIL",
        "GIT_COMMITTER_NAME",
        "GIT_COMMITTER_EMAIL",
        "EMAIL",
    ] {
        cmd.env_remove(key);
    }
    if env_identity {
        cmd.env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@example.com")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@example.com");
    }
    cmd.output().expect("run program")
}

#[test]
fn a_dry_run_needs_no_identity() {
    if Command::new("git").arg("--version").output().is_err() {
        return;
    }
    let rgit = env!("CARGO_BIN_EXE_rgit");
    for env_identity in [false, true] {
        for committed in [false, true] {
            let tmp = tempfile::tempdir().expect("temporary directory");
            let home = tmp.path().join("home");
            let repo = tmp.path().join("repo");
            std::fs::create_dir_all(&home).unwrap();
            std::fs::create_dir_all(&repo).unwrap();
            let git = |args: &[&str]| run("git", &repo, &home, true, args);
            assert!(git(&["init", "-q"]).status.success());
            std::fs::write(repo.join("a"), "a\n").unwrap();
            assert!(git(&["add", "a"]).status.success());
            if committed {
                assert!(git(&["commit", "-q", "-m", "one"]).status.success());
                std::fs::write(repo.join("a"), "b\n").unwrap();
                std::fs::write(repo.join("new"), "n\n").unwrap();
            }
            for args in [
                &["commit", "--dry-run"][..],
                &["commit", "-a", "--dry-run"],
                &["commit", "-a", "--dry-run", "--porcelain"],
                &["commit", "-a", "--dry-run", "--short"],
                &["commit", "-a", "--dry-run", "-m", "x"],
                &["commit", "-s", "--dry-run", "-m", "x"],
                &["commit", "--dry-run", "--allow-empty", "-m", "x"],
            ] {
                let want = run("git", &repo, &home, env_identity, args);
                let got = run(rgit, &repo, &home, env_identity, args);
                let lossy = |o: &Output| {
                    (
                        o.status.code(),
                        String::from_utf8_lossy(&o.stdout).into_owned(),
                        String::from_utf8_lossy(&o.stderr).replace("rgit", "git"),
                    )
                };
                assert_eq!(
                    lossy(&got),
                    lossy(&want),
                    "{args:?} (identity in the environment: {env_identity}, commits: {committed})"
                );
            }
        }
    }
}
