// SPDX-License-Identifier: MIT
//! Check a repository and tidy it up: count its objects, run `fsck`, then
//! an automatic `gc` (like `git count-objects -v`, `git fsck` and
//! `git gc --auto`).
//!
//! ```text
//! cargo run -p rgit-lib --example maintenance -- <repository>
//! cargo run -p rgit-lib --example maintenance -- . --gc
//! ```

use std::process::ExitCode;

use rgit::{FsckFinding, FsckOptions, GcOptions, Repository};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: maintenance <repository> [--gc]");
        return ExitCode::from(129);
    };
    let run_gc = args.next().is_some_and(|a| a == "--gc");

    let result = (|| -> rgit::Result<bool> {
        let repo = Repository::open(&path)?;
        let counts = repo.count_objects()?;
        println!(
            "{} loose objects, {} objects in {} packs",
            counts.loose, counts.in_pack, counts.packs
        );

        let report = repo.fsck_each(&FsckOptions::new(), |finding| match finding {
            FsckFinding::Dangling { id, kind } => println!("dangling {kind} {id}"),
            other => println!("{other:?}"),
        })?;
        println!(
            "checked {} objects: {} errors, {} warnings",
            report.objects, report.errors, report.warnings
        );

        if run_gc {
            let gc = repo.gc(&GcOptions::new().auto(true))?;
            if gc.ran {
                println!(
                    "gc: {} packs written, {} objects pruned",
                    gc.repack.packs.len(),
                    gc.prune.objects
                );
            } else {
                println!("gc: nothing to do");
            }
        }
        for d in repo.take_diagnostics() {
            eprintln!("{d}");
        }
        Ok(report.is_ok())
    })();
    match result {
        Ok(true) => ExitCode::SUCCESS,
        Ok(false) => ExitCode::from(1),
        Err(e) => {
            for d in e.diagnostics() {
                eprintln!("{d}");
            }
            eprintln!("fatal: {e}");
            ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(128))
        }
    }
}
