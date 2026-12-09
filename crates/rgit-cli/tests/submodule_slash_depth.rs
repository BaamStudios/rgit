// SPDX-License-Identifier: MIT
//! Differential tests (against the reference git) of gitlink pathspecs with a
//! trailing slash (`sub/`) and of shallow `submodule update --depth=<n>`
//! (rgit issue #750; t7400 69-70, t7406 55).

use rgit_difftest::{Check, Fixture};

fn checks() -> impl Iterator<Item = Check> {
    Check::OUTPUT
        .into_iter()
        .chain([Check::Worktree, Check::Index, Check::Refs])
}

thread_local! {
    static FAILURES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// Records a mismatch instead of stopping, so one run lists all of them.
fn note(r: Result<Option<rgit_difftest::Outcome>, rgit_difftest::Mismatch>) {
    if let Err(m) = r {
        FAILURES.with(|f| f.borrow_mut().push(m.report().to_string()));
    }
}

fn finish() {
    FAILURES.with(|f| {
        let f = f.borrow();
        assert!(
            f.is_empty(),
            "{} mismatches:\n{}",
            f.len(),
            f.join("\n=====\n")
        );
    });
}

fn compare(mut fx: Fixture, dir: &str, args: &[&str]) {
    note(fx.compare(args).in_dir(dir).checks(checks()).try_run());
}

/// `super` with a committed submodule `sub` and a second, unstaged one `init`
/// that has a new commit not yet staged.
fn fixture() -> Fixture {
    Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["config", "--global", "protocol.file.allow", "always"])
        .git(["init", "-q", "up"])
        .write("up/a", "a\n")
        .git(["-C", "up", "add", "a"])
        .git(["-C", "up", "commit", "-q", "-m", "first"])
        .git(["init", "-q", "super"])
        .write("super/f", "f\n")
        .git(["-C", "super", "add", "f"])
        .git(["-C", "super", "commit", "-q", "-m", "init"])
        .git(["-C", "super", "submodule", "add", "-q", "../up", "sub"])
        .git(["-C", "super", "commit", "-q", "-m", "sub"])
        .git(["-C", "super", "submodule", "add", "-q", "../up", "init"])
}

#[test]
fn pathspec_with_trailing_slash() {
    for args in [
        &["ls-files", "init/"][..],
        &["ls-files", "--stage", "init/", "sub/"],
        &["ls-files", "-s", "--", "sub/"],
        &["ls-files", "-o", "sub/"],
        &["ls-files", "--error-unmatch", "sub/"],
        &["ls-files", "--error-unmatch", "nothere/"],
        &["status", "--short", "init/"],
        &["status", "--porcelain", "sub/", "init/"],
        &["diff", "--cached", "--raw", "init/"],
        &["diff", "--cached", "--exit-code", "init/"],
        &["diff-index", "--cached", "HEAD", "init/"],
        &["diff-files", "sub/"],
        &["add", "-n", "init/"],
        &["add", "init/"],
        &["add", "--", "sub/"],
        &["rm", "-n", "sub/"],
        &["rm", "--cached", "sub/"],
        &["rm", "-f", "sub/"],
        &["commit", "-q", "-m", "x", "--", "sub/"],
        &["log", "--oneline", "--", "sub/"],
        &["rev-list", "HEAD", "--", "sub/"],
        &["check-ignore", "-v", "sub/"],
        &["ls-tree", "HEAD", "sub/"],
        &["ls-tree", "-r", "HEAD", "--", "sub/"],
        &["grep", "-l", "a", "--", "sub/"],
    ] {
        compare(fixture(), "super", args);
    }
    finish();
}

#[test]
fn reset_with_trailing_slash() {
    let staged = || {
        fixture()
            .tick()
            .write("super/init/b", "b\n")
            .git(["-C", "super/init", "add", "b"])
            .git(["-C", "super/init", "commit", "-q", "-m", "second"])
            .git(["-C", "super", "add", "init"])
    };
    for args in [
        &["reset", "init/"][..],
        &["reset", "-q", "--", "init/"],
        &["reset", "--mixed", "init/"],
        &["reset", "HEAD", "init/"],
        &["reset", "--patch", "init/"],
        &["restore", "--staged", "init/"],
        &["restore", "--source=HEAD", "--staged", "init/"],
        &["checkout", "HEAD", "--", "init/"],
        &["reset", "sub/"],
        &["reset", "nothere/"],
    ] {
        compare(staged(), "super", args);
    }
    let advanced = || {
        fixture()
            .tick()
            .write("super/sub/b", "b\n")
            .git(["-C", "super/sub", "add", "b"])
            .git(["-C", "super/sub", "commit", "-q", "-m", "second"])
    };
    for args in [
        &["status", "--short", "sub/"][..],
        &["diff", "--raw", "sub/"],
        &["diff", "--submodule=log", "sub/"],
        &["add", "sub/"],
        &["add", "-u", "sub/"],
        &["commit", "-q", "-a", "-m", "x", "sub/"],
        &["stash", "push", "sub/"],
        &["submodule", "status", "sub/"],
        &["submodule", "summary", "sub/"],
        &["submodule", "update", "sub/"],
        &["submodule", "update", "--force", "sub/"],
        &["submodule", "foreach", "pwd"],
        &["submodule", "deinit", "sub/"],
        &["submodule", "deinit", "-f", "sub/"],
        &["submodule", "sync", "sub/"],
    ] {
        compare(advanced(), "super", args);
    }
    // from within the submodule's parent subdirectory
    compare(staged(), "super/init", &["status", "--short", ".."]);
    finish();
}

/// `up` has three commits; `super` records the first one for `sub`, then
/// `up` moves on, so a clone with `--depth=1` does not hold the recorded one.
fn outside_depth(allow_sha: bool) -> Fixture {
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["config", "--global", "protocol.file.allow", "always"])
        .git(["init", "-q", "up"])
        .write("up/a", "1\n")
        .git(["-C", "up", "add", "a"])
        .git(["-C", "up", "commit", "-q", "-m", "c1"])
        .git(["init", "-q", "super"])
        .write("super/f", "f\n")
        .git(["-C", "super", "add", "f"])
        .git(["-C", "super", "commit", "-q", "-m", "init"])
        .git(["-C", "super", "submodule", "add", "-q", "../up", "sub"])
        .git(["-C", "super", "commit", "-q", "-m", "sub at c1"])
        .tick()
        .write("up/a", "2\n")
        .git(["-C", "up", "commit", "-q", "-a", "-m", "c2"])
        .tick()
        .write("up/a", "3\n")
        .git(["-C", "up", "commit", "-q", "-a", "-m", "c3"]);
    if allow_sha {
        fx = fx.git([
            "-C",
            "up",
            "config",
            "uploadpack.allowReachableSHA1InWant",
            "true",
        ]);
    }
    fx.git(["clone", "-q", "super", "clone"])
}

#[test]
fn shallow_update_outside_depth() {
    for allow in [false, true] {
        for args in [
            &["submodule", "update", "--init", "--depth=1"][..],
            &["submodule", "update", "--init", "--depth", "1"],
            &["submodule", "update", "--init", "--depth=2"],
            &["submodule", "update", "--init", "--depth=3"],
            &["submodule", "update", "--init", "--depth=1", "sub/"],
            &["submodule", "update", "--init", "--depth=1", "--quiet"],
            &["submodule", "update", "--init", "--depth=0"],
            &["submodule", "update", "--init", "--depth=-1"],
            &["submodule", "update", "--init", "--depth=x"],
        ] {
            let mut fx = outside_depth(allow);
            fx.compare(args).in_dir("clone").checks(checks()).run();
        }
        // The submodule's own repository: objects and shallow file.
        let mut fx = outside_depth(allow);
        note(
            fx.compare(["submodule", "update", "--init", "--depth=1"])
                .in_dir("clone")
                .repo("clone/.git/modules/sub")
                .checks(Check::ALL)
                .try_run(),
        );
    }
    finish();
}

#[test]
fn shallow_update_existing_submodule() {
    // update --depth of an already cloned (full) submodule whose recorded
    // commit moved on
    for allow in [false, true] {
        let mk = || {
            outside_depth(allow)
                .git(["-C", "clone", "submodule", "update", "--init", "-q"])
                .git([
                    "-C",
                    "super",
                    "-c",
                    "protocol.file.allow=always",
                    "submodule",
                    "update",
                    "--remote",
                    "-q",
                ])
                .git(["-C", "super", "add", "sub"])
                .git(["-C", "super", "commit", "-q", "-m", "bump"])
                .git([
                    "-C",
                    "clone",
                    "pull",
                    "-q",
                    "--no-recurse-submodules",
                    "../super",
                ])
        };
        compare(mk(), "clone", &["submodule", "update", "--depth=1"]);
    }
    finish();
}

#[test]
fn recommend_shallow_and_shallow_config() {
    let gm = |fx: Fixture| {
        fx.git([
            "-C",
            "clone",
            "config",
            "-f",
            ".gitmodules",
            "submodule.sub.shallow",
            "true",
        ])
    };
    for args in [
        &["submodule", "update", "--init", "--recommend-shallow"][..],
        &["submodule", "update", "--init", "--no-recommend-shallow"],
        &[
            "submodule",
            "update",
            "--init",
            "--recommend-shallow",
            "--depth=2",
        ],
    ] {
        compare(gm(outside_depth(true)), "clone", args);
        compare(gm(outside_depth(false)), "clone", args);
        compare(outside_depth(true), "clone", args);
    }
    compare(
        outside_depth(true),
        "clone",
        &[
            "-c",
            "submodule.recurse=true",
            "submodule",
            "update",
            "--init",
            "--depth=1",
        ],
    );
    finish();
}

#[test]
fn clone_shallow_submodules() {
    let mut fx = outside_depth(true);
    fx.compare([
        "clone",
        "--recurse-submodules",
        "--shallow-submodules",
        "super",
        "c2",
    ])
    .checks(checks())
    .run();
    let mut fx = outside_depth(false);
    fx.compare([
        "clone",
        "--recurse-submodules",
        "--shallow-submodules",
        "--depth=1",
        "super",
        "c2",
    ])
    .checks(checks())
    .run();
    finish();
}

#[test]
fn fetch_of_a_sha_outside_the_depth() {
    for cfg in [
        None,
        Some("uploadpack.allowReachableSHA1InWant"),
        Some("uploadpack.allowTipSHA1InWant"),
        Some("uploadpack.allowAnySHA1InWant"),
    ] {
        for args in [
            &["--depth=1", "{c1}"][..],
            &["--depth=1", "{c2}"],
            &["--depth=1", "{c3}"],
            &["--depth=2", "{c1}"],
            &["--depth=1", "origin", "{c1}"],
            &["--depth=1", "--quiet", "origin", "{c2}"],
        ] {
            let mut fx = Fixture::new()
                .rgit(env!("CARGO_BIN_EXE_rgit"))
                .git(["config", "--global", "protocol.file.allow", "always"])
                .git(["init", "-q", "up"])
                .write("up/a", "1\n")
                .git(["-C", "up", "add", "a"])
                .git(["-C", "up", "commit", "-q", "-m", "c1"])
                .tick()
                .write("up/a", "2\n")
                .git(["-C", "up", "commit", "-q", "-a", "-m", "c2"])
                .tick()
                .write("up/a", "3\n")
                .git(["-C", "up", "commit", "-q", "-a", "-m", "c3"]);
            if let Some(c) = cfg {
                fx = fx.git(["-C", "up", "config", c, "true"]);
            }
            let shas = ["HEAD~2", "HEAD~1", "HEAD"].map(|r| {
                String::from_utf8(fx.git_stdout(["-C", "up", "rev-parse", r]))
                    .unwrap()
                    .trim()
                    .to_string()
            });
            let url = format!("file://{}", fx.work_dir().join("up").display());
            let fx = fx.git(["clone", "-q", "--depth=1", url.as_str(), "c"]);
            let args: Vec<String> = ["fetch"]
                .into_iter()
                .chain(args.iter().copied())
                .map(|a| match a {
                    "{c1}" => shas[0].clone(),
                    "{c2}" => shas[1].clone(),
                    "{c3}" => shas[2].clone(),
                    a => a.to_string(),
                })
                .collect();
            let mut fx = fx;
            note(fx.compare(&args).in_dir("c").checks(Check::ALL).try_run());
        }
    }
    finish();
}

#[test]
fn stash_ignores_a_moved_submodule() {
    let moved = || {
        fixture()
            .tick()
            .write("super/sub/b", "b\n")
            .git(["-C", "super/sub", "add", "b"])
            .git(["-C", "super/sub", "commit", "-q", "-m", "second"])
    };
    compare(moved(), "super", &["stash"]);
    compare(
        moved().git(["-C", "super", "add", "sub"]),
        "super",
        &["stash"],
    );
    compare(moved().write("super/f", "g\n"), "super", &["stash"]);
    compare(
        moved().write("super/f", "g\n"),
        "super",
        &["stash", "push", "sub/"],
    );
    finish();
}
