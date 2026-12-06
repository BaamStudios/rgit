// SPDX-License-Identifier: MIT
//! `--update-refs` (Documentation/git-rebase.adoc, `rebase.updateRefs`):
//! the `update-ref` commands added after the commits that branches point
//! to, and the state file `rebase-merge/update-refs`.
//!
//! The file holds three lines per ref, sorted by name: the ref, its value
//! when the rebase started (the null id when it did not exist) and the
//! commit its `update-ref` command recorded (the null id until then). It
//! follows the edits of the todo list: refs whose `update-ref` command
//! was removed are dropped (and no longer count as checked out), new
//! ones are added. The layout and the messages were taken from the
//! behaviour of the `git` binary.

use std::collections::BTreeMap;

use rgit_refs::RefUpdate;

use super::todo;
use super::{Repo, msg, ref_tx, state_dir};
use crate::prelude::*;

use rgit_porcelain::sequencer::update_refs as state;
pub(crate) use rgit_porcelain::sequencer::update_refs::Record;

/// Adds `update-ref` commands after each commit (or merge) of `todo` that local
/// branches point to; a branch checked out in a worktree gets a comment
/// instead. The branch being rebased (`head_name`) is left out, unless
/// its commit also has a branch checked out in another worktree; then it
/// gets the comment too (observed with the git binary).
pub(crate) fn add_commands(repo: &Repo, todo: &mut todo::Todo, head_name: &str, comment: &str) {
    let worktrees = crate::worktrees::list(
        &repo.setup,
        crate::worktrees::main_is_bare(&repo.setup, &repo.config),
    );
    state::add_commands(
        todo,
        repo.refs.list("refs/heads/"),
        head_name,
        |n| {
            crate::worktrees::checked_out(&worktrees, n, true).map(|w| w.path.display().to_string())
        },
        |name, path| format!("{comment} {}", msg::ref_checked_out_at(name, path)),
    );
}

/// The records of the file.
pub(crate) fn read(repo: &Repo) -> BTreeMap<String, Record> {
    state::read(&state_dir(repo), repo.hash)
}

/// Makes the file follow the `update-ref` commands of the done list and
/// `todo`: removed refs are dropped, new ones recorded with their value.
pub(crate) fn sync(repo: &Repo, todo: &todo::Todo) -> Result<(), Die> {
    state::sync(&state_dir(repo), repo.hash, todo, |n| repo.refs.resolve(n))
        .map_err(|e| Die::Fatal(e.to_string()))
}

/// What [`apply`] did: the refs it moved, the ones it could not move, and
/// the error lines.
#[derive(Debug, Default)]
pub(crate) struct Applied {
    updated: Vec<String>,
    failed: Vec<String>,
    errors: Vec<String>,
}

impl Applied {
    pub(crate) fn ok(&self) -> bool {
        self.failed.is_empty()
    }

    /// Prints the errors and the lists of refs.
    pub(crate) fn report(&self) {
        for e in &self.errors {
            eprintln!("error: {e}");
        }
        if !self.updated.is_empty() {
            eprintln!("{}", msg::UPDATED_REFS);
            for n in &self.updated {
                eprintln!("\t{n}");
            }
        }
        if !self.failed.is_empty() {
            eprintln!("{}", msg::FAILED_REFS);
            for n in &self.failed {
                eprintln!("\t{n}");
            }
        }
    }
}

/// At the end of the rebase: moves the recorded refs (from the value they
/// had when the rebase started).
pub(crate) fn apply(ctx: &Context, repo: &Repo, records: &BTreeMap<String, Record>) -> Applied {
    let mut out = Applied::default();
    for (name, r) in records {
        let Some(new) = r.after else {
            continue;
        };
        let update = match r.before {
            Some(old) => RefUpdate::update(name.as_str(), new, Some(old)),
            None => RefUpdate::create(name.as_str(), new),
        };
        match ref_tx(
            ctx,
            repo,
            update.message(msg::REWRITTEN_DURING_REBASE),
            false,
        ) {
            Ok(()) => out.updated.push(name.clone()),
            Err(e) => {
                let why = match e {
                    Die::Fatal(m) | Die::Error(m, _) => m,
                    _ => String::new(),
                };
                out.errors.push(msg::update_ref_failed(name, &why));
                out.failed.push(name.clone());
            }
        }
    }
    out
}
