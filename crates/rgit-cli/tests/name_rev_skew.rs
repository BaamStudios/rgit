// SPDX-License-Identifier: MIT
//! `name-rev` and `describe --contains` on histories whose commit dates are
//! not monotonic (a commit older than its parent), with and without a
//! commit-graph, against the reference git (#748). With a graph the walk is
//! cut off by generation numbers, without one by commit dates.

use rgit_difftest::{Check, Fixture, Normalizer};

fn sorted() -> Normalizer {
    Normalizer::new("sorted lines", |s: &str| {
        let mut v: Vec<&str> = s.lines().collect();
        v.sort_unstable();
        v.join("\n")
    })
}

/// How the commit-graph of a fixture looks.
#[derive(Clone, Copy, Debug)]
enum Graph {
    /// No graph file.
    None,
    /// A graph over everything.
    Full,
    /// A graph written before the last commits and tags were added.
    Partial,
    /// A graph with topological levels only (generation version 1).
    LevelsOnly,
    /// A graph chain: a base layer, then a split layer for the rest.
    Split,
    /// A full graph that `core.commitGraph=false` switches off.
    Disabled,
}

/// A random history (`seed`) of 40 commits with merges and skewed
/// committer dates (some before their parents, one at the epoch, one far
/// in the future), light and annotated tags, and a few branches.
fn skewed_history(seed: u64, graph: Graph) -> Fixture {
    let mut state = seed;
    let mut next = move |n: usize| -> usize {
        state = state
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1_442_695_040_888_963_407);
        ((state >> 33) as usize) % n
    };
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return fx;
    }
    let tree = String::from_utf8(fx.git_stdout(["write-tree"])).unwrap();
    let tree = tree.trim().to_owned();
    let mut commits: Vec<String> = Vec::new();
    let total = 40;
    let early = if matches!(graph, Graph::Partial | Graph::Split) {
        28
    } else {
        total
    };
    for i in 0..total {
        if i == early {
            fx = fx.git(["commit-graph", "write", "--reachable"]);
        }
        let mut args = vec!["commit-tree".to_owned(), tree.clone()];
        args.extend(["-m".to_owned(), format!("c{i}")]);
        if !commits.is_empty() {
            // Mostly the previous commit, so that the history is deep.
            let p = if next(10) < 7 {
                commits[commits.len() - 1].clone()
            } else {
                commits[next(commits.len())].clone()
            };
            args.extend(["-p".to_owned(), p.clone()]);
            if commits.len() > 2 && next(10) < 2 {
                let q = commits[next(commits.len())].clone();
                if q != p {
                    args.extend(["-p".to_owned(), q]);
                }
            }
        }
        let base = 1_500_000_000 + 100 * i as i64;
        let date = match next(10) {
            0 => 0,
            1 => 4_000_000_000,
            2 | 3 => base - 1000 * (1 + next(8) as i64),
            _ => base,
        };
        let stamp = format!("@{date} +0000");
        fx = fx
            .env("GIT_COMMITTER_DATE", &stamp)
            .env("GIT_AUTHOR_DATE", &stamp);
        let id = String::from_utf8(fx.git_stdout(&args)).unwrap();
        commits.push(id.trim().to_owned());
        if i % 4 == 3 {
            let tag = format!("v{i}");
            if next(2) == 0 {
                fx = fx.git(["tag", &tag, &commits[i]]);
            } else {
                fx = fx.git(["tag", "-a", "-m", "t", &tag, &commits[i]]);
            }
        }
    }
    for b in 0..5 {
        let c = commits[next(commits.len())].clone();
        fx = fx.git(["update-ref", &format!("refs/heads/b{b}"), &c]);
    }
    let last = commits[commits.len() - 1].clone();
    fx = fx.git(["update-ref", "refs/heads/main", &last]);
    match graph {
        Graph::None => {}
        Graph::Full | Graph::Disabled => {
            fx = fx.git(["commit-graph", "write", "--reachable"]);
        }
        Graph::Partial => {}
        Graph::LevelsOnly => {
            fx = fx.git([
                "-c",
                "commitGraph.generationVersion=1",
                "commit-graph",
                "write",
                "--reachable",
            ]);
        }
        Graph::Split => {
            fx = fx.git(["commit-graph", "write", "--reachable", "--split"]);
        }
    }
    if matches!(graph, Graph::Disabled) {
        fx = fx.git(["config", "core.commitGraph", "false"]);
    }
    fx
}

fn run_all(seed: u64, graph: Graph) {
    let mut fx = skewed_history(seed, graph);
    if fx.is_skipped() {
        return;
    }
    let revs = String::from_utf8(fx.git_stdout(["rev-list", "--all"])).unwrap();
    let revs: Vec<&str> = revs.lines().collect();
    // Every commit on its own: the cut-off depends on the oldest argument.
    for rev in revs.iter().step_by(3) {
        for opts in [
            &["name-rev", "--tags"][..],
            &["name-rev"][..],
            &["name-rev", "--no-undefined", "--tags"][..],
            &["name-rev", "--always", "--tags"][..],
            &["name-rev", "--name-only", "--refs=refs/tags/v1*"][..],
            &["name-rev", "--tags", "--exclude=v1*"][..],
        ] {
            let mut args: Vec<&str> = opts.to_vec();
            args.push(rev);
            fx.compare(args).checks(Check::OUTPUT).read_only().run();
        }
        fx.compare(["describe", "--contains", rev])
            .checks(Check::OUTPUT)
            .read_only()
            .run();
        fx.compare(["describe", "--contains", "--all", rev])
            .checks(Check::OUTPUT)
            .read_only()
            .run();
    }
    // All commits at once, in the given order and reversed.
    let mut args = vec!["name-rev", "--tags"];
    args.extend(revs.iter().copied());
    fx.compare(&args).checks(Check::OUTPUT).read_only().run();
    let mut rev_args = vec!["name-rev"];
    rev_args.extend(revs.iter().rev().copied());
    fx.compare(&rev_args)
        .checks(Check::OUTPUT)
        .read_only()
        .run();
    // The listing forms.
    for opts in [
        &["name-rev", "--all"][..],
        &["name-rev", "--all", "--tags"][..],
        &["name-rev", "--all", "--refs=refs/heads/*"][..],
    ] {
        fx.compare(opts.to_vec())
            .checks(Check::OUTPUT)
            .normalize_stdout(sorted())
            .read_only()
            .run();
    }
    let stdin: String = revs.iter().map(|r| format!("{r}\n")).collect();
    for opts in [
        &["name-rev", "--annotate-stdin", "--tags"][..],
        &["name-rev", "--annotate-stdin", "--name-only", "--tags"][..],
        &["name-rev", "--annotate-stdin"][..],
    ] {
        fx.compare(opts.to_vec())
            .stdin(stdin.clone())
            .checks(Check::OUTPUT)
            .read_only()
            .run();
    }
}

#[test]
fn skewed_dates_without_graph() {
    for seed in 1..=8 {
        run_all(seed, Graph::None);
    }
}

#[test]
fn skewed_dates_with_graph() {
    for seed in 1..=8 {
        run_all(seed, Graph::Full);
    }
}

#[test]
fn skewed_dates_with_partial_graph() {
    for seed in 1..=16 {
        run_all(seed, Graph::Partial);
    }
}

#[test]
fn skewed_dates_with_levels_only_graph() {
    for seed in 1..=8 {
        run_all(seed, Graph::LevelsOnly);
    }
}

#[test]
fn skewed_dates_with_split_graph() {
    for seed in 1..=8 {
        run_all(seed, Graph::Split);
    }
}

#[test]
fn skewed_dates_with_graph_switched_off() {
    for seed in 1..=4 {
        run_all(seed, Graph::Disabled);
    }
}
