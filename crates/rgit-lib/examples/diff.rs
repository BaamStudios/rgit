// SPDX-License-Identifier: MIT
//! Print what `git diff` prints, or a summary of the changes.
//!
//! ```text
//! cargo run -p rgit-lib --example diff -- [--cached | <rev> | <rev> <rev>] [--stat | --dirstat]
//!     [--color] [--color-moved] [--ext-diff] [--reverse] [--pickaxe=<string>]
//! ```
//!
//! Without a revision the index is compared with the work tree, with
//! `--cached` `HEAD` with the index, with one revision that revision
//! with the work tree, with two the two revisions. `--stat` prints one
//! line per file with its line counts and the `--shortstat` line instead
//! of the patch, `--dirstat` git's directory shares. `--color` colours
//! the patch as `git diff --color=always` (with `--color-moved` also
//! the moved lines, `zebra`), `--ext-diff` runs the
//! configured external diff programs, `--reverse` swaps the sides and
//! `--pickaxe=<string>` keeps the files where the count of `<string>`
//! changed (`-S`).

use std::process::ExitCode;

use rgit::{DiffOptions, OpenOptions};

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match run(&args) {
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

fn run(args: &[String]) -> rgit::Result<()> {
    let repo = OpenOptions::new().discover(".")?;
    let stat = args.iter().any(|a| a == "--stat");
    let revs: Vec<&String> = args.iter().filter(|a| !a.starts_with("--")).collect();
    let options = if args.iter().any(|a| a == "--cached") {
        DiffOptions::tree_to_index(repo.rev_parse(revs.first().map_or("HEAD", |r| r))?)
    } else {
        match revs.as_slice() {
            [] => DiffOptions::index_to_work_tree(),
            [rev] => DiffOptions::tree_to_work_tree(repo.rev_parse(rev)?),
            [old, new, ..] => {
                DiffOptions::tree_to_tree(Some(repo.rev_parse(old)?), Some(repo.rev_parse(new)?))
            }
        }
    };
    let has = |flag: &str| args.iter().any(|a| a == flag);
    let mut options = options
        .color(has("--color"))
        .external_diff(has("--ext-diff"))
        .reverse(has("--reverse"));
    if has("--color-moved") {
        options = options.color_moved(rgit::ColorMoved::Zebra);
    }
    if let Some(s) = args.iter().find_map(|a| a.strip_prefix("--pickaxe=")) {
        options = options.pickaxe(s);
    }
    let diff = repo.diff(options)?;
    if has("--dirstat") {
        let dirstat = rgit::DirstatOptions::from_config(&repo)?;
        return diff.write_dirstat(&mut std::io::stdout().lock(), &dirstat);
    }
    if !stat {
        return diff.write_patch(&mut std::io::stdout().lock());
    }
    for entry in diff.entries() {
        let Some(s) = diff.file_stats(entry)? else {
            continue;
        };
        if s.binary {
            println!("{} | Bin", entry.new_path());
        } else {
            println!("{} | +{} -{}", entry.new_path(), s.insertions, s.deletions);
        }
    }
    println!("{}", diff.stats()?);
    Ok(())
}
