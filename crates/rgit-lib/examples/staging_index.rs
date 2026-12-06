// SPDX-License-Identifier: MIT
//! Stage paths into a second index file and show what it holds, leaving
//! the repository's own index alone, like
//! `GIT_INDEX_FILE=<file> git add <path>... && GIT_INDEX_FILE=<file> git ls-files --stage`.
//!
//! ```text
//! cargo run -p rgit-lib --example staging_index -- <dir> <index-file> <path>...
//! ```
//!
//! The handle gets the user's environment plus `RGIT_EXAMPLE=1` for the
//! programs it starts (filter drivers of the staged files see it), and a
//! `Cancel` token that Ctrl-C would trip in a real program: here it is
//! never cancelled, so the add runs to the end.

use std::process::ExitCode;

use rgit::{AddOptions, Cancel, Error, OpenOptions};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(dir), Some(index)) = (args.next(), args.next()) else {
        eprintln!("usage: staging_index <dir> <index-file> <path>...");
        return ExitCode::from(129);
    };
    let paths: Vec<Vec<u8>> = args.map(|a| a.as_encoded_bytes().to_vec()).collect();
    match run(&dir, &index, &paths) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error::Cancelled) => {
            eprintln!("cancelled; the index is unchanged");
            ExitCode::from(130)
        }
        Err(e) => {
            for diagnostic in e.diagnostics() {
                eprintln!("{diagnostic}");
            }
            eprintln!("fatal: {e}");
            ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(128))
        }
    }
}

fn run(dir: &std::ffi::OsStr, index: &std::ffi::OsStr, paths: &[Vec<u8>]) -> rgit::Result<()> {
    let repo = OpenOptions::new()
        .index_file(index)
        .env_var("RGIT_EXAMPLE", "1")
        .discover(dir)?;
    let cancel = Cancel::new();
    repo.add(paths, AddOptions::new().cancel(cancel))?;
    println!("{}:", repo.index_path().display());
    for entry in repo.index()?.entries() {
        println!(
            "{} {} {}\t{}",
            entry.mode(),
            entry.id(),
            entry.stage(),
            entry.path()
        );
    }
    Ok(())
}
