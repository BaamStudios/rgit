// SPDX-License-Identifier: MIT
//! `Repository::shortlog` (#728) against `git shortlog`.

use rgit::{LogOptions, OpenOptions, ShortlogEntry, ShortlogGroup, ShortlogOptions};
use rgit_difftest::Fixture;

/// Commits by two authors, one committed by someone else, with trailers,
/// a `[PATCH]` subject and a mailmap.
fn history() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .git(["commit", "-q", "--allow-empty", "-m", "one"])
        .tick()
        .git([
            "-c",
            "user.name=Bob Builder",
            "-c",
            "user.email=bob@example.com",
            "commit",
            "-q",
            "--allow-empty",
            "--author=Bob Builder <bob@example.com>",
            "-m",
            "[PATCH 1/2] two",
            "-m",
            "Co-authored-by: Ada Author <ada@example.com>\nReviewed-by: plain value",
        ])
        .tick()
        .git(["commit", "-q", "--allow-empty", "-m", "three\nwrapped"])
        .tick()
        .git([
            "commit",
            "-q",
            "--allow-empty",
            "--author=Old Bob <old@example.com>",
            "-m",
            "four",
        ])
        .write(
            ".mailmap",
            "Bob Builder <bob@example.com> <old@example.com>\n",
        )
}

/// Our groups in `git shortlog` text.
fn text(groups: &[ShortlogEntry], summary: bool) -> String {
    let mut out = String::new();
    for g in groups {
        if summary {
            out.push_str(&format!("{:6}\t{}\n", g.subjects.len(), g.name));
            continue;
        }
        out.push_str(&format!("{} ({}):\n", g.name, g.subjects.len()));
        for s in &g.subjects {
            out.push_str(&format!("      {s}\n"));
        }
        out.push('\n');
    }
    out
}

#[test]
fn shortlog_matches_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = OpenOptions::isolated().open(fx.work_dir()).unwrap();
    let cases: Vec<(&[&str], ShortlogOptions, bool)> = vec![
        (&[], ShortlogOptions::new(), false),
        (&["-n", "-s"], ShortlogOptions::new().numbered(true), true),
        (&["-e"], ShortlogOptions::new().email(true), false),
        (
            &["-c"],
            ShortlogOptions::new().group(ShortlogGroup::Committer),
            false,
        ),
        (
            &["--group=trailer:co-authored-by", "--group=author", "-e"],
            ShortlogOptions::new()
                .group(ShortlogGroup::Trailer("co-authored-by".into()))
                .group(ShortlogGroup::Author)
                .email(true),
            false,
        ),
        (
            &["--group=trailer:reviewed-by"],
            ShortlogOptions::new().group(ShortlogGroup::Trailer("reviewed-by".into())),
            false,
        ),
        (
            &["--group=format:%al"],
            ShortlogOptions::new().group(ShortlogGroup::Format("%al".into())),
            false,
        ),
    ];
    for (args, options, summary) in cases {
        let mut git_args = vec!["shortlog"];
        git_args.extend_from_slice(args);
        git_args.push("HEAD");
        let git = String::from_utf8(fx.git_stdout(&git_args)).unwrap();
        let ours = repo.shortlog(LogOptions::new(), &options).unwrap();
        assert_eq!(text(&ours, summary), git, "{args:?}");
    }
}
