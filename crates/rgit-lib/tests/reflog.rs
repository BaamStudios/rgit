// SPDX-License-Identifier: MIT
//! Reflogs (#728) against the reference `git`: reading, expiring and
//! deleting entries.

use rgit::{OpenOptions, ReflogExpireOptions, Repository};
use rgit_difftest::Fixture;

fn open(fx: &Fixture) -> Repository {
    OpenOptions::isolated()
        .open(fx.work_dir())
        .expect("open the fixture repository")
}

/// `main` with three commits, then reset back one (the dropped commit is
/// unreachable), then a fourth; a branch `side`.
fn history() -> Fixture {
    Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .git(["commit", "-q", "--allow-empty", "-m", "one"])
        .tick()
        .git(["commit", "-q", "--allow-empty", "-m", "two"])
        .tick()
        .git(["commit", "-q", "--allow-empty", "-m", "three"])
        .tick()
        .git(["reset", "-q", "--hard", "HEAD~1"])
        .tick()
        .git(["commit", "-q", "--allow-empty", "-m", "four"])
        .git(["branch", "side"])
}

fn read_log(fx: &Fixture, name: &str) -> Vec<u8> {
    std::fs::read(fx.work_dir().join(".git/logs").join(name)).unwrap_or_default()
}

#[test]
fn reflog_matches_git() {
    let fx = history();
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    assert_eq!(repo.reflog("nothing").unwrap().count(), 0);
    for name in ["HEAD", "main", "refs/heads/main", "side"] {
        let ours: String = repo
            .reflog(name)
            .unwrap()
            .map(|e| {
                format!(
                    "{} {} <{}> {}|{}\n",
                    e.new.to_hex(),
                    e.committer.name,
                    e.committer.email,
                    e.committer.time.unwrap().seconds,
                    e.message
                )
            })
            .collect();
        let git = fx.git_stdout(["log", "-g", "--format=%H %gn <%ge> %ct|%gs", name]);
        let git = String::from_utf8(git).unwrap();
        // `%ct` is the commit's time; the entries were written at the same
        // tick as their commits, except the reset.
        let strip = |s: &str| -> Vec<String> {
            s.lines()
                .map(|l| {
                    let (head, msg) = l.split_once('|').unwrap();
                    format!("{}|{msg}", head.rsplit_once(' ').unwrap().0)
                })
                .collect()
        };
        assert_eq!(strip(&ours), strip(&git), "{name}");
    }
}

#[test]
fn expire_matches_git() {
    let cases: &[(&[&str], ReflogExpireOptions)] = &[
        (
            &["--expire=all", "main"],
            ReflogExpireOptions::new()
                .reference("main")
                .expire(u64::MAX),
        ),
        (
            &["--expire=never", "--expire-unreachable=all", "HEAD"],
            ReflogExpireOptions::new()
                .reference("HEAD")
                .expire(0)
                .expire_unreachable(u64::MAX),
        ),
        (
            &["--expire=never", "--expire-unreachable=all", "--all"],
            ReflogExpireOptions::new()
                .all(true)
                .expire(0)
                .expire_unreachable(u64::MAX),
        ),
        (
            &[
                "--expire=never",
                "--expire-unreachable=all",
                "--rewrite",
                "main",
            ],
            ReflogExpireOptions::new()
                .reference("main")
                .expire(0)
                .expire_unreachable(u64::MAX)
                .rewrite(true),
        ),
        (
            &["--expire=all", "--dry-run", "main"],
            ReflogExpireOptions::new()
                .reference("main")
                .expire(u64::MAX)
                .dry_run(true),
        ),
    ];
    for (args, options) in cases {
        let git_fx = history();
        if git_fx.is_skipped() {
            return;
        }
        let mut git_args = vec!["reflog", "expire"];
        git_args.extend_from_slice(args);
        let _ = git_fx.git_stdout(&git_args);
        let fx = history();
        let repo = open(&fx);
        let report = repo.expire_reflogs(options).unwrap();
        for log in ["HEAD", "refs/heads/main", "refs/heads/side"] {
            assert_eq!(
                read_log(&fx, log),
                read_log(&git_fx, log),
                "{args:?} {log} ({report:?})"
            );
        }
    }
}

#[test]
fn delete_matches_git() {
    for (spec, n, updateref) in [("main@{1}", 1, false), ("main@{0}", 0, true)] {
        let git_fx = history();
        if git_fx.is_skipped() {
            return;
        }
        let mut args = vec!["reflog", "delete"];
        if updateref {
            args.push("--updateref");
            args.push("--rewrite");
        }
        args.push(spec);
        let _ = git_fx.git_stdout(&args);
        let fx = history();
        let repo = open(&fx);
        let report = repo
            .delete_reflog_entry(
                "main",
                n,
                &ReflogExpireOptions::new()
                    .updateref(updateref)
                    .rewrite(updateref),
            )
            .unwrap();
        assert_eq!(report.pruned, 1);
        assert_eq!(
            read_log(&fx, "refs/heads/main"),
            read_log(&git_fx, "refs/heads/main"),
            "{spec}"
        );
        assert_eq!(
            fx.git_stdout(["rev-parse", "main"]),
            git_fx.git_stdout(["rev-parse", "main"]),
            "{spec}"
        );
    }
}
