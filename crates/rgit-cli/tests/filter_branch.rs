// SPDX-License-Identifier: MIT
//! `filter-branch` against the reference git: usage and errors, the
//! rewritten history, refs, backups, tags and work tree for each kind of
//! filter, `--prune-empty`, `--subdirectory-filter`, remapping to the
//! ancestor and `--state-branch`.
//!
//! Skipped when the reference git has no `filter-branch` (it is a script
//! that not every installation ships).

use rgit_difftest::{Check, Fixture, Normalizer};

fn fixture() -> Option<Fixture> {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .env("FILTER_BRANCH_SQUELCH_WARNING", "1");
    if fx.is_skipped() || !fx.git_output(["filter-branch", "-h"]).status.success() {
        eprintln!("skipping: the reference git has no filter-branch command");
        return None;
    }
    Some(fx)
}

/// Commit `path` (content: its name) and tag it with `tag`.
fn commit(fx: Fixture, path: &str, tag: &str) -> Fixture {
    fx.tick()
        .write(path, format!("{path}\n"))
        .git(["add", path])
        .git(["commit", "-q", "-m", path])
        .git(["tag", tag])
}

/// A, B, then D (on side) and C merged, E on top; an annotated tag on E.
fn history() -> Option<Fixture> {
    let fx = fixture()?.git(["init", "-q"]);
    let fx = commit(fx, "a.t", "A");
    let fx = commit(fx, "dir/b.t", "B");
    let fx = commit(fx.git(["checkout", "-q", "-b", "side"]), "d.t", "D");
    let fx = commit(fx.git(["checkout", "-q", "main"]), "dir/c.t", "C");
    let fx = fx.tick().git(["merge", "-q", "--no-edit", "side"]);
    let fx = commit(fx, "e.t", "E");
    Some(fx.git(["tag", "-m", "annotated", "ann", "E"]))
}

/// The progress line shows elapsed seconds, and git advances its count only
/// when the elapsed second changes, so the counter depends on timing too.
fn progress() -> Normalizer {
    Normalizer::regex(
        r"\(\d+/\d+\) \(\d+ seconds passed, remaining \d+ predicted\)",
        "(N/M) (N seconds passed, remaining N predicted)",
    )
}

fn same(fx: &mut Fixture, args: &[&str]) {
    let mut argv = vec!["filter-branch"];
    argv.extend_from_slice(args);
    fx.compare(&argv).normalize_stdout(progress()).run();
}

fn same_output(fx: &mut Fixture, args: &[&str]) {
    let mut argv = vec!["filter-branch"];
    argv.extend_from_slice(args);
    fx.compare(&argv)
        .checks(Check::OUTPUT)
        .normalize_stdout(progress())
        .run();
}

#[test]
fn usage_and_errors() {
    let Some(mut fx) = history() else { return };
    for args in [
        &["-h"][..],
        &["--bogus"],
        &["--env-filter=true"],
        &["--msg-filter"],
        &["--prune-empty", "--commit-filter", "true"],
        &["-f", "HEAD^"],
        &["-f", "main..main"],
        &["-f", "main", "xy-problem"],
        &["-f", "--msg-filter", "false"],
        &["-f", "--env-filter", "false"],
        &["-f", "--tree-filter", "false"],
        &["-f", "--index-filter", "false"],
        &["-f", "--parent-filter", "false"],
        &["-f", "--commit-filter", "false"],
        &["-f", "--setup", "false"],
        &["-f", "--env-filter", "exit 3"],
        &["-f", "--commit-filter", "echo nonsense"],
    ] {
        same_output(&mut fx, args);
    }
    let mut fx = fx.write("a.t", "changed\n");
    same_output(&mut fx, &["main"]);
}

#[test]
fn identical_rewrite_and_backups() {
    let Some(mut fx) = history() else { return };
    same(&mut fx, &["main"]);
    same(&mut fx, &["--msg-filter", "cat; echo x", "main"]);
    // A backup exists: refused without -f, replaced with it.
    same(&mut fx, &["--msg-filter", "cat; echo y", "main"]);
    same(
        &mut fx,
        &[
            "-f",
            "--msg-filter",
            "cat; echo y",
            "--original",
            "refs/bak",
            "side",
        ],
    );
    same(
        &mut fx,
        &[
            "-f",
            "--env-filter",
            "GIT_AUTHOR_NAME=Someone",
            "--",
            "--all",
        ],
    );
}

#[test]
fn tree_and_index_filters() {
    let Some(mut fx) = history() else { return };
    same(
        &mut fx,
        &[
            "--tree-filter",
            "mv a.t moved.t || :; echo new >new.t; rm -f e.t",
            "main",
        ],
    );
    same(
        &mut fx,
        &[
            "-f",
            "--index-filter",
            "git rm -q --cached --ignore-unmatch dir/b.t",
            "--prune-empty",
            "main",
        ],
    );
    same(
        &mut fx,
        &[
            "-f",
            "--setup",
            "n=0; count() { n=$((n+1)); }",
            "--env-filter",
            "count; GIT_AUTHOR_NAME=\"author $n\"",
            "--msg-filter",
            "cat; echo \"$GIT_COMMIT $n\"",
            "side",
        ],
    );
}

#[test]
fn parent_commit_and_tag_filters() {
    let Some(mut fx) = history() else { return };
    same(
        &mut fx,
        &[
            "--commit-filter",
            "if test \"$GIT_AUTHOR_NAME\" = x; then skip_commit \"$@\"; else git commit-tree \"$@\"; fi",
            "--parent-filter",
            "tee -a ../parents-seen",
            "--tag-name-filter",
            "sed s/^/new-/",
            "--",
            "--all",
        ],
    );
    same(
        &mut fx,
        &[
            "-f",
            "--commit-filter",
            "test \"$GIT_COMMIT\" = \"$(git rev-parse D)\" && skip_commit \"$@\" || git commit-tree \"$@\"",
            "--tag-name-filter",
            "cat",
            "main",
        ],
    );
}

#[test]
fn subdirectory_filter_and_remap() {
    let Some(mut fx) = history() else { return };
    let fx2 = fx.git(["branch", "only-a", "A"]);
    fx = fx2;
    same(
        &mut fx,
        &[
            "--subdirectory-filter",
            "dir",
            "--",
            "main",
            "side",
            "only-a",
        ],
    );
    let fx2 = fx.git(["reset", "-q", "--hard", "refs/original/refs/heads/main"]);
    fx = fx2;
    same(
        &mut fx,
        &["-f", "--prune-empty", "main", "side", "--", "d.t"],
    );
}

#[test]
fn prune_empty_deletes_branch() {
    let Some(fx) = history() else { return };
    let mut fx = fx.git(["branch", "first", "A"]);
    same(
        &mut fx,
        &[
            "--prune-empty",
            "--index-filter",
            "git rm -q --cached a.t",
            "first",
        ],
    );
}

#[test]
fn state_branch() {
    // Later than the last commit: which identity the state commit gets
    // shows.
    let Some(fx) = history() else { return };
    let mut fx = fx.tick();
    same(
        &mut fx,
        &[
            "--state-branch",
            "state",
            "--msg-filter",
            "cat; echo z",
            "main~1..main",
        ],
    );
    let fx2 = fx.git(["reset", "-q", "--hard", "E"]).tick();
    fx = fx2;
    same(
        &mut fx,
        &[
            "-f",
            "--state-branch",
            "state",
            "--msg-filter",
            "cat; echo z",
            "main",
        ],
    );
}
