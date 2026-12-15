// SPDX-License-Identifier: MIT
//! `count_commits`, `ahead_behind` and `ahead_behind_many` against
//! `git rev-list --count` and `git rev-list --left-right --count` on
//! generated histories (merges, criss-cross merges, disjoint roots), with
//! and without a commit-graph and reachability bitmaps.

use rgit::{Cancel, CommitRange, Divergence, Error, OpenOptions, Repository};
use rgit_difftest::Fixture;

const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// A deterministic pseudo-random sequence.
struct Lcg(u64);

impl Lcg {
    fn next(&mut self, below: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((self.0 >> 33) as usize) % below
    }
}

/// `n` commits, each with a branch `b<i>`: mostly one parent, some merges
/// of two earlier commits (criss-cross ones among them), a few new roots.
fn generate(seed: u64, n: usize) -> Fixture {
    let mut fx = Fixture::new().git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return fx;
    }
    let mut rng = Lcg(seed);
    for i in 0..n {
        let mut args: Vec<String> = vec!["commit-tree".into(), EMPTY_TREE.into()];
        if i > 0 {
            match rng.next(20) {
                0 => {}
                1..=4 => {
                    let a = rng.next(i);
                    let b = rng.next(i);
                    args.push("-p".into());
                    args.push(format!("b{a}"));
                    if a != b {
                        args.push("-p".into());
                        args.push(format!("b{b}"));
                    }
                }
                _ => {
                    // Mostly continue a recent line.
                    let p = if rng.next(3) == 0 {
                        rng.next(i)
                    } else {
                        i - 1 - rng.next(i.min(3))
                    };
                    args.push("-p".into());
                    args.push(format!("b{p}"));
                }
            }
        }
        args.push("-m".into());
        args.push(format!("c{i}"));
        let id = String::from_utf8(fx.git_stdout(&args)).unwrap();
        fx = fx
            .git(["update-ref", &format!("refs/heads/b{i}"), id.trim()])
            .tick();
    }
    fx.git([
        "update-ref",
        "refs/heads/main",
        &format!("refs/heads/b{}", n - 1),
    ])
}

#[derive(Clone, Copy, Debug)]
enum Setup {
    Plain,
    Graph,
    /// The graph, then more commits than it knows.
    GraphStale,
    Bitmap,
    /// A bitmap, then more commits than it knows.
    BitmapStale,
    Both,
}

fn prepare(seed: u64, setup: Setup) -> Fixture {
    let n = 70;
    let fx = generate(seed, n);
    if fx.is_skipped() {
        return fx;
    }
    let extend = |fx: Fixture| {
        let tip = String::from_utf8(fx.git_stdout(["rev-parse", "b20"])).unwrap();
        let tip2 = String::from_utf8(fx.git_stdout(["rev-parse", "b66"])).unwrap();
        let a = String::from_utf8(fx.git_stdout([
            "commit-tree",
            EMPTY_TREE,
            "-p",
            tip.trim(),
            "-p",
            tip2.trim(),
            "-m",
            "late-merge",
        ]))
        .unwrap();
        let b = String::from_utf8(fx.git_stdout([
            "commit-tree",
            EMPTY_TREE,
            "-p",
            a.trim(),
            "-m",
            "late-child",
        ]))
        .unwrap();
        fx.git(["update-ref", "refs/heads/late", b.trim()]).git([
            "update-ref",
            "refs/heads/late-merge",
            a.trim(),
        ])
    };
    match setup {
        Setup::Plain => fx,
        Setup::Graph => fx.git(["commit-graph", "write", "--reachable"]),
        Setup::GraphStale => extend(fx.git(["commit-graph", "write", "--reachable"])),
        Setup::Bitmap => fx.git(["repack", "-a", "-d", "-q", "-b"]),
        Setup::BitmapStale => extend(fx.git(["repack", "-a", "-d", "-q", "-b"])),
        Setup::Both => {
            fx.git(["repack", "-a", "-d", "-q", "-b"])
                .git(["commit-graph", "write", "--reachable"])
        }
    }
}

fn open(fx: &Fixture) -> Repository {
    OpenOptions::isolated().open(fx.work_dir()).unwrap()
}

fn git_count(fx: &Fixture, args: &[&str]) -> u64 {
    let mut a = vec!["rev-list", "--count"];
    a.extend_from_slice(args);
    String::from_utf8(fx.git_stdout(a))
        .unwrap()
        .trim()
        .parse()
        .unwrap()
}

fn git_divergence(fx: &Fixture, a: &str, b: &str) -> Divergence {
    let out = String::from_utf8(fx.git_stdout([
        "rev-list",
        "--left-right",
        "--count",
        &format!("{a}...{b}"),
    ]))
    .unwrap();
    let mut it = out.split_whitespace().map(|n| n.parse::<u64>().unwrap());
    let (ahead, behind) = (it.next().unwrap(), it.next().unwrap());
    divergence(ahead, behind)
}

fn divergence(ahead: u64, behind: u64) -> Divergence {
    // The type is non-exhaustive: start from the default.
    let mut d = Divergence::default();
    d.ahead = ahead;
    d.behind = behind;
    d
}

fn all_setups() -> [Setup; 6] {
    [
        Setup::Plain,
        Setup::Graph,
        Setup::GraphStale,
        Setup::Bitmap,
        Setup::BitmapStale,
        Setup::Both,
    ]
}

#[test]
fn count_commits_matches_rev_list() {
    for (seed, setup) in (1u64..).zip(all_setups()) {
        let fx = prepare(seed * 7919, setup);
        if fx.is_skipped() {
            return;
        }
        let repo = open(&fx);
        let mut names: Vec<String> = (0..70).step_by(3).map(|i| format!("b{i}")).collect();
        names.push("main".into());
        if matches!(setup, Setup::GraphStale | Setup::BitmapStale) {
            names.push("late".into());
            names.push("late-merge".into());
        }
        let mut rng = Lcg(seed);
        let none: &[&str] = &[];
        for _ in 0..40 {
            let a = &names[rng.next(names.len())];
            let b = &names[rng.next(names.len())];
            let c = &names[rng.next(names.len())];
            let cases: Vec<(CommitRange, Vec<String>)> = vec![
                (CommitRange::new().rev(a), vec![a.clone()]),
                (
                    CommitRange::new().rev(format!("{a}..{b}")),
                    vec![format!("{a}..{b}")],
                ),
                (
                    CommitRange::new().rev(format!("{a}...{b}")),
                    vec![format!("{a}...{b}")],
                ),
                (
                    CommitRange::new().include(a).include(b).exclude(c),
                    vec![a.clone(), b.clone(), format!("^{c}")],
                ),
                (
                    CommitRange::new().include(a).exclude(b).exclude(c),
                    vec![a.clone(), format!("^{b}"), format!("^{c}")],
                ),
            ];
            for (range, args) in cases {
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                let want = git_count(&fx, &args);
                let got = repo.count_commits(&range, none, None).unwrap();
                assert_eq!(got, want, "{setup:?} {args:?}");
            }
        }
        // The empty range counts HEAD.
        let head = repo.count_commits(&CommitRange::new(), none, None).unwrap();
        assert_eq!(head, git_count(&fx, &["HEAD"]), "{setup:?} HEAD");
    }
}

#[test]
fn ahead_behind_matches_rev_list() {
    for (seed, setup) in (1u64..).zip(all_setups()) {
        let fx = prepare(seed * 104_729, setup);
        if fx.is_skipped() {
            return;
        }
        let repo = open(&fx);
        let mut names: Vec<String> = (0..70).map(|i| format!("b{i}")).collect();
        if matches!(setup, Setup::GraphStale | Setup::BitmapStale) {
            names.push("late".into());
            names.push("late-merge".into());
        }
        let mut rng = Lcg(seed + 5);
        for _ in 0..60 {
            let a = &names[rng.next(names.len())];
            let b = &names[rng.next(names.len())];
            let want = git_divergence(&fx, a, b);
            assert_eq!(
                repo.ahead_behind(a, b, None).unwrap(),
                want,
                "{setup:?} {a}...{b}"
            );
        }
        let same = repo.ahead_behind("b3", "b3", None).unwrap();
        assert_eq!(same, divergence(0, 0));

        // One base against all tips in one call.
        for base in ["b0", "b35", "main", "b69"] {
            let tips: Vec<&str> = names.iter().map(String::as_str).collect();
            let many = repo.ahead_behind_many(base, &tips, None).unwrap();
            assert_eq!(many.len(), tips.len());
            for (tip, got) in tips.iter().zip(&many) {
                // ahead: tip-only, behind: base-only.
                assert_eq!(
                    *got,
                    git_divergence(&fx, tip, base),
                    "{setup:?} {tip} vs {base}"
                );
            }
        }
        assert!(
            repo.ahead_behind_many::<&str>("main", &[], None)
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn more_than_64_tips_and_duplicates() {
    let fx = generate(99, 150);
    if fx.is_skipped() {
        return;
    }
    let fx = fx.git(["commit-graph", "write", "--reachable"]);
    let repo = open(&fx);
    let mut tips: Vec<String> = (0..150).map(|i| format!("b{i}")).collect();
    tips.push("b7".into());
    let refs: Vec<&str> = tips.iter().map(String::as_str).collect();
    let many = repo.ahead_behind_many("b100", &refs, None).unwrap();
    for (tip, got) in refs.iter().zip(&many) {
        assert_eq!(*got, git_divergence(&fx, tip, "b100"), "{tip}");
    }
}

#[test]
fn paths_follow_history_simplification() {
    let fx = Fixture::new()
        .git(["init", "-q", "-b", "main"])
        .write("a.txt", "one\n")
        .write("dir/b.txt", "bee\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "first"])
        .tick()
        .write("a.txt", "two\n")
        .git(["commit", "-q", "-am", "second"])
        .tick()
        .git(["switch", "-q", "-c", "side"])
        .write("dir/b.txt", "side\n")
        .git(["commit", "-q", "-am", "side b"])
        .tick()
        .git(["switch", "-q", "main"])
        .write("a.txt", "three\n")
        .git(["commit", "-q", "-am", "third"])
        .tick()
        .git(["merge", "-q", "--no-edit", "side"])
        .tick()
        .write("dir/b.txt", "after\n")
        .git(["commit", "-q", "-am", "after"]);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    for (rev, paths) in [
        ("main", vec!["a.txt"]),
        ("main", vec!["dir"]),
        ("main", vec!["dir/b.txt", "a.txt"]),
        ("main~2..main", vec!["a.txt"]),
        ("side..main", vec!["dir"]),
        ("main", vec!["nothing"]),
    ] {
        let mut args = vec![rev, "--"];
        args.extend(paths.iter().copied());
        let want = git_count(&fx, &args);
        let got = repo
            .count_commits(&CommitRange::new().rev(rev), &paths, None)
            .unwrap();
        assert_eq!(got, want, "{rev} -- {paths:?}");
    }
}

#[test]
fn errors_and_cancel() {
    let fx = prepare(3, Setup::Graph);
    if fx.is_skipped() {
        return;
    }
    let repo = open(&fx);
    let none: &[&str] = &[];
    assert!(matches!(
        repo.count_commits(&CommitRange::new().rev("no-such"), none, None),
        Err(Error::RevisionNotFound { .. } | Error::Revision { .. })
    ));
    assert!(matches!(
        repo.ahead_behind("b1", "no-such", None),
        Err(Error::RevisionNotFound { .. } | Error::Revision { .. })
    ));
    assert!(matches!(
        repo.ahead_behind_many("b1", &["b2", "no-such"], None),
        Err(Error::RevisionNotFound { .. } | Error::Revision { .. })
    ));
    let cancel = Cancel::new();
    cancel.cancel();
    assert!(matches!(
        repo.ahead_behind("b1", "b60", Some(&cancel)),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        repo.ahead_behind_many("b1", &["b60"], Some(&cancel)),
        Err(Error::Cancelled)
    ));
    assert!(matches!(
        repo.count_commits(&CommitRange::new().rev("b60"), none, Some(&cancel)),
        Err(Error::Cancelled)
    ));
}
