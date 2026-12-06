// SPDX-License-Identifier: MIT
//! Print `HEAD` and the references under a prefix, like
//! `git for-each-ref --format='%(objectname) %(refname)' <prefix>`.
//!
//! ```text
//! cargo run -p rgit-lib --example references -- <repository> [<prefix>]
//! cargo run -p rgit-lib --example references -- /srv/git/project.git refs/tags/
//! ```
//!
//! The repository is opened isolated, the way a server would: no
//! environment, no system or user configuration.

use std::process::ExitCode;

use rgit::{Head, OpenOptions, Target};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: references <repository> [<prefix>]");
        return ExitCode::from(129);
    };
    let prefix = args.next().unwrap_or_else(|| "refs/".into());
    match run(&path, prefix.as_encoded_bytes()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fatal: {e}");
            ExitCode::from(128)
        }
    }
}

fn run(path: &std::ffi::OsStr, prefix: &[u8]) -> rgit::Result<()> {
    let repo = OpenOptions::isolated().open(path)?;

    match repo.head()? {
        Head::Branch { name, id: Some(id) } => println!("HEAD -> {name} ({id})"),
        Head::Branch { name, id: None } => println!("HEAD -> {name} (no commits yet)"),
        Head::Detached(id) => println!("HEAD detached at {id}"),
        _ => println!("HEAD: unknown state"),
    }

    for reference in repo.references(prefix)? {
        let id = reference
            .id
            .map_or_else(|| "(none)".to_string(), |id| id.to_string());
        match &reference.target {
            Target::Symbolic(to) => println!("{id} {} -> {to}", reference.name),
            _ => println!("{id} {}", reference.name),
        }
    }
    Ok(())
}
