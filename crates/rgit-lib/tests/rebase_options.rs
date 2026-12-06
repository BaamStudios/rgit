// SPDX-License-Identifier: MIT
//! The options of `git rebase` that change the commits, against the
//! reference `git` (#587): `--signoff`, `--committer-date-is-author-date`,
//! `--reset-author-date`, `--empty`, `--[no-]keep-empty`, signing (`-S`,
//! `commit.gpgSign`) and the hooks of a rebase (`pre-rebase`,
//! `--no-verify`, the commit hooks), with both back ends where git has
//! them. Author, committer and dates are the same on both sides, so the
//! commits must have the same ids.

use std::path::{Path, PathBuf};

use rgit::{
    Error, MapEnv, OpenOptions, RebaseCallbacks, RebaseEmpty, RebaseOptions, RebaseOutcome,
    Repository,
};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

/// A copy of the fixture's work tree next to it (`../lib`).
fn copy(fx: &Fixture) -> PathBuf {
    fn walk(from: &Path, to: &Path) {
        std::fs::create_dir_all(to).unwrap();
        for e in std::fs::read_dir(from).unwrap() {
            let e = e.unwrap();
            let target = to.join(e.file_name());
            if e.file_type().unwrap().is_dir() {
                walk(&e.path(), &target);
            } else if e.file_name().to_string_lossy().ends_with(".lock") {
                // A lock of git's detached auto maintenance, still running.
            } else if let Err(err) = std::fs::copy(e.path(), &target) {
                assert_eq!(err.kind(), std::io::ErrorKind::NotFound, "{err}");
            }
        }
    }
    let to = fx.work_dir().parent().unwrap().join("lib");
    let _ = std::fs::remove_dir_all(&to);
    walk(&fx.work_dir(), &to);
    to
}

/// The library on `dir`, with the identities and the clock of the
/// fixture.
fn open(fx: &Fixture, dir: &Path) -> Repository {
    let date = format!("{} +0000", fx.time());
    let home = fx.home_dir();
    let env = MapEnv::new([
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_ATTR_NOSYSTEM", "1"),
        ("HOME", home.to_str().unwrap()),
        ("GIT_AUTHOR_NAME", AUTHOR_NAME),
        ("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL),
        ("GIT_AUTHOR_DATE", &date),
        ("GIT_COMMITTER_NAME", COMMITTER_NAME),
        ("GIT_COMMITTER_EMAIL", COMMITTER_EMAIL),
        ("GIT_COMMITTER_DATE", &date),
        ("TZ", "UTC"),
    ]);
    OpenOptions::new().environment(env).open(dir).unwrap()
}

/// What git prints (and whether it succeeds) on both sides.
fn both(fx: &Fixture, args: &[&str]) -> [(bool, Vec<u8>); 2] {
    let mut lib = vec!["-C", "../lib"];
    lib.extend_from_slice(args);
    let a = fx.git_output(lib);
    let b = fx.git_output(args.to_vec());
    [
        (a.status.success(), a.stdout),
        (b.status.success(), b.stdout),
    ]
}

fn in_lib(fx: &Fixture, args: &[&str]) {
    let mut all = vec!["-C", "../lib"];
    all.extend_from_slice(args);
    let out = fx.git_output(all);
    assert!(out.status.success(), "git {args:?}");
}

fn read(dir: &Path, rel: &str) -> Option<String> {
    std::fs::read(dir.join(rel))
        .ok()
        .map(|d| String::from_utf8(d).unwrap())
}

/// The same commits, refs, index, files and state on both sides.
fn assert_same(fx: &Fixture, lib: &Path, state_files: &[&str]) {
    for args in [
        &["log", "--all", "--format=%H %P %s %an %ad %cn %cd%n%B"][..],
        &["for-each-ref", "--format=%(refname) %(objectname)"],
        &["rev-parse", "HEAD"],
        &["log", "-g", "--format=%H %gs", "HEAD"],
    ] {
        let [(lo, lib), (go, git)] = both(fx, args);
        assert_eq!(
            (lo, String::from_utf8_lossy(&lib)),
            (go, String::from_utf8_lossy(&git)),
            "git {args:?}"
        );
    }
    assert_same_but_ids(fx, lib, state_files);
}

/// As [`assert_same`] but for the ids of the commits and their author
/// dates (`--reset-author-date` takes the clock, as git does).
fn assert_same_but_ids(fx: &Fixture, lib: &Path, state_files: &[&str]) {
    for args in [
        &["log", "--all", "--format=%s %an %cn %cd%n%B"][..],
        &["ls-files", "-s"],
        &["status", "--porcelain"],
        &["symbolic-ref", "-q", "HEAD"],
        &["log", "-g", "--format=%gs", "HEAD"],
    ] {
        let [(lo, lib), (go, git)] = both(fx, args);
        assert_eq!(
            (lo, String::from_utf8_lossy(&lib)),
            (go, String::from_utf8_lossy(&git)),
            "git {args:?}"
        );
    }
    let git = fx.work_dir();
    for f in state_files {
        assert_eq!(read(lib, f), read(&git, f), "{f}");
    }
}

/// Runs git, which may stop or fail.
fn may_fail(fx: Fixture, args: &[&str]) -> Fixture {
    let _ = fx.git_output(args.to_vec());
    fx
}

/// `main` and `topic` fork from `base`; `topic` has an empty commit, a
/// commit whose change `main` has too (with more, so another patch id)
/// and one more commit.
fn chain() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "1\n")
        .git(["add", "a.txt"])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .git(["branch", "topic"])
        .write("a.txt", "2\n")
        .write("m.txt", "main\n")
        .git(["add", "a.txt", "m.txt"])
        .git(["commit", "-q", "-m", "main change"])
        .tick()
        .git(["switch", "-q", "topic"])
        .git(["commit", "-q", "--allow-empty", "-m", "empty to begin with"])
        .tick()
        .write("a.txt", "2\n")
        .git(["add", "a.txt"])
        .git(["commit", "-q", "-m", "same as main"])
        .tick()
        .write("t.txt", "topic\n")
        .git(["add", "t.txt"])
        .git(["commit", "-q", "-m", "topic"])
        .tick()
        .tick()
}

/// The rebase on both sides; git with `args` (before `main`).
fn rebase_both(
    fx: Fixture,
    options: RebaseOptions,
    args: &[&str],
) -> (Fixture, PathBuf, RebaseOutcome) {
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let outcome = repo.rebase(&options.clone()).unwrap();
    let mut all = vec!["rebase", "-q"];
    all.extend_from_slice(args);
    all.push("main");
    let fx = may_fail(fx.env("GIT_EDITOR", "true"), &all);
    (fx, lib, outcome)
}

#[test]
fn signoff_and_dates_like_git() {
    for apply in [false, true] {
        let backend: &[&str] = if apply { &["--apply"] } else { &[] };
        for (options, args) in [
            (
                RebaseOptions::new("main")
                    .signoff(true)
                    .committer_date_is_author_date(true),
                &["--signoff", "--committer-date-is-author-date"][..],
            ),
            (
                RebaseOptions::new("main").ignore_date(true),
                &["--reset-author-date"][..],
            ),
        ] {
            let fx = chain();
            if fx.is_skipped() {
                return;
            }
            // The apply back end stops at an empty commit (as git does).
            let fx = if apply {
                fx.git(["rebase", "-q", "--onto", "topic~3", "topic~2", "topic"])
            } else {
                fx
            };
            let mut all = backend.to_vec();
            all.extend_from_slice(args);
            let before = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_secs();
            let ignore = args.contains(&"--reset-author-date");
            let (fx, lib, outcome) = rebase_both(fx, options.apply_backend(apply), &all);
            assert!(
                matches!(outcome, RebaseOutcome::Rebased { .. }),
                "{apply} {args:?}: {outcome:?}"
            );
            if ignore {
                // The author dates are the clock's on both sides.
                assert_same_but_ids(&fx, &lib, &[]);
                let [(_, l), (_, g)] = both(&fx, &["log", "--format=%at", "main..HEAD"]);
                for (side, out) in [("lib", l), ("git", g)] {
                    for t in String::from_utf8_lossy(&out).lines() {
                        assert!(t.parse::<u64>().unwrap() >= before, "{apply} {side}: {t}");
                    }
                }
            } else {
                assert_same(&fx, &lib, &[]);
            }
        }
    }
}

#[test]
fn options_force_a_rebase_that_is_up_to_date_like_git() {
    for apply in [false, true] {
        let fx = chain();
        if fx.is_skipped() {
            return;
        }
        // `topic` on `main` already.
        let fx = fx
            .git(["reset", "-q", "--hard", "main"])
            .write("u.txt", "u\n");
        let fx = fx
            .git(["add", "u.txt"])
            .git(["commit", "-q", "-m", "on main"])
            .tick();
        let mut args = vec!["--signoff"];
        if apply {
            args.push("--apply");
        }
        let options = RebaseOptions::new("main")
            .signoff(true)
            .apply_backend(apply);
        let (fx, lib, outcome) = rebase_both(fx, options, &args);
        assert!(
            matches!(outcome, RebaseOutcome::Rebased { .. }),
            "{outcome:?}"
        );
        assert_same(&fx, &lib, &[]);
        let [l, _] = both(&fx, &["log", "-1", "--format=%B"]);
        assert!(String::from_utf8_lossy(&l.1).contains("Signed-off-by:"));
    }
}

#[test]
fn empty_commits_like_git() {
    for (options, args, stops) in [
        (RebaseOptions::new("main"), &[][..], false),
        (
            RebaseOptions::new("main").keep_empty(false),
            &["--no-keep-empty"][..],
            false,
        ),
        (
            RebaseOptions::new("main").empty(RebaseEmpty::Keep),
            &["--empty=keep"][..],
            false,
        ),
        (
            RebaseOptions::new("main").empty(RebaseEmpty::Drop),
            &["--empty=drop"][..],
            false,
        ),
        (
            RebaseOptions::new("main").empty(RebaseEmpty::Stop),
            &["--empty=stop"][..],
            true,
        ),
    ] {
        let fx = chain();
        if fx.is_skipped() {
            return;
        }
        let (fx, lib, outcome) = rebase_both(fx, options.reapply_cherry_picks(true), &{
            let mut a = vec!["--reapply-cherry-picks"];
            a.extend_from_slice(args);
            a
        });
        assert_eq!(
            matches!(outcome, RebaseOutcome::Stopped { .. }),
            stops,
            "{args:?}: {outcome:?}"
        );
        assert_same(&fx, &lib, &[]);
        if stops {
            // Committing it empty goes on as `git rebase --continue`.
            let repo = open(&fx, &lib);
            repo.continue_operation().unwrap();
            let fx = fx.git(["rebase", "--continue"]);
            assert_same(&fx, &lib, &[]);
        }
    }
    // The apply back end has neither.
    let fx = chain();
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    for options in [
        RebaseOptions::new("main")
            .apply_backend(true)
            .empty(RebaseEmpty::Keep),
        RebaseOptions::new("main")
            .apply_backend(true)
            .keep_empty(false),
    ] {
        let err = repo.rebase(&options).unwrap_err();
        assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
    }
}

#[cfg(unix)]
const LOG_HOOK: &str =
    "#!/bin/sh\necho \"$(basename \"$0\") $*\" | sed \"s|$(pwd)/||g\" >> .git/hook.log\n";

#[cfg(unix)]
#[test]
fn pre_rebase_hook_like_git() {
    for (exit, no_verify) in [(0, false), (1, false), (1, true)] {
        let fx = chain();
        if fx.is_skipped() {
            return;
        }
        let hook = format!("{LOG_HOOK}exit {exit}\n");
        let fx = fx.write_executable(".git/hooks/pre-rebase", &hook);
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let options = RebaseOptions::new("main")
            .callbacks(RebaseCallbacks::new().run_hooks(true))
            .no_verify(no_verify);
        let result = repo.rebase(&options);
        let mut args = vec!["rebase", "-q"];
        if no_verify {
            args.push("--no-verify");
        }
        args.push("main");
        let git = fx.git_output(args.clone());
        assert_eq!(
            result.is_ok(),
            git.status.success(),
            "{exit} {no_verify}: {result:?}"
        );
        if exit == 1 && !no_verify {
            assert!(
                matches!(result, Err(Error::HookFailed { .. })),
                "{result:?}"
            );
        }
        assert_eq!(read(&lib, ".git/hook.log").is_some(), !no_verify);
        assert_same(&fx, &lib, &[".git/hook.log"]);
    }
}

#[cfg(unix)]
#[test]
fn commit_hooks_of_a_rebase_like_git() {
    for apply in [false, true] {
        let fx = chain();
        if fx.is_skipped() {
            return;
        }
        let mut fx = fx.git(["rebase", "-q", "--onto", "topic~3", "topic~2", "topic"]);
        for hook in [
            "pre-rebase",
            "post-checkout",
            "pre-commit",
            "prepare-commit-msg",
            "commit-msg",
            "post-commit",
            "post-rewrite",
            "applypatch-msg",
            "pre-applypatch",
            "post-applypatch",
        ] {
            fx = fx.write_executable(format!(".git/hooks/{hook}"), LOG_HOOK);
        }
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let options = RebaseOptions::new("main")
            .apply_backend(apply)
            .callbacks(RebaseCallbacks::new().run_hooks(true));
        repo.rebase(&options).unwrap();
        let mut args = vec!["rebase", "-q"];
        if apply {
            args.push("--apply");
        }
        args.push("main");
        let fx = fx.git(args);
        assert!(read(&lib, ".git/hook.log").is_some());
        assert_same(&fx, &lib, &[".git/hook.log"]);
    }
}

#[cfg(unix)]
#[test]
fn reword_and_fixup_run_the_hooks_of_git_commit() {
    let fx = chain();
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx.git(["rebase", "-q", "--onto", "topic~3", "topic~2", "topic"]);
    for hook in [
        "pre-commit",
        "prepare-commit-msg",
        "commit-msg",
        "post-commit",
        "post-rewrite",
    ] {
        fx = fx.write_executable(format!(".git/hooks/{hook}"), LOG_HOOK);
    }
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let mut todo = repo.rebase_todo(&RebaseOptions::new("main~1")).unwrap();
    let ids: Vec<_> = todo
        .commands()
        .iter()
        .filter_map(|c| match c {
            rgit::RebaseCommand::Pick(id) => Some(*id),
            _ => None,
        })
        .collect();
    assert_eq!(ids.len(), 2, "{todo:?}");
    *todo.commands_mut() = vec![
        rgit::RebaseCommand::Reword(ids[0]),
        rgit::RebaseCommand::Fixup {
            commit: ids[1],
            message: rgit::FixupMessage::Discard,
        },
    ];
    let options = RebaseOptions::new("main~1")
        .todo(todo)
        .committer_date_is_author_date(true)
        .callbacks(RebaseCallbacks::new().run_hooks(true));
    repo.rebase(&options).unwrap();
    let fx = fx
        .env("GIT_EDITOR", "true")
        .env(
            "GIT_SEQUENCE_EDITOR",
            // perl, not `sed -i`: BSD sed (macOS) wants a suffix argument.
            "perl -i -pe 's/^pick/reword/ if $. == 1; s/^pick/fixup/ if $. == 2'",
        )
        .git([
            "rebase",
            "-q",
            "-i",
            "--committer-date-is-author-date",
            "main~1",
        ]);
    assert_same(&fx, &lib, &[".git/hook.log"]);
}

/// A signing program in the place of `gpg`: the same signature for every
/// payload, so both sides make the same commits.
#[cfg(unix)]
const FAKE_GPG: &str = "#!/bin/sh\ncat >/dev/null\necho '[GNUPG:] SIG_CREATED D 1 8 00 0 X' >&2\nprintf -- '-----BEGIN PGP SIGNATURE-----\\n\\nfake\\n-----END PGP SIGNATURE-----\\n'\n";

#[cfg(unix)]
#[test]
fn signing_like_git() {
    for apply in [false, true] {
        for config in [false, true] {
            let fx = chain();
            if fx.is_skipped() {
                return;
            }
            let fx = fx
                .git(["rebase", "-q", "--onto", "topic~3", "topic~2", "topic"])
                .write_executable("../gpg.sh", FAKE_GPG);
            let gpg = fx.work_dir().parent().unwrap().join("gpg.sh");
            let fx = fx
                .git(["config", "gpg.program", gpg.to_str().unwrap()])
                .git(["config", "user.signingKey", "KEY"]);
            let fx = if config {
                fx.git(["config", "commit.gpgSign", "true"])
            } else {
                fx
            };
            let options = RebaseOptions::new("main").apply_backend(apply);
            let options = if config {
                options.config_signing(true)
            } else {
                options.sign_with_key(None)
            };
            let mut args = vec![];
            if apply {
                args.push("--apply");
            }
            if !config {
                args.push("-S");
            }
            let (fx, lib, outcome) = rebase_both(fx, options, &args);
            assert!(
                matches!(outcome, RebaseOutcome::Rebased { .. }),
                "{outcome:?}"
            );
            assert_same(&fx, &lib, &[]);
            let [l, _] = both(&fx, &["cat-file", "commit", "HEAD"]);
            assert!(
                String::from_utf8_lossy(&l.1).contains("gpgsig "),
                "{apply} {config}"
            );
        }
    }
}

#[test]
fn signing_after_a_stop_and_with_a_callback() {
    // A conflict: `topic` changes `a.txt` as `main` does not.
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "1\n")
        .git(["add", "a.txt"])
        .git(["commit", "-q", "-m", "base"])
        .tick()
        .git(["branch", "topic"])
        .write("a.txt", "main\n")
        .git(["commit", "-q", "-am", "main"])
        .tick()
        .git(["switch", "-q", "topic"])
        .write("a.txt", "topic\n")
        .git(["commit", "-q", "-am", "topic"])
        .tick()
        .write("b.txt", "b\n")
        .git(["add", "b.txt"])
        .git(["commit", "-q", "-m", "more"])
        .tick();
    if fx.is_skipped() {
        return;
    }
    for apply in [false, true] {
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let signed = |payload: &[u8]| {
            assert!(!payload.windows(6).any(|w| w == b"gpgsig"));
            Ok(b"-----BEGIN SIG-----\nx\n-----END SIG-----\n".to_vec())
        };
        let callbacks = RebaseCallbacks::new().sign(signed);
        let outcome = repo
            .rebase(
                &RebaseOptions::new("main")
                    .apply_backend(apply)
                    .callbacks(callbacks.clone()),
            )
            .unwrap();
        assert!(
            matches!(outcome, RebaseOutcome::Conflicts { .. }),
            "{outcome:?}"
        );
        std::fs::write(lib.join("a.txt"), "both\n").unwrap();
        in_lib(&fx, &["add", "a.txt"]);
        repo.continue_operation_with(&callbacks).unwrap();
        for rev in ["HEAD", "HEAD^"] {
            let out = fx.git_stdout(["-C", "../lib", "cat-file", "commit", rev]);
            assert!(
                String::from_utf8_lossy(&out).contains("gpgsig -----BEGIN SIG-----"),
                "{apply} {rev}"
            );
        }
        // A failing signature stops the rebase, as in git.
        in_lib(&fx, &["reset", "-q", "--hard", "ORIG_HEAD"]);
        let refuse = RebaseCallbacks::new().sign(|_| Err("no key".to_owned()));
        let outcome = repo.rebase(
            &RebaseOptions::new("main")
                .apply_backend(apply)
                .callbacks(refuse),
        );
        let stopped = match outcome {
            Ok(RebaseOutcome::Conflicts { .. } | RebaseOutcome::Stopped { .. }) | Err(_) => true,
            Ok(_) => false,
        };
        assert!(stopped, "{apply}: {outcome:?}");
        let _ = repo.abort_operation();
    }
}

#[test]
fn force_rebase_trailer_and_keep_base_like_git() {
    for (options, args) in [
        (
            RebaseOptions::new("main").force_rebase(true),
            &["--force-rebase"][..],
        ),
        (
            RebaseOptions::new("main")
                .force_rebase(true)
                .apply_backend(true),
            &["--force-rebase", "--apply"][..],
        ),
        (
            RebaseOptions::new("main").trailer("Reviewed-by: R <r@example.com>"),
            &["--trailer", "Reviewed-by: R <r@example.com>"][..],
        ),
        (
            RebaseOptions::new("main").keep_base(true),
            &["--keep-base"][..],
        ),
    ] {
        let fx = chain();
        if fx.is_skipped() {
            return;
        }
        let fx = fx.git(["rebase", "-q", "--onto", "topic~3", "topic~2", "topic"]);
        let (fx, lib, outcome) = rebase_both(fx, options, args);
        // `--keep-base` keeps the base the branch is on: up to date.
        assert!(
            matches!(
                outcome,
                RebaseOutcome::Rebased { .. } | RebaseOutcome::UpToDate
            ),
            "{args:?}: {outcome:?}"
        );
        assert_same(&fx, &lib, &[]);
    }
    let fx = chain();
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    for options in [
        RebaseOptions::new("main")
            .apply_backend(true)
            .trailer("A: b"),
        RebaseOptions::new("main").keep_base(true).onto("main"),
        RebaseOptions::new("main").keep_base(true).root(true),
    ] {
        let err = repo.rebase(&options).unwrap_err();
        assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
    }
}

#[test]
fn autostash_like_git() {
    for apply in [false, true] {
        let fx = chain();
        if fx.is_skipped() {
            return;
        }
        let fx = fx
            .git(["rebase", "-q", "--onto", "topic~3", "topic~2", "topic"])
            .write("t.txt", "local change\n")
            .write("a.txt", "staged\n")
            .git(["add", "a.txt"]);
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        // Without it, local changes refuse the rebase.
        assert!(
            repo.rebase(&RebaseOptions::new("main").apply_backend(apply))
                .is_err()
        );
        let options = RebaseOptions::new("main")
            .apply_backend(apply)
            .autostash(true);
        let outcome = repo.rebase(&options).unwrap();
        assert!(
            matches!(outcome, RebaseOutcome::Rebased { .. }),
            "{outcome:?}"
        );
        let mut args = vec!["rebase", "-q", "--autostash"];
        if apply {
            args.push("--apply");
        }
        args.push("main");
        let fx = may_fail(fx, &args);
        assert_same(&fx, &lib, &["t.txt", "a.txt"]);
        let [l, g] = both(&fx, &["stash", "list"]);
        assert_eq!(l, g);
    }
}

#[test]
fn ignore_whitespace_and_apply_options_like_git() {
    // `main` changes whitespace on line `main_line`; `topic` changes
    // `two` and adds a line with trailing whitespace.
    let base = |main_line: &str| {
        Fixture::new()
            .git(["init", "-q", "-b", "main"])
            .write("a.txt", "one\ntwo\nthree\n")
            .git(["add", "a.txt"])
            .git(["commit", "-q", "-m", "base"])
            .tick()
            .git(["branch", "topic"])
            .write("a.txt", main_line)
            .git(["commit", "-q", "-am", "main: trailing space"])
            .tick()
            .git(["switch", "-q", "topic"])
            .write("a.txt", "one\nTWO\nthree\nfour \n")
            .git(["commit", "-q", "-am", "topic: four"])
            .tick()
    };
    for (main_line, options, args) in [
        (
            "one\ntwo  \nthree x\n",
            RebaseOptions::new("main").ignore_whitespace(true),
            &["--ignore-whitespace"][..],
        ),
        (
            "one  \ntwo\nthree x\n",
            RebaseOptions::new("main").whitespace(rgit::WhitespaceAction::Fix),
            &["--whitespace=fix"][..],
        ),
        (
            "one  \ntwo\nthree x\n",
            RebaseOptions::new("main").context(1),
            &["-C1"][..],
        ),
    ] {
        let fx = base(main_line);
        if fx.is_skipped() {
            return;
        }
        let (fx, lib, _) = rebase_both(fx, options, args);
        assert_same(&fx, &lib, &["a.txt"]);
    }
}

/// The apply back end with `--ignore-whitespace` matches lines as git
/// does: whitespace runs of any length (CR included) match, line ends
/// are ignored, but trailing or leading whitespace never matches none.
#[test]
fn apply_ignore_whitespace_matching_like_git() {
    for main_file in [
        "one\ntwo  \nthree x\n",
        "one  \ntwo\nthree x\n",
        "  one\ntwo\nthree x\n",
        "one\r\ntwo\r\nthree x\n",
        "one\ntwo\nthree x\n",
    ] {
        let fx = Fixture::new()
            .git(["init", "-q", "-b", "main"])
            .write("a.txt", "one\ntwo\nthree x\n")
            .git(["add", "a.txt"])
            .git(["commit", "-q", "-m", "base"])
            .tick()
            .git(["branch", "topic"])
            .write("a.txt", main_file.replace("three x", "three \t x"))
            .git(["commit", "-q", "-am", "main: whitespace"])
            .tick()
            .git(["switch", "-q", "topic"])
            .write("a.txt", "one\nTWO\nthree x\n")
            .git(["commit", "-q", "-am", "topic: two"])
            .tick();
        if fx.is_skipped() {
            return;
        }
        let options = RebaseOptions::new("main")
            .apply_backend(true)
            .ignore_whitespace(true);
        let (fx, lib, outcome) = rebase_both(fx, options, &["--apply", "--ignore-whitespace"]);
        let git_stopped = fx.work_dir().join(".git/rebase-apply").exists();
        assert_eq!(
            matches!(outcome, RebaseOutcome::Rebased { .. }),
            !git_stopped,
            "{main_file:?}: {outcome:?}"
        );
        assert_same(&fx, &lib, &["a.txt"]);
    }
}

#[test]
fn rerere_autoupdate_like_git() {
    for autoupdate in [true, false] {
        let fx = Fixture::new()
            .git(["init", "-q", "-b", "main"])
            .git(["config", "rerere.enabled", "true"])
            .write("a.txt", "1\n")
            .git(["add", "a.txt"])
            .git(["commit", "-q", "-m", "base"])
            .tick()
            .git(["branch", "topic"])
            .write("a.txt", "main\n")
            .git(["commit", "-q", "-am", "main"])
            .tick()
            .git(["switch", "-q", "topic"])
            .write("a.txt", "topic\n")
            .git(["commit", "-q", "-am", "topic"])
            .tick();
        if fx.is_skipped() {
            return;
        }
        // Record a resolution, then go back.
        let fx = may_fail(fx, &["rebase", "-q", "main"])
            .write("a.txt", "both\n")
            .git(["add", "a.txt"])
            .env("GIT_EDITOR", "true")
            .git(["rebase", "--continue"])
            .git(["reset", "-q", "--hard", "ORIG_HEAD"])
            .tick();
        let lib = copy(&fx);
        let repo = open(&fx, &lib);
        let outcome = repo
            .rebase(&RebaseOptions::new("main").rerere_autoupdate(autoupdate))
            .unwrap();
        assert!(
            matches!(outcome, RebaseOutcome::Conflicts { .. }),
            "{outcome:?}"
        );
        let flag = if autoupdate {
            "--rerere-autoupdate"
        } else {
            "--no-rerere-autoupdate"
        };
        let fx = may_fail(fx, &["rebase", "-q", flag, "main"]);
        assert_same(
            &fx,
            &lib,
            &["a.txt", ".git/rebase-merge/allow_rerere_autoupdate"],
        );
    }
}

#[test]
fn reschedule_failed_exec_like_git() {
    let fx = chain();
    if fx.is_skipped() {
        return;
    }
    let fx = fx.git(["rebase", "-q", "--onto", "topic~3", "topic~2", "topic"]);
    let lib = copy(&fx);
    let repo = open(&fx, &lib);
    let mut todo = repo.rebase_todo(&RebaseOptions::new("main")).unwrap();
    let first = todo.commands()[0].clone();
    todo.commands_mut()
        .insert(1, rgit::RebaseCommand::Exec("false".into()));
    let _ = first;
    let callbacks = RebaseCallbacks::new().exec(|command, _| command != "false");
    let outcome = repo
        .rebase(
            &RebaseOptions::new("main")
                .todo(todo)
                .empty(RebaseEmpty::Drop)
                .reschedule_failed_exec(true)
                .callbacks(callbacks),
        )
        .unwrap();
    assert!(
        matches!(outcome, RebaseOutcome::ExecFailed { .. }),
        "{outcome:?}"
    );
    let fx = fx
        .env(
            "GIT_SEQUENCE_EDITOR",
            // perl, not `sed -i`: BSD sed (macOS) wants a suffix argument.
            r#"perl -i -pe '$_ .= "exec false\n" if $. == 1'"#,
        )
        .env("GIT_EDITOR", "true");
    let fx = may_fail(
        fx,
        &[
            "rebase",
            "-q",
            "-i",
            "--empty=drop",
            "--reschedule-failed-exec",
            "main",
        ],
    );
    assert_same(
        &fx,
        &lib,
        &[
            ".git/rebase-merge/git-rebase-todo",
            ".git/rebase-merge/done",
        ],
    );
}
