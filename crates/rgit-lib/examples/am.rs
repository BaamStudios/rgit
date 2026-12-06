// SPDX-License-Identifier: MIT
//! Apply a mailbox of patches one commit each, like `git am -3`, and go
//! on or give up after a stop, like `git am --continue` / `--skip` /
//! `--abort`.
//!
//! ```text
//! cargo run -p rgit-lib --example am -- <mbox>
//! cargo run -p rgit-lib --example am -- --continue | --skip | --abort
//! ```
//!
//! Run it in the work tree of a repository. A stop prints the patch and
//! its conflicts; resolve them, `git add` the files and continue.

use std::process::ExitCode;

use rgit::{AmOptions, AmOutcome, Level, OpenOptions};

fn main() -> ExitCode {
    let Some(arg) = std::env::args().nth(1) else {
        eprintln!("usage: am <mbox> | --continue | --skip | --abort");
        return ExitCode::from(129);
    };
    match run(&arg) {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::from(128)
        }
    }
}

/// Whether every mail is applied.
fn run(arg: &str) -> rgit::Result<bool> {
    let repo = OpenOptions::new().discover(".")?;
    let options = AmOptions::new().three_way(true);
    let outcome = match arg {
        "--continue" => repo.am_continue(&options)?,
        "--skip" => repo.am_skip(&options)?,
        "--abort" => {
            repo.am_abort()?;
            return Ok(true);
        }
        path => {
            let mbox = std::fs::read(path).map_err(|e| rgit::Error::Io {
                path: path.into(),
                source: e,
            })?;
            repo.am(&mbox, &options)?
        }
    };
    for d in repo.take_diagnostics() {
        let prefix = match d.level {
            Level::Warning => "warning: ",
            Level::Error => "error: ",
            _ => "",
        };
        eprintln!("{prefix}{}", d.text);
    }
    Ok(match outcome {
        AmOutcome::Applied { head } => {
            if let Some(head) = head {
                println!("applied, HEAD is now {head}");
            }
            true
        }
        AmOutcome::Conflicts {
            patch,
            subject,
            conflicts,
        } => {
            println!("patch {patch} ({subject}) has conflicts:");
            for c in &conflicts {
                println!("  {}", c.path);
            }
            false
        }
        AmOutcome::Failed { patch, subject } => {
            println!("patch {patch} ({subject}) does not apply");
            false
        }
        AmOutcome::Empty { patch, subject } => {
            println!("patch {patch} ({subject}) is empty; skip it");
            false
        }
        _ => false,
    })
}
