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
            &["log", "--oneline"],
            &["log", "--oneline", "--graph", "--all"],
            &["log", "--oneline", "--", "one"],
            &["log", "--", "one/two/file"],
            &["rev-list", "--count", "HEAD", "--", "file"],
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

/// A history of packed commits, none stored as a delta, each with a
/// message longer than what `rgit.performance.partialCommits` decodes.
/// The last byte of the zlib stream (of its checksum) of the commit
/// before the newest one is flipped when `damaged`.
fn packed_history(damaged: bool) -> Fixture {
    let mut fx = fixture();
    if fx.is_skipped() {
        return fx;
    }
    for n in 0..4u32 {
        let mut message = format!("subject {n}\n\n");
        for line in 0..40u32 {
            let word = (n * 97 + line).wrapping_mul(2_654_435_761);
            message.push_str(&format!(
                "line {line} of commit {n}: {word:08x} {:x}\n",
                !word
            ));
        }
        fx = fx
            .write("file", format!("{n}\n"))
            .write(format!("dir/f{n}"), "x\n")
            .git(["add", "."])
            .git(["commit", "-q", "-m", &message])
            .tick();
    }
    fx = fx.git(["repack", "-a", "-d", "-q", "--window=0", "--depth=0"]);
    if !damaged {
        return fx;
    }
    let head = String::from_utf8(fx.git_stdout(["rev-parse", "HEAD~1"])).expect("an id");
    let packs = fx.work_dir().join(".git/objects/pack");
    let idx = std::fs::read_dir(&packs)
        .expect("the pack directory")
        .filter_map(|e| Some(e.ok()?.path()))
        .find(|p| p.extension().is_some_and(|e| e == "idx"))
        .expect("an idx");
    let listing = fx.git_stdout(["verify-pack".as_ref(), "-v".as_ref(), idx.as_os_str()]);
    let listing = String::from_utf8(listing).expect("a listing");
    // `<id> commit <size> <size in pack> <offset>`
    let fields: Vec<&str> = listing
        .lines()
        .find(|l| l.starts_with(head.trim()))
        .expect("the commit")
        .split_whitespace()
        .collect();
    assert_eq!(fields[1], "commit");
    let (in_pack, offset): (usize, usize) = (
        fields[3].parse().expect("a size"),
        fields[4].parse().expect("an offset"),
    );
    let pack = idx.with_extension("pack");
    let mut data = std::fs::read(&pack).expect("the pack");
    data[offset + in_pack - 1] ^= 0xff;
    let mut perms = std::fs::metadata(&pack).expect("the pack").permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(false);
    std::fs::set_permissions(&pack, perms).expect("a writable pack");
    std::fs::write(&pack, data).expect("the damaged pack");
    fx
}

/// Walks that need only the start of the damaged commit of
/// [`packed_history`]: it is not shown by the ones limited to paths.
const HEAD_WALKS: &[&[&str]] = &[
    &["log", "--oneline"],
    &["log", "--oneline", "--", "dir/f1"],
    &["rev-list", "--count", "HEAD", "--", "dir"],
];

/// Walks that read all of the damaged commit (to show it, when limited
/// to a path it touches).
const WHOLE_WALKS: &[&[&str]] = &[
    &["log", "--oneline", "--", "file"],
    &["log", "--format=%h %s"],
    &["log"],
];

/// By default a commit is inflated to its end in every walk, so one whose
/// zlib stream is damaged behind the part a walk uses stops the walk as
/// it stops git's (the wording of the messages after zlib's differs from
/// git's, with or without this knob).
#[test]
fn damaged_commit_end_is_reported_by_default() {
    let mut fx = packed_history(true);
    if fx.is_skipped() {
        return;
    }
    let whole = &[
        ("RGIT_PERFORMANCE", "fast"),
        ("GIT_CONFIG_COUNT", "1"),
        ("GIT_CONFIG_KEY_0", "rgit.performance.partialCommits"),
        ("GIT_CONFIG_VALUE_0", "false"),
    ];
    for args in HEAD_WALKS.iter().chain(WHOLE_WALKS) {
        fx.compare(*args)
            .checks([Check::ExitCode, Check::Stdout])
            .read_only()
            .run();
        for env in [&[][..], whole] {
            let o = rgit(&fx, env, args);
            assert_ne!(o.status.code(), Some(0), "{args:?} {env:?}");
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(
                err.starts_with("error: inflate: data stream error (incorrect data check)\n"),
                "{args:?} {env:?}: {err}"
            );
        }
    }
}

/// `rgit.performance.partialCommits` (profiles `fast` and `max`) is the
/// documented trade: a walk that needs only the start of a commit does
/// not look at the rest, so it shows the history where git stops at the
/// damaged commit. Every other walk still reports it, and so does fsck.
#[test]
fn partial_commits_do_not_read_the_end_of_a_commit() {
    let fx = packed_history(true);
    if fx.is_skipped() {
        return;
    }
    let intact = packed_history(false);
    for env in [
        &[("RGIT_PERFORMANCE", "fast")][..],
        &[("RGIT_PERFORMANCE", "max")],
        &[
            ("GIT_CONFIG_COUNT", "1"),
            ("GIT_CONFIG_KEY_0", "rgit.performance.partialCommits"),
            ("GIT_CONFIG_VALUE_0", "true"),
        ],
    ] {
        for args in HEAD_WALKS {
            let o = rgit(&fx, env, args);
            assert_eq!(o.status.code(), Some(0), "{args:?} {env:?}");
            assert!(o.stderr.is_empty(), "{args:?}: {:?}", stdout(&o));
            assert_eq!(stdout(&o), stdout(&rgit(&intact, &[], args)), "{args:?}");
        }
        for args in WHOLE_WALKS {
            let o = rgit(&fx, env, args);
            assert_ne!(o.status.code(), Some(0), "{args:?} {env:?}");
            let err = String::from_utf8_lossy(&o.stderr);
            assert!(
                err.starts_with("error: inflate: data stream error (incorrect data check)\n"),
                "{args:?} {env:?}: {err}"
            );
        }
        let o = rgit(&fx, env, &["fsck"]);
        assert_ne!(o.status.code(), Some(0), "fsck {env:?}");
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
