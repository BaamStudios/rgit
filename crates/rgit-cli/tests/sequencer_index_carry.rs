// SPDX-License-Identifier: MIT
//! A sequence of picks carries the index it wrote to the next pick instead
//! of reading the file again. The carried index may be used only while the
//! file is the one that was written: whatever else changes it between two
//! picks (a hook, an `exec` line, an external write that keeps size and
//! modification time, `--autostash`) must be seen by the next pick, as in
//! git.

use rgit_difftest::{Check, Fixture};

fn lines(tag: &str) -> String {
    (1..=8).map(|i| format!("{tag} {i}\n")).collect()
}

/// `main` with one file; `topic` adds three files one commit each.
fn fixture() -> Fixture {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"])
        .write("base", lines("base"))
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .git(["checkout", "-q", "-b", "topic"]);
    for n in ["one", "two", "three"] {
        fx = fx
            .write(n, lines(n))
            .git(["add", "."])
            .git(["commit", "-q", "-m", n])
            .tick();
    }
    fx.git(["checkout", "-q", "main"])
}

fn all() -> [Check; 10] {
    Check::ALL
}

/// A hook that rewrites the index after the first commit (another inode,
/// other stat data): the next pick reads the new file.
#[test]
fn a_hook_rewriting_the_index_between_picks() {
    let mut fx = fixture().write_executable(
        ".git/hooks/post-commit",
        "#!/bin/sh\n[ -e .git/hooked ] || { : >.git/hooked; touch base; git update-index --really-refresh; }\n",
    );
    fx.compare(["cherry-pick", "topic~3..topic"])
        .checks(all())
        .run();
}

/// A hook stages a file after the first commit of the sequence: git checks
/// the index it holds in memory (unchanged), the next pick keeps the staged
/// file and commits it with its own changes.
#[test]
fn a_hook_staging_a_file_between_picks() {
    let mut fx = fixture().write_executable(
        ".git/hooks/post-commit",
        "#!/bin/sh\n[ -e staged ] || { echo s >staged; git add staged; }\n",
    );
    fx.compare(["cherry-pick", "topic~3..topic"])
        .checks(all())
        .run();
}

/// An `exec` line that changes the index of the sequence.
#[test]
fn an_exec_line_changing_the_index() {
    let mut fx = fixture();
    fx.compare([
        "rebase",
        "--exec",
        "echo e >>exec-file; git add exec-file",
        "main",
        "topic",
    ])
    .checks(all())
    .run();
}

/// The index is overwritten in place with the same size and the same
/// modification time between two picks: the next pick must read it again
/// (here the file no longer matches its checksum, and git says so).
#[test]
fn an_external_write_with_the_same_size_and_time() {
    let mut fx = fixture().write_executable(
        ".git/hooks/post-commit",
        "#!/bin/sh\n[ -e .done ] && exit 0\n: >.done\n\
         cp -p .git/index .git/index.ref\n\
         printf 'X' | dd of=.git/index bs=1 seek=40 conv=notrunc 2>/dev/null\n\
         touch -r .git/index.ref .git/index\n",
    );
    fx.compare(["cherry-pick", "topic~3..topic"])
        .checks([Check::ExitCode, Check::Refs])
        .run();
}

/// `--autostash` stashes and restores local changes around the picks.
#[test]
fn autostash_around_the_picks() {
    let mut fx = fixture().write("base", lines("changed"));
    fx.compare(["rebase", "--autostash", "main", "topic"])
        .checks(all())
        .run();
}

/// The repository handle of a pick is kept for the next one only while the
/// configuration files are as they were: a hook that changes the identity
/// after the first commit gives the next commits the new one.
#[test]
fn a_hook_changing_the_configuration_between_picks() {
    let mut fx = fixture().write_executable(
        ".git/hooks/post-commit",
        "#!/bin/sh\n[ -e .git/hooked ] || { : >.git/hooked; git config user.name Other; }\n",
    );
    fx.compare(["cherry-pick", "topic~3..topic"])
        .checks(all())
        .run();
}

/// The same with a rewrite in place that keeps size and modification time.
#[test]
fn a_same_size_configuration_rewrite_between_picks() {
    let mut fx = fixture()
        .git(["config", "user.name", "Aaaaa"])
        .write_executable(
            ".git/hooks/post-commit",
            "#!/bin/sh\n[ -e .git/hooked ] && exit 0\n: >.git/hooked\n\
         cp -p .git/config .git/config.ref\n\
         sed 's/Aaaaa/Bbbbb/' .git/config.ref >.git/config.new\n\
         cat .git/config.new >.git/config\n\
         touch -r .git/config.ref .git/config\n",
        );
    fx.compare(["cherry-pick", "topic~3..topic"])
        .checks(all())
        .run();
}
