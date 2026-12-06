// SPDX-License-Identifier: MIT
//! `git branch -a -vv`, `git tag -l` and `git worktree list` in a few
//! lines: `cargo run -p rgit-lib --example branches -- <dir>`.

use std::process::ExitCode;

use rgit::{BranchFilter, BranchKind, Repository};

fn main() -> ExitCode {
    let dir = std::env::args().nth(1).unwrap_or_else(|| ".".into());
    match run(&dir) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            for d in e.diagnostics() {
                eprintln!("{d}");
            }
            eprintln!("fatal: {e}");
            ExitCode::from(128)
        }
    }
}

fn run(dir: &str) -> rgit::Result<()> {
    let repo = Repository::open(dir)?;
    for branch in repo.branches(BranchFilter::All)? {
        let mark = if branch.is_head { '*' } else { ' ' };
        let name = match branch.kind {
            BranchKind::Remote => format!("remotes/{}", branch.shorthand()),
            _ => branch.shorthand().to_string(),
        };
        let id = branch
            .id
            .map_or_else(|| "(none)".to_owned(), |id| id.to_string()[..7].to_owned());
        match (&branch.symbolic, &branch.upstream) {
            (Some(to), _) => println!("{mark} {name} -> {to}"),
            (None, Some(up)) => println!("{mark} {name} {id} [{up}]"),
            (None, None) => println!("{mark} {name} {id}"),
        }
    }
    for tag in repo.tags()? {
        let kind = if tag.is_annotated() {
            "annotated"
        } else {
            "lightweight"
        };
        println!("tag {} {} ({kind})", tag.shorthand(), tag.target);
    }
    for wt in repo.worktrees()? {
        let at = match (&wt.branch, wt.head) {
            (Some(b), _) => b.to_string(),
            (None, Some(id)) => format!("detached at {id}"),
            (None, None) => "no commit".to_owned(),
        };
        println!("worktree {} ({at})", wt.path.display());
    }
    Ok(())
}
