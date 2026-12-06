// SPDX-License-Identifier: MIT
//! Show the attributes of files and what the repository would store for
//! them: for every path, the attributes asked for (like `git check-attr`)
//! and the size of the file in the work tree and as a blob (after filter
//! drivers, line endings, `ident` and `working-tree-encoding`, like `git
//! hash-object --path`).
//!
//! ```text
//! cargo run -p rgit-lib --example worktree_content -- <dir> <path>...
//! ```
//!
//! Paths are relative to the top of the work tree of the repository
//! `<dir>` lies in.

use std::process::ExitCode;

use rgit::{AttributeSource, BStr, OpenOptions};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let dir = args.next().unwrap_or_else(|| ".".into());
    let paths: Vec<String> = args.map(|a| a.to_string_lossy().into_owned()).collect();
    match run(&dir, &paths) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            for diagnostic in e.diagnostics() {
                eprintln!("{diagnostic}");
            }
            eprintln!("fatal: {e}");
            ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(128))
        }
    }
}

fn run(dir: &std::ffi::OsStr, paths: &[String]) -> rgit::Result<()> {
    let repo = OpenOptions::new().discover(dir)?;
    let Some(top) = repo.work_dir().map(std::path::Path::to_path_buf) else {
        return Err(rgit::Error::BareRepository);
    };

    // One checker and one converter for all paths: the attribute files
    // are read once, process filters are started once.
    let mut checker = repo.attribute_checker(
        ["text", "eol", "diff", "filter", "working-tree-encoding"],
        AttributeSource::WorkTree,
    )?;
    let converter = repo.content_converter()?;

    for path in paths {
        for (name, value) in checker.check(path) {
            if !value.is_unspecified() {
                println!("{path}: {name}: {}", BStr::new(value.as_bytes()));
            }
        }
        let Ok(data) = std::fs::read(top.join(path)) else {
            continue;
        };
        let size = data.len();
        let blob = converter.to_git(path, data)?;
        println!(
            "{path}: {size} bytes in the work tree, {} as a blob",
            blob.len()
        );
    }
    drop(converter);

    // Warnings about attribute files, messages of filters.
    for diagnostic in repo.take_diagnostics() {
        eprintln!("{diagnostic}");
    }
    Ok(())
}
