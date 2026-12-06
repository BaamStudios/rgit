// SPDX-License-Identifier: MIT
//! Reference names that are not UTF-8 through the library (#214, #736):
//! branches and tags git creates with Latin-1 bytes, a lone continuation
//! byte and real UTF-8 are listed, found, resolved and walked with their
//! raw bytes, and the names the library writes are the bytes git reads.
//!
//! Not on macOS for the files backend: a loose reference is a file named
//! like the reference, and the file systems of macOS refuse names that are
//! not UTF-8 (for git as well).
#![cfg(unix)]

use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;

use bstr::ByteSlice;
use rgit::{
    BranchFilter, DescribeOptions, Expected, Head, LogOptions, MapEnv, MergeOptions, MergeOutcome,
    OpenOptions, Repository, StatusOptions, SwitchOptions, TagOptions,
};
use rgit_difftest::Fixture;

fn open(fx: &Fixture) -> Repository {
    let date = format!("{} +0000", fx.time());
    OpenOptions::new()
        .environment(MapEnv::new([
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_ATTR_NOSYSTEM", "1"),
            ("GIT_COMMITTER_NAME", "Cy Committer"),
            ("GIT_COMMITTER_EMAIL", "cy@example.com"),
            ("GIT_COMMITTER_DATE", date.as_str()),
            ("GIT_AUTHOR_NAME", "Al Author"),
            ("GIT_AUTHOR_EMAIL", "al@example.com"),
            ("GIT_AUTHOR_DATE", date.as_str()),
        ]))
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

fn os(raw: &[u8]) -> &OsStr {
    OsStr::from_bytes(raw)
}

/// The output of `git <args>` (arguments as raw bytes).
fn git(fx: &Fixture, args: &[&[u8]]) -> Vec<u8> {
    fx.git_stdout(args.iter().map(|a| os(a)))
}

/// The lines of `git <args>`.
fn git_lines(fx: &Fixture, args: &[&[u8]]) -> Vec<Vec<u8>> {
    git(fx, args)
        .split(|&b| b == b'\n')
        .filter(|l| !l.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

fn rev(fx: &Fixture, spec: &[u8]) -> String {
    String::from_utf8(git(fx, &[b"rev-parse", b"--verify", spec]))
        .unwrap()
        .trim_end()
        .to_owned()
}

/// Two commits on `main`, branches `caf\xe9` (Latin-1), `ab\x80` (a lone
/// continuation byte), `zz\xc3\xa9` (UTF-8) and `side\xe9` with its own
/// commit, a lightweight tag `t\xe9` and an annotated tag `ann\xe9`.
fn fixture(format: &str, packed: bool) -> Option<Fixture> {
    if cfg!(target_os = "macos") && format == "files" {
        return None;
    }
    let mut fx = Fixture::new()
        .git([
            "init",
            "-q",
            "-b",
            "main",
            &format!("--ref-format={format}"),
        ])
        .write("a.txt", "one\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .tick()
        .write("a.txt", "one\ntwo\n")
        .git(["commit", "-q", "-am", "second"])
        .git([os(b"update-ref"), os(b"refs/heads/caf\xe9"), os(b"HEAD")])
        .git([os(b"branch"), os(b"ab\x80"), os(b"HEAD~1")])
        .git([os(b"branch"), os(b"zz\xc3\xa9")])
        .git([os(b"tag"), os(b"t\xe9"), os(b"HEAD~1")])
        .git([
            os(b"tag"),
            os(b"-a"),
            os(b"-m"),
            os(b"release"),
            os(b"ann\xe9"),
        ])
        .git([os(b"switch"), os(b"-q"), os(b"-c"), os(b"side\xe9")])
        .tick()
        .write("s.txt", "side\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "side work"])
        .git(["switch", "-q", "main"]);
    if packed {
        fx = fx.git(["pack-refs", "--all"]);
    }
    (!fx.is_skipped()).then_some(fx)
}

/// Every repository layout the backends have: loose files, `packed-refs`
/// and reftable.
fn fixtures() -> Vec<Fixture> {
    [("files", false), ("files", true), ("reftable", false)]
        .into_iter()
        .filter_map(|(format, packed)| fixture(format, packed))
        .collect()
}

#[test]
fn references_list_and_find_raw_names_like_for_each_ref() {
    for fx in fixtures() {
        let repo = open(&fx);
        let listed: Vec<Vec<u8>> = repo
            .references("refs/")
            .unwrap()
            .map(|r| [r.id.unwrap().to_string().as_bytes(), b" ", &r.name].concat())
            .collect();
        let expected = git_lines(
            &fx,
            &[b"for-each-ref", b"--format=%(objectname) %(refname)"],
        );
        assert_eq!(listed, expected);

        // A prefix that is not UTF-8.
        let below: Vec<Vec<u8>> = repo
            .references(b"refs/heads/caf\xe9")
            .unwrap()
            .map(|r| r.name.to_vec())
            .collect();
        assert_eq!(below, vec![b"refs/heads/caf\xe9".to_vec()]);

        let cafe = repo.find_reference(b"refs/heads/caf\xe9").unwrap().unwrap();
        assert_eq!(cafe.name, b"refs/heads/caf\xe9".as_slice());
        assert_eq!(cafe.shorthand(), b"caf\xe9".as_slice());
        assert!(cafe.shorthand().to_str().is_err());
        assert_eq!(
            cafe.id.unwrap().to_string(),
            rev(&fx, b"refs/heads/caf\xe9")
        );
        assert_eq!(repo.find_reference(b"refs/heads/caf\xe8").unwrap(), None);
        // What `check-ref-format` rejects is still an error.
        let err = repo.find_reference(b"refs/heads/a..\xe9").unwrap_err();
        assert!(matches!(err, rgit::Error::InvalidRefName { .. }), "{err:?}");

        let branches: Vec<Vec<u8>> = repo
            .branches(BranchFilter::Local)
            .unwrap()
            .map(|b| b.name.to_vec())
            .collect();
        assert_eq!(
            branches,
            git_lines(
                &fx,
                &[b"for-each-ref", b"--format=%(refname)", b"refs/heads/"]
            )
        );
        let tags: Vec<Vec<u8>> = repo
            .tags()
            .unwrap()
            .map(|t| [t.name.as_slice(), b" ", t.target.to_string().as_bytes()].concat())
            .collect();
        assert_eq!(
            tags,
            git_lines(
                &fx,
                &[
                    b"for-each-ref",
                    b"--format=%(refname) %(*objectname)%(if:equals=)%(*objectname)%(then)%(objectname)%(end)",
                    b"refs/tags/",
                ],
            )
        );
    }
}

#[test]
fn head_rev_parse_and_log_take_raw_names() {
    for fx in fixtures() {
        let fx = fx.git([os(b"switch"), os(b"-q"), os(b"caf\xe9")]);
        let repo = open(&fx);
        match repo.head().unwrap() {
            Head::Branch { name, id } => {
                assert_eq!(name, b"refs/heads/caf\xe9".as_slice());
                assert_eq!(id.unwrap().to_string(), rev(&fx, b"HEAD"));
            }
            other => panic!("expected a branch, got {other:?}"),
        }
        assert_eq!(
            repo.head().unwrap().shorthand().unwrap(),
            b"caf\xe9".as_slice()
        );

        for spec in [
            &b"caf\xe9"[..],
            b"refs/heads/caf\xe9",
            b"heads/caf\xe9",
            b"ab\x80",
            b"zz\xc3\xa9",
            b"t\xe9",
            b"ann\xe9",
            b"ann\xe9^{commit}",
            b"side\xe9~1",
            b"side\xe9^{/side}",
            b"caf\xe9@{0}",
        ] {
            let id = repo
                .rev_parse(spec)
                .unwrap_or_else(|e| panic!("rev-parse {spec:?}: {e}"));
            assert_eq!(id.to_string(), rev(&fx, spec), "rev-parse {spec:?}");
        }
        // The error gives the expression back as it came.
        match repo.rev_parse(b"caf\xe8").unwrap_err() {
            rgit::Error::RevisionNotFound { spec } => assert_eq!(spec, b"caf\xe8".as_slice()),
            other => panic!("expected RevisionNotFound, got {other:?}"),
        }

        for range in [&b"side\xe9"[..], b"t\xe9..side\xe9", b"^ab\x80"] {
            let ids: Vec<Vec<u8>> = repo
                .log(LogOptions::new().rev(range).rev("main"))
                .unwrap()
                .map(|c| c.unwrap().id.to_string().into_bytes())
                .collect();
            assert_eq!(
                ids,
                git_lines(&fx, &[b"rev-list", range, b"main"]),
                "log {range:?}"
            );
        }
    }
}

#[test]
fn branches_and_tags_with_raw_names_are_written_as_git_reads_them() {
    for fx in fixtures() {
        let repo = open(&fx);
        let id = repo.create_branch(b"n\xe9w", b"t\xe9", false).unwrap();
        assert_eq!(id.to_string(), rev(&fx, b"refs/heads/n\xe9w"));
        assert_eq!(
            git(
                &fx,
                &[b"reflog", b"show", b"--format=%gs", b"refs/heads/n\xe9w"]
            ),
            b"branch: Created from t\xe9\n"
        );
        repo.rename_branch(b"n\xe9w", b"renamed\xe9", false)
            .unwrap();
        assert_eq!(id.to_string(), rev(&fx, b"refs/heads/renamed\xe9"));
        assert_eq!(repo.find_reference(b"refs/heads/n\xe9w").unwrap(), None);
        repo.delete_branch(b"renamed\xe9", true).unwrap();
        assert!(git_lines(&fx, &[b"for-each-ref", b"refs/heads/renamed\xe9"]).is_empty());

        let tag = repo
            .create_tag(b"v\xe9", b"main", TagOptions::new().message("raw\n"))
            .unwrap();
        assert_eq!(tag.to_string(), rev(&fx, b"refs/tags/v\xe9"));
        let object = git(&fx, &[b"cat-file", b"tag", b"v\xe9"]);
        assert!(
            object.windows(8).any(|w| w == b"\ntag v\xe9\n"),
            "{}",
            String::from_utf8_lossy(&object)
        );
        repo.delete_tag(b"v\xe9").unwrap();
        assert!(git_lines(&fx, &[b"for-each-ref", b"refs/tags/v\xe9"]).is_empty());

        let main = repo.rev_parse("main").unwrap();
        repo.transaction()
            .create(b"refs/x/\xff", main)
            .symbolic(b"refs/x/sym\xe9", b"refs/x/\xff")
            .message("raw names")
            .commit()
            .unwrap();
        assert_eq!(
            git(&fx, &[b"symbolic-ref", b"refs/x/sym\xe9"]),
            b"refs/x/\xff\n"
        );
        assert_eq!(main.to_string(), rev(&fx, b"refs/x/sym\xe9"));
        repo.transaction()
            .delete(b"refs/x/\xff", Expected::Value(main))
            .commit()
            .unwrap();
        assert!(git_lines(&fx, &[b"for-each-ref", b"refs/x/\xff"]).is_empty());
    }
}

#[test]
fn switch_upstream_and_status_use_raw_names() {
    for fx in fixtures() {
        let repo = open(&fx);
        repo.switch(SwitchOptions::branch(b"caf\xe9")).unwrap();
        assert_eq!(
            git(&fx, &[b"symbolic-ref", b"HEAD"]),
            b"refs/heads/caf\xe9\n"
        );
        assert_eq!(
            git(&fx, &[b"reflog", b"show", b"--format=%gs", b"-1", b"HEAD"]),
            b"checkout: moving from main to caf\xe9\n"
        );

        repo.set_upstream_bytes(b"caf\xe9", Some(&b"side\xe9"[..]))
            .unwrap();
        assert_eq!(
            git(&fx, &[b"config", b"branch.caf\xe9.merge"]),
            b"refs/heads/side\xe9\n"
        );
        // The handle keeps the configuration it was opened with.
        let repo = open(&fx);
        let status = repo.status(StatusOptions::new()).unwrap();
        let up = status.upstream().expect("an upstream");
        assert_eq!(up.name, b"refs/heads/side\xe9".as_slice());
        assert_eq!(up.shorthand, b"side\xe9".as_slice());
        let upstream = repo
            .branches(BranchFilter::Local)
            .unwrap()
            .find(|b| b.is_head)
            .and_then(|b| b.upstream);
        assert_eq!(upstream.unwrap(), b"refs/heads/side\xe9".as_slice());
        assert_eq!(
            repo.rev_parse(b"@{upstream}").unwrap().to_string(),
            rev(&fx, b"side\xe9")
        );

        repo.switch(SwitchOptions::create(b"fresh\xe9", None))
            .unwrap();
        assert_eq!(
            git(&fx, &[b"symbolic-ref", b"HEAD"]),
            b"refs/heads/fresh\xe9\n"
        );
    }
}

#[test]
fn describe_and_merge_name_raw_references() {
    for fx in fixtures() {
        let repo = open(&fx);
        let cases: [(DescribeOptions, &[&[u8]]); 3] = [
            (DescribeOptions::new(), &[b"describe"]),
            (
                DescribeOptions::new().tags(true).rev(b"HEAD~1"),
                &[b"describe", b"--tags", b"HEAD~1"],
            ),
            (
                DescribeOptions::new().rev(b"side\xe9"),
                &[b"describe", b"side\xe9"],
            ),
        ];
        for (options, args) in cases {
            let found = repo.describe(options).unwrap();
            let expected = git(&fx, args);
            assert_eq!(
                found.as_bstr(),
                expected.strip_suffix(b"\n").unwrap(),
                "{args:?}"
            );
        }
        let found = repo.describe(DescribeOptions::new()).unwrap();
        assert_eq!(found.name.unwrap(), b"ann\xe9".as_slice());

        let outcome = repo
            .merge(
                b"side\xe9",
                &MergeOptions::new().fast_forward(rgit::FastForward::Never),
            )
            .unwrap();
        assert!(
            matches!(outcome, MergeOutcome::Merged { .. }),
            "{outcome:?}"
        );
        assert_eq!(
            git(&fx, &[b"log", b"-1", b"--format=%B"]),
            // As git does, the message is made UTF-8 (the Latin-1 byte
            // read as such) when the commit is written.
            b"Merge branch 'side\xc3\xa9'\n\n"
        );
        assert_eq!(
            git(&fx, &[b"reflog", b"show", b"--format=%gs", b"-1", b"main"]),
            b"merge side\xe9: Merge made by the 'ort' strategy.\n"
        );
    }
}

#[test]
fn init_takes_a_raw_initial_branch() {
    let tmp = tempfile::tempdir().unwrap();
    let formats = if cfg!(target_os = "macos") {
        vec![rgit::RefFormat::Reftable]
    } else {
        vec![rgit::RefFormat::Files, rgit::RefFormat::Reftable]
    };
    for (n, format) in formats.into_iter().enumerate() {
        let dir = tmp.path().join(n.to_string());
        let repo = Repository::init(
            &dir,
            rgit::InitOptions::new()
                .initial_branch(b"m\xe9")
                .ref_format(format),
        )
        .unwrap();
        assert_eq!(
            repo.head().unwrap().branch().unwrap(),
            b"refs/heads/m\xe9".as_slice()
        );
        if format == rgit::RefFormat::Files {
            assert_eq!(
                std::fs::read(dir.join(".git/HEAD")).unwrap(),
                b"ref: refs/heads/m\xe9\n"
            );
        }
    }
}

#[test]
fn clone_checks_out_a_raw_branch_like_git() {
    let Some(fx) = fixture("files", false) else {
        return;
    };
    let src = fx.work_dir().display().to_string();
    let root = tempfile::tempdir().unwrap();
    let twin = root.path().join("twin");
    let fx = fx.git([
        os(b"clone"),
        os(b"-q"),
        os(b"-b"),
        os(b"caf\xe9"),
        os(src.as_bytes()),
        twin.as_os_str(),
    ]);
    let ours = root.path().join("ours");
    let repo = Repository::clone(
        &src,
        &ours,
        rgit::CloneOptions::new()
            .branch(b"caf\xe9")
            .open_options(OpenOptions::isolated()),
    )
    .unwrap();
    assert_eq!(
        repo.head().unwrap().branch().unwrap(),
        b"refs/heads/caf\xe9".as_slice()
    );
    let show = |dir: &std::path::Path, args: &[&[u8]]| {
        let mut all: Vec<&[u8]> = vec![b"-C", dir.as_os_str().as_bytes()];
        all.extend_from_slice(args);
        git(&fx, &all)
    };
    for args in [
        &[b"symbolic-ref".as_slice(), b"HEAD"][..],
        &[b"config", b"--get-regexp", b"^branch\\."],
        &[b"for-each-ref"],
    ] {
        assert_eq!(show(&ours, args), show(&twin, args), "{args:?}");
    }
    let err = Repository::clone(
        &src,
        root.path().join("missing"),
        rgit::CloneOptions::new()
            .branch(b"nope\xe9")
            .open_options(OpenOptions::isolated()),
    )
    .unwrap_err();
    assert!(
        matches!(&err, rgit::Error::ReferenceNotFound { name, .. } if name == b"nope\xe9".as_slice()),
        "{err:?}"
    );
}
