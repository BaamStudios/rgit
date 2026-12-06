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

/// git run in `fx` with the extra variables `vars`: its standard output.
fn git_with(fx: &Fixture, dir: &std::path::Path, vars: &[(&str, &str)], args: &[&str]) -> String {
    let mut cmd = std::process::Command::new(fx.reference_git());
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .envs(vars.iter().copied())
        .args(args)
        .current_dir(dir);
    let out = cmd.output().unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn committed() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write("a.txt", "a\n")
        .git(["add", "a.txt"])
        .git(["commit", "-q", "-m", "one"])
        .write("b.txt", "b\n")
}

#[test]
fn index_file_is_used_like_git_index_file() {
    let (git, lib) = (committed(), committed());
    if git.is_skipped() {
        return;
    }
    let other = [("GIT_INDEX_FILE", ".git/other-index")];
    let git = git
        .env("GIT_INDEX_FILE", ".git/other-index")
        .git(["add", "b.txt"]);
    let repo = OpenOptions::new()
        .environment(vars(&lib, &[]))
        .index_file(".git/other-index")
        .open(lib.work_dir())
        .unwrap();
    repo.add(["b.txt"], AddOptions::new()).unwrap();
    assert_eq!(repo.index_path(), lib.work_dir().join(".git/other-index"));
    let staged = |fx: &Fixture, vars: &[(&str, &str)]| {
        git_with(fx, &fx.work_dir(), vars, &["ls-files", "--stage"])
    };
    assert_eq!(staged(&lib, &other), staged(&git, &other));
    assert!(staged(&lib, &other).contains("b.txt"));
    // The repository's own index is untouched.
    assert_eq!(staged(&lib, &[]), staged(&git, &[]));
    assert!(!staged(&lib, &[]).contains("b.txt"));
}

#[test]
fn object_dir_and_alternates_are_used_like_git() {
    let fx = committed();
    if fx.is_skipped() {
        return;
    }
    // A second object directory that holds one blob only.
    let side = fx.work_dir().join("side-objects");
    std::fs::create_dir_all(&side).unwrap();
    let side_str = side.to_str().unwrap();
    let blob = git_with(
        &fx,
        &fx.work_dir(),
        &[("GIT_OBJECT_DIRECTORY", side_str)],
        &["hash-object", "-w", "b.txt"],
    );
    let blob = rgit::ObjectId::from_hex(rgit::HashKind::Sha1, blob.trim().as_bytes()).unwrap();

    // Not in the repository, found through the alternate as git finds it.
    let plain = open(&fx, &[]);
    assert!(!plain.exists(&blob));
    let repo = OpenOptions::new()
        .environment(vars(&fx, &[]))
        .alternate(&side)
        .open(fx.work_dir())
        .unwrap();
    let want = git_with(
        &fx,
        &fx.work_dir(),
        &[("GIT_ALTERNATE_OBJECT_DIRECTORIES", side_str)],
        &["cat-file", "-p", &blob.to_string()],
    );
    assert_eq!(repo.find_blob(&blob).unwrap().data(), want.as_bytes());

    // With the object directory itself: new objects go there.
    let repo = OpenOptions::new()
        .environment(vars(&fx, &[]))
        .object_dir("side-objects")
        .open(fx.work_dir())
        .unwrap();
    assert!(repo.exists(&blob));
    let id = repo.write_blob(b"new\n").unwrap();
    let hex = id.to_string();
    assert!(side.join(&hex[..2]).join(&hex[2..]).is_file());
    let in_side = git_with(
        &fx,
        &fx.work_dir(),
        &[("GIT_OBJECT_DIRECTORY", side_str)],
        &["cat-file", "-t", &hex],
    );
    assert_eq!(in_side, "blob\n");
    assert!(!plain.exists(&id));
}

#[test]
fn work_tree_is_used_like_git_work_tree() {
    let (git, lib) = (Fixture::new(), Fixture::new());
    if git.is_skipped() {
        return;
    }
    let setup = |fx: &Fixture| {
        let top = fx.work_dir();
        git_with(fx, &top, &[], &["init", "-q", "--bare", "repo.git"]);
        std::fs::create_dir_all(top.join("files/dir")).unwrap();
        std::fs::write(top.join("files/dir/f.txt"), "f\n").unwrap();
        top
    };
    let (gtop, ltop) = (setup(&git), setup(&lib));
    let gdir = gtop.join("repo.git");
    git_with(
        &git,
        &gtop,
        &[
            ("GIT_DIR", gdir.to_str().unwrap()),
            ("GIT_WORK_TREE", gtop.join("files").to_str().unwrap()),
        ],
        &["add", "dir"],
    );
    let repo = OpenOptions::new()
        .environment(vars(&lib, &[]))
        .work_tree("../files")
        .open(ltop.join("repo.git"))
        .unwrap();
    assert_eq!(
        repo.work_dir().unwrap().canonicalize().unwrap(),
        ltop.join("files").canonicalize().unwrap()
    );
    repo.add(["dir"], AddOptions::new()).unwrap();
    let staged = |top: &std::path::Path, fx: &Fixture| {
        git_with(fx, &top.join("repo.git"), &[], &["ls-files", "--stage"])
    };
    assert_eq!(staged(&ltop, &lib), staged(&gtop, &git));
    assert!(staged(&ltop, &lib).contains("dir/f.txt"));
}

#[test]
fn namespace_reaches_hooks_like_git_namespace() {
    if cfg!(windows) {
        return;
    }
    let hook = "#!/bin/sh\nprintf '%s\\n' \"${GIT_NAMESPACE-none}\" >ns.out\n";
    let make = || {
        committed()
            .git(["add", "b.txt"])
            .write_executable(".git/hooks/post-commit", hook)
    };
    let (git, lib) = (make(), make());
    if git.is_skipped() {
        return;
    }
    let git = git
        .env("GIT_NAMESPACE", "a/b")
        .git(["commit", "-q", "-m", "two"]);
    let repo = OpenOptions::new()
        .environment(vars(&lib, &[]))
        .namespace("a/b")
        .open(lib.work_dir())
        .unwrap();
    repo.commit(CommitOptions::new().message("two\n").run_hooks(true))
        .unwrap();
    let read = |fx: &Fixture| std::fs::read_to_string(fx.work_dir().join("ns.out")).unwrap();
    assert_eq!(read(&lib), read(&git));
    assert_eq!(read(&lib), "a/b\n");
    // References are not namespaced for the handle itself, as for git.
    let refs = |fx: &Fixture, vars: &[(&str, &str)]| {
        git_with(
            fx,
            &fx.work_dir(),
            vars,
            &["for-each-ref", "--format=%(refname)"],
        )
    };
    assert_eq!(refs(&lib, &[]), refs(&git, &[("GIT_NAMESPACE", "a/b")]));
}

#[test]
fn credential_helpers_get_the_environment_of_the_handle() {
    if cfg!(windows) {
        return;
    }
    let fx = committed().git([
        "config",
        "credential.helper",
        "!f() { test \"$1\" = get && { echo username=${RGIT_PROBE-none}; echo password=${CARGO_MANIFEST_DIR-unset}; }; }; f",
    ]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx, &[("RGIT_PROBE", "from-handle")]);
    let cred = repo
        .fill_credential("https://example.com/repo.git")
        .unwrap();
    assert_eq!(cred.username.unwrap(), "from-handle");
    // A variable of the process (cargo sets it) is not handed on.
    assert_eq!(cred.password.unwrap(), "unset");
}

#[test]
fn reftable_auto_compaction_is_a_handle_option() {
    let make = || {
        Fixture::new()
            .git(["init", "-q", "--ref-format=reftable"])
            .write("a.txt", "a\n")
            .git(["add", "a.txt"])
            .git(["commit", "-q", "-m", "a"])
    };
    let (git, lib) = (make(), make());
    if git.is_skipped() {
        return;
    }
    let tables = |fx: &Fixture| {
        std::fs::read_to_string(fx.work_dir().join(".git/reftable/tables.list"))
            .unwrap()
            .lines()
            .count()
    };
    for b in ["b1", "b2", "b3"] {
        git_with(
            &git,
            &git.work_dir(),
            &[("GIT_TEST_REFTABLE_AUTOCOMPACTION", "false")],
            &["branch", b],
        );
    }
    let repo = OpenOptions::new()
        .environment(vars(&lib, &[]))
        .reftable_auto_compaction(false)
        .open(lib.work_dir())
        .unwrap();
    for b in ["b1", "b2", "b3"] {
        repo.create_branch(b, "HEAD", false).unwrap();
    }
    assert_eq!(tables(&lib), tables(&git));
    assert!(tables(&lib) > 1);
}

#[test]
fn alternate_refs_command_gets_the_environment_of_the_handle() {
    if cfg!(windows) {
        return;
    }
    let fx = committed();
    if fx.is_skipped() {
        return;
    }
    let top = fx.work_dir();
    let probe = top.join("probe.out");
    // `up` is the remote; `alt` lends its objects to the repository.
    for dir in ["up", "alt"] {
        git_with(&fx, &top, &[], &["clone", "-q", ".", dir]);
    }
    std::fs::write(
        top.join(".git/objects/info/alternates"),
        format!("{}\n", top.join("alt/.git/objects").display()),
    )
    .unwrap();
    let up = top.join("up");
    std::fs::write(up.join("u.txt"), "u\n").unwrap();
    let author = [
        ("GIT_AUTHOR_NAME", "A"),
        ("GIT_AUTHOR_EMAIL", "a@x"),
        ("GIT_COMMITTER_NAME", "A"),
        ("GIT_COMMITTER_EMAIL", "a@x"),
    ];
    git_with(&fx, &up, &author, &["add", "u.txt"]);
    git_with(&fx, &up, &author, &["commit", "-q", "-m", "u"]);
    let cmd = format!(
        "f() {{ printf '%s|%s\\n' \"${{RGIT_PROBE-none}}\" \"${{CARGO_MANIFEST_DIR-unset}}\" >{}; }}; f",
        probe.display()
    );
    git_with(
        &fx,
        &top,
        &[],
        &["config", "core.alternateRefsCommand", &cmd],
    );
    git_with(
        &fx,
        &top,
        &[],
        &["remote", "add", "up", up.to_str().unwrap()],
    );

    let repo = open(&fx, &[("RGIT_PROBE", "handle")]);
    repo.fetch("up", rgit::FetchOptions::new()).unwrap();
    assert_eq!(std::fs::read_to_string(&probe).unwrap(), "handle|unset\n");
}
