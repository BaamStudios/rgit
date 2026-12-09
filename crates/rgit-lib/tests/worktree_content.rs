// SPDX-License-Identifier: MIT
//! Attributes and content conversion of the library against the reference
//! `git`: `git check-attr` for attributes, `git hash-object --path` and
//! `git cat-file --filters` for the conversions, `git add` for a failing
//! filter driver.

use rgit::{AttrState, AttributeSource, Error, MapEnv, OpenOptions, Repository};
use rgit_difftest::Fixture;

/// The repository of `fx`, without the system attributes file (as the
/// fixture's git runs).
fn open(fx: &Fixture) -> Repository {
    OpenOptions::isolated()
        .environment(MapEnv::new([
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_ATTR_NOSYSTEM", "1"),
        ]))
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("git output is UTF-8 in these tests")
}

/// What the checker says, in the format of `git check-attr`.
fn check_lines(checker: &mut rgit::AttributeChecker<'_>, paths: &[&str], all: bool) -> Vec<String> {
    let mut out = Vec::new();
    for path in paths {
        let mut line = |name: &rgit::BStr, value: rgit::AttrValue<'_>| {
            out.push(format!(
                "{path}: {name}: {}",
                rgit::BStr::new(value.as_bytes())
            ));
        };
        if all {
            for (name, value) in checker.check_all(path) {
                line(name, value);
            }
        } else {
            for (name, value) in checker.check(path) {
                line(name, value);
            }
        }
    }
    out
}

fn attributes_fixture() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write(
            ".gitattributes",
            "[attr]prose text diff=prose\n*.c diff=cpp text\n*.png binary\ndocs/ export-ignore\n*.md prose\n",
        )
        .write("src/.gitattributes", "*.c -text eol=lf\n!diff\n")
        .write("src/deep/.gitattributes", "x.c diff=deep\n")
        .write("src/deep/x.c", "x\n")
        .write(".git/info/attributes", "*.png -diff whatever=1\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "attributes"])
}

const PATHS: &[&str] = &[
    "a.c",
    "logo.png",
    "README.md",
    "docs/",
    "docs",
    "src/b.c",
    "src/deep/x.c",
    "src/deep/y.c",
    "src/deep/x.txt",
];

#[test]
fn attributes_like_check_attr() {
    let fx = attributes_fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let names = ["text", "diff", "eol", "binary", "export-ignore", "whatever"];
    let mut checker = repo
        .attribute_checker(names, AttributeSource::WorkTree)
        .unwrap();
    let mut args = vec!["check-attr"];
    args.extend(names);
    args.push("--");
    args.extend(PATHS);
    let git = text(fx.git_stdout(&args));
    assert_eq!(
        check_lines(&mut checker, PATHS, false),
        git.lines().collect::<Vec<_>>()
    );

    // --all, in the order git first saw the names.
    let mut args = vec!["check-attr", "-a", "--"];
    args.extend(PATHS);
    let git = text(fx.git_stdout(&args));
    assert_eq!(
        check_lines(&mut checker, PATHS, true),
        git.lines().collect::<Vec<_>>()
    );

    // The one-path form.
    assert_eq!(
        repo.attributes("src/deep/x.c", ["diff", "text"]).unwrap(),
        [
            ("diff".into(), AttrState::Value("deep".into())),
            ("text".into(), AttrState::Unset)
        ]
    );
}

#[test]
fn attributes_from_the_index_and_from_a_tree() {
    let fx = attributes_fixture();
    if fx.is_skipped() {
        return;
    }
    let first = text(fx.git_stdout(["rev-parse", "HEAD"]));
    // The work tree changes; the index keeps the old files, then the index
    // changes too and the first commit keeps them.
    let fx = fx
        .write("src/.gitattributes", "*.c text eol=crlf\n")
        .git(["add", "src/.gitattributes"])
        .write(".gitattributes", "*.c diff=other\n");
    let repo = open(&fx);
    let names = ["text", "diff", "eol"];
    let cases = [
        (AttributeSource::WorkTree, vec![]),
        (AttributeSource::Index, vec!["--cached"]),
        (
            AttributeSource::Tree(
                rgit::ObjectId::from_hex(rgit::HashKind::Sha1, first.trim().as_bytes()).unwrap(),
            ),
            vec!["--source", first.trim()],
        ),
    ];
    for (source, flags) in cases {
        let mut checker = repo.attribute_checker(names, source).unwrap();
        let mut args = vec!["check-attr"];
        args.extend(flags.iter().copied());
        args.extend(names);
        args.push("--");
        args.extend(PATHS);
        let git = text(fx.git_stdout(&args));
        assert_eq!(
            check_lines(&mut checker, PATHS, false),
            git.lines().collect::<Vec<_>>(),
            "{source:?}"
        );
    }
}

#[test]
fn invalid_and_computed_attribute_names() {
    let fx = Fixture::new().git(["init", "-q"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let err = repo.attributes("a", ["-bad"]).unwrap_err();
    assert!(matches!(err, Error::InvalidAttribute { .. }), "{err:?}");
    assert_eq!(err.to_string(), "-bad: not a valid attribute name");
}

#[test]
fn builtin_objectmode_like_check_attr() {
    let fx = Fixture::new()
        .git(["init", "-q"])
        .write("plain.txt", "x\n")
        .write_executable("run.sh", "#!/bin/sh\n")
        .symlink("plain.txt", "link")
        .write("dir/inner.txt", "y\n")
        .git(["init", "-q", "sub"])
        .write("sub/f", "z\n")
        .git(["-C", "sub", "add", "f"])
        .git([
            "-C",
            "sub",
            "-c",
            "user.name=a",
            "-c",
            "user.email=b@c",
            "commit",
            "-q",
            "-m",
            "s",
        ])
        .git(["add", "plain.txt", "run.sh", "link", "dir", "sub"])
        .write("untracked.txt", "u\n");
    if fx.is_skipped() {
        return;
    }
    const PATHS: &[&str] = &["plain.txt", "run.sh", "link", "dir", "sub", "untracked.txt"];
    let repo = open(&fx);
    for (source, flags) in [
        (AttributeSource::WorkTree, &[][..]),
        (AttributeSource::Index, &["--cached"][..]),
    ] {
        let mut checker = repo
            .attribute_checker(["diff", "builtin_objectmode"], source)
            .unwrap();
        let mut args = vec!["check-attr"];
        args.extend(flags.iter().copied());
        args.extend(["diff", "builtin_objectmode", "--"]);
        args.extend(PATHS);
        let git = text(fx.git_stdout(&args));
        assert_eq!(
            check_lines(&mut checker, PATHS, false),
            git.lines().collect::<Vec<_>>(),
            "{source:?}"
        );
    }
    // A path that exists nowhere: unspecified (git stops).
    let found = repo.attributes("missing", ["builtin_objectmode"]).unwrap();
    assert_eq!(found[0].1, AttrState::Unspecified);
}

/// The blob `git hash-object --path=<path>` makes of `data`.
fn git_to_git(fx: &Fixture, path: &str, data: &[u8]) -> Vec<u8> {
    let file = format!("input-{}", path.replace('/', "-"));
    std::fs::write(fx.work_dir().join("..").join(&file), data).unwrap();
    let input = fx.work_dir().join("..").join(&file);
    let id = text(fx.git_stdout([
        "hash-object",
        "-w",
        &format!("--path={path}"),
        input.to_str().unwrap(),
    ]));
    fx.git_stdout(["cat-file", "blob", id.trim()])
}

fn conversion_fixture() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .git(["config", "filter.upper.clean", "tr a-z A-Z"])
        .git(["config", "filter.upper.smudge", "tr A-Z a-z"])
        .write(
            ".gitattributes",
            "*.txt text\n*.bat text eol=crlf\n*.id ident\n*.u16 working-tree-encoding=UTF-16LE text\n*.up filter=upper\n*.bin -text\n",
        )
        .write("a.id", "$Id$\n")
        .write("b.bat", "x\r\ny\r\n")
        .write("c.up", "shout\n")
        .write("d.txt", "dos\r\nline\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "conversions"])
}

#[test]
fn convert_to_git_like_hash_object() {
    let fx = conversion_fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let utf16: Vec<u8> = "h\u{e9}\r\n"
        .encode_utf16()
        .flat_map(u16::to_le_bytes)
        .collect();
    let cases: [(&str, &[u8]); 7] = [
        ("x.txt", b"one\r\ntwo\r\n"),
        ("x.bat", b"one\r\ntwo\n"),
        ("x.id", b"$Id: 0123456789012345678901234567890123456789 $\n"),
        ("x.u16", &utf16),
        ("x.up", b"quiet\r\n"),
        ("x.bin", b"keep\r\n"),
        ("plain", b"as is\r\n"),
    ];
    let converter = repo.content_converter().unwrap();
    for (path, data) in cases {
        let want = git_to_git(&fx, path, data);
        assert_eq!(converter.to_git(path, data).unwrap(), want, "{path}");
        assert_eq!(repo.convert_to_git(path, data).unwrap(), want, "{path}");
        assert_eq!(
            converter.converts(path),
            !matches!(path, "plain" | "x.bin"),
            "{path}"
        );
    }
}

#[test]
fn convert_to_worktree_like_cat_file_filters() {
    let fx = conversion_fixture();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let converter = repo.content_converter().unwrap();
    for path in ["a.id", "b.bat", "c.up", "d.txt", ".gitattributes"] {
        let blob = fx.git_stdout(["cat-file", "blob", &format!("HEAD:{path}")]);
        let want = fx.git_stdout(["cat-file", "--filters", &format!("HEAD:{path}")]);
        assert_eq!(
            converter.to_worktree(path, blob.clone()).unwrap(),
            want,
            "{path}"
        );
        assert_eq!(
            repo.convert_to_worktree(path, blob).unwrap(),
            want,
            "{path}"
        );
    }
}

#[test]
fn a_required_filter_that_fails() {
    let fx = Fixture::new()
        .git(["init", "-q"])
        .git(["config", "filter.broken.clean", "false"])
        .git(["config", "filter.broken.required", "true"])
        .git(["config", "filter.soft.clean", "false"])
        .write(".gitattributes", "*.b filter=broken\n*.s filter=soft\n")
        .write("x.b", "data\n")
        .write("x.s", "data\n");
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let err = repo.convert_to_git("x.b", "data\n").unwrap_err();
    let out = fx.git_output(["add", "x.b"]);
    let stderr = text(out.stderr);
    assert!(!out.status.success());
    assert_eq!(
        format!("fatal: {err}"),
        stderr.lines().last().unwrap(),
        "{stderr}"
    );
    match &err {
        Error::Conversion {
            path, diagnostics, ..
        } => {
            assert_eq!(path, "x.b");
            let printed: Vec<String> = diagnostics.iter().map(ToString::to_string).collect();
            let git: Vec<&str> = stderr
                .lines()
                .filter(|l| !l.starts_with("fatal:"))
                .collect();
            assert_eq!(printed, git);
        }
        other => panic!("expected Conversion, got {other:?}"),
    }
    assert_eq!(err.exit_code(), 128);

    // Not required: the content passes unchanged, git's messages become
    // diagnostics.
    let _ = repo.take_diagnostics();
    assert_eq!(repo.convert_to_git("x.s", "data\n").unwrap(), b"data\n");
    let out = fx.git_output(["add", "x.s"]);
    let printed: Vec<String> = repo
        .take_diagnostics()
        .iter()
        .map(ToString::to_string)
        .collect();
    assert_eq!(printed, text(out.stderr).lines().collect::<Vec<_>>());
}
