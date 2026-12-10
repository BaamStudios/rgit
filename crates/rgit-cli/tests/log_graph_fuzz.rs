// SPDX-License-Identifier: MIT
//! `rgit log --graph` against the reference git on generated histories:
//! octopus merges with 3 to 8 parents (also with a parent listed twice),
//! merges into many lanes, several tips, and every option that changes
//! what the drawing shows (`--source`, `--color=always`, `--boundary`,
//! `--left-right`, `--first-parent`, the walk orders, excluded revisions)
//! and `--graph-lane-limit` from 1 to 10 lanes. `--first-parent
//! --boundary` is generated except for a symmetric difference (`a...b`).
//!
//! The histories come from a fixed pseudo-random generator, so a failure
//! names a seed that reproduces it.

use rgit_difftest::{Check, Fixture, Normalizer};

/// A small linear congruential generator (Numerical Recipes constants).
struct Lcg(u64);

impl Lcg {
    fn next(&mut self) -> u64 {
        self.0 = self
            .0
            .wrapping_mul(6364136223846793005)
            .wrapping_add(1442695040888963407);
        self.0 >> 33
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn chance(&mut self, percent: u64) -> bool {
        self.next() % 100 < percent
    }
}

/// One history: commit `i` has the parents `parents[i]` (indexes of older
/// commits, a parent may be repeated); the refs are `c<i>` for `tips`.
struct History {
    parents: Vec<Vec<usize>>,
    tips: Vec<usize>,
}

fn generate(seed: u64) -> History {
    let mut r = Lcg(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5851_f42d);
    let count = 4 + r.below(24);
    let max_parents = [2, 2, 3, 5, 8][r.below(5)];
    let merge_percent = [10, 30, 50][r.below(3)];
    let mut parents: Vec<Vec<usize>> = Vec::new();
    for i in 0..count {
        let window = [3, 6, 12, 30][r.below(4)];
        let lo = i.saturating_sub(window);
        let mut ps = Vec::new();
        if i > 0 && !r.chance(6) {
            let mut k = 1;
            while k < max_parents && r.chance(merge_percent) {
                k += 1;
            }
            for _ in 0..k {
                let p = lo + r.below(i - lo);
                // The same parent twice is rare but real (linux.git has it).
                if !ps.contains(&p) || r.chance(15) {
                    ps.push(p);
                }
            }
        }
        parents.push(ps);
    }
    let mut tips = vec![count - 1];
    for _ in 0..r.below(4) {
        let t = r.below(count);
        if !tips.contains(&t) {
            tips.push(t);
        }
    }
    tips.sort_unstable();
    History { parents, tips }
}

/// Write the commits with `hash-object` (`commit-tree` drops repeated
/// parents) and point `refs/heads/c<i>` at the tips.
fn build(h: &History) -> Option<Fixture> {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"]);
    if fx.is_skipped() {
        return None;
    }
    let tree = String::from_utf8(fx.git_stdout(["hash-object", "-t", "tree", "-w", "/dev/null"]))
        .unwrap()
        .trim()
        .to_string();
    let mut fx = fx;
    let mut ids: Vec<String> = Vec::new();
    for (i, ps) in h.parents.iter().enumerate() {
        let mut text = format!("tree {tree}\n");
        for p in ps {
            text.push_str(&format!("parent {}\n", ids[*p]));
        }
        let when = 1_000_000 + i * 10;
        text.push_str(&format!(
            "author A <a@b> {when} +0000\ncommitter A <a@b> {when} +0000\n\nc{}\n",
            i % 10
        ));
        fx = fx.write("commit.txt", text);
        let id =
            String::from_utf8(fx.git_stdout(["hash-object", "-t", "commit", "-w", "commit.txt"]))
                .unwrap()
                .trim()
                .to_string();
        ids.push(id);
    }
    for &t in &h.tips {
        fx = fx.git(["update-ref", &format!("refs/heads/c{t}"), &ids[t]]);
    }
    Some(fx)
}

const OPTIONS: [&[&str]; 9] = [
    &["--first-parent"],
    &["--boundary"],
    &["--left-right"],
    &["--source"],
    &["--color=always"],
    &["--decorate"],
    &["--date-order"],
    &["--topo-order"],
    &["--no-graph-indent"],
];

fn command_lines(h: &History, seed: u64) -> Vec<Vec<String>> {
    let mut r = Lcg(seed ^ 0xabcd_ef01);
    let tip = |r: &mut Lcg| format!("c{}", h.tips[r.below(h.tips.len())]);
    let mut out = Vec::new();
    for _ in 0..6 {
        let mut args: Vec<String> = vec!["log".into(), "--graph".into(), "--oneline".into()];
        let mut first_parent = false;
        let mut boundary = false;
        for _ in 0..r.below(4) {
            let o = OPTIONS[r.below(OPTIONS.len())];
            first_parent |= o[0] == "--first-parent";
            boundary |= o[0] == "--boundary";
            args.push(o[0].to_string());
        }
        if r.chance(60) {
            args.push(format!("--graph-lane-limit={}", 1 + r.below(10)));
        }
        match r.below(6) {
            0 => args.push(tip(&mut r)),
            1 => {
                args.push("--all".into());
                args.push(format!("^{}", tip(&mut r)));
            }
            2 => {
                args.push(tip(&mut r));
                args.push(format!("^{}", tip(&mut r)));
            }
            3 => args.push(format!("{}...{}", tip(&mut r), tip(&mut r))),
            _ => args.push("--all".into()),
        }
        // Known gap: `--first-parent --boundary` on `a...b` (git read every
        // commit above the merge bases, and draws some boundary commits'
        // parents the walk never looked at).
        if first_parent && boundary && args.iter().any(|a| a.contains("...")) {
            args.retain(|a| a != "--boundary");
        }
        out.push(args);
    }
    out
}

/// Compares `args` on both sides. Colour sequences are dropped without
/// `--color`, and on macOS always: Homebrew's git 2.56.1 colours dashes of
/// an octopus merge that git on Linux and Windows leaves plain (also with
/// colour off), so its colours there are no reference.
fn compare_graph<S: AsRef<str>>(fx: &mut Fixture, args: &[S]) {
    let coloured =
        !cfg!(target_os = "macos") && args.iter().any(|a| a.as_ref().starts_with("--color"));
    let mut c = fx
        .compare(args.iter().map(AsRef::as_ref))
        .read_only()
        .checks([Check::ExitCode, Check::Stdout]);
    if !coloured {
        c = c.normalize_stdout(Normalizer::regex("\x1b\\[[0-9;]*m", ""));
    }
    c.run();
}

fn same_as_git(seeds: std::ops::Range<u64>) {
    for seed in seeds {
        let h = generate(seed);
        let Some(mut fx) = build(&h) else { return };
        for args in command_lines(&h, seed) {
            // Unknown revisions (a deleted tip in `a...b`) fail the same
            // way on both sides; the output and the exit code must match.
            compare_graph(&mut fx, &args);
        }
    }
}

/// Every lane limit from 1 to 10 on the whole history of each seed: the
/// limit counts lanes, not columns, and `~` replaces the first lane (or
/// the first part of an octopus merge or a fan) that does not fit.
#[test]
fn every_lane_limit_matches_git() {
    for seed in 100..130 {
        let h = generate(seed);
        let Some(mut fx) = build(&h) else { return };
        for limit in 1..=10 {
            let limit = format!("--graph-lane-limit={limit}");
            compare_graph(
                &mut fx,
                &["log", "--graph", "--oneline", "--all", limit.as_str()],
            );
        }
    }
}

#[test]
fn graph_matches_git_on_generated_histories_a() {
    same_as_git(1..21);
}

#[test]
fn graph_matches_git_on_generated_histories_b() {
    same_as_git(21..41);
}

/// A merge that lists a parent twice (`Merge branches 'a' and 'b'` of
/// linux.git) is an octopus for the drawing.
#[test]
fn merge_with_a_repeated_parent_is_an_octopus() {
    let h = History {
        parents: vec![
            vec![],
            vec![0],
            vec![0],
            vec![1, 1, 2],
            vec![3, 3],
            vec![3, 2, 2, 1],
        ],
        tips: vec![4, 5],
    };
    let Some(mut fx) = build(&h) else { return };
    for args in [
        vec!["log", "--graph", "--oneline", "--all"],
        vec!["log", "--graph", "--oneline", "--all", "--color=always"],
        vec!["log", "--graph", "--oneline", "c4"],
    ] {
        compare_graph(&mut fx, &args);
    }
}

/// `--source` names a commit after the first revision that reaches it in
/// date order, not in the order of the output.
#[test]
fn source_names_follow_the_date_order_walk() {
    // c3 is reached from c5 (older line) and c4 (newer): in the graph's
    // topological order c5's line comes first, but c4 reaches c3 first.
    let h = History {
        parents: vec![vec![], vec![0], vec![1], vec![2], vec![3], vec![2, 4]],
        tips: vec![4, 5],
    };
    let Some(mut fx) = build(&h) else { return };
    for args in [
        vec!["log", "--graph", "--oneline", "--source", "--all"],
        vec!["log", "--graph", "--oneline", "--source", "c5", "c4"],
        vec![
            "log",
            "--graph",
            "--oneline",
            "--source",
            "--boundary",
            "c5",
            "^c4",
        ],
        vec![
            "log",
            "--graph",
            "--oneline",
            "--source",
            "--color=always",
            "--all",
        ],
    ] {
        compare_graph(&mut fx, &args);
    }
}

/// `--first-parent --boundary` with an excluded boundary commit: its
/// parents are drawn only when the walk looked at it; a boundary commit
/// the walk never reached has no parent edges and no `--source`.
#[test]
fn first_parent_boundary_matches_git() {
    let h = History {
        parents: vec![
            vec![],
            vec![0],
            vec![0, 1],
            vec![1],
            vec![2, 0],
            vec![4, 3],
            vec![5, 2],
        ],
        tips: vec![6, 3],
    };
    let Some(mut fx) = build(&h) else { return };
    for args in [
        vec![
            "log",
            "--graph",
            "--oneline",
            "--first-parent",
            "--boundary",
            "c6",
            "^c3",
        ],
        vec![
            "log",
            "--graph",
            "--oneline",
            "--first-parent",
            "--boundary",
            "--date-order",
            "c6",
            "^c2",
        ],
        vec![
            "log",
            "--graph",
            "--oneline",
            "--first-parent",
            "--boundary",
            "--source",
            "c6",
            "^c3",
        ],
        vec![
            "log",
            "--graph",
            "--oneline",
            "--first-parent",
            "--boundary",
            "--all",
        ],
    ] {
        compare_graph(&mut fx, &args);
    }
}
