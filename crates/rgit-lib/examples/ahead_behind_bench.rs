// SPDX-License-Identifier: MIT
//! Times `ahead_behind_many` for the branches `<prefix>0` .. `<prefix><count-1>`
//! against one base, and `count_commits` for the base.
//!
//! `cargo run --release -p rgit-lib --example ahead_behind_bench -- <repo> <base> bb/ 1000`

use std::time::Instant;

use rgit::{CommitRange, OpenOptions};

fn main() -> rgit::Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let [path, base, prefix, count] = args.as_slice() else {
        eprintln!("usage: ahead_behind_bench <repo> <base> <branch prefix> <count>");
        return Ok(());
    };
    let Ok(count) = count.parse::<usize>() else {
        return Ok(());
    };
    let repo = OpenOptions::isolated().open(path)?;
    let tips: Vec<String> = (0..count).map(|i| format!("{prefix}{i}")).collect();
    let start = Instant::now();
    let result = repo.ahead_behind_many(base, &tips, None)?;
    println!(
        "ahead_behind_many: {} tips in {:?}",
        tips.len(),
        start.elapsed()
    );
    let (ahead, behind) = result
        .iter()
        .fold((0, 0), |(a, b), d| (a + d.ahead, b + d.behind));
    println!("sum ahead {ahead}, sum behind {behind}");
    let start = Instant::now();
    let one = repo.ahead_behind(&tips[0], base, None)?;
    println!("ahead_behind (one pair): {:?} -> {one:?}", start.elapsed());
    let start = Instant::now();
    let n = repo.count_commits(&CommitRange::new().rev(base), &[] as &[&str], None)?;
    println!("count_commits({base}): {n} in {:?}", start.elapsed());
    Ok(())
}
