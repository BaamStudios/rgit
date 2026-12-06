// SPDX-License-Identifier: MIT
//! Rebase the current branch onto `<upstream>` with the repository's
//! hooks, like `git rebase <upstream>`, or go on with the operation in
//! progress, like `git <operation> --continue`.
//!
//! ```text
//! cargo run -p rgit --example rebase -- <upstream> [<dir>]
//! cargo run -p rgit --example rebase -- --continue [<dir>]
//! ```
//!
//! The notes of the rewritten commits are copied as `notes.rewriteRef`
//! says, `post-rewrite` runs, and with `rerere.enabled` conflicts are
//! recorded and earlier resolutions replayed. On a stop, resolve and add
//! the files, then run it again with `--continue`; that also goes on
//! with a cherry-pick, a revert, a merge or an `am` session.

use std::process::ExitCode;

use rgit::{
    OpenOptions, Operation, PickCallbacks, RebaseCallbacks, RebaseOptions, RebaseOutcome,
    Repository, SequenceOutcome,
};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(what) = args.next() else {
        eprintln!("usage: rebase (<upstream> | --continue) [<dir>]");
        return ExitCode::from(129);
    };
    let dir = args.next().unwrap_or_else(|| ".".into());
    let result = OpenOptions::new().discover(&dir).and_then(|repo| {
        let done = if what == "--continue" {
            go_on(&repo)
        } else {
            rebase(&repo, &what.to_string_lossy())
        };
        for diagnostic in repo.take_diagnostics() {
            eprintln!("{}", diagnostic.text);
        }
        done
    });
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("fatal: {e}");
            ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(128))
        }
    }
}

fn callbacks() -> RebaseCallbacks {
    RebaseCallbacks::new().run_hooks(true)
}

fn rebase(repo: &Repository, upstream: &str) -> rgit::Result<bool> {
    let outcome = repo.rebase(&RebaseOptions::new(upstream).callbacks(callbacks()))?;
    println!("{outcome:?}");
    Ok(matches!(
        outcome,
        RebaseOutcome::UpToDate
            | RebaseOutcome::FastForwarded { .. }
            | RebaseOutcome::Rebased { .. }
    ))
}

fn go_on(repo: &Repository) -> rgit::Result<bool> {
    let rebase = callbacks();
    let pick = PickCallbacks::new();
    let outcome = match repo.operation() {
        Some(Operation::Rebase) => repo.continue_operation_with(&rebase)?,
        Some(Operation::CherryPick | Operation::Revert) => repo.continue_operation_with(&pick)?,
        _ => repo.continue_operation()?,
    };
    println!("{outcome:?}");
    Ok(matches!(outcome, SequenceOutcome::Completed { .. }))
}
