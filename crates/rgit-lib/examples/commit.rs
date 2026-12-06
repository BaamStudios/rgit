// SPDX-License-Identifier: MIT
//! Stage every change of a work tree and commit it, like
//! `git add -A && git commit -m <message>`, then print the summary line
//! git prints (`[main 1a2b3c4] <message>`).
//!
//! ```text
//! cargo run -p rgit-lib --example commit -- <dir> <message> [--hooks]
//! ```
//!
//! The repository is found from `<dir>` upwards. The user's identity and
//! configuration apply (`OpenOptions::new`). With `--hooks` the
//! repository's `pre-commit`, `commit-msg` and `post-commit` hooks run;
//! their output is printed.

use std::process::ExitCode;

use rgit::{AddOptions, CommitOptions, Error, Head, OpenOptions};

fn main() -> ExitCode {
    let mut args = std::env::args_os().skip(1);
    let (Some(dir), Some(message)) = (args.next(), args.next()) else {
        eprintln!("usage: commit <dir> <message> [--hooks]");
        return ExitCode::from(129);
    };
    let hooks = args.next().is_some_and(|a| a == "--hooks");
    match run(&dir, message.as_encoded_bytes(), hooks) {
        Ok(()) => ExitCode::SUCCESS,
        Err(Error::NothingToCommit) => {
            println!("no staged changes, so no commit was made");
            ExitCode::from(1)
        }
        Err(e) => {
            for diagnostic in e.diagnostics() {
                eprintln!("{diagnostic}");
            }
            if let Error::HookFailed { output, .. } = &e {
                eprint!("{output}");
            }
            eprintln!("fatal: {e}");
            ExitCode::from(u8::try_from(e.exit_code()).unwrap_or(128))
        }
    }
}

fn run(dir: &std::ffi::OsStr, message: &[u8], hooks: bool) -> rgit::Result<()> {
    let repo = OpenOptions::new().discover(dir)?;

    // `git add -A`: new, modified and deleted files of the whole work tree.
    let staged = repo.add([] as [&str; 0], AddOptions::new())?;
    for path in &staged.added {
        println!("add '{path}'");
    }
    for path in &staged.removed {
        println!("remove '{path}'");
    }

    let options = CommitOptions::new()
        .message(message)
        .run_hooks(hooks)
        .on_hook_output(|hook, output| eprint!("{hook}: {output}"));
    let id = repo.commit(options)?;

    // The summary line of `git commit`.
    let commit = repo.find_commit(&id)?;
    let branch = match repo.head()? {
        Head::Branch { name, .. } => name
            .strip_prefix(b"refs/heads/")
            .map(|n| String::from_utf8_lossy(n).into_owned())
            .unwrap_or_else(|| name.to_string()),
        _ => "detached HEAD".to_string(),
    };
    let root = if commit.parents.is_empty() {
        " (root-commit)"
    } else {
        ""
    };
    println!("[{branch}{root} {:.7}] {}", id, commit.summary());

    for diagnostic in repo.take_diagnostics() {
        eprintln!("{diagnostic}");
    }
    Ok(())
}
