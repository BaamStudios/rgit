// SPDX-License-Identifier: MIT
//! `git stash -p` with the terminal question done by the caller: every
//! hunk is shown and stashed when the answer is `y`.
//! `cargo run -p rgit-lib --example stash_patch -- <dir>`.

use std::io::{BufRead, Write};
use std::process::ExitCode;

use rgit::{Repository, StashOptions};

fn main() -> ExitCode {
    let dir = std::env::args().nth(1).unwrap_or_else(|| ".".into());
    match run(&dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            for d in e.diagnostics() {
                eprintln!("{d}");
            }
            eprintln!("fatal: {e}");
            ExitCode::from(1)
        }
    }
}

fn run(dir: &str) -> rgit::Result<()> {
    let repo = Repository::open(dir)?;
    let options = StashOptions::new().message("picked hunks").patch(|hunk| {
        let mut out = std::io::stdout();
        if hunk.is_deletion() {
            let _ = write!(out, "{}: deleted. Stash the deletion [y,n]? ", hunk.path());
        } else {
            let _ = write!(
                out,
                "--- {}\n{}Stash this hunk [y,n]? ",
                hunk.path(),
                hunk.text()
            );
        }
        let _ = out.flush();
        let mut answer = String::new();
        let _ = std::io::stdin().lock().read_line(&mut answer);
        answer.trim_start().starts_with('y')
    });
    match repo.stash_push(options)? {
        Some(id) => println!("Saved working directory and index state as {id}"),
        None => println!("No local changes to save"),
    }
    Ok(())
}
