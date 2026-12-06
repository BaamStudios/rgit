// SPDX-License-Identifier: MIT
//! `Cancel` tokens of the writing operations (#724): a cancelled
//! operation returns `Error::Cancelled` and leaves the repository as git
//! sees it before; a rebase cancelled between commands stays in progress
//! and ends like `git rebase` once continued.

use rgit::{
    AddOptions, ApplyOptions, BranchOptions, Cancel, CommitOptions, DeleteBranchOptions,
    DeleteTagOptions, Error, MapEnv, MergeOptions, MoveOptions, OpenOptions, PickOptions,
    RebaseCallbacks, RebaseCommand, RebaseOptions, RebaseTodo, RefFilterOptions, RemoveOptions,
    RenameBranchOptions, Repository, ResetMode, ResetOptions, RestoreOptions, StashApplyOptions,
    StashOptions, SwitchOptions, TagOptions,
};
use rgit::{
    MaintenanceAutoOptions, MaintenanceRunOptions, MaintenanceTask, MultiPackIndexOptions,
    SparseCheckoutOptions,
};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

fn open(fx: &Fixture) -> Repository {
    let date = format!("{} +0000", fx.time());
    let home = fx.home_dir();
    OpenOptions::new()
        .environment(MapEnv::new([
            ("HOME", home.to_str().unwrap()),
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_AUTHOR_NAME", AUTHOR_NAME),
            ("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL),
            ("GIT_AUTHOR_DATE", &date),
            ("GIT_COMMITTER_NAME", COMMITTER_NAME),
            ("GIT_COMMITTER_EMAIL", COMMITTER_EMAIL),
            ("GIT_COMMITTER_DATE", &date),
            ("TZ", "UTC"),
        ]))
        .open(fx.work_dir())
        .unwrap()
}

/// What git says about the repository.
fn state(fx: &Fixture) -> String {
    let mut out = String::new();
    for args in [
        &["for-each-ref"][..],
        &["rev-parse", "HEAD"],
        &["ls-files", "--stage"],
        &["status", "--porcelain", "--untracked-files=all"],
    ] {
        out.push_str(&String::from_utf8(fx.git_output(args).stdout).unwrap());
    }
    out
}

/// `main` with two commits, `side` with one, and changes in the work
/// tree.
fn repo() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "one\n")
        .git(["add", "a.txt"])
        .git(["commit", "-q", "-m", "first"])
        .tick()
        .git(["switch", "-q", "-c", "side"])
        .write("s.txt", "side\n")
        .git(["add", "s.txt"])
        .git(["commit", "-q", "-m", "side"])
        .tick()
        .git(["switch", "-q", "main"])
        .write("a.txt", "two\n")
        .git(["commit", "-q", "-am", "second"])
        .git(["tag", "t1"])
        .tick()
        .write("new.txt", "new\n")
        .write("a.txt", "three\n")
}

fn cancelled() -> Cancel {
    let c = Cancel::new();
    c.cancel();
    c
}

fn is_cancelled<T: std::fmt::Debug>(r: rgit::Result<T>) -> bool {
    matches!(r, Err(Error::Cancelled))
}

#[test]
fn cancelled_writes_change_nothing() {
    let fx = repo();
    if fx.is_skipped() {
        return;
    }
    let before = state(&fx);
    let r = open(&fx);
    let c = cancelled;
    assert!(is_cancelled(
        r.add(["new.txt"], AddOptions::new().cancel(c()))
    ));
    assert!(is_cancelled(r.remove(
        ["a.txt"],
        RemoveOptions::new().cached(true).cancel(c())
    )));
    assert!(is_cancelled(r.rename(
        "a.txt",
        "b.txt",
        MoveOptions::new().cancel(c())
    )));
    assert!(is_cancelled(
        r.restore(RestoreOptions::new(["a.txt"]).cancel(c()))
    ));
    assert!(is_cancelled(
        r.commit(
            CommitOptions::new()
                .message("x\n")
                .allow_empty(true)
                .cancel(c())
        )
    ));
    assert!(is_cancelled(r.create_branch_with(
        "topic",
        None,
        BranchOptions::new().cancel(c())
    )));
    assert!(is_cancelled(r.create_tag(
        "v1",
        "HEAD",
        TagOptions::new().cancel(c())
    )));
    assert!(is_cancelled(
        r.switch(SwitchOptions::branch("side").cancel(c()))
    ));
    assert!(is_cancelled(
        r.merge("side", &MergeOptions::new().cancel(c()))
    ));
    let side = r.rev_parse("side").unwrap();
    assert!(is_cancelled(
        r.cherry_pick(&[side], &PickOptions::new().cancel(c()))
    ));
    assert!(is_cancelled(
        r.revert(&[side], &PickOptions::new().cancel(c()))
    ));
    assert!(is_cancelled(
        r.rebase(&RebaseOptions::new("side").cancel(c()))
    ));
    let patch =
        b"diff --git a/a.txt b/a.txt\n--- a/a.txt\n+++ b/a.txt\n@@ -1 +1 @@\n-three\n+four\n";
    assert!(is_cancelled(
        r.apply(patch, &ApplyOptions::new().cancel(c()))
    ));
    assert!(is_cancelled(
        r.for_each_ref(&RefFilterOptions::new().cancel(c()))
            .map(|refs| refs.count())
    ));
    let c = cancelled;
    assert!(is_cancelled(r.reset_with(
        "HEAD~1",
        ResetMode::Hard,
        [] as [&str; 0],
        ResetOptions::new().cancel(c())
    )));
    assert!(is_cancelled(r.reset_with(
        "HEAD~1",
        ResetMode::Mixed,
        ["a.txt"],
        ResetOptions::new().cancel(c())
    )));
    assert!(is_cancelled(r.delete_branch_with(
        "side",
        DeleteBranchOptions::new().force(true).cancel(c())
    )));
    assert!(is_cancelled(r.rename_branch_with(
        "side",
        "other",
        RenameBranchOptions::new().cancel(c())
    )));
    assert!(is_cancelled(
        r.delete_tag_with("t1", DeleteTagOptions::new().cancel(c()))
    ));
    let c = cancelled;
    assert!(is_cancelled(r.stash_push(StashOptions::new().cancel(c()))));
    assert!(is_cancelled(
        r.stash_create(StashOptions::new().cancel(c()))
    ));
    assert!(is_cancelled(
        r.stash_apply(0, StashApplyOptions::new().cancel(c()))
    ));
    assert!(is_cancelled(
        r.stash_pop(0, StashApplyOptions::new().cancel(c()))
    ));
    assert!(is_cancelled(r.stash_branch_with(
        "s",
        0,
        StashApplyOptions::new().cancel(c())
    )));
    assert!(is_cancelled(r.stash_drop_with(0, &c())));
    assert!(is_cancelled(r.stash_clear_with(&c())));
    assert!(is_cancelled(r.stash_store_with(side, None, &c())));
    assert_eq!(state(&fx), before);
    assert_eq!(r.operation(), None);
}

/// Every file below `.git` with its contents.
fn git_dir(fx: &Fixture) -> Vec<(std::path::PathBuf, Vec<u8>)> {
    fn walk(dir: &std::path::Path, out: &mut Vec<(std::path::PathBuf, Vec<u8>)>) {
        for e in std::fs::read_dir(dir).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                walk(&path, out);
            } else {
                let data = std::fs::read(&path).unwrap();
                out.push((path, data));
            }
        }
    }
    let mut out = Vec::new();
    walk(&fx.work_dir().join(".git"), &mut out);
    out.sort();
    out
}

#[test]
fn cancelled_maintenance_and_sparse_checkout_change_nothing() {
    let fx = repo()
        .git(["repack", "-q", "-d"])
        .git(["config", "gc.auto", "1"])
        .git(["config", "maintenance.pack-refs.auto", "1"]);
    if fx.is_skipped() {
        return;
    }
    let before = (state(&fx), git_dir(&fx));
    let r = open(&fx);
    let c = cancelled;
    assert!(is_cancelled(r.multi_pack_index_write(
        &MultiPackIndexOptions::new().cancel(c())
    )));
    assert!(is_cancelled(r.maintenance_run_with(
        &[MaintenanceTask::PackRefs, MaintenanceTask::Gc],
        &MaintenanceRunOptions::new().cancel(c())
    )));
    assert!(is_cancelled(r.maintenance_run_auto(
        &MaintenanceAutoOptions::new().cancel(c())
    )));
    assert!(is_cancelled(r.sparse_checkout_set(
        ["dir"],
        SparseCheckoutOptions::new().cancel(c())
    )));
    assert!(is_cancelled(r.sparse_checkout_disable_with(
        SparseCheckoutOptions::new().cancel(c())
    )));
    assert_eq!((state(&fx), git_dir(&fx)), before);
    // In a sparse checkout: `add` and `reapply`.
    let fx = fx.git(["sparse-checkout", "set", "--cone", "dir"]);
    let before = (state(&fx), git_dir(&fx));
    let r = open(&fx);
    assert!(is_cancelled(r.sparse_checkout_add(
        ["other"],
        SparseCheckoutOptions::new().cancel(c())
    )));
    assert!(is_cancelled(r.sparse_checkout_reapply(
        SparseCheckoutOptions::new().cone(false).cancel(c())
    )));
    assert!(is_cancelled(r.sparse_checkout_disable_with(
        SparseCheckoutOptions::new().cancel(c())
    )));
    assert_eq!((state(&fx), git_dir(&fx)), before);
    // Not cancelled, the same calls run.
    let live = Cancel::new;
    r.sparse_checkout_disable_with(SparseCheckoutOptions::new().cancel(live()))
        .unwrap();
    r.maintenance_run_with(
        &[MaintenanceTask::PackRefs],
        &MaintenanceRunOptions::new().cancel(live()),
    )
    .unwrap();
    r.multi_pack_index_write(&MultiPackIndexOptions::new().cancel(live()))
        .unwrap();
    r.maintenance_run_auto(&MaintenanceAutoOptions::new().cancel(live()))
        .unwrap();
}

/// A rebase whose `exec` cancels the token: it stops before the next
/// command, stays in progress, and ends where git's rebase ends.
#[test]
fn rebase_cancelled_between_commands_can_be_continued() {
    let make = || {
        Fixture::new()
            .git(["init", "-q", "-b", "main"])
            .write("a.txt", "a\n")
            .git(["add", "a.txt"])
            .git(["commit", "-q", "-m", "base"])
            .tick()
            .git(["switch", "-q", "-c", "topic"])
            .write("t1.txt", "1\n")
            .git(["add", "t1.txt"])
            .git(["commit", "-q", "-m", "t1"])
            .tick()
            .write("t2.txt", "2\n")
            .git(["add", "t2.txt"])
            .git(["commit", "-q", "-m", "t2"])
            .tick()
            .git(["switch", "-q", "main"])
            .write("m.txt", "m\n")
            .git(["add", "m.txt"])
            .git(["commit", "-q", "-m", "main"])
            .tick()
            .git(["switch", "-q", "topic"])
    };
    let (git, lib) = (make(), make());
    if git.is_skipped() {
        return;
    }
    let git = git.git(["rebase", "-q", "main"]);

    let repo = open(&lib);
    let t1 = repo.rev_parse("topic~1").unwrap();
    let t2 = repo.rev_parse("topic").unwrap();
    let cancel = Cancel::new();
    let in_exec = cancel.clone();
    let todo = RebaseTodo::new()
        .push(RebaseCommand::Pick(t1))
        .push(RebaseCommand::Exec("stop".into()))
        .push(RebaseCommand::Pick(t2));
    let options = RebaseOptions::new("main")
        .todo(todo)
        .callbacks(RebaseCallbacks::new().exec(move |_, _| {
            in_exec.cancel();
            true
        }))
        .cancel(cancel);
    assert!(is_cancelled(repo.rebase(&options)));
    assert_eq!(repo.operation(), Some(rgit::Operation::Rebase));
    repo.continue_operation().unwrap();
    assert_eq!(repo.operation(), None);
    let log = |fx: &Fixture| {
        String::from_utf8(fx.git_output(["log", "--format=%s %T", "topic"]).stdout).unwrap()
    };
    assert_eq!(log(&lib), log(&git));
}
