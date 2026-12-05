// SPDX-License-Identifier: MIT
//! Merge a branch into the current one and report the outcome, like
//! `git merge --no-edit <branch>`.
//!
//! ```text
//! cargo run -p rgit --example merge -- <branch> [<dir>]
//! ```
//!
//! On conflicts the merge stops with the conflicted paths listed; resolve
//! them, add them and run `git merge --continue` (or call
//! `Repository::continue_operation`).

use std::process::ExitCode;

use rgit::{MergeOptions, MergeOutcome, OpenOptions};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(branch) = args.next() else {
        eprintln!("usage: merge <branch> [<dir>]");
        return ExitCode::from(129);
    };
    let dir = args.next().unwrap_or_else(|| ".".into());
    match run(&branch.to_string_lossy(), &dir) {
        Ok(clean) => {
            if clean {
                ExitCode::SUCCESS
            } else {
                ExitCode::from(1)
            }
        }
        Err(e) => {
            eprintln!("fatal: {e}");
            ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(128))
        }
    }
}

fn run(branch: &str, dir: &std::ffi::OsStr) -> rgit::Result<bool> {
    let repo = OpenOptions::new().discover(dir)?;
    match repo.merge(branch, &MergeOptions::new())? {
        MergeOutcome::UpToDate => println!("Already up to date."),
        MergeOutcome::FastForward { from, to } => match from {
            Some(from) => println!("Fast-forward {from}..{to}"),
            None => println!("Fast-forward to {to}"),
        },
        MergeOutcome::Merged { commit } => println!("Merge made by the 'ort' strategy: {commit}"),
        MergeOutcome::Staged { tree } => println!("Staged the merged tree {tree}"),
        MergeOutcome::Conflicts { conflicts } => {
            for c in &conflicts {
                println!("CONFLICT: {}", c.path);
            }
            println!("Automatic merge failed; fix conflicts and then commit the result.");
            return Ok(false);
        }
        other => println!("{other:?}"),
    }
    Ok(true)
}
