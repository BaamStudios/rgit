// SPDX-License-Identifier: MIT
//! History beyond the plain log (#728) against the reference `git`: path
//! limiting and text filters of `log`, merge bases, `describe`, `blame`.

use rgit::{
    BlameOptions, DescribeOptions, Error, LogOptions, ObjectId, OpenOptions, PatternSyntax,
    Repository,
};
use rgit_difftest::Fixture;

fn open(fx: &Fixture) -> Repository {
    OpenOptions::isolated()
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

fn text(bytes: Vec<u8>) -> String {
    String::from_utf8(bytes).expect("git output is UTF-8 in these tests")
}

fn id(repo: &Repository, rev: &str) -> ObjectId {
    repo.rev_parse(rev).expect("revision")
}

/// `main` with a merged side branch, a criss-cross free history, tags, a
/// rename and a file changed on both sides.
fn history() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "one\ntwo\nthree\nfour\n")
        .write("dir/b.txt", "bee\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first commit"])
        .tick()
        .write("a.txt", "one\n2\nthree\nfour\n")
        .git(["commit", "-q", "-am", "second commit"])
        .git(["tag", "-a", "-m", "release one", "v1"])
        .tick()
        .git(["switch", "-q", "-c", "side"])
        .write("dir/b.txt", "bee\nside\n")
        .git(["commit", "-q", "-am", "side work on b"])
        .tick()
        .write("side.txt", "side\n")
        .git(["add", "side.txt"])
        .git(["commit", "-q", "-m", "side file"])
        .tick()
        .git(["switch", "-q", "main"])
        .write("a.txt", "one\n2\nthree\nfour\nfive\n")
        .git(["commit", "-q", "-am", "third commit"])
        .git(["tag", "light"])
        .tick()
        .git(["merge", "-q", "--no-edit", "side"])
        .tick()
        .git(["mv", "a.txt", "c.txt"])
        .git(["commit", "-q", "-m", "rename a to c"])
        .tick()
        .write("c.txt", "zero\none\n2\nthree\nfour\nfive\n")
        .git(["commit", "-q", "-am", "prepend zero"])
}

fn ids(lines: &str) -> Vec<String> {
    lines.lines().map(str::to_owned).collect()
}

fn log_ids(repo: &Repository, options: LogOptions) -> Vec<String> {
    repo.log(options)
        .expect("log")
        .map(|c| c.expect("commit").id.to_hex())
        .collect()
}

#[test]
fn log_path_limiting_matches_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    path_limiting_matches_git(&fx);
}

/// With the changed-path Bloom filters of a commit-graph (#728).
#[test]
fn log_path_limiting_with_bloom_filters_matches_git() {
    let fx = history().git(["commit-graph", "write", "--reachable", "--changed-paths"]);
    if fx.is_skipped() {
        return;
    }
    path_limiting_matches_git(&fx);
}

fn path_limiting_matches_git(fx: &Fixture) {
    let repo = open(fx);
    for (paths, full) in [
        (&["a.txt"][..], false),
        (&["dir"][..], false),
        (&["dir/b.txt", "side.txt"][..], false),
        (&["dir"][..], true),
        (&["c.txt"][..], false),
        (&["*.txt"][..], false),
        (&["nothing"][..], false),
    ] {
        let mut args = vec!["log", "--format=%H"];
        if full {
            args.push("--full-history");
        }
        args.push("--");
        args.extend(paths);
        let expected = ids(&text(fx.git_stdout(&args)));
        let mut options = LogOptions::new().full_history(full);
        for p in paths {
            options = options.path(p);
        }
        assert_eq!(log_ids(&repo, options), expected, "log {args:?}");
    }
}

#[test]
fn log_text_filters_match_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let cases: Vec<(Vec<&str>, LogOptions)> = vec![
        (vec!["--grep=commit"], LogOptions::new().grep("commit")),
        (
            vec!["--grep=^s", "--invert-grep"],
            LogOptions::new().grep("^s").invert_grep(true),
        ),
        (
            vec!["--grep=SIDE", "-i"],
            LogOptions::new().grep("SIDE").ignore_case(true),
        ),
        (
            vec!["-E", "--grep=(first|third) commit"],
            LogOptions::new()
                .grep("(first|third) commit")
                .pattern_syntax(PatternSyntax::Extended),
        ),
        (
            vec!["--grep=side", "--grep=file", "--all-match"],
            LogOptions::new().grep("side").grep("file").all_match(true),
        ),
        (vec!["--author=nobody"], LogOptions::new().author("nobody")),
        (vec!["--committer=@"], LogOptions::new().committer("@")),
        (
            vec!["--grep=commit", "--", "dir"],
            LogOptions::new().grep("commit").path("dir"),
        ),
    ];
    for (args, options) in cases {
        let mut all = vec!["log", "--format=%H"];
        all.extend(&args);
        let expected = ids(&text(fx.git_stdout(&all)));
        assert_eq!(log_ids(&repo, options), expected, "log {args:?}");
    }
}

#[test]
fn log_rejects_a_bad_pattern() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let err = repo
        .log(
            LogOptions::new()
                .grep("a(")
                .pattern_syntax(PatternSyntax::Extended),
        )
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
}

#[test]
fn merge_bases_match_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let main = id(&repo, "main");
    let side = id(&repo, "side");
    let v1 = id(&repo, "v1");
    let light = id(&repo, "light");
    let expected = text(fx.git_stdout(["merge-base", "light", "side"]));
    assert_eq!(
        repo.merge_base(&light, &side).unwrap().unwrap().to_hex(),
        expected.trim()
    );
    // A tag is peeled to its commit.
    let expected = text(fx.git_stdout(["merge-base", "--all", "v1", "side", "light"]));
    let found: Vec<String> = repo
        .merge_bases(&v1, &[side, light])
        .unwrap()
        .iter()
        .map(ObjectId::to_hex)
        .collect();
    assert_eq!(found, ids(&expected));
    assert!(repo.is_ancestor(&v1, &main).unwrap());
    assert!(repo.is_ancestor(&main, &main).unwrap());
    assert!(!repo.is_ancestor(&main, &side).unwrap());
    assert!(!repo.is_ancestor(&light, &side).unwrap());
}

#[test]
fn merge_base_of_unrelated_histories_is_none() {
    let fx = history()
        .git(["switch", "-q", "--orphan", "other"])
        .write("x", "x\n")
        .git(["add", "x"])
        .git(["commit", "-q", "-m", "unrelated"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    assert_eq!(
        repo.merge_base(&id(&repo, "other"), &id(&repo, "main"))
            .unwrap(),
        None
    );
}

#[test]
fn describe_matches_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let cases: Vec<(Vec<&str>, DescribeOptions)> = vec![
        (vec![], DescribeOptions::new()),
        (vec!["--tags"], DescribeOptions::new().tags(true)),
        (
            vec!["--long", "v1"],
            DescribeOptions::new().long(true).rev("v1"),
        ),
        (vec!["v1"], DescribeOptions::new().rev("v1")),
        (vec!["--abbrev=0"], DescribeOptions::new().abbrev(0)),
        (vec!["--abbrev=12"], DescribeOptions::new().abbrev(12)),
        (vec!["--all"], DescribeOptions::new().all(true)),
        (
            vec!["--all", "side"],
            DescribeOptions::new().all(true).rev("side"),
        ),
        (
            vec!["--tags", "--match=l*"],
            DescribeOptions::new().tags(true).matching("l*"),
        ),
        (
            vec!["--first-parent"],
            DescribeOptions::new().first_parent(true),
        ),
        (
            vec!["--tags", "--exact-match", "light"],
            DescribeOptions::new().tags(true).candidates(0).rev("light"),
        ),
    ];
    for (args, options) in cases {
        let mut all = vec!["describe"];
        all.extend(&args);
        let expected = text(fx.git_stdout(&all));
        let found = repo.describe(options).expect("describe");
        assert_eq!(found.to_string(), expected.trim_end(), "describe {args:?}");
    }
}

#[test]
fn describe_fails_like_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    for (args, options) in [
        (
            vec!["describe", "--exact-match"],
            DescribeOptions::new().candidates(0),
        ),
        (
            vec!["describe", "--match=none*"],
            DescribeOptions::new().matching("none*"),
        ),
        (
            vec!["describe", "--exclude=v*", "--exclude=l*", "--tags"],
            DescribeOptions::new()
                .exclude("v*")
                .exclude("l*")
                .tags(true),
        ),
    ] {
        let out = fx.git_output(&args);
        assert_eq!(out.status.code(), Some(128), "{args:?}");
        let stderr = text(out.stderr);
        let err = repo.describe(options).unwrap_err();
        assert!(matches!(err, Error::NoName { .. }), "{err:?}");
        assert_eq!(format!("fatal: {err}\n"), stderr, "{args:?}");
    }
    let found = repo
        .describe(DescribeOptions::new().matching("none*").always(true))
        .unwrap();
    let expected = text(fx.git_stdout(["describe", "--match=none*", "--always"]));
    assert_eq!(found.to_string(), expected.trim_end());
    assert_eq!(found.name, None);
}

#[test]
fn describe_contains_blobs_and_marks_match_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let blob = text(fx.git_stdout(["rev-parse", "v1:a.txt"]));
    let blob = blob.trim_end();
    let cases: Vec<(Vec<&str>, DescribeOptions)> = vec![
        (
            vec!["--contains", "HEAD~3"],
            DescribeOptions::new().contains(true).rev("HEAD~3"),
        ),
        (
            vec!["--contains", "--all", "side~1"],
            DescribeOptions::new()
                .contains(true)
                .all(true)
                .rev("side~1"),
        ),
        (
            vec!["--contains", "--match=l*", "HEAD~3"],
            DescribeOptions::new()
                .contains(true)
                .matching("l*")
                .rev("HEAD~3"),
        ),
        (vec![blob], DescribeOptions::new().rev(blob)),
        (vec!["--dirty"], DescribeOptions::new().dirty("-dirty")),
        (vec!["--broken"], DescribeOptions::new().broken("-broken")),
    ];
    let check = |cases: &[(Vec<&str>, DescribeOptions)], what: &str| {
        for (args, options) in cases {
            let mut all = vec!["describe"];
            all.extend(args);
            let expected = text(fx.git_stdout(&all));
            let found = repo.describe(options.clone()).expect("describe");
            assert_eq!(found.to_string(), expected.trim_end(), "{what} {args:?}");
        }
    };
    check(&cases, "clean");
    let found = repo.describe(DescribeOptions::new().rev(blob)).unwrap();
    assert_eq!(found.path.as_ref().unwrap(), "a.txt");

    // A touched file is not a change; a changed one is.
    let file = fx.work_dir().join("c.txt");
    let data = std::fs::read(&file).unwrap();
    std::fs::write(&file, &data).unwrap();
    let marks = vec![
        (vec!["--dirty"], DescribeOptions::new().dirty("-dirty")),
        (
            vec!["--dirty=.mod", "--tags"],
            DescribeOptions::new().dirty(".mod").tags(true),
        ),
    ];
    check(&marks, "touched");
    std::fs::write(&file, b"changed\n").unwrap();
    check(&marks, "changed");
    let found = repo
        .describe(DescribeOptions::new().dirty("-dirty"))
        .unwrap();
    assert_eq!(found.mark.as_ref().unwrap(), "-dirty");

    let err = repo
        .describe(DescribeOptions::new().dirty("-d").rev("HEAD"))
        .unwrap_err();
    let out = fx.git_output(["describe", "--dirty", "HEAD"]);
    assert_eq!(text(out.stderr), format!("fatal: {err}\n"));
}

/// Per line of the blamed file: commit, original line, original path, and
/// whether it is a boundary commit, from `git blame --line-porcelain`.
fn git_blame(fx: &Fixture, args: &[&str]) -> Vec<(String, usize, String, bool)> {
    let mut all = vec!["blame", "--line-porcelain"];
    all.extend(args);
    let out = text(fx.git_stdout(&all));
    let mut lines = Vec::new();
    let mut current: Option<(String, usize, String, bool)> = None;
    for line in out.lines() {
        if line.starts_with('\t') {
            lines.push(current.take().expect("header before line"));
        } else if let Some(entry) = &mut current {
            if let Some(name) = line.strip_prefix("filename ") {
                entry.2 = name.to_owned();
            } else if line == "boundary" {
                entry.3 = true;
            }
        } else {
            let mut words = line.split(' ');
            let hex = words.next().unwrap().to_owned();
            let orig: usize = words.next().unwrap().parse().unwrap();
            current = Some((hex, orig, String::new(), false));
        }
    }
    lines
}

fn rgit_blame(
    repo: &Repository,
    path: &str,
    options: BlameOptions,
) -> Vec<(String, usize, String, bool)> {
    let blame = repo.blame(path, options).expect("blame");
    blame
        .lines()
        .map(|l| {
            (
                l.hunk.commit.to_hex(),
                l.orig_line,
                l.hunk.orig_path.to_string(),
                l.hunk.boundary,
            )
        })
        .collect()
}

#[test]
fn blame_matches_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    assert_eq!(
        rgit_blame(&repo, "c.txt", BlameOptions::new()),
        git_blame(&fx, &["c.txt"])
    );
    assert_eq!(
        rgit_blame(&repo, "dir/b.txt", BlameOptions::new()),
        git_blame(&fx, &["dir/b.txt"])
    );
    assert_eq!(
        rgit_blame(&repo, "a.txt", BlameOptions::new().rev("v1")),
        git_blame(&fx, &["v1", "--", "a.txt"])
    );
    assert_eq!(
        rgit_blame(&repo, "c.txt", BlameOptions::new().lines(2, 4)),
        git_blame(&fx, &["-L", "2,4", "c.txt"])
    );
    assert_eq!(
        rgit_blame(&repo, "c.txt", BlameOptions::new().show_root(true)),
        git_blame(&fx, &["--root", "c.txt"])
    );
    assert_eq!(
        rgit_blame(&repo, "dir/b.txt", BlameOptions::new().first_parent(true)),
        git_blame(&fx, &["--first-parent", "dir/b.txt"])
    );
    let blame = repo.blame("c.txt", BlameOptions::new()).unwrap();
    assert_eq!(blame.content(), "zero\none\n2\nthree\nfour\nfive\n");
    assert_eq!(blame.hunks().iter().map(|h| h.lines).sum::<usize>(), 6);
}

#[test]
fn blame_errors() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let err = repo.blame("missing.txt", BlameOptions::new()).unwrap_err();
    assert!(matches!(err, Error::PathNotFound { .. }), "{err:?}");
    assert_eq!(err.to_string(), "no such path missing.txt in HEAD");
    let err = repo
        .blame("c.txt", BlameOptions::new().lines(9, 12))
        .unwrap_err();
    assert!(matches!(err, Error::InvalidArgument { .. }), "{err:?}");
    let out = fx.git_output(["blame", "-L", "9,12", "c.txt"]);
    assert_eq!(text(out.stderr), format!("fatal: {err}\n"));
}

#[test]
fn blame_work_tree_reverse_since_and_ignore_files_match_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    // The work tree version: a changed line and a new one.
    std::fs::write(
        fx.work_dir().join("c.txt"),
        "zero\none\nTWO\nthree\nfour\nfive\nsix\n",
    )
    .unwrap();
    assert_eq!(
        rgit_blame(&repo, "c.txt", BlameOptions::new().work_tree(true)),
        git_blame(&fx, &["c.txt"])
    );
    let blame = repo
        .blame("c.txt", BlameOptions::new().work_tree(true))
        .unwrap();
    assert!(blame.hunks().iter().any(rgit::BlameHunk::is_uncommitted));
    assert_eq!(
        rgit_blame(
            &repo,
            "c.txt",
            BlameOptions::new().contents("zero\nnew\n2\n").rev("HEAD~1")
        ),
        {
            let input = fx.work_dir().join("../contents.txt");
            std::fs::write(&input, "zero\nnew\n2\n").unwrap();
            let input = input.to_str().unwrap().to_owned();
            git_blame(&fx, &["--contents", &input, "HEAD~1", "--", "c.txt"])
        }
    );
    let err = repo
        .blame("missing.txt", BlameOptions::new().work_tree(true))
        .unwrap_err();
    let out = fx.git_output(["blame", "missing.txt"]);
    assert_eq!(text(out.stderr), format!("fatal: {err}\n"));

    // `--reverse`, `--since`, `^rev`.
    assert_eq!(
        rgit_blame(
            &repo,
            "a.txt",
            BlameOptions::new().reverse("v1").rev("light")
        ),
        git_blame(&fx, &["--reverse", "v1..light", "--", "a.txt"])
    );
    let since = fx.time() - 2;
    assert_eq!(
        rgit_blame(&repo, "c.txt", BlameOptions::new().since(since)),
        git_blame(&fx, &[&format!("--since={since}"), "HEAD", "--", "c.txt"])
    );
    assert_eq!(
        rgit_blame(&repo, "c.txt", BlameOptions::new().exclude("v1")),
        git_blame(&fx, &["v1..HEAD", "--", "c.txt"])
    );

    // `blame.ignoreRevsFile` from the configuration, and a file given.
    let last = text(fx.git_stdout(["rev-parse", "HEAD"]));
    std::fs::write(
        fx.work_dir().join(".ignore-revs"),
        format!("# skip\n{last}"),
    )
    .unwrap();
    fx.git_stdout(["config", "blame.ignoreRevsFile", ".ignore-revs"]);
    let repo = open(&fx);
    assert_eq!(
        rgit_blame(&repo, "c.txt", BlameOptions::new()),
        git_blame(&fx, &["HEAD", "--", "c.txt"])
    );
    assert_eq!(
        rgit_blame(&repo, "c.txt", BlameOptions::new().ignore_revs_file("")),
        git_blame(&fx, &["--ignore-revs-file=", "HEAD", "--", "c.txt"])
    );
    std::fs::write(fx.work_dir().join(".ignore-revs"), "nonsense\n").unwrap();
    let err = repo.blame("c.txt", BlameOptions::new()).unwrap_err();
    let out = fx.git_output(["blame", "HEAD", "--", "c.txt"]);
    assert_eq!(text(out.stderr), format!("fatal: {err}\n"));
}

#[test]
fn blame_textconv_matches_git() {
    let fx = history()
        .write(".gitattributes", "*.txt diff=upper\n")
        .git(["config", "diff.upper.textconv", "tr a-z A-Z <"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    assert_eq!(
        rgit_blame(&repo, "c.txt", BlameOptions::new()),
        git_blame(&fx, &["HEAD", "--", "c.txt"])
    );
    let blame = repo.blame("c.txt", BlameOptions::new()).unwrap();
    assert!(blame.content().starts_with(b"ZERO\n"));
    let plain = repo
        .blame("c.txt", BlameOptions::new().textconv(false))
        .unwrap();
    assert!(plain.content().starts_with(b"zero\n"));
}
