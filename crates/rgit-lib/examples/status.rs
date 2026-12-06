// SPDX-License-Identifier: MIT
//! Open the repository a directory lies in and print the current branch
//! and the status in the format of `git status --short --branch`, with
//! renames, the upstream and the operation in progress.
//!
//! ```text
//! cargo run -p rgit-lib --example status -- [<dir>]
//! ```
//!
//! The repository is found from `<dir>` (default: the current directory)
//! upwards, like the `git` command does. The user's configuration applies
//! (`OpenOptions::new`); see `OpenOptions::isolated` for a server.

use std::process::ExitCode;

use rgit::{AheadBehind, Head, InProgress, OpenOptions, Renames, Repository, StatusOptions};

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

    // Renames as `git status` finds them (`status.renames`).
    let status = repo.status(StatusOptions::new().renames(Renames::FromConfig))?;
    let mut branch = match &status.head {
        Head::Detached(_) => "HEAD (no branch)".to_string(),
        head if head.is_unborn() => {
            format!("No commits yet on {}", head.shorthand().unwrap_or_default())
        }
        head => head.shorthand().unwrap_or_default().to_string(),
    };
    if let Some(up) = status.upstream() {
        branch.push_str(&format!("...{}", up.shorthand));
        match up.ahead_behind {
            AheadBehind::Gone => branch.push_str(" [gone]"),
            AheadBehind::Counts {
                ahead: 0,
                behind: 0,
            } => {}
            AheadBehind::Counts { ahead, behind: 0 } => {
                branch.push_str(&format!(" [ahead {ahead}]"))
            }
            AheadBehind::Counts { ahead: 0, behind } => {
                branch.push_str(&format!(" [behind {behind}]"));
            }
            AheadBehind::Counts { ahead, behind } => {
                branch.push_str(&format!(" [ahead {ahead}, behind {behind}]"));
            }
            _ => branch.push_str(" [different]"),
        }
    }
    println!("## {branch}");
    for entry in &status.entries {
        let [x, y] = entry.code();
        match entry.source.as_ref().or(entry.worktree_source.as_ref()) {
            Some(from) => println!("{}{} {} -> {}", x as char, y as char, from.path, entry.path),
            None => println!("{}{} {}", x as char, y as char, entry.path),
        }
    }
    match status.operation() {
        Some(InProgress::Merge) => eprintln!("(merging)"),
        Some(InProgress::Rebase(r)) => eprintln!("(rebasing, {} commands left)", r.todo.len()),
        Some(other) => eprintln!("({other:?})"),
        None => {}
    }

    // Warnings the git command would have printed on the way (an
    // unreadable ignore file, a damaged copy of an object, ...).
    for diagnostic in repo.take_diagnostics() {
        eprintln!("{diagnostic}");
    }
    Ok(())
}
