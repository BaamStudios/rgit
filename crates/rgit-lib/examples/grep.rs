// SPDX-License-Identifier: MIT
//! Search the files of a repository, like
//! `git grep -n -E [--untracked] [--recurse-submodules] [-W] <pattern>
//! [-- <path>...]`, printing `path:line:text` (`path=line=text` for
//! function headers, `path-line-text` for context).
//!
//! ```text
//! cargo run -p rgit-lib --example grep -- [--untracked] [--recurse-submodules] [-W] <repository> <pattern> [<path>...]
//! cargo run -p rgit-lib --example grep -- -W . 'fn (grep|search)' crates
//! ```

use std::process::ExitCode;

use rgit::{GrepOptions, PatternSyntax, Repository};

fn main() -> ExitCode {
    let mut args = std::env::args().skip(1).peekable();
    let mut options = GrepOptions::new().syntax(PatternSyntax::Extended);
    while let Some(flag) = args.next_if(|a| a.starts_with('-')) {
        options = match flag.as_str() {
            "--untracked" => options.untracked(true),
            "--recurse-submodules" => options.recurse_submodules(true),
            "-W" => options.function_context(true),
            _ => {
                eprintln!("unknown option {flag}");
                return ExitCode::from(129);
            }
        };
    }
    let (Some(repo), Some(pattern)) = (args.next(), args.next()) else {
        eprintln!(
            "usage: grep [--untracked] [--recurse-submodules] [-W] <repository> <pattern> [<path>...]"
        );
        return ExitCode::from(129);
    };
    options = options.pattern(pattern);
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
                let sep = if line.is_function() {
                    '='
                } else if line.is_context() {
                    '-'
                } else {
                    ':'
                };
                println!("{}{sep}{}{sep}{}", file.path(), line.number(), line.text());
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
