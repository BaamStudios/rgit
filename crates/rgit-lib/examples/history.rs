// SPDX-License-Identifier: MIT
//! Who changed a file and when: the commits that touched it (like
//! `git log --oneline -- <path>`), the release it is at (like
//! `git describe --tags --always`) and a blame of it.
//!
//! ```text
//! cargo run -p rgit-lib --example history -- <repository> <path>
//! cargo run -p rgit-lib --example history -- . crates/rgit-lib/src/lib.rs
//! ```

use std::process::ExitCode;

use rgit::{BlameOptions, DescribeOptions, LogOptions, Repository};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(repo), Some(path)) = (args.next(), args.next()) else {
        eprintln!("usage: history <repository> <path>");
        return ExitCode::from(129);
    };
    let path = path.as_encoded_bytes().to_vec();

    let result = (|| -> rgit::Result<()> {
        let repo = Repository::open(&repo)?;
        let at = repo.describe(DescribeOptions::new().tags(true).always(true))?;
        println!("HEAD is {at}");

        println!("\ncommits that changed the file:");
        for commit in repo.log(LogOptions::new().path(&path).max_count(10))? {
            let commit = commit?;
            println!("  {:.7} {}", commit.id, commit.summary());
        }

        println!("\nblame:");
        let blame = repo.blame(&path, BlameOptions::new())?;
        for line in blame.lines() {
            let mark = if line.hunk.boundary { "^" } else { " " };
            print!(
                "{mark}{:.7} {:4} {}",
                line.hunk.commit, line.line, line.text
            );
        }
        Ok(())
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("fatal: {e}");
            ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(128))
        }
    }
}
