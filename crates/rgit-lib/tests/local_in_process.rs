// SPDX-License-Identifier: MIT
//! Fetching and cloning from a local path in this process (#994): with
//! `in_process_local` no `git-upload-pack` is started.

use std::path::Path;
use std::process::Command;

use rgit::{CloneOptions, FetchOptions, FetchStatus, LsRemoteOptions, OpenOptions, Repository};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

fn commit(work: &Path, name: &str) {
    std::fs::write(work.join(name), format!("{name}\n")).unwrap();
    git(work, &["add", name]);
    git(work, &["commit", "-q", "-m", name]);
}

/// Handle options: local `file` URLs allowed, nothing else from the system.
fn open() -> OpenOptions {
    OpenOptions::isolated().config_override("protocol.file.allow", Some("always"))
}

#[test]
fn clone_fetch_and_ls_remote_start_no_upload_pack() {
    let dir = tempfile::tempdir().unwrap();
    let work = dir.path().join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    commit(&work, "one");

    for url in [
        work.to_str().unwrap().to_owned(),
        format!("file://{}", work.display()),
    ] {
        let target = dir
            .path()
            .join(format!("clone-{}", url.starts_with("file")));
        let repo = Repository::clone(
            &url,
            &target,
            CloneOptions::new()
                .open_options(open())
                .in_process_local(true),
        )
        .unwrap();
        assert!(target.join("one").exists());

        // A program that would fail if it were started.
        repo.config_mut(rgit::ConfigScope::Local)
            .unwrap()
            .set("remote.origin.uploadpack", "/nonexistent/upload-pack")
            .unwrap();
        let before = repo.fetch("origin", FetchOptions::new());
        assert!(before.is_err(), "without the option the program is run");

        commit(&work, &format!("two-{}", url.len()));
        let outcome = repo
            .fetch("origin", FetchOptions::new().in_process_local(true))
            .unwrap();
        assert!(
            outcome
                .updates
                .iter()
                .any(|u| u.status != FetchStatus::UpToDate)
        );

        let refs = repo
            .ls_remote("origin", LsRemoteOptions::new().in_process_local(true))
            .unwrap();
        assert!(refs.iter().any(|r| r.name.ends_with(b"refs/heads/main")));
    }
}
