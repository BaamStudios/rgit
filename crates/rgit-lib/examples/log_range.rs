// SPDX-License-Identifier: MIT
//! Print the history of a range, one line per commit, like
//! `git log --oneline --first-parent <range>`.
//!
//! ```text
//! cargo run -p rgit-lib --example log_range -- <repository> [<range>] [<max-count>]
//! cargo run -p rgit-lib --example log_range -- . v1.0..main 20
//! ```
//!
//! `<range>` is any revision argument `git log` takes (`main`, `^v1.0`,
//! `v1.0..main`, `a...b`); without one the history of `HEAD` is shown.

use std::process::ExitCode;

use rgit::{LogOptions, Repository};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: log_range <repository> [<range>] [<max-count>]");
        return ExitCode::from(129);
    };
    let range = args.next();
    let max_count = args.next().and_then(|n| n.to_str()?.parse::<usize>().ok());

    let result = (|| -> rgit::Result<()> {
        let repo = Repository::open(&path)?;
        let mut options = LogOptions::new().first_parent(true);
        if let Some(range) = &range {
            options = options.rev(range.as_encoded_bytes());
        }
        if let Some(n) = max_count {
            options = options.max_count(n);
        }
        // The walk is lazy: commits are read as the loop asks for them.
        for commit in repo.log(options)? {
            let commit = commit?;
            println!("{:.7} {}", commit.id, commit.summary());
        }
        Ok(())
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fatal: {e}");
            ExitCode::from(128)
        }
    }
}
