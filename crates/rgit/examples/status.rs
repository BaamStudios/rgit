// SPDX-License-Identifier: MIT
//! Open the repository a directory lies in and print the current branch
//! and the status in the format of `git status --short --branch`.
//!
//! ```text
//! cargo run -p rgit --example status -- [<dir>]
//! ```
//!
//! The repository is found from `<dir>` (default: the current directory)
//! upwards, like the `git` command does. The user's configuration applies
//! (`OpenOptions::new`); see `OpenOptions::isolated` for a server.

use std::process::ExitCode;

use rgit::{Head, OpenOptions, Repository, StatusOptions};

fn main() -> ExitCode {
    let dir = std::env::args_os().nth(1).unwrap_or_else(|| ".".into());
    match run(&dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            // What git prints before the fatal line, then the message.
            for diagnostic in e.diagnostics() {
                eprintln!("{diagnostic}");
            }
            eprintln!("fatal: {e}");
            ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(128))
        }
    }
}

fn run(dir: &std::ffi::OsStr) -> rgit::Result<()> {
    let repo: Repository = OpenOptions::new().discover(dir)?;

    let status = repo.status(StatusOptions::new())?;
    match &status.head {
        Head::Detached(_) => println!("## HEAD (no branch)"),
        head if head.is_unborn() => {
            let branch = head.shorthand().unwrap_or_default();
            println!("## No commits yet on {branch}");
        }
        head => println!("## {}", head.shorthand().unwrap_or_default()),
    }
    for entry in &status.entries {
        let [x, y] = entry.code();
        println!("{}{} {}", x as char, y as char, entry.path);
    }

    // Warnings the git command would have printed on the way (an
    // unreadable ignore file, a damaged copy of an object, ...).
    for diagnostic in repo.take_diagnostics() {
        eprintln!("{diagnostic}");
    }
    Ok(())
}
