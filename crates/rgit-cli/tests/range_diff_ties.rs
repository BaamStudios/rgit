// SPDX-License-Identifier: MIT
//! Differential test of the commit pairing of `rgit range-diff` on generated
//! tie-heavy series (small files with few distinct lines, empty commits,
//! duplicated, reordered and tweaked commits) against the reference git,
//! for several creation factors and the one-sided variants. See rgit #615.

use rgit_difftest::Fixture;

/// A small deterministic generator (splitmix64).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    fn range(&mut self, lo: usize, hi: usize) -> usize {
        lo + self.below(hi - lo + 1)
    }

    fn chance(&mut self, percent: usize) -> bool {
        self.below(100) < percent
    }
}

type Files = Vec<Vec<u8>>;

fn mutate(rng: &mut Rng, files: &Files, vals: &[u8]) -> Files {
    let mut out = files.clone();
    for _ in 0..rng.range(1, 2) {
        let f = rng.below(out.len());
        let i = rng.below(out[f].len());
        let old = out[f][i];
        let others: Vec<u8> = vals.iter().copied().filter(|&v| v != old).collect();
        out[f][i] = others[rng.below(others.len())];
    }
    out
}

/// One commit of a series: `None` is an empty commit.
type Item = Option<Files>;

fn series(rng: &mut Rng, start: &Files, vals: &[u8], n: usize) -> Vec<Item> {
    let mut cur = start.clone();
    let mut out = Vec::new();
    for _ in 0..n {
        if rng.chance(10) {
            out.push(None);
        } else {
            cur = mutate(rng, &cur, vals);
            out.push(Some(cur.clone()));
        }
    }
    out
}

fn write_files(fx: Fixture, files: &Files) -> Fixture {
    let mut fx = fx;
    for (i, f) in files.iter().enumerate() {
        let text: Vec<u8> = f.iter().flat_map(|&c| [c, b'\n']).collect();
        fx = fx.write(format!("f{i}"), text);
    }
    fx
}

fn build(mut fx: Fixture, branch: &str, files: &Files, items: &[Item], msgs: &[String]) -> Fixture {
    fx = fx.git(["checkout", "-q", "-b", branch, "base"]);
    fx = write_files(fx, files);
    for (item, msg) in items.iter().zip(msgs) {
        fx = fx.tick();
        if let Some(state) = item {
            fx = write_files(fx, state).git(["add", "."]);
        }
        fx = fx.git(["commit", "-q", "--allow-empty", "-m", msg]);
    }
    fx
}

/// The repository for `seed`, with the branches `base`, `L` and `R`.
fn generate(seed: u64) -> Fixture {
    let mut rng = Rng(seed);
    let nfiles = rng.range(1, 3);
    let nlines = rng.range(4, 12);
    let vals = &b"ABCD"[..rng.range(2, 4)];
    let files: Files = (0..nfiles)
        .map(|_| (0..nlines).map(|_| vals[rng.below(vals.len())]).collect())
        .collect();
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return fx;
    }
    fx = write_files(fx, &files).git(["add", "."]).tick();
    fx = fx
        .git(["commit", "-q", "-m", "base"])
        .git(["branch", "base"]);

    let nleft = rng.range(0, 5);
    let left = series(&mut rng, &files, vals, nleft);
    let mode = rng.below(5);
    let mut right: Vec<Item> = match mode {
        0 => {
            let n = rng.range(0, 5);
            series(&mut rng, &files, vals, n)
        }
        _ => {
            let mut r = left.clone();
            match mode {
                1 => {}
                2 if !r.is_empty() => {
                    let pick = r[rng.below(r.len())].clone();
                    r.insert(rng.below(r.len() + 1), pick);
                }
                3 => {
                    for i in (1..r.len()).rev() {
                        r.swap(i, rng.below(i + 1));
                    }
                }
                4 if !r.is_empty() => {
                    let i = rng.below(r.len());
                    let base = r[i].clone().unwrap_or_else(|| files.clone());
                    r[i] = Some(mutate(&mut rng, &base, vals));
                }
                _ => {}
            }
            r
        }
    };
    if rng.chance(30) && !right.is_empty() {
        right.remove(rng.below(right.len()));
    }
    if rng.chance(30) {
        let extra = if rng.chance(50) {
            None
        } else {
            Some(mutate(&mut rng, &files, vals))
        };
        right.insert(rng.below(right.len() + 1), extra);
    }
    let same_msgs = rng.chance(50);
    let lm: Vec<String> = (0..left.len()).map(|i| format!("c{i}")).collect();
    let rm: Vec<String> = (0..right.len())
        .map(|i| {
            if same_msgs && i < lm.len() {
                lm[i].clone()
            } else {
                format!("d{i}")
            }
        })
        .collect();
    fx = build(fx, "L", &files, &left, &lm);
    fx = fx.git(["checkout", "-q", "main"]);
    build(fx, "R", &files, &right, &rm)
}

#[test]
fn pairing_matches_git_on_tie_heavy_series() {
    for seed in 0..40 {
        let mut fx = generate(seed);
        if fx.is_skipped() {
            return;
        }
        for cf in ["0", "40", "80", "100", "130", "160", "250"] {
            let cf = format!("--creation-factor={cf}");
            for extra in [&[][..], &["--left-only"][..], &["--right-only"][..]] {
                let mut args = vec!["range-diff".to_string(), cf.clone()];
                args.extend(extra.iter().map(|s| s.to_string()));
                args.extend(["base..L".to_string(), "base..R".to_string()]);
                fx.compare(args).output_only().run();
            }
        }
    }
}

#[test]
fn identical_empty_commits_are_paired() {
    let fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q", "-b", "main"]);
    if fx.is_skipped() {
        return;
    }
    let mut fx = fx
        .write("f", "a\n")
        .git(["add", "."])
        .tick()
        .git(["commit", "-q", "-m", "base"])
        .git(["branch", "base"]);
    for (branch, msgs) in [("L", ["e1", "e2"]), ("R", ["e1", "e2"])] {
        fx = fx.git(["checkout", "-q", "-b", branch, "base"]);
        for m in msgs {
            fx = fx.tick().git(["commit", "-q", "--allow-empty", "-m", m]);
        }
    }
    fx.compare(["range-diff", "base..L", "base..R"])
        .output_only()
        .run();
}

#[test]
fn same_object_on_both_sides_is_not_a_range() {
    let mut fx = generate(3);
    if fx.is_skipped() {
        return;
    }
    for args in [
        vec!["range-diff", "L..L", "R..R"],
        vec!["range-diff", "base..base", "base..R"],
        vec!["range-diff", "L..L", "--", "x"],
    ] {
        fx.compare(args).output_only().run();
    }
}
