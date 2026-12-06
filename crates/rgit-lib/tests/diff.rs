// SPDX-License-Identifier: MIT
//! `Repository::diff` against the reference `git`: repositories are built
//! with git, then `Diff::write_patch` is compared byte for byte with what
//! `git diff` prints for the same comparison and options, and the entries
//! and statistics with `--name-status`, `--numstat` and `--shortstat`.

use rgit::{DiffAlgorithm, DiffOptions, DiffStatus, LineOrigin, ObjectId, OpenOptions, Repository};
use rgit_difftest::Fixture;

fn open(fx: &Fixture) -> Repository {
    OpenOptions::isolated()
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

/// Bytes that are not UTF-8 (binary files with `--text`) are compared
/// as replacement characters on both sides.
fn text(bytes: Vec<u8>) -> String {
    String::from_utf8_lossy(&bytes).into_owned()
}

fn id(repo: &Repository, spec: &str) -> ObjectId {
    repo.rev_parse(spec).expect("revision")
}

fn patch(repo: &Repository, options: DiffOptions) -> String {
    let diff = repo.diff(options).expect("diff");
    let mut out = Vec::new();
    diff.write_patch(&mut out).expect("write the patch");
    text(out)
}

/// `git <args>` and the library's patch for `options` are the same.
fn same(fx: &Fixture, repo: &Repository, options: DiffOptions, args: &[&str]) {
    let ours = patch(repo, options);
    let git = text(fx.git_stdout(args));
    rgit_difftest::assert_same_text(&args.join(" "), &git, &ours);
}

fn lines(n: usize, tag: &str) -> String {
    (1..=n).map(|i| format!("{tag} line {i}\n")).collect()
}

/// Two commits with modifications, an addition, a deletion, a rename with
/// changes, a mode change, a symbolic link and a binary file.
fn two_commits() -> Fixture {
    Fixture::new()
        .git(["init", "-q"])
        .write("a.txt", lines(20, "a"))
        .write("dir/b.txt", "bee\n")
        .write("gone.txt", "going away\n")
        .write("move-me.txt", lines(30, "moved"))
        .write("script.sh", "echo hi\n")
        .write("bin.dat", b"\x00\x01\x02binary\x00".as_slice())
        .write("no-eol.txt", "first\nlast")
        .symlink("a.txt", "link")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        .write(
            "a.txt",
            lines(20, "a").replace("a line 5\n", "a line five\n") + "a line 21\n",
        )
        .write("dir/b.txt", "bee\nbuzz\n")
        .remove("gone.txt")
        .remove("move-me.txt")
        .write(
            "moved/here.txt",
            lines(30, "moved").replace("moved line 30", "the end"),
        )
        .write("new file.txt", "fresh\n")
        .write("bin.dat", b"\x00\x01\x03binary\x00\xff".as_slice())
        .write("no-eol.txt", "first\nlast changed")
        .remove("link")
        .symlink("dir/b.txt", "link")
        .git(["update-index", "--add", "--chmod=+x", "script.sh"])
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "two"])
}

#[test]
fn tree_to_tree_matches_git_diff() {
    let fx = two_commits();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let (one, two) = (id(&repo, "HEAD~1"), id(&repo, "HEAD"));
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(one), Some(two)),
        &["diff", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(one), Some(two)).renames(false),
        &["diff", "--no-renames", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(one), Some(two)).rename_threshold(99),
        &["diff", "-M99%", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(two), Some(one)).context_lines(1),
        &["diff", "-U1", "HEAD", "HEAD~1"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(one), Some(two)).binary_patch(true),
        &["diff", "--binary", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(one), Some(two)).text(true),
        &["diff", "--text", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(one), Some(two)).full_index(true),
        &["diff", "--full-index", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(None, Some(two)),
        &["diff", "4b825dc642cb6eb9a060e54bf8d69288fbee4904", "HEAD"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(one), Some(two)).pathspec(["dir", "*.dat"]),
        &["diff", "HEAD~1", "HEAD", "--", "dir", "*.dat"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(one), Some(two)).prefixes("old/", "new/"),
        &[
            "diff",
            "--src-prefix=old/",
            "--dst-prefix=new/",
            "HEAD~1",
            "HEAD",
        ],
    );
}

#[test]
fn entries_and_stats_match_git() {
    let fx = two_commits();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let diff = repo
        .diff(DiffOptions::tree_to_tree(
            Some(id(&repo, "HEAD~1")),
            Some(id(&repo, "HEAD")),
        ))
        .unwrap();

    // --name-status: letters (with the similarity of renames) and paths.
    let mut ours = String::new();
    for e in diff.entries() {
        ours.push(e.status().letter() as char);
        if let Some(s) = e.similarity() {
            ours.push_str(&format!("{s:03}\t{}", e.old_path()));
        }
        ours.push_str(&format!("\t{}\n", e.new_path()));
    }
    let git = text(fx.git_stdout(["diff", "--name-status", "HEAD~1", "HEAD"]));
    rgit_difftest::assert_same_text("--name-status", &git, &ours);

    // --raw: modes and full ids.
    let mut ours = String::new();
    for e in diff.entries() {
        let mode = |m: Option<rgit::EntryMode>| format!("{:06o}", m.map_or(0, |m| m.bits()));
        let oid = |i: Option<ObjectId>| i.map_or_else(|| "0".repeat(40), |i| i.to_string());
        ours.push_str(&format!(
            ":{} {} {} {} {}\n",
            mode(e.old_mode()),
            mode(e.new_mode()),
            oid(e.old_id()),
            oid(e.new_id()),
            e.status().letter() as char
        ));
    }
    let git: String = text(fx.git_stdout(["diff", "--raw", "--no-abbrev", "HEAD~1", "HEAD"]))
        .lines()
        .map(|l| {
            let (meta, _paths) = l.split_once('\t').unwrap();
            // The similarity after R is not part of this comparison.
            format!("{}\n", meta.trim_end_matches(char::is_numeric))
        })
        .collect();
    rgit_difftest::assert_same_text("--raw", &git, &ours);

    // --numstat.
    let mut ours = String::new();
    for e in diff.entries() {
        let Some(s) = diff.file_stats(e).unwrap() else {
            continue;
        };
        let counts = if s.binary {
            "-\t-".to_owned()
        } else {
            format!("{}\t{}", s.insertions, s.deletions)
        };
        ours.push_str(&format!("{counts}\t{}\n", e.new_path()));
    }
    let git = text(fx.git_stdout(["diff", "--numstat", "--no-renames", "HEAD~1", "HEAD"]));
    let ours_no_renames = {
        let diff = repo
            .diff(
                DiffOptions::tree_to_tree(Some(id(&repo, "HEAD~1")), Some(id(&repo, "HEAD")))
                    .renames(false),
            )
            .unwrap();
        let mut s = String::new();
        for e in diff.entries() {
            let Some(st) = diff.file_stats(e).unwrap() else {
                continue;
            };
            let counts = if st.binary {
                "-\t-".to_owned()
            } else {
                format!("{}\t{}", st.insertions, st.deletions)
            };
            s.push_str(&format!("{counts}\t{}\n", e.new_path()));
        }
        s
    };
    rgit_difftest::assert_same_text("--numstat", &git, &ours_no_renames);
    assert!(!ours.is_empty());

    // --shortstat.
    let git = text(fx.git_stdout(["diff", "--shortstat", "HEAD~1", "HEAD"]));
    assert_eq!(format!("{}\n", diff.stats().unwrap()), git);
}

#[test]
fn hunks_are_parsed_from_the_patch() {
    let fx = two_commits();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let diff = repo
        .diff(
            DiffOptions::tree_to_tree(Some(id(&repo, "HEAD~1")), Some(id(&repo, "HEAD")))
                .pathspec(["a.txt"]),
        )
        .unwrap();
    let entry = diff.entries().next().expect("a.txt changed");
    assert_eq!(entry.status(), DiffStatus::Modified);
    let patch = diff.patch(entry).unwrap();
    assert!(!patch.is_binary());
    let hunks: Vec<_> = patch.hunks().collect();
    assert_eq!(
        hunks.len(),
        2,
        "{}",
        String::from_utf8_lossy(patch.as_bytes())
    );
    assert_eq!(
        (
            hunks[0].old_start(),
            hunks[0].old_lines(),
            hunks[0].new_start(),
            hunks[0].new_lines()
        ),
        (2, 7, 2, 7)
    );
    let changed: Vec<_> = hunks[0]
        .lines()
        .filter(|l| l.origin != LineOrigin::Context)
        .map(|l| (l.origin, l.content.to_string()))
        .collect();
    assert_eq!(
        changed,
        [
            (LineOrigin::Deletion, "a line 5".to_owned()),
            (LineOrigin::Addition, "a line five".to_owned())
        ]
    );
    assert_eq!(
        hunks[1]
            .lines()
            .filter(|l| l.origin == LineOrigin::Addition)
            .count(),
        1
    );

    // The file without a final line feed.
    let diff = repo
        .diff(
            DiffOptions::tree_to_tree(Some(id(&repo, "HEAD~1")), Some(id(&repo, "HEAD")))
                .pathspec(["no-eol.txt"]),
        )
        .unwrap();
    let patch = diff.patch(diff.entries().next().unwrap()).unwrap();
    let origins: Vec<_> = patch
        .hunks()
        .next()
        .unwrap()
        .lines()
        .map(|l| l.origin)
        .collect();
    assert_eq!(
        origins,
        [
            LineOrigin::Context,
            LineOrigin::Deletion,
            LineOrigin::NoNewlineAtEnd,
            LineOrigin::Addition,
            LineOrigin::NoNewlineAtEnd
        ]
    );

    // Binary files have no hunks.
    let diff = repo
        .diff(
            DiffOptions::tree_to_tree(Some(id(&repo, "HEAD~1")), Some(id(&repo, "HEAD")))
                .pathspec(["bin.dat"]),
        )
        .unwrap();
    let patch = diff.patch(diff.entries().next().unwrap()).unwrap();
    assert!(patch.is_binary());
    assert_eq!(patch.hunks().count(), 0);
}

#[test]
fn work_tree_and_index_match_git_diff() {
    let fx = two_commits()
        .tick()
        .write("dir/b.txt", "bee\nbuzz\nstaged\n")
        .git(["add", "dir/b.txt"])
        .write("dir/b.txt", "bee\nbuzz\nstaged\nand not staged\n")
        .write(
            "a.txt",
            lines(21, "a").replace("a line 9\n", "a  line   9\n"),
        )
        .remove("new file.txt")
        .git(["mv", "moved/here.txt", "renamed.txt"])
        .write("untracked.txt", "not part of any diff\n")
        .write("intent.txt", "intent to add\n")
        .git(["add", "-N", "intent.txt"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let head = id(&repo, "HEAD");
    // The library first: `git diff` refreshes the index.
    let cases: Vec<(DiffOptions, Vec<&str>)> = vec![
        (DiffOptions::index_to_work_tree(), vec!["diff"]),
        (DiffOptions::tree_to_index(head), vec!["diff", "--cached"]),
        (DiffOptions::tree_to_work_tree(head), vec!["diff", "HEAD"]),
        (
            DiffOptions::tree_to_work_tree(id(&repo, "HEAD~1")),
            vec!["diff", "HEAD~1"],
        ),
        (
            DiffOptions::index_to_work_tree().ignore_whitespace_change(true),
            vec!["diff", "-b"],
        ),
        (
            DiffOptions::index_to_work_tree().ignore_all_space(true),
            vec!["diff", "-w"],
        ),
        (
            DiffOptions::index_to_work_tree().pathspec(["dir/"]),
            vec!["diff", "--", "dir/"],
        ),
    ];
    let ours: Vec<String> = cases.iter().map(|(o, _)| patch(&repo, o.clone())).collect();
    for ((_, args), ours) in cases.iter().zip(ours) {
        let git = text(fx.git_stdout(args));
        rgit_difftest::assert_same_text(&args.join(" "), &git, &ours);
    }
    let cached = repo.diff(DiffOptions::tree_to_index(head)).unwrap();
    let renamed = cached
        .entries()
        .find(|e| e.status() == DiffStatus::Renamed)
        .expect("the staged rename");
    assert_eq!(renamed.old_path(), "moved/here.txt");
    assert_eq!(renamed.new_path(), "renamed.txt");
    assert_eq!(renamed.similarity(), Some(100));
}

#[test]
fn files_with_only_new_stat_data_are_left_out() {
    let fx = Fixture::new()
        .git(["init", "-q"])
        .write("f.txt", "same\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        // The same contents, written again later: the stat data differ.
        .write("f.txt", "same\n");
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let diff = repo.diff(DiffOptions::index_to_work_tree()).unwrap();
    assert!(diff.is_empty(), "{diff:?}");
    assert_eq!(diff.stats().unwrap().to_string(), " 0 files changed");
}

#[test]
fn algorithms_match_git() {
    let old = "a\nb\nc\nd\ne\nf\ng\nh\ni\nj\n\
               fn one() {\n  x\n}\n\nfn two() {\n  y\n}\n";
    let new = "a\nc\nb\nd\ne\nf\nh\ng\ni\nj\n\
               fn one() {\n  x\n}\n\nfn three() {\n  z\n}\n\nfn two() {\n  y\n}\n";
    let fx = Fixture::new()
        .git(["init", "-q"])
        .write("f.txt", old)
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        .write("f.txt", new)
        .git(["commit", "-q", "-am", "two"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let (one, two) = (id(&repo, "HEAD~1"), id(&repo, "HEAD"));
    for (algorithm, name) in [
        (DiffAlgorithm::Myers, "myers"),
        (DiffAlgorithm::Minimal, "minimal"),
        (DiffAlgorithm::Patience, "patience"),
        (DiffAlgorithm::Histogram, "histogram"),
    ] {
        same(
            &fx,
            &repo,
            DiffOptions::tree_to_tree(Some(one), Some(two)).algorithm(algorithm),
            &[
                "diff",
                &format!("--diff-algorithm={name}"),
                "HEAD~1",
                "HEAD",
            ],
        );
    }
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(one), Some(two))
            .indent_heuristic(false)
            .interhunk_context(4),
        &[
            "diff",
            "--no-indent-heuristic",
            "--inter-hunk-context=4",
            "HEAD~1",
            "HEAD",
        ],
    );
}

#[test]
fn configuration_sets_the_defaults() {
    let fx = two_commits()
        .git(["config", "diff.renames", "false"])
        .git(["config", "diff.context", "1"])
        .git(["config", "diff.noprefix", "true"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(id(&repo, "HEAD~1")), Some(id(&repo, "HEAD"))),
        &["diff", "HEAD~1", "HEAD"],
    );
}

#[test]
fn mnemonic_prefixes_name_the_sides() {
    let fx = two_commits()
        .git(["config", "diff.mnemonicPrefix", "true"])
        .write("dir/b.txt", "changed\n")
        .git(["add", "dir/b.txt"])
        .write("a.txt", "changed too\n");
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let head = id(&repo, "HEAD");
    let cases = [
        (DiffOptions::index_to_work_tree(), vec!["diff"]),
        (DiffOptions::tree_to_index(head), vec!["diff", "--cached"]),
        (DiffOptions::tree_to_work_tree(head), vec!["diff", "HEAD"]),
    ];
    for (options, args) in cases {
        same(&fx, &repo, options, &args);
    }
}

#[test]
fn bare_repositories_have_no_work_tree_diff() {
    let fx = Fixture::new().git(["init", "-q", "--bare", "."]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let err = repo.diff(DiffOptions::index_to_work_tree()).unwrap_err();
    assert!(matches!(err, rgit::Error::BareRepository), "{err:?}");
}

/// `write` (one of the `Diff::write_*` writers) of `options` and `git
/// <args>` are the same.
fn same_with(
    fx: &Fixture,
    repo: &Repository,
    options: DiffOptions,
    args: &[&str],
    write: impl Fn(&rgit::Diff<'_>, &mut Vec<u8>) -> rgit::Result<()>,
) {
    let diff = repo.diff(options).expect("diff");
    let mut out = Vec::new();
    write(&diff, &mut out).expect("write");
    let git = text(fx.git_stdout(args));
    rgit_difftest::assert_same_text(&args.join(" "), &git, &text(out));
}

#[test]
fn stat_raw_and_name_formats_match_git() {
    let fx = two_commits();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let (one, two) = (id(&repo, "HEAD~1"), id(&repo, "HEAD"));
    let o = || DiffOptions::tree_to_tree(Some(one), Some(two));
    let stat =
        |s: rgit::StatOptions| move |d: &rgit::Diff<'_>, out: &mut Vec<u8>| d.write_stat(out, &s);
    let def = rgit::StatOptions::default();
    same_with(
        &fx,
        &repo,
        o(),
        &["diff", "--stat=80", "HEAD~1", "HEAD"],
        stat(def),
    );
    let narrow = rgit::StatOptions {
        width: 40,
        name_width: Some(10),
        ..def
    };
    same_with(
        &fx,
        &repo,
        o(),
        &["diff", "--stat=40,10", "HEAD~1", "HEAD"],
        stat(narrow),
    );
    let graph = rgit::StatOptions {
        graph_width: Some(5),
        count: Some(3),
        ..def
    };
    same_with(
        &fx,
        &repo,
        o(),
        &[
            "diff",
            "--stat=80",
            "--stat-graph-width=5",
            "--stat-count=3",
            "HEAD~1",
            "HEAD",
        ],
        stat(graph),
    );
    same_with(
        &fx,
        &repo,
        o(),
        &["diff", "--numstat", "HEAD~1", "HEAD"],
        |d, out| d.write_numstat(out),
    );
    same_with(
        &fx,
        &repo,
        o(),
        &["diff", "--summary", "HEAD~1", "HEAD"],
        |d, out| d.write_summary(out),
    );
    same_with(
        &fx,
        &repo,
        o(),
        &["diff", "--name-only", "HEAD~1", "HEAD"],
        |d, out| d.write_name_only(out),
    );
    same_with(
        &fx,
        &repo,
        o(),
        &["diff", "--name-status", "HEAD~1", "HEAD"],
        |d, out| d.write_name_status(out),
    );
    same_with(
        &fx,
        &repo,
        o(),
        &["diff", "--raw", "HEAD~1", "HEAD"],
        |d, out| d.write_raw(out),
    );
    same_with(
        &fx,
        &repo,
        o().abbrev(12),
        &["diff", "--raw", "--abbrev=12", "HEAD~1", "HEAD"],
        |d, out| d.write_raw(out),
    );
    same_with(
        &fx,
        &repo,
        o().nul_terminated(true),
        &["diff", "-z", "--name-status", "HEAD~1", "HEAD"],
        |d, out| d.write_name_status(out),
    );
    same_with(
        &fx,
        &repo,
        o().nul_terminated(true),
        &["diff", "-z", "--numstat", "HEAD~1", "HEAD"],
        |d, out| d.write_numstat(out),
    );
    same_with(
        &fx,
        &repo,
        o().copies(true),
        &["diff", "-C", "--summary", "HEAD~1", "HEAD"],
        |d, out| d.write_summary(out),
    );
}

#[test]
fn work_tree_formats_match_git() {
    let fx = two_commits()
        .write("a.txt", "changed in the work tree\n")
        .write("dir/b.txt", "bee\nbuzz\nmore\n")
        .remove("script.sh");
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let o = DiffOptions::index_to_work_tree;
    same_with(&fx, &repo, o(), &["diff", "--raw"], |d, out| {
        d.write_raw(out)
    });
    same_with(&fx, &repo, o(), &["diff", "--stat=80"], |d, out| {
        d.write_stat(out, &rgit::StatOptions::default())
    });
    same_with(&fx, &repo, o(), &["diff", "--name-status"], |d, out| {
        d.write_name_status(out)
    });
}

/// `-diff`, `diff.<driver>.binary`, textconv and hunk-header patterns.
#[test]
fn diff_drivers_match_git() {
    let fx = Fixture::new()
        .git(["init", "-q"])
        .write(
            ".gitattributes",
            "*.nodiff -diff\n*.up diff=upper\n*.fn diff=fn\n*.bin diff=bin\n",
        )
        .git(["config", "diff.upper.textconv", "tr a-z A-Z <"])
        .git(["config", "diff.fn.xfuncname", "^FN (.*)$"])
        .git(["config", "diff.bin.binary", "true"])
        .write("x.nodiff", "one\ntwo\n")
        .write("y.up", "hello\nworld\n")
        .write("z.fn", format!("FN start\n{}", lines(10, "body")))
        .write("w.bin", "text but binary\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        .write("x.nodiff", "one\nthree\n")
        .write("y.up", "hello\nthere\n")
        .write(
            "z.fn",
            format!(
                "FN start\n{}",
                lines(10, "body").replace("body line 9", "nine")
            ),
        )
        .write("w.bin", "text but binary, longer\n")
        .git(["commit", "-q", "-a", "-m", "two"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let (one, two) = (id(&repo, "HEAD~1"), id(&repo, "HEAD"));
    let o = || DiffOptions::tree_to_tree(Some(one), Some(two));
    same(&fx, &repo, o(), &["diff", "HEAD~1", "HEAD"]);
    same(
        &fx,
        &repo,
        o().textconv(false),
        &["diff", "--no-textconv", "HEAD~1", "HEAD"],
    );
    same_with(
        &fx,
        &repo,
        o(),
        &["diff", "--stat=80", "HEAD~1", "HEAD"],
        |d, out| d.write_stat(out, &rgit::StatOptions::default()),
    );
    same_with(
        &fx,
        &repo,
        o(),
        &["diff", "--numstat", "HEAD~1", "HEAD"],
        |d, out| d.write_numstat(out),
    );
    let diff = repo.diff(o()).unwrap();
    let z = diff.entries().find(|e| e.new_path() == "z.fn").unwrap();
    let patch = diff.patch(z).unwrap();
    assert_eq!(patch.hunks().next().unwrap().heading(), "start");
    let x = diff.entries().find(|e| e.new_path() == "x.nodiff").unwrap();
    assert!(diff.file_stats(x).unwrap().unwrap().binary);
}

#[test]
fn word_diff_matches_git() {
    let fx = two_commits();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let (one, two) = (id(&repo, "HEAD~1"), id(&repo, "HEAD"));
    let o = || DiffOptions::tree_to_tree(Some(one), Some(two));
    same(
        &fx,
        &repo,
        o().word_diff(rgit::WordDiff::Plain),
        &["diff", "--word-diff=plain", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        o().word_diff(rgit::WordDiff::Porcelain),
        &["diff", "--word-diff=porcelain", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        o().word_diff(rgit::WordDiff::Plain)
            .word_regex("[a-z]+|[0-9]+"),
        &[
            "diff",
            "--word-diff=plain",
            "--word-diff-regex=[a-z]+|[0-9]+",
            "HEAD~1",
            "HEAD",
        ],
    );
}

/// A conflict: `git diff` shows the combined diff of the unmerged path.
#[test]
fn unmerged_paths_are_combined_diffs() {
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("c.txt", lines(10, "base"))
        .write("other.txt", "other\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .git(["checkout", "-q", "-b", "side"])
        .write(
            "c.txt",
            lines(10, "base").replace("base line 5", "side five"),
        )
        .git(["commit", "-q", "-a", "-m", "side"])
        .git(["checkout", "-q", "main"])
        .write(
            "c.txt",
            lines(10, "base").replace("base line 5", "main five"),
        )
        .write("other.txt", "other changed\n")
        .git(["commit", "-q", "-a", "-m", "main"])
        .tick();
    if fx.is_skipped() {
        return;
    }
    // The merge stops with a conflict.
    let _ = fx.git_output(["merge", "-q", "side"]);
    std::fs::write(fx.work_dir().join("other.txt"), "other changed again\n").unwrap();
    let repo = open(&fx);
    same(&fx, &repo, DiffOptions::index_to_work_tree(), &["diff"]);
    same_with(
        &fx,
        &repo,
        DiffOptions::index_to_work_tree(),
        &["diff", "--name-status"],
        |d, out| d.write_name_status(out),
    );
    same_with(
        &fx,
        &repo,
        DiffOptions::index_to_work_tree(),
        &["diff", "--stat=80"],
        |d, out| d.write_stat(out, &rgit::StatOptions::default()),
    );
}

#[test]
fn selection_and_order_match_git() {
    let fx = two_commits();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let (one, two) = (id(&repo, "HEAD~1"), id(&repo, "HEAD"));
    let o = || DiffOptions::tree_to_tree(Some(one), Some(two));
    same(
        &fx,
        &repo,
        o().pickaxe("buzz"),
        &["diff", "-Sbuzz", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        o().pickaxe_regex("a line [0-9]+$"),
        &[
            "diff",
            "-Sa line [0-9]+$",
            "--pickaxe-regex",
            "HEAD~1",
            "HEAD",
        ],
    );
    same(
        &fx,
        &repo,
        o().pickaxe_grep("fi(ve|rst)"),
        &["diff", "-Gfi(ve|rst)", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        o().pickaxe("BUZZ")
            .pickaxe_ignore_case(true)
            .pickaxe_all(true),
        // `git log -i` ignores case; `git diff` has no option for it.
        &["diff", "-Sbuzz", "--pickaxe-all", "HEAD~1", "HEAD"],
    );
    let bee = id(&repo, "HEAD:dir/b.txt");
    same(
        &fx,
        &repo,
        o().find_object(bee),
        &["diff", &format!("--find-object={bee}"), "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        o().diff_filter("M"),
        &["diff", "--diff-filter=M", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        o().renames(true).diff_filter("ad"),
        &["diff", "-M", "--diff-filter=ad", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        o().reverse(true),
        &["diff", "-R", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        o().relative("dir"),
        &["diff", "--relative=dir", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        o().break_rewrites(50, 60),
        &["diff", "-B", "HEAD~1", "HEAD"],
    );
    std::fs::write(fx.work_dir().join("../order"), "*.sh\nno-eol*\n").unwrap();
    let order = fx.work_dir().join("../order");
    same(
        &fx,
        &repo,
        o().order_file(&order),
        &["diff", &format!("-O{}", order.display()), "HEAD~1", "HEAD"],
    );
    let err = repo.diff(o().diff_filter("Q")).unwrap_err();
    let out = fx.git_output(["diff", "--diff-filter=Q", "HEAD~1", "HEAD"]);
    assert_eq!(text(out.stderr), format!("error: {err}\n"));
}

#[test]
fn colours_dirstat_and_compact_summary_match_git() {
    let fx = two_commits()
        .write(".gitattributes", "*.txt whitespace=trailing-space\n")
        .write("a.txt", lines(20, "a") + "trailing \n\tmixed  \n")
        .write("dir/deep/c.txt", lines(12, "c"));
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let (one, two) = (id(&repo, "HEAD~1"), id(&repo, "HEAD"));
    let o = || DiffOptions::tree_to_tree(Some(one), Some(two));
    same(
        &fx,
        &repo,
        o().color(true),
        &["diff", "--color=always", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::index_to_work_tree().color(true),
        &["diff", "--color=always"],
    );
    let stat =
        |s: rgit::StatOptions| move |d: &rgit::Diff<'_>, out: &mut Vec<u8>| d.write_stat(out, &s);
    let compact = rgit::StatOptions {
        compact_summary: true,
        ..Default::default()
    };
    same_with(
        &fx,
        &repo,
        o(),
        &["diff", "--stat=80", "--compact-summary", "HEAD~1", "HEAD"],
        stat(compact),
    );
    same_with(
        &fx,
        &repo,
        o().color(true),
        &["diff", "--stat=80", "--color=always", "HEAD~1", "HEAD"],
        stat(rgit::StatOptions::default()),
    );
    let fx = fx.git(["add", "-A"]);
    let repo = open(&fx);
    let staged = || DiffOptions::tree_to_index(id(&repo, "HEAD"));
    for (params, args) in [
        (rgit::DirstatOptions::new(), "--dirstat"),
        (rgit::DirstatOptions::new().lines(), "--dirstat=lines"),
        (
            rgit::DirstatOptions::new()
                .parse("files,0,cumulative")
                .unwrap(),
            "--dirstat=files,0,cumulative",
        ),
    ] {
        same_with(
            &fx,
            &repo,
            staged(),
            &["diff", "--cached", args],
            move |d: &rgit::Diff<'_>, out: &mut Vec<u8>| d.write_dirstat(out, &params),
        );
    }
    assert!(rgit::DirstatOptions::new().parse("bogus").is_err());
}

#[test]
fn big_file_threshold_makes_files_binary_like_git() {
    let fx = Fixture::new()
        .git(["init", "-q"])
        .write("big.txt", lines(40, "big"))
        .write("small.txt", "small\n")
        .git(["add", "."])
        .git([
            "-c",
            "user.name=a",
            "-c",
            "user.email=b@c",
            "commit",
            "-q",
            "-m",
            "one",
        ])
        .git(["config", "core.bigFileThreshold", "100"])
        .write("big.txt", lines(41, "big"))
        .write("small.txt", "smaller\n");
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    same(&fx, &repo, DiffOptions::index_to_work_tree(), &["diff"]);
    same_with(
        &fx,
        &repo,
        DiffOptions::index_to_work_tree(),
        &["diff", "--numstat"],
        |d: &rgit::Diff<'_>, out: &mut Vec<u8>| d.write_numstat(out),
    );
    let fx = fx.git(["add", "."]);
    let repo = open(&fx);
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_index(id(&repo, "HEAD")),
        &["diff", "--cached"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_index(id(&repo, "HEAD")).text(true),
        &["diff", "--cached", "-a"],
    );
}

#[test]
fn textconv_cache_is_read_and_written_like_git() {
    let fx = two_commits();
    if fx.is_skipped() {
        return;
    }
    // The filter appends the text of `mode` (outside the work tree).
    let mode = fx.home_dir().join("mode");
    let filter = fx.home_dir().join("upper.sh");
    std::fs::write(
        &filter,
        format!("#!/bin/sh\ntr a-z A-Z <\"$1\"\ncat '{}'\n", mode.display()),
    )
    .unwrap();
    std::fs::write(&mode, "upper\n").unwrap();
    let command = format!("sh '{}'", filter.display());
    let fx = fx
        .write(".gitattributes", "*.txt diff=upper\n")
        .git(["config", "diff.upper.textconv", command.as_str()])
        .git(["config", "diff.upper.cachetextconv", "true"]);
    let (one, two) = {
        let repo = open(&fx);
        (id(&repo, "HEAD~1"), id(&repo, "HEAD"))
    };
    let o = || DiffOptions::tree_to_tree(Some(one), Some(two));
    // rgit fills the cache; git then reads it (its filter now answers
    // differently).
    let repo = open(&fx);
    let ours = patch(&repo, o());
    let notes = text(fx.git_stdout(["ls-tree", "-r", "--name-only", "refs/notes/textconv/upper"]));
    assert!(!notes.is_empty(), "no cache written");
    let message = text(fx.git_stdout(["log", "-1", "--format=%B", "refs/notes/textconv/upper"]));
    assert_eq!(message.trim_end(), command);
    std::fs::write(&mode, "changed\n").unwrap();
    let git = text(fx.git_stdout(["diff", "HEAD~1", "HEAD"]));
    rgit_difftest::assert_same_text("diff (rgit's cache)", &git, &ours);
    // And the other way round: git's cache entries are read.
    let fx = fx.git(["update-ref", "-d", "refs/notes/textconv/upper"]);
    std::fs::write(&mode, "third\n").unwrap();
    let git = text(fx.git_stdout(["diff", "HEAD~1", "HEAD"]));
    std::fs::write(&mode, "fourth\n").unwrap();
    let repo = open(&fx);
    rgit_difftest::assert_same_text("diff (git's cache)", &git, &patch(&repo, o()));
}

#[test]
fn external_diff_programs_run_like_git() {
    let fx = two_commits();
    if fx.is_skipped() {
        return;
    }
    // Prints its arguments, temporary files by their contents.
    let script = fx.home_dir().join("ext.sh");
    std::fs::write(
        &script,
        "#!/bin/sh\n\
         show() { case $1 in /dev/null) echo null;; /* | [A-Za-z]:*) echo tmp; cat \"$1\";; *) echo \"work tree $1\"; cat \"$1\";; esac; }\n\
         echo \"path $1 ($GIT_DIFF_PATH_COUNTER/$GIT_DIFF_PATH_TOTAL) ${OWN:-global}\"\n\
         show \"$2\"; echo \"$3 $4\"; show \"$5\"; echo \"$6 $7\"\n\
         [ $# -gt 7 ] && printf '%s\\n%s' \"$8\" \"$9\"\n\
         exit 0\n",
    )
    .unwrap();
    let command = format!("sh '{}'", script.display());
    let fx = fx
        .write(".gitattributes", "dir/* diff=own\n")
        .git(["config", "diff.external", command.as_str()])
        .git([
            "config",
            "diff.own.command",
            format!("OWN=own {command}").as_str(),
        ])
        .write("a.txt", lines(21, "a"));
    let repo = open(&fx);
    let (one, two) = (id(&repo, "HEAD~1"), id(&repo, "HEAD"));
    let o = || DiffOptions::tree_to_tree(Some(one), Some(two)).external_diff(true);
    same(&fx, &repo, o(), &["diff", "HEAD~1", "HEAD"]);
    same(
        &fx,
        &repo,
        o().renames(false),
        &["diff", "--no-renames", "HEAD~1", "HEAD"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::index_to_work_tree().external_diff(true),
        &["diff"],
    );
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_index(two).external_diff(true),
        &["diff", "--cached"],
    );
    // Off by default.
    same(
        &fx,
        &repo,
        DiffOptions::tree_to_tree(Some(one), Some(two)),
        &["diff", "--no-ext-diff", "HEAD~1", "HEAD"],
    );
    // A failing program.
    let fx = fx.git(["config", "diff.external", "false"]);
    let repo = open(&fx);
    let diff = repo
        .diff(DiffOptions::tree_to_tree(Some(one), Some(two)).external_diff(true))
        .unwrap();
    let err = diff.write_patch(&mut Vec::new()).unwrap_err();
    assert!(err.to_string().contains("external diff died"), "{err}");
}

#[test]
fn spawned_programs_get_the_handles_environment() {
    let fx = two_commits()
        .write(".gitattributes", "*.txt diff=mark\n")
        .git([
            "config",
            "diff.mark.textconv",
            "f() { cat \"$1\"; printf '%s\\n' \"$RGIT_TEST_MARK\"; }; f",
        ])
        .git([
            "config",
            "diff.external",
            "printf 'ext %s\\n' \"$RGIT_TEST_MARK\" #",
        ]);
    if fx.is_skipped() {
        return;
    }
    let path = std::env::var("PATH").unwrap_or_default();
    let env = rgit::MapEnv::new([
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("PATH", path.as_str()),
        ("RGIT_TEST_MARK", "from-the-handle"),
    ]);
    let repo = rgit::OpenOptions::new()
        .environment(env)
        .open(fx.work_dir())
        .unwrap();
    let (one, two) = (id(&repo, "HEAD~1"), id(&repo, "HEAD"));
    let o = || DiffOptions::tree_to_tree(Some(one), Some(two));
    let ext = patch(&repo, o().external_diff(true));
    assert!(ext.contains("ext from-the-handle"), "{ext}");
    let conv = patch(&repo, o().pathspec(["a.txt"]));
    assert!(conv.contains("from-the-handle"), "{conv}");
    let found: Vec<_> = repo
        .grep(
            rgit::GrepOptions::new()
                .pattern("from-the-handle")
                .textconv(true),
        )
        .unwrap()
        .map(|f| f.unwrap().path().to_owned())
        .collect();
    assert!(found.iter().any(|p| p == "a.txt"), "{found:?}");
}

/// Blocks of code moved between files and within one, some re-indented.
fn moved_blocks() -> Fixture {
    let block = |tag: &str, indent: &str| -> String {
        (1..=6)
            .map(|i| format!("{indent}let {tag}_value_{i} = compute_something({i});\n"))
            .collect()
    };
    let one = format!(
        "head\n{}middle\n{}tail\n",
        block("alpha", ""),
        block("beta", "")
    );
    let two = format!("start\n{}end\n", block("gamma", ""));
    Fixture::new()
        .git(["init", "-q"])
        .write("one.rs", &one)
        .write("two.rs", &two)
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .tick()
        .write(
            "one.rs",
            format!("head\nmiddle\n{}tail\n", block("gamma", "    ")),
        )
        .write(
            "two.rs",
            format!("start\n{}{}end\n", block("beta", ""), block("alpha", "  ")),
        )
        .git(["commit", "-q", "-a", "-m", "two"])
}

#[test]
fn moved_lines_are_coloured_like_git() {
    use rgit::{ColorMoved, ColorMovedWs};
    let fx = moved_blocks();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let (one, two) = (id(&repo, "HEAD~1"), id(&repo, "HEAD"));
    let o = || DiffOptions::tree_to_tree(Some(one), Some(two)).color(true);
    for (mode, arg) in [
        (ColorMoved::No, "--color-moved=no"),
        (ColorMoved::Plain, "--color-moved=plain"),
        (ColorMoved::Blocks, "--color-moved=blocks"),
        (ColorMoved::Zebra, "--color-moved"),
        (ColorMoved::DimmedZebra, "--color-moved=dimmed-zebra"),
    ] {
        same(
            &fx,
            &repo,
            o().color_moved(mode),
            &["diff", "--color=always", arg, "HEAD~1", "HEAD"],
        );
    }
    for (ws, arg) in [
        (
            ColorMovedWs::new().allow_indentation_change(true),
            "--color-moved-ws=allow-indentation-change",
        ),
        (
            ColorMovedWs::new().ignore_all_space(true),
            "--color-moved-ws=ignore-all-space",
        ),
        (
            ColorMovedWs::new()
                .ignore_space_change(true)
                .ignore_space_at_eol(true),
            "--color-moved-ws=ignore-space-change,ignore-space-at-eol",
        ),
    ] {
        same(
            &fx,
            &repo,
            o().color_moved(ColorMoved::Zebra).color_moved_ws(ws),
            &[
                "diff",
                "--color=always",
                "--color-moved",
                arg,
                "HEAD~1",
                "HEAD",
            ],
        );
    }
    let plain = patch(&repo, o().color_moved(ColorMoved::Plain));
    assert!(
        plain.contains("\x1b[1;35m") && plain.contains("\x1b[1;36m"),
        "{plain}"
    );
    // A conflicting option.
    let both = ColorMovedWs::new()
        .allow_indentation_change(true)
        .ignore_all_space(true);
    assert!(matches!(
        repo.diff(o().color_moved_ws(both)),
        Err(rgit::Error::InvalidArgument { .. })
    ));
    // The configuration is the default.
    let fx = fx.git(["config", "diff.colorMoved", "zebra"]).git([
        "config",
        "diff.colorMovedWS",
        "allow-indentation-change",
    ]);
    let repo = open(&fx);
    same(
        &fx,
        &repo,
        o(),
        &["diff", "--color=always", "HEAD~1", "HEAD"],
    );
    let fx = fx.git(["config", "diff.colorMoved", "sideways"]);
    let repo = open(&fx);
    assert!(matches!(repo.diff(o()), Err(rgit::Error::Config { .. })));
    assert!(repo.diff(o().color_moved(ColorMoved::Plain)).is_ok());
}

#[test]
fn combined_diffs_of_conflicts_are_coloured_like_git() {
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("f", "a\nb\nc")
        .write("g", "keep\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "base"])
        .git(["checkout", "-q", "-b", "side"])
        .write("f", "X\nb\nc")
        .write("g", "keep\nside\n")
        .git(["commit", "-q", "-a", "-m", "side"])
        .git(["checkout", "-q", "main"])
        .write("f", "Y\nb\nc\n")
        .write("g", "keep\nmain\n")
        .git(["commit", "-q", "-a", "-m", "main"]);
    if fx.is_skipped() {
        return;
    }
    let _ = fx.git_output(["merge", "-q", "side"]);
    std::fs::write(fx.work_dir().join("f"), "Z\nb\nc").unwrap();
    std::fs::write(fx.work_dir().join("g"), "keep\n\tboth \n").unwrap();
    let repo = open(&fx);
    let coloured = patch(&repo, DiffOptions::index_to_work_tree().color(true));
    assert!(
        coloured.contains("\x1b[1mdiff --cc f\x1b[m\n"),
        "{coloured}"
    );
    assert!(coloured.contains("\x1b[31m -X\x1b[m\n"), "{coloured}");
    for (options, args) in [
        (
            DiffOptions::index_to_work_tree().color(true),
            &["diff", "--color=always"][..],
        ),
        (DiffOptions::index_to_work_tree(), &["diff"]),
        (
            DiffOptions::index_to_work_tree().prefixes("old/", "new/"),
            &["diff", "--src-prefix=old/", "--dst-prefix=new/"],
        ),
    ] {
        same(&fx, &repo, options, args);
    }
    let fx = fx
        .git(["config", "color.diff.meta", "blue"])
        .git(["config", "color.diff.old", "magenta"])
        .git(["config", "diff.mnemonicPrefix", "true"]);
    let repo = open(&fx);
    same(
        &fx,
        &repo,
        DiffOptions::index_to_work_tree().color(true),
        &["diff", "--color=always"],
    );
}
