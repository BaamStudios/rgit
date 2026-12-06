// SPDX-License-Identifier: MIT
//! References as text: `Repository::for_each_ref` and
//! `Repository::format_reference` (#728) against `git for-each-ref`.

use rgit::{Error, OpenOptions, RefFilterOptions, RefQuoting, Repository};
use rgit_difftest::Fixture;

fn open(fx: &Fixture) -> Repository {
    OpenOptions::isolated()
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

/// Branches, annotated and lightweight tags, a remote-tracking branch with
/// an upstream, trailers and a symbolic reference.
fn refs() -> Fixture {
    let mut fx = Fixture::new().git(["init", "-q", "-b", "main"]);
    for i in 1..=3 {
        fx = fx
            .write("f", format!("{i}\n"))
            .git(["add", "f"])
            .git([
                "commit",
                "-q",
                "-m",
                &format!("commit {i}"),
                "-m",
                &format!("body {i}\n\nSigned-off-by: A <a@example.com>"),
            ])
            .git([
                "tag",
                "-a",
                "-m",
                &format!("release {i}"),
                &format!("v1.{i}"),
            ])
            .tick();
    }
    fx.git(["tag", "v1.10", "HEAD~1"])
        .git(["tag", "light", "HEAD~2"])
        .git(["branch", "side", "HEAD~1"])
        .git(["branch", "Zeta"])
        .git(["update-ref", "refs/remotes/origin/main", "HEAD~1"])
        .git([
            "symbolic-ref",
            "refs/remotes/origin/HEAD",
            "refs/remotes/origin/main",
        ])
        .git(["config", "branch.main.remote", "origin"])
        .git(["config", "branch.main.merge", "refs/heads/main"])
}

const FORMATS: &[&str] = &[
    "",
    "%(refname)",
    "%(refname:short) %(objectname:short) %(objecttype) %(objectsize)",
    "%(refname:lstrip=-1)|%(refname:rstrip=1)|%(refname:strip=2)",
    "%(HEAD)%(upstream:short) %(upstream:track) %(upstream:trackshort) %(push)",
    "%(symref) %(symref:short)",
    "%(contents:subject)|%(contents:body)|%(trailers:only,unfold)",
    "%(*objectname:short) %(*objecttype) %(taggername) %(taggerdate:iso)",
    "%(if)%(*objectname)%(then)tag%(else)commit%(end) %(align:12,right)%(refname:short)%(end)",
    "%(authorname) %(authoremail:trim) %(committerdate:short) %(creatordate:unix)",
    "%(describe) %(describe:tags,abbrev=4)",
    "%(objectsize:disk) %(deltabase)",
    "%(color:red)%(refname:short)",
];

const SELECTIONS: &[&[&str]] = &[
    &[],
    &["--sort=-version:refname"],
    &["--sort=objectsize", "--sort=-refname"],
    &["--sort=-creatordate"],
    &["--ignore-case", "--sort=refname"],
    &["--merged=side"],
    &["--no-merged=side"],
    &["--contains=side"],
    &["--no-contains=side"],
    &["--points-at=HEAD"],
    &["--count=3"],
    &["refs/tags"],
    &["refs/tags/v1.*", "--exclude=refs/tags/v1.1"],
];

/// The options `args` stands for.
fn options(args: &[&str], format: &str) -> RefFilterOptions {
    let mut o = RefFilterOptions::new();
    if !format.is_empty() {
        o = o.format(format);
    }
    for a in args {
        o = if let Some(k) = a.strip_prefix("--sort=") {
            o.sort(k)
        } else if *a == "--ignore-case" {
            o.ignore_case(true)
        } else if let Some(r) = a.strip_prefix("--merged=") {
            o.merged(r)
        } else if let Some(r) = a.strip_prefix("--no-merged=") {
            o.no_merged(r)
        } else if let Some(r) = a.strip_prefix("--contains=") {
            o.contains(r)
        } else if let Some(r) = a.strip_prefix("--no-contains=") {
            o.no_contains(r)
        } else if let Some(r) = a.strip_prefix("--points-at=") {
            o.points_at(r)
        } else if let Some(n) = a.strip_prefix("--count=") {
            o.count(n.parse().unwrap())
        } else if let Some(p) = a.strip_prefix("--exclude=") {
            o.exclude(p)
        } else {
            o.pattern(*a)
        };
    }
    o
}

fn lines(repo: &Repository, o: &RefFilterOptions) -> Vec<u8> {
    let mut out = Vec::new();
    for r in repo.for_each_ref(o).unwrap() {
        out.extend_from_slice(&r.unwrap().text);
        out.push(b'\n');
    }
    out
}

#[test]
fn for_each_ref_matches_git() {
    let fx = refs();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let mut failed = Vec::new();
    for format in FORMATS {
        for args in SELECTIONS {
            let mut git_args = vec!["for-each-ref"];
            let fmt_arg = format!("--format={format}");
            if !format.is_empty() {
                git_args.push(&fmt_arg);
            }
            git_args.extend_from_slice(args);
            let git = fx.git_stdout(&git_args);
            let ours = lines(&repo, &options(args, format));
            if ours != git {
                failed.push(format!(
                    "{git_args:?}:\n  git:  {:?}\n  ours: {:?}",
                    String::from_utf8_lossy(&git),
                    String::from_utf8_lossy(&ours)
                ));
            }
        }
    }
    assert!(failed.is_empty(), "{}", failed.join("\n"));
}

#[test]
fn quoting_color_and_omit_empty_match_git() {
    let fx = refs();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let cases: &[(&str, RefQuoting)] = &[
        ("--shell", RefQuoting::Shell),
        ("--perl", RefQuoting::Perl),
        ("--python", RefQuoting::Python),
        ("--tcl", RefQuoting::Tcl),
    ];
    for (flag, q) in cases {
        let git = fx.git_stdout([
            "for-each-ref",
            flag,
            "--format=%(refname) %(contents:subject)",
        ]);
        let o = RefFilterOptions::new()
            .format("%(refname) %(contents:subject)")
            .quoting(*q);
        assert_eq!(lines(&repo, &o), git, "{flag}");
    }
    let git = fx.git_stdout([
        "for-each-ref",
        "--color=always",
        "--format=%(color:green)%(refname)",
    ]);
    let o = RefFilterOptions::new()
        .format("%(color:green)%(refname)")
        .color(true);
    assert_eq!(lines(&repo, &o), git);
    let git = fx.git_stdout([
        "for-each-ref",
        "--omit-empty",
        "--format=%(if)%(symref)%(then)%(refname)%(end)",
    ]);
    let o = RefFilterOptions::new()
        .format("%(if)%(symref)%(then)%(refname)%(end)")
        .omit_empty(true);
    assert_eq!(lines(&repo, &o), git);
}

#[test]
fn format_reference_and_errors() {
    let fx = refs();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let fmt = "%(refname:short) %(upstream:track) %(objectname)";
    let git = fx.git_stdout([
        "for-each-ref",
        &format!("--format={fmt}"),
        "refs/heads/main",
    ]);
    let ours = repo.format_reference("refs/heads/main", fmt).unwrap();
    assert_eq!(format!("{ours}\n").as_bytes(), git.as_slice());

    let err = repo
        .format_reference("refs/heads/none", "%(refname)")
        .unwrap_err();
    assert!(matches!(err, Error::ReferenceNotFound { .. }), "{err:?}");

    let bad = RefFilterOptions::new().format("%(nosuchatom)");
    let err = repo.for_each_ref(&bad).unwrap_err();
    assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
    assert_eq!(err.to_string(), "unknown field name: nosuchatom");

    let bad = RefFilterOptions::new().merged("v1.1^{tree}");
    let err = repo.for_each_ref(&bad).unwrap_err();
    assert_eq!(err.to_string(), "option `merged' must point to a commit");

    let bad = RefFilterOptions::new().contains("no-such-rev");
    assert!(repo.for_each_ref(&bad).is_err());
}
