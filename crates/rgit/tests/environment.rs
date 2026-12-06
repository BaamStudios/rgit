// SPDX-License-Identifier: MIT
//! The environment of the handle (#724) against the reference `git`:
//! programs the library starts get the handle's `Environment`, not the
//! process's.
//!
//! git runs with a fixed environment in these tests (the fixture clears
//! the process environment), the library with the same variables in a
//! `MapEnv`; both must hand the same variables to hooks and filters. The
//! test process itself has `CARGO_MANIFEST_DIR` set by cargo: a program
//! the library starts must not see it.

use rgit::{AddOptions, CommitOptions, MapEnv, OpenOptions, Repository};
use rgit_difftest::Fixture;
use rgit_difftest::env::{AUTHOR_EMAIL, AUTHOR_NAME, COMMITTER_EMAIL, COMMITTER_NAME};

/// The variables of the fixture's git, plus `extra`.
fn vars(fx: &Fixture, extra: &[(&str, &str)]) -> MapEnv {
    let date = format!("{} +0000", fx.time());
    let home = fx.home_dir();
    let path = std::env::var("PATH").unwrap_or_default();
    let mut vars = vec![
        ("HOME", home.to_str().unwrap().to_owned()),
        ("PATH", path),
        ("GIT_CONFIG_NOSYSTEM", "1".to_owned()),
        ("GIT_ATTR_NOSYSTEM", "1".to_owned()),
        ("GIT_AUTHOR_NAME", AUTHOR_NAME.to_owned()),
        ("GIT_AUTHOR_EMAIL", AUTHOR_EMAIL.to_owned()),
        ("GIT_AUTHOR_DATE", date.clone()),
        ("GIT_COMMITTER_NAME", COMMITTER_NAME.to_owned()),
        ("GIT_COMMITTER_EMAIL", COMMITTER_EMAIL.to_owned()),
        ("GIT_COMMITTER_DATE", date),
        ("TZ", "UTC".to_owned()),
    ];
    vars.extend(extra.iter().map(|(k, v)| (*k, (*v).to_owned())));
    MapEnv::new(vars)
}

fn open(fx: &Fixture, extra: &[(&str, &str)]) -> Repository {
    OpenOptions::new()
        .environment(vars(fx, extra))
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

const PROBE: &str = "printf '%s|%s\\n' \"${RGIT_PROBE-none}\" \"${CARGO_MANIFEST_DIR-unset}\"";

fn hooked() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write("a.txt", "a\n")
        .git(["add", "a.txt"])
        .write_executable(
            ".git/hooks/post-commit",
            format!("#!/bin/sh\n{PROBE} >probe.out\n"),
        )
}

#[test]
fn hooks_get_the_environment_of_the_handle() {
    if cfg!(windows) {
        return;
    }
    let (git, lib) = (hooked(), hooked());
    if git.is_skipped() {
        return;
    }
    let git = git
        .env("RGIT_PROBE", "handle")
        .git(["commit", "-q", "-m", "one"]);
    open(&lib, &[("RGIT_PROBE", "handle")])
        .commit(CommitOptions::new().message("one\n").run_hooks(true))
        .unwrap();
    let want = std::fs::read_to_string(git.work_dir().join("probe.out")).unwrap();
    let got = std::fs::read_to_string(lib.work_dir().join("probe.out")).unwrap();
    assert_eq!(want, "handle|unset\n");
    assert_eq!(got, want);
}

#[test]
fn env_var_and_env_remove_change_what_programs_see() {
    if cfg!(windows) {
        return;
    }
    let fx = hooked();
    if fx.is_skipped() {
        return;
    }
    // Over the process environment: the hook sees the process's
    // variables unless the handle removes them.
    let repo = OpenOptions::new()
        .environment(vars(&fx, &[]))
        .env_var("RGIT_PROBE", "set")
        .env_var("CARGO_MANIFEST_DIR", "over")
        .open(fx.work_dir())
        .unwrap();
    repo.commit(CommitOptions::new().message("one\n").run_hooks(true))
        .unwrap();
    let got = std::fs::read_to_string(fx.work_dir().join("probe.out")).unwrap();
    assert_eq!(got, "set|over\n");

    let repo = OpenOptions::new()
        .environment(vars(&fx, &[("RGIT_PROBE", "x")]))
        .env_remove("RGIT_PROBE")
        .open(fx.work_dir())
        .unwrap();
    std::fs::write(fx.work_dir().join("a.txt"), "b\n").unwrap();
    repo.add(["a.txt"], AddOptions::new()).unwrap();
    repo.commit(CommitOptions::new().message("two\n").run_hooks(true))
        .unwrap();
    let got = std::fs::read_to_string(fx.work_dir().join("probe.out")).unwrap();
    assert_eq!(got, "none|unset\n");
}

fn filtered() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .git([
            "config",
            "filter.probe.clean",
            "sed \"s/X/${RGIT_PROBE-none}-${CARGO_MANIFEST_DIR-unset}/\"",
        ])
        .write(".gitattributes", "*.txt filter=probe\n")
        .write("a.txt", "X\n")
}

#[test]
fn filter_drivers_get_the_environment_of_the_handle() {
    if cfg!(windows) {
        return;
    }
    let (git, lib) = (filtered(), filtered());
    if git.is_skipped() {
        return;
    }
    let git = git.env("RGIT_PROBE", "clean").git(["add", "a.txt"]);
    open(&lib, &[("RGIT_PROBE", "clean")])
        .add(["a.txt"], AddOptions::new())
        .unwrap();
    let blob = |fx: &Fixture| fx.git_stdout(["cat-file", "-p", ":a.txt"]);
    assert_eq!(blob(&git), b"clean-unset\n");
    assert_eq!(blob(&lib), blob(&git));
}

/// `%ad` with `--date=local` by git run with exactly `tz` as `TZ`
/// (`None`: no `TZ`, the zone of the system).
fn git_local_date(fx: &Fixture, tz: Option<&str>) -> String {
    let mut cmd = std::process::Command::new(fx.reference_git());
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(["log", "-1", "--format=%ad", "--date=local"])
        .current_dir(fx.work_dir());
    if let Some(tz) = tz {
        cmd.env("TZ", tz);
    }
    let out = cmd.output().unwrap();
    assert!(out.status.success());
    String::from_utf8(out.stdout).unwrap().trim_end().to_owned()
}

#[test]
fn local_dates_take_tz_from_the_handle() {
    let fx = hooked().git(["commit", "-q", "-m", "one"]);
    if fx.is_skipped() {
        return;
    }
    for tz in [None, Some("XYZ-2"), Some("America/New_York"), Some("UTC")] {
        let mut env = MapEnv::new([("GIT_CONFIG_NOSYSTEM", "1")]);
        if let Some(tz) = tz {
            env.set("TZ", tz);
        }
        let repo = OpenOptions::new()
            .environment(env)
            .open(fx.work_dir())
            .unwrap();
        let head = repo.head().unwrap().id().unwrap();
        let ours = repo
            .commit_format("%ad")
            .unwrap()
            .date_format("local")
            .unwrap()
            .format(&head)
            .unwrap();
        assert_eq!(
            ours.to_string().trim_end(),
            git_local_date(&fx, tz),
            "TZ={tz:?}"
        );
    }
}
