// SPDX-License-Identifier: MIT
//! Who did what: the authors of the last commits with their subjects
//! (like `git shortlog -n`), the newest commits in a user format with
//! their notes, and the newest entries of the reflog of `HEAD`.
//!
//! ```text
//! cargo run -p rgit-lib --example pretty -- <repository>
//! cargo run -p rgit-lib --example pretty -- .
//! ```

use std::process::ExitCode;

use rgit::{LogOptions, Repository, ShortlogOptions};

fn main() -> ExitCode {
    let Some(repo) = std::env::args_os().nth(1) else {
        eprintln!("usage: pretty <repository>");
        return ExitCode::from(129);
    };
    let result = (|| -> rgit::Result<()> {
        let repo = Repository::open(&repo)?;

        println!("authors of the last 100 commits:");
        let groups = repo.shortlog(
            LogOptions::new().max_count(100),
            &ShortlogOptions::new().numbered(true),
        )?;
        for group in groups.iter().take(5) {
            println!("{:6}  {}", group.subjects.len(), group.name);
        }

        println!("\nnewest commits:");
        let format = repo.commit_format("%h %as %<(20,trunc)%aN %s")?;
        let mut out = Vec::new();
        for commit in repo.log(LogOptions::new().max_count(5))? {
            let id = commit?.id;
            format.write(&id, &mut out)?;
            if let Some(note) = repo.note(&id)? {
                out.extend_from_slice(b"    note: ");
                out.extend_from_slice(&note);
            }
        }
        print!("{}", String::from_utf8_lossy(&out));

        println!("\nreflog of HEAD:");
        for (n, entry) in repo.reflog("HEAD")?.take(5).enumerate() {
            println!("HEAD@{{{n}}} {:.7} {}", entry.new, entry.message);
        }
        Ok(())
    })();
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}
