// SPDX-License-Identifier: MIT
//! `git sparse-checkout set <dirs>` followed by `git sparse-checkout list`:
//! `cargo run -p rgit-lib --example sparse_checkout -- <dir> <cone-dir>...`.
//! Without directories it prints the current patterns.

use std::process::ExitCode;

use rgit::{Repository, SparseCheckoutOptions, SparsePatterns};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let dir = args.next().unwrap_or_else(|| ".".into());
    let dirs: Vec<String> = args.collect();
    match run(&dir, &dirs) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            for d in e.diagnostics() {
                eprintln!("{d}");
            }
            eprintln!("fatal: {e}");
            ExitCode::from(128)
        }
    }
}

fn run(dir: &str, dirs: &[String]) -> rgit::Result<()> {
    if !dirs.is_empty() {
        let repo = Repository::open(dir)?;
        repo.sparse_checkout_set(dirs, SparseCheckoutOptions::new())?;
        for d in repo.take_diagnostics() {
            eprintln!("{d}");
        }
    }
    // A new handle sees the new settings.
    let repo = Repository::open(dir)?;
    match repo.sparse_checkout_list()? {
        SparsePatterns::Cone(dirs) => dirs.iter().for_each(|d| println!("{d}")),
        SparsePatterns::Patterns(lines) => lines.iter().for_each(|l| println!("{l}")),
        _ => {}
    }
    Ok(())
}
