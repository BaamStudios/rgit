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
