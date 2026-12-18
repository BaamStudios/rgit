// SPDX-License-Identifier: MIT
//! Two repositories in one process with different settings behave each by
//! its own (#724): path protection (config), alternates (handle option)
//! and replace refs (handle environment). Nothing a handle reads is
//! process-wide.

use rgit::{AddOptions, MapEnv, ObjectId, OpenOptions, Repository};
use rgit_difftest::Fixture;

fn git(fx: &Fixture, args: &[&str]) -> String {
    let out = std::process::Command::new(fx.reference_git())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .args(args)
        .current_dir(fx.work_dir())
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

fn env(fx: &Fixture, extra: &[(&str, &str)]) -> MapEnv {
    let mut vars = vec![
        ("HOME", fx.home_dir().to_str().unwrap().to_owned()),
        ("GIT_CONFIG_NOSYSTEM", "1".to_owned()),
        ("GIT_ATTR_NOSYSTEM", "1".to_owned()),
    ];
    vars.extend(extra.iter().map(|(k, v)| (*k, (*v).to_owned())));
    MapEnv::new(vars)
}

/// A repository with two commits `one` and `two`.
fn two_commits() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .git(["config", "user.name", "T"])
        .git(["config", "user.email", "t@example.com"])
        .write("a.txt", "a\n")
        .git(["add", "a.txt"])
        .git(["commit", "-q", "-m", "one"])
        .write("a.txt", "b\n")
        .git(["commit", "-q", "-a", "-m", "two"])
}

fn open(fx: &Fixture, extra: &[(&str, &str)]) -> Repository {
    OpenOptions::new()
        .environment(env(fx, extra))
        .open(fx.work_dir())
        .unwrap()
}

#[test]
fn path_protection_is_a_setting_of_the_repository() {
    let (loose, strict) = (two_commits(), two_commits());
    if loose.is_skipped() {
        return;
    }
    git(&loose, &["config", "core.protectNTFS", "false"]);
    for fx in [&loose, &strict] {
        std::fs::create_dir_all(fx.work_dir().join("GIT~1")).unwrap();
        std::fs::write(fx.work_dir().join("GIT~1/f"), "x\n").unwrap();
    }
    let (a, b) = (open(&loose, &[]), open(&strict, &[]));
    // Interleaved on purpose: opening the second must not change the first.
    assert!(b.add(["GIT~1/f"], AddOptions::new()).is_err());
    a.add(["GIT~1/f"], AddOptions::new()).unwrap();
    assert!(b.add(["GIT~1/f"], AddOptions::new()).is_err());
    assert!(git(&loose, &["ls-files"]).contains("GIT~1/f"));
    assert!(!git(&strict, &["ls-files"]).contains("GIT~1"));
}

#[test]
fn alternates_belong_to_the_handle() {
    let (a_fx, b_fx) = (two_commits(), two_commits());
    if a_fx.is_skipped() {
        return;
    }
    let side = a_fx.work_dir().join("side-objects");
    std::fs::create_dir_all(&side).unwrap();
    let out = std::process::Command::new(a_fx.reference_git())
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", a_fx.home_dir())
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_OBJECT_DIRECTORY", &side)
        .args(["hash-object", "-w", "--stdin"])
        .current_dir(a_fx.work_dir())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            use std::io::Write as _;
            c.stdin.take().unwrap().write_all(b"only in the side\n")?;
            c.wait_with_output()
        })
        .unwrap();
    let blob = ObjectId::from_hex(
        rgit::HashKind::Sha1,
        String::from_utf8(out.stdout).unwrap().trim().as_bytes(),
    )
    .unwrap();

    let with = OpenOptions::new()
        .environment(env(&a_fx, &[]))
        .alternate(&side)
        .open(a_fx.work_dir())
        .unwrap();
    let without = open(&b_fx, &[]);
    assert!(with.exists(&blob));
    assert!(!without.exists(&blob));
    // A third handle on the first repository, opened later without the
    // alternate, does not see it either.
    assert!(!open(&a_fx, &[]).exists(&blob));
    assert!(with.exists(&blob));
}

#[test]
fn replace_refs_are_a_setting_of_the_handle() {
    let (a_fx, b_fx) = (two_commits(), two_commits());
    if a_fx.is_skipped() {
        return;
    }
    for fx in [&a_fx, &b_fx] {
        git(fx, &["replace", "HEAD", "HEAD~1"]);
    }
    let (a, b) = (
        open(&a_fx, &[("GIT_NO_REPLACE_OBJECTS", "1")]),
        open(&b_fx, &[]),
    );
    let summary = |r: &Repository| {
        let head = r.rev_parse("HEAD").unwrap();
        String::from_utf8_lossy(&r.find_commit(&head).unwrap().message).into_owned()
    };
    let (a_msg, b_msg) = (summary(&a), summary(&b));
    assert!(a_msg.starts_with("two"), "{a_msg}");
    assert!(b_msg.starts_with("one"), "{b_msg}");
    // And once more after both exist.
    assert!(summary(&a).starts_with("two"));
    assert!(summary(&b).starts_with("one"));
}
