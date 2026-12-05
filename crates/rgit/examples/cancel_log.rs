// SPDX-License-Identifier: MIT
//! Stop a long history walk from another thread.
//!
//! ```text
//! cargo run -p rgit --example cancel_log -- <repository> [<milliseconds>]
//! ```
//!
//! The walk counts every commit reachable from all branches and tags. A
//! second thread cancels it after the given time (default 50 ms); the walk
//! then ends with `Error::Cancelled` at the next commit it reads (which
//! can be while `log` is still reading the starting points). In an editor the
//! second thread would be the user moving on, in a server a closed
//! connection or a deadline.

use std::process::ExitCode;
use std::time::{Duration, Instant};

use rgit::{Cancel, Error, LogOptions, Repository};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let Some(path) = args.next() else {
        eprintln!("usage: cancel_log <repository> [<milliseconds>]");
        return ExitCode::from(129);
    };
    let after = args
        .next()
        .and_then(|ms| ms.to_str()?.parse().ok())
        .map_or(Duration::from_millis(50), Duration::from_millis);

    let repo = match Repository::open(&path) {
        Ok(repo) => repo,
        Err(e) => {
            eprintln!("fatal: {e}");
            return ExitCode::from(128);
        }
    };

    // Walk from every branch and tag: a long walk on a large repository.
    let mut options = LogOptions::new();
    match repo.references("refs/") {
        Ok(refs) => {
            for name in refs
                .iter()
                .filter(|r| r.name.starts_with(b"refs/heads/") || r.name.starts_with(b"refs/tags/"))
                .map(|r| &r.name)
            {
                options = options.rev(name);
            }
        }
        Err(e) => {
            eprintln!("fatal: {e}");
            return ExitCode::from(128);
        }
    }

    let cancel = Cancel::new();
    let options = options.cancel(cancel.clone());
    let started = Instant::now();

    std::thread::scope(|scope| {
        // The other thread: cancel after a while. A scoped thread so it
        // can be joined; a plain `std::thread::spawn` works the same way,
        // `Cancel` is `Send + Sync + Clone`.
        let stopper = cancel.clone();
        scope.spawn(move || {
            std::thread::sleep(after);
            stopper.cancel();
        });

        let mut count = 0usize;
        // Starting the walk reads the commits of the starting points, so
        // it can be cancelled already.
        let walk = match repo.log(options) {
            Ok(walk) => walk,
            Err(Error::Cancelled) => {
                println!("cancelled before the first commit");
                return ExitCode::SUCCESS;
            }
            Err(e) => {
                eprintln!("fatal: {e}");
                return ExitCode::from(128);
            }
        };
        for commit in walk {
            match commit {
                Ok(_) => count += 1,
                Err(Error::Cancelled) => {
                    println!(
                        "cancelled after {count} commits and {:?}",
                        started.elapsed()
                    );
                    return ExitCode::SUCCESS;
                }
                Err(e) => {
                    eprintln!("fatal: {e}");
                    return ExitCode::from(128);
                }
            }
        }
        // Finished before the deadline; the stopper thread still runs
        // until its sleep ends, the scope waits for it.
        println!("walked all {count} commits in {:?}", started.elapsed());
        ExitCode::SUCCESS
    })
}
