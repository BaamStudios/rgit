// SPDX-License-Identifier: MIT
//! Search the tracked files of a repository, like
//! `git grep -n -E <pattern> [-- <path>...]`, printing `path:line:text`.
//!
//! ```text
//! cargo run -p rgit --example grep -- <repository> <pattern> [<path>...]
//! cargo run -p rgit --example grep -- . 'fn (grep|search)' crates
//! ```

use std::process::ExitCode;

use rgit::{GrepOptions, PatternSyntax, Repository};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1);
    let (Some(repo), Some(pattern)) = (args.next(), args.next()) else {
        eprintln!("usage: grep <repository> <pattern> [<path>...]");
        return ExitCode::from(129);
    };
    let mut options = GrepOptions::new()
        .pattern(pattern)
        .syntax(PatternSyntax::Extended);
    for path in args {
        options = options.path(path);
    }

    let result = (|| -> rgit::Result<bool> {
        let repo = Repository::open(&repo)?;
        let mut found = false;
        for file in repo.grep(options)? {
            let file = file?;
            found = true;
            if file.is_binary() {
                println!("Binary file {} matches", file.path());
                continue;
            }
            for line in file.lines() {
                println!("{}:{}:{}", file.path(), line.number(), line.text());
            }
        }
        Ok(found)
    })();
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            eprintln!("fatal: {e}");
            ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(128))
        }
    }
}
