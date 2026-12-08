// SPDX-License-Identifier: MIT
//! rgit's own modes (docs/modes/): by default every case below matches the
//! reference git byte for byte; `rgit.correctness=strict` changes exactly
//! the listed known breakages of git, and the performance profiles change
//! nothing in the output.

use std::process::{Command, Output};

use rgit_difftest::{Check, Fixture};

const RGIT: &str = env!("CARGO_BIN_EXE_rgit");

fn fixture() -> Fixture {
    Fixture::new().rgit(RGIT).git(["init", "-q", "-b", "main"])
}

/// rgit alone in the fixture's work directory, with `env` added.
fn rgit(fx: &Fixture, env: &[(&str, &str)], args: &[&str]) -> Output {
    Command::new(RGIT)
        .current_dir(fx.work_dir())
        .env("HOME", fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env_remove("RGIT_CORRECTNESS")
        .env_remove("RGIT_PERFORMANCE")
        .envs(env.iter().copied())
        .args(args)
        .output()
        .expect("run rgit")
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

const STRICT: &[(&str, &str)] = &[("RGIT_CORRECTNESS", "strict")];

/// `one/two/three/file` and `file`, committed, staged and changed again.
fn nested() -> Fixture {
    let mut fx = fixture();
    for f in ["file", "one/file", "one/two/file", "one/two/three/file"] {
        fx = fx.write(f, "a\n");
    }
    fx = fx.git(["add", "."]).git(["commit", "-q", "-m", "a"]).tick();
    for f in ["file", "one/file", "one/two/file", "one/two/three/file"] {
        fx = fx.write(f, "b\n");
    }
    fx = fx.git(["add", "."]);
    for f in ["file", "one/file", "one/two/file", "one/two/three/file"] {
        fx = fx.write(f, "c\n");
    }
    fx
}

#[test]
fn max_depth_outside_trees_dies_like_git() {
    let mut fx = nested();
    if fx.is_skipped() {
        return;
    }
    for args in [
        &["diff-files", "--max-depth=1", "--name-only"][..],
        &[
            "diff-index",
            "--cached",
            "--max-depth=1",
            "--name-only",
            "HEAD",
        ],
        &["diff-index", "--max-depth=1", "--name-only", "HEAD"],
        &["diff", "--max-depth=1", "--name-only"],
        &["diff", "--cached", "--max-depth=0", "--name-only"],
        &["diff", "--max-depth=-1", "--name-only"],
    ] {
        fx.compare(args).checks(Check::OUTPUT).read_only().run();
    }
}

#[test]
fn max_depth_outside_trees_strict() {
    let fx = nested();
    if fx.is_skipped() {
        return;
    }
    let cases: &[(&[&str], &str)] = &[
        (&["diff-files", "--max-depth=0", "--name-only"], "file\n"),
        (
            &["diff-files", "--max-depth=1", "--name-only"],
            "file\none/file\n",
        ),
        (
            &["diff-files", "--max-depth=0", "--name-only", "--", "one"],
            "",
        ),
        (
            &[
                "diff-files",
                "--max-depth=1",
                "--name-only",
                "--",
                "one/two",
            ],
            "one/two/file\n",
        ),
        (
            &[
                "diff-index",
                "--cached",
                "--max-depth=1",
                "--name-only",
                "HEAD",
                "--",
                "one",
            ],
            "one/file\n",
        ),
        (&["diff", "--max-depth=0", "--name-only"], "file\n"),
        (
            &[
                "diff-files",
                "--max-depth=2",
                "--name-only",
                "--",
                "one/two",
            ],
            "one/two/file\none/two/three/file\n",
        ),
    ];
    for (args, want) in cases {
        let o = rgit(&fx, STRICT, args);
        assert_eq!(o.status.code(), Some(0), "{args:?}");
        assert_eq!(stdout(&o), *want, "{args:?}");
    }
}

#[test]
fn rename_from_bad_branch_name() {
    let fx = fixture().git(["commit", "-q", "--allow-empty", "-m", "a"]);
    if fx.is_skipped() {
        return;
    }
    let head = fx.git_stdout(["rev-parse", "HEAD"]);
    let mut fx = fx.write(".git/refs/heads/broken...ref", &head);
    fx.compare(["branch", "-m", "broken...ref", "renamed"])
        .checks(Check::OUTPUT)
        .run();
    let o = rgit(&fx, STRICT, &["branch", "-m", "broken...ref", "renamed"]);
    assert_eq!(o.status.code(), Some(0));
    let o = rgit(&fx, &[], &["rev-parse", "renamed"]);
    assert_eq!(o.stdout, head);
}

#[test]
fn shortlog_detached_glob() {
    let mut fx = fixture()
        .git(["commit", "-q", "--allow-empty", "-m", "a"])
        .git(["branch", "other"]);
    if fx.is_skipped() {
        return;
    }
    fx.compare(["shortlog", "--glob", "heads/*"])
        .checks(Check::OUTPUT)
        .read_only()
        .run();
    let want = rgit(&fx, &[], &["shortlog", "--glob=heads/*"]);
    let o = rgit(&fx, STRICT, &["shortlog", "--glob", "heads/*"]);
    assert_eq!(o.status.code(), Some(0));
    assert_eq!(o.stdout, want.stdout);
}

#[test]
fn script_help_all_like_git() {
    let mut fx = fixture();
    if fx.is_skipped() {
        return;
    }
    for cmd in ["merge-one-file", "mergetool", "submodule"] {
        fx.compare([cmd, "--help-all"])
            .checks(Check::OUTPUT)
            .read_only()
            .run();
        fx.compare([cmd, "-h"])
            .checks(Check::OUTPUT)
            .read_only()
            .run();
        let o = rgit(&fx, STRICT, &[cmd, "--help-all"]);
        assert_eq!(o.status.code(), Some(0), "{cmd}");
        assert!(
            stdout(&o).starts_with(&format!("usage: git {cmd} ")),
            "{cmd}"
        );
    }
}

#[test]
fn script_help_all_outside_repository() {
    let mut fx = Fixture::new()
        .rgit(RGIT)
        .env("GIT_CEILING_DIRECTORIES", "/");
    if fx.is_skipped() {
        return;
    }
    for cmd in ["merge-one-file", "mergetool", "submodule"] {
        fx.compare([cmd, "--help-all"])
            .checks(Check::OUTPUT)
            .read_only()
            .run();
    }
}

#[test]
fn invalid_mode_values_warn() {
    let fx = fixture();
    if fx.is_skipped() {
        return;
    }
    let o = rgit(
        &fx,
        &[("RGIT_CORRECTNESS", "sloppy")],
        &["diff-files", "--name-only"],
    );
    assert_eq!(o.status.code(), Some(0));
    let err = String::from_utf8_lossy(&o.stderr);
    assert_eq!(
        err.matches("warning: ignoring invalid value 'sloppy' of RGIT_CORRECTNESS")
            .count(),
        1,
        "{err}"
    );
    let o = rgit(
        &fx,
        &[],
        &[
            "-c",
            "rgit.performance.checkoutWorkers=many",
            "diff-files",
            "--name-only",
        ],
    );
    assert_eq!(o.status.code(), Some(0));
    let err = String::from_utf8_lossy(&o.stderr);
    assert!(err.contains("bad numeric config value 'many'"), "{err}");
}

/// The profiles change how rgit works, never what it prints.
#[test]
fn performance_profiles_keep_output() {
    let mut fx = nested().git(["commit", "-q", "-m", "b"]).tick();
    if fx.is_skipped() {
        return;
    }
    fx = fx.git(["branch", "side", "HEAD~1"]);
    for profile in ["default", "fast", "max"] {
        for args in [
            &["log", "--oneline", "--stat"][..],
            &["grep", "-n", "c"],
            &["status", "--porcelain"],
            &["rev-list", "--all", "--objects"],
        ] {
            fx.compare(args)
                .env("RGIT_PERFORMANCE", profile)
                .checks(Check::OUTPUT)
                .read_only()
                .run();
        }
        fx.compare(["checkout", "-q", "side"])
            .env("RGIT_PERFORMANCE", profile)
            .run();
        fx.compare(["checkout", "-q", "main"])
            .env("RGIT_PERFORMANCE", profile)
            .run();
    }
}

#[test]
fn log_z_tformat_with_stat() {
    let mut fx = fixture()
        .write("a", "a\n")
        .git(["add", "a"])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        .write("b", "b\n")
        .git(["add", "b"])
        .git(["commit", "-q", "-m", "two"]);
    if fx.is_skipped() {
        return;
    }
    let args = ["log", "-z", "--stat", "--pretty=tformat:%s"];
    fx.compare(args).checks(Check::OUTPUT).read_only().run();
    let o = rgit(&fx, STRICT, &args);
    let stat = |f: &str| format!(" {f} | 1 +\n 1 file changed, 1 insertion(+)\n");
    assert_eq!(
        o.stdout,
        format!("two\n{}\0one\n{}\0", stat("b"), stat("a")).into_bytes()
    );
}
