// SPDX-License-Identifier: MIT
//! The similarity scores of rename, copy and break detection against the
//! reference git over a generated corpus of file pairs (issue #973).
//!
//! git does not compare lines exactly: it reduces every piece of a file
//! (up to a newline or 64 bytes) to one of 107927 buckets and adds up the
//! pieces of a bucket. Files with many distinct pieces therefore score
//! slightly higher than an exact comparison, and one point off in the
//! printed percentage is the usual symptom. The corpus has enough pairs
//! and enough large files that such collisions occur.

use rgit_difftest::Fixture;

/// A small deterministic generator (xorshift64*).
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 >> 12;
        self.0 ^= self.0 << 25;
        self.0 ^= self.0 >> 27;
        self.0.wrapping_mul(0x2545_f491_4f6c_dd1d)
    }

    fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

const WORDS: [&str; 10] = [
    "foo",
    "bar",
    "int x;",
    "return 0;",
    "}",
    "{",
    "    if (a) {",
    "hello world",
    "\t\tfoo(bar);",
    "",
];

/// The contents of a file of one of several kinds.
fn generate(rng: &mut Rng) -> Vec<u8> {
    let kind = rng.below(8);
    let n = [1, 2, 3, 5, 10, 30, 100, 300, 800][rng.below(9) as usize];
    if kind == 0 {
        let len = 10 + rng.below(3000);
        let alphabet = [0u8, 1, 2, 10, 65, 66, 67, 200];
        return (0..len).map(|_| alphabet[rng.below(8) as usize]).collect();
    }
    let mut lines: Vec<String> = (0..n)
        .map(|_| match kind {
            1 => WORDS[rng.below(4) as usize].to_string(),
            2 => (0..1 + rng.below(300))
                .map(|_| char::from(b'a' + rng.below(4) as u8))
                .collect(),
            _ => format!("{}{}", WORDS[rng.below(10) as usize], rng.below(50)),
        })
        .collect();
    if kind == 3 {
        for l in &mut lines {
            l.push('\r');
        }
    }
    if kind == 4 {
        for l in &mut lines {
            if rng.below(2) == 0 {
                l.push('\r');
            }
        }
    }
    let mut out = lines.join("\n").into_bytes();
    out.push(b'\n');
    if rng.below(5) == 0 {
        out.pop();
    }
    out
}

/// A copy of `data` with about `permille / 1000` of the bytes changed.
fn mutate(rng: &mut Rng, data: &[u8]) -> Vec<u8> {
    let permille = [0, 20, 100, 300, 600][rng.below(5) as usize];
    let mut out = Vec::with_capacity(data.len() + 16);
    for &b in data {
        let x = rng.below(1000);
        if x < permille / 3 {
            continue;
        }
        if x < permille * 2 / 3 {
            out.push(b'a' + rng.below(4) as u8);
            continue;
        }
        out.push(b);
        if x >= 1000 - permille / 3 {
            out.push(b'a' + rng.below(4) as u8);
        }
    }
    if rng.below(5) == 0 {
        let crlf: Vec<u8> = out
            .iter()
            .flat_map(|&b| {
                if b == b'\n' {
                    vec![b'\r', b'\n']
                } else {
                    vec![b]
                }
            })
            .collect();
        out = crlf;
    }
    out
}

fn fixture(seed: u64, pairs: usize) -> Fixture {
    let mut rng = Rng(seed);
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"]);
    let mut new = Vec::new();
    for i in 0..pairs {
        let old = generate(&mut rng);
        let changed = if rng.below(10) == 0 {
            generate(&mut rng)
        } else {
            mutate(&mut rng, &old)
        };
        fx = fx.write(format!("old/f{i:03}"), &old);
        new.push((format!("new/g{i:03}"), changed));
    }
    fx = fx
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "first"])
        .git(["tag", "v1"])
        .tick()
        .git(["rm", "-rq", "old"]);
    for (name, data) in new {
        fx = fx.write(name, data);
    }
    fx.git(["add", "-A"]).git(["commit", "-q", "-m", "second"])
}

#[test]
fn scores_match_git_over_generated_pairs() {
    for (seed, pairs) in [(1, 150), (2, 150), (3, 150)] {
        let mut fx = fixture(seed, pairs);
        for opts in [
            &["-M"][..],
            &["-M1%"],
            &["-M30%"],
            &["-C"],
            &["-C", "--find-copies-harder", "-M20%"],
            &["-B", "-M"],
            &["-B20%/30%", "-M1%"],
            &["-M", "--stat"],
            &["-M", "--summary"],
            &["-M", "--name-status"],
            &["-M", "-p", "--stat", "--summary"],
        ] {
            let mut argv = vec!["diff-tree", "-r", "-l0"];
            argv.extend_from_slice(opts);
            argv.extend_from_slice(&["v1", "HEAD"]);
            fx.compare(&argv).output_only().run();
        }
    }
}

/// The experiment that found the bucket function: two different lines
/// that git cannot tell apart.
#[test]
fn colliding_lines_score_like_git() {
    // The character at index 2 is lowered by 2 and the last one raised by
    // 1; both land in the same bucket.
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("x", "\t\tfoo(bar);4\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "a"])
        .git(["tag", "v1"])
        .tick()
        .remove("x")
        .write("y", "\t\tdoo(bar);5\n")
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "b"]);
    for opts in [&["-M"][..], &["-M99%"], &["-M100%"], &["-M", "--stat"]] {
        let mut argv = vec!["diff-tree", "-r"];
        argv.extend_from_slice(opts);
        argv.extend_from_slice(&["v1", "HEAD"]);
        fx.compare(&argv).output_only().run();
    }
}

/// A few base texts and small edits of them: many sources and
/// destinations with equal scores, exact duplicates, files that stay
/// (modified or not) and files that go.
fn tie_fixture(seed: u64) -> Fixture {
    let mut rng = Rng(seed);
    let bases: Vec<Vec<String>> = (0..5)
        .map(|b| (0..30).map(|i| format!("base {b} line {i}\n")).collect())
        .collect();
    let variant = |rng: &mut Rng| -> String {
        let mut l = bases[rng.below(5) as usize].clone();
        for _ in 0..rng.below(4) * 3 {
            let i = rng.below(30) as usize;
            l[i] = format!("edit {}\n", rng.below(3));
        }
        l.concat()
    };
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"]);
    let n = 12 + rng.below(10) as usize;
    let mut next = Vec::new();
    for i in 0..n {
        fx = fx.write(format!("old/f{i:02}"), variant(&mut rng));
        // A file stays (maybe changed), goes, or both.
        match rng.below(3) {
            0 => next.push((format!("old/f{i:02}"), Some(variant(&mut rng)))),
            1 => next.push((format!("old/f{i:02}"), None)),
            _ => {}
        }
    }
    fx = fx
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "first"])
        .git(["tag", "v1"])
        .tick();
    // Stayers: the file is rewritten (or kept as it was, when `None`).
    for (name, data) in next {
        if let Some(d) = data {
            fx = fx.write(name, d);
        }
    }
    let gone = 2 + rng.below(6);
    for i in 0..n as u64 {
        if rng.below(10) < gone {
            fx = fx.remove_if_present(format!("old/f{i:02}"));
        }
    }
    for j in 0..(6 + rng.below(10)) {
        fx = fx.write(format!("new/g{j:02}"), variant(&mut rng));
    }
    fx.git(["add", "-A"]).git(["commit", "-q", "-m", "second"])
}

/// The seeds of the tie corpus (`TIE_SEEDS=a..b` widens it for a search).
fn tie_seeds() -> std::ops::RangeInclusive<u64> {
    std::env::var("TIE_SEEDS")
        .ok()
        .and_then(|v| {
            let (a, b) = v.split_once("..")?;
            Some(a.parse().ok()?..=b.parse().ok()?)
        })
        .unwrap_or(1..=60)
}

#[test]
fn ties_pair_like_git() {
    for seed in tie_seeds() {
        let mut fx = tie_fixture(seed);
        for opts in [
            &["-M"][..],
            &["-M1%"],
            &["-C"],
            &["-C", "-M1%"],
            &["-C", "--find-copies-harder"],
            &["-C", "--find-copies-harder", "-M20%"],
            &["-B", "-M"],
            &["-B", "-C"],
            &["-B", "-M", "-C"],
            &["-B", "-C", "--find-copies-harder"],
            &["-B20%/30%", "-M1%", "-C"],
            &["-B", "-M", "-C", "-C", "-M30%"],
        ] {
            let mut argv = vec!["diff-tree", "-r", "-l0"];
            argv.extend_from_slice(opts);
            argv.extend_from_slice(&["v1", "HEAD"]);
            if std::env::var_os("TIE_EXPLORE").is_some() {
                let hit = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    fx.compare(&argv).output_only().run();
                }));
                if hit.is_err() {
                    println!("TIEFAIL seed {seed} {opts:?}");
                }
            } else {
                fx.compare(&argv).output_only().run();
            }
        }
    }
}

fn lines(prefix: &str, n: usize) -> String {
    (1..=n).map(|j| format!("{prefix} line {j}\n")).collect()
}

/// A bare `-M` or `-C` (and a score of 0) after an option with a score
/// sets the default score again.
#[test]
fn bare_rename_options_reset_the_score() {
    let base = lines("T", 60);
    let near = base
        .replace("line 7\n", "LINE 7\n")
        .replace("line 8\n", "LINE 8\n");
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("old", &base)
        .write("keep", lines("K", 60))
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "a"])
        .git(["tag", "v1"])
        .tick()
        .remove("old")
        .write("weak", base.replace("line 1", "x").replace("line 2", "y"))
        .write("near", near)
        .git(["add", "-A"])
        .git(["commit", "-q", "-m", "b"]);
    for opts in [
        &["-M1%", "-M"][..],
        &["-M1%", "--find-renames"],
        &["-M90%", "-C"],
        &["-C1%", "-M"],
        &["-M1%", "--find-copies"],
        &["-C90%", "-C"],
        &["-M0"],
        &["-M1%", "-M0"],
        &["-M90%", "-C", "-M1%"],
    ] {
        let mut argv = vec!["diff-tree", "-r", "-l0"];
        argv.extend_from_slice(opts);
        argv.extend_from_slice(&["v1", "HEAD"]);
        fx.compare(&argv).output_only().run();
    }
}

/// A broken pair takes a copy of another file whatever its own
/// dissimilarity is: the copy replaces the pair in the output.
#[test]
fn broken_pair_takes_a_copy() {
    for source in ["small", "big", "same", "gone"] {
        let mut fx = Fixture::new()
            .rgit(env!("CARGO_BIN_EXE_rgit"))
            .git(["init", "-q"])
            .write("x", lines("X", 150))
            .write("y", lines("Y", 100))
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", "a"])
            .git(["tag", "v1"])
            .tick()
            .write("y", format!("{}{}", lines("Y", 80), lines("X", 150)));
        fx = match source {
            "small" => fx.write("x", lines("X", 150).replace("line 1\n", "line ONE\n")),
            "big" => fx.write("x", lines("Z", 100)),
            "gone" => fx.remove("x"),
            _ => fx,
        };
        fx = fx.git(["add", "-A"]).git(["commit", "-q", "-m", "b"]);
        for opts in [
            &["-C"][..],
            &["-B", "-C"],
            &["-B20%/30%", "-C"],
            &["-B20%/90%", "-M"],
            &["-B", "-M"],
            &["-B20%/10%", "-C"],
        ] {
            let mut argv = vec!["diff-tree", "-r", "-l0"];
            argv.extend_from_slice(opts);
            argv.extend_from_slice(&["v1", "HEAD"]);
            fx.compare(&argv).output_only().run();
        }
    }
}

/// Sources that go with equal scores while a broken pair is around: the
/// candidate slots still hold the sources of exact renames and the old
/// half of the broken pair ranks above an equal score.
#[test]
fn ties_with_a_broken_pair_and_exact_renames() {
    for exact in 0..4 {
        let mut fx = Fixture::new()
            .rgit(env!("CARGO_BIN_EXE_rgit"))
            .git(["init", "-q"]);
        for n in ["b3", "b9", "ba", "bb"] {
            fx = fx.write(n, lines("T", 60));
        }
        fx = fx.write("b6", lines("U", 60));
        for i in 1..=exact {
            fx = fx.write(format!("a{i}"), lines(&format!("E{i}"), 60));
        }
        fx = fx
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", "a"])
            .git(["tag", "v1"])
            .tick()
            .git(["rm", "-rq", "."]);
        let near = lines("T", 60)
            .replace("line 7\n", "LINE 7\n")
            .replace("line 8\n", "LINE 8\n");
        fx = fx.write("b6", &near).write("b7", &near);
        for i in 1..=exact {
            fx = fx.write(format!("xa{i}"), lines(&format!("E{i}"), 60));
        }
        let mut fx = fx.git(["add", "-A"]).git(["commit", "-q", "-m", "b"]);
        for opts in [&["-B", "-M"][..], &["-B", "-C"]] {
            let mut argv = vec!["diff-tree", "-r", "-l0"];
            argv.extend_from_slice(opts);
            argv.extend_from_slice(&["v1", "HEAD"]);
            fx.compare(&argv).output_only().run();
        }
    }
}

/// A new file that is a half copy of several unchanged files with the same
/// score (issue #624, the `Cargo.toml` files of a workspace): the source
/// with `--find-copies-harder` is the same as git's.
#[test]
fn copies_harder_picks_the_same_source_among_equals() {
    for n in [2usize, 3, 5, 8, 12] {
        let mut fx = Fixture::new()
            .rgit(env!("CARGO_BIN_EXE_rgit"))
            .git(["init", "-q"]);
        for i in 0..n {
            fx = fx.write(format!("crates/c{i:02}/Cargo.toml"), lines("[package]", 20));
        }
        fx = fx
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", "a"])
            .tick()
            .write(
                "crates/new/Cargo.toml",
                format!("{}{}", lines("[package]", 10), lines("[extra]", 10)),
            )
            .git(["add", "-A"])
            .git(["commit", "-q", "-m", "b"]);
        for argv in [
            &["diff-tree", "-r", "-C", "-C", "HEAD"][..],
            &["diff-tree", "-r", "-C", "--find-copies-harder", "HEAD"],
            &["diff-tree", "-r", "-C", "-C", "-M30%", "HEAD"],
            &["diff-tree", "-r", "-B", "-C", "-C", "HEAD"],
        ] {
            fx.compare(argv).output_only().run();
        }
    }
}
