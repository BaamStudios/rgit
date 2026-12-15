// SPDX-License-Identifier: MIT
//! The last commit of every entry of a directory, like a forge shows it
//! next to a file listing.
//!
//! ```text
//! cargo run -p rgit-lib --example last_commits -- <repo> [<rev> [<dir> [<seconds>]]]
//! ```
//!
//! Prints `<commit> <name>` per entry (`-` for an entry the time budget
//! left unsettled) and the number of walked commits on standard error.

use std::process::ExitCode;
use std::time::Duration;

use rgit::{LastCommitOptions, OpenOptions};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(path) = args.first() else {
        eprintln!("usage: last_commits <repo> [<rev> [<dir> [<seconds>]]]");
        return ExitCode::from(129);
    };
    let rev = args.get(1).map_or("HEAD", String::as_str);
    let dir = args.get(2).map_or("", String::as_str);
    let budget = args.get(3).and_then(|s| s.parse::<f64>().ok());
    match run(path, rev, dir, budget) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(128)
        }
    }
}

fn run(path: &str, rev: &str, dir: &str, budget: Option<f64>) -> rgit::Result<()> {
    let repo = OpenOptions::isolated().open(path)?;
    let commit = repo.rev_parse(rev)?;
    let mut options = LastCommitOptions::new();
    if let Some(seconds) = budget {
        options = options.time_budget(Duration::from_secs_f64(seconds));
    }
    let last = repo.last_commits(&commit, dir, options)?;
    for entry in &last.entries {
        match entry.commit {
            Some(id) => println!("{id} {}", entry.name),
            None => println!("- {}", entry.name),
        }
    }
    eprintln!(
        "{} entries, complete: {}, {} commits visited, {} tree pairs compared",
        last.entries.len(),
        last.complete,
        last.commits_visited,
        last.trees_compared
    );
    Ok(())
}
