// SPDX-License-Identifier: MIT
//! Find the first commit for which a command fails, like
//! `git bisect start <bad> <good> && git bisect run <cmd>`, with the
//! bisection checking out each commit to test and resetting when it is
//! done.
//!
//! ```text
//! cargo run -p rgit-lib --example bisect_run -- <bad> <good> <cmd> [<arg>...]
//! ```
//!
//! The command runs in the top of the work tree; its exit code is read as
//! git reads it (0 good, 125 skip, 1 to 127 bad, anything else stops).

use std::process::{Command, ExitCode};

use rgit::{BisectOptions, BisectStep, BisectVerdict, OpenOptions, ResetWhenFound};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 {
        eprintln!("usage: bisect_run <bad> <good> <cmd> [<arg>...]");
        return ExitCode::from(129);
    }
    match run(&args[0], &args[1], &args[2..]) {
        Ok(found) => {
            if found {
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

fn run(bad: &str, good: &str, command: &[String]) -> rgit::Result<bool> {
    let repo = OpenOptions::new().discover(".")?;
    let options = BisectOptions::new()
        .bad(bad)
        .good(good)
        .checkout(true)
        .reset_when_found(ResetWhenFound::Original);
    repo.bisect_start(&options)?;
    let step = repo.bisect_run(|commit, work_dir| {
        println!("testing {commit}");
        let status = Command::new(&command[0])
            .args(&command[1..])
            .current_dir(work_dir)
            .status();
        BisectVerdict::from_exit_code(status.ok().and_then(|s| s.code()))
    })?;
    match step {
        BisectStep::Found { commit } => {
            println!("{commit} is the first bad commit");
            Ok(true)
        }
        other => {
            println!("{other:?}");
            repo.bisect_reset()?;
            Ok(false)
        }
    }
}
