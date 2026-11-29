// SPDX-License-Identifier: MIT
//! `scalar`: rgit run through a `scalar` link. The home directory is the
//! test's own and background maintenance only ever reaches the
//! `GIT_TEST_MAINT_SCHEDULER` stubs, so nothing touches the machine; the
//! enlistments are deleted at the end, which also ends their file system
//! monitor daemons.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");

struct Env {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    bin: PathBuf,
}

impl Env {
    fn new() -> Env {
        let tmp = tempfile::tempdir().expect("tempdir");
        let root = tmp.path().canonicalize().expect("canonical");
        let bin = root.join("bin");
        std::fs::create_dir_all(&bin).expect("bin");
        std::fs::create_dir_all(root.join("home")).expect("home");
        std::os::unix::fs::symlink(RGIT, bin.join("scalar")).expect("scalar link");
        std::os::unix::fs::symlink(RGIT, bin.join("git")).expect("git link");
        Env {
            _tmp: tmp,
            root,
            bin,
        }
    }

    fn run(&self, prog: &str, dir: &Path, args: &[&str]) -> Output {
        let path = format!(
            "{}:{}",
            self.bin.display(),
            std::env::var("PATH").unwrap_or_default()
        );
        Command::new(self.bin.join(prog))
            .args(args)
            .current_dir(dir)
            .env("PATH", path)
            .env("HOME", self.root.join("home"))
            .env("XDG_CONFIG_HOME", self.root.join("home/.config"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env(
                "GIT_TEST_MAINT_SCHEDULER",
                "crontab:false,launchctl:false,schtasks:false",
            )
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@example.com")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@example.com")
            .env_remove("GIT_EXEC_PATH")
            .env_remove("GIT_DIR")
            .env_remove("GIT_CONFIG_PARAMETERS")
            .env_remove("GIT_TRACE2_EVENT")
            .output()
            .expect("run")
    }

    fn scalar(&self, args: &[&str]) -> Output {
        self.run("scalar", &self.root, args)
    }

    fn git(&self, dir: &Path, args: &[&str]) -> Output {
        let out = self.run("git", dir, args);
        assert!(out.status.success(), "git {args:?}: {}", text(&out.stderr));
        out
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn usage() {
    let env = Env::new();
    for args in [&[][..], &["-h"], &["bogus"], &["-x", "list"]] {
        let out = env.scalar(args);
        assert_eq!(out.status.code(), Some(129), "{args:?}");
        let err = text(&out.stderr);
        assert!(
            err.starts_with("usage: scalar [-C <directory>] [-c <key>=<value>] <command>"),
            "{err}"
        );
        assert!(err.contains("\n\tclone\n\tlist\n"), "{err}");
    }
    // `-h` of a subcommand: usage on standard output, success.
    let out = env.scalar(&["register", "-h"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(
        text(&out.stdout).starts_with("usage: scalar register [--[no-]maintenance] [<enlistment>]")
    );
    let out = env.scalar(&["list", "extra"]);
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(
        text(&out.stderr),
        "fatal: `scalar list` does not take arguments\n"
    );
    let out = env.scalar(&["delete"]);
    assert_eq!(out.status.code(), Some(129));
    let out = env.scalar(&["run", "bogus"]);
    assert_eq!(out.status.code(), Some(129));
    assert!(text(&out.stderr).starts_with("error: no such task: 'bogus'\n"));
}

#[test]
fn register_list_reconfigure_delete() {
    let env = Env::new();
    let src = env.root.join("enl/src");
    std::fs::create_dir_all(&src).expect("mkdir");
    env.git(&src, &["init", "-q"]);

    let out = env.scalar(&["register", "--no-maintenance", "enl"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let config = std::fs::read_to_string(src.join(".git/config")).expect("config");
    assert!(
        config.contains("\tGCWarning = false # set by scalar\n"),
        "{config}"
    );
    assert!(
        config.contains("\tskipHash = true # set by scalar\n"),
        "{config}"
    );

    let out = env.scalar(&["list"]);
    assert_eq!(text(&out.stdout), format!("{}\n", src.display()));

    // A value already set is kept, except the ones reconfigure overwrites.
    env.git(&src, &["config", "gui.GCWarning", "true"]);
    env.git(&src, &["config", "index.skipHash", "false"]);
    let out = env.scalar(&["reconfigure", "enl"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    let get = |key: &str| text(&env.git(&src, &["config", key]).stdout);
    assert_eq!(get("gui.gcwarning"), "true\n");
    assert_eq!(get("index.skiphash"), "true\n");

    let out = env.scalar(&["delete", "enl"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
    assert!(!env.root.join("enl").exists());
    let out = env.scalar(&["list"]);
    assert_eq!(text(&out.stdout), "");
}

#[test]
fn missing_enlistment() {
    let env = Env::new();
    let out = env.scalar(&["register", "nope"]);
    assert_eq!(out.status.code(), Some(128));
    assert_eq!(
        text(&out.stderr),
        format!(
            "fatal: '{}' does not exist\n",
            env.root.join("nope").display()
        )
    );
    // Unregistering what is gone is fine.
    let out = env.scalar(&["unregister", "nope"]);
    assert!(out.status.success(), "{}", text(&out.stderr));
}
