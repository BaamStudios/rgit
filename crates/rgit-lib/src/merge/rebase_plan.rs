// SPDX-License-Identifier: MIT
//! Parts of planning a rebase shared with the command line: the fork
//! point of the upstream (`--fork-point`), the empty root commit of
//! `--root` and the `update-ref` commands of `--update-refs`.

use rgit_hash::ObjectId;
use rgit_ident::ident::Role;
use rgit_porcelain::sequencer::update_refs;

use super::RebaseCommand;
use super::sequence::RebaseTodo;
use crate::{Error, Repository, Result};

impl Repository {
    /// `--root` without `--onto`: an empty root commit to replay onto.
    pub(super) fn squash_onto_commit(&self) -> Result<ObjectId> {
        let author = self.identity(Role::Author)?;
        let committer = self.identity(Role::Committer)?;
        let empty = ObjectId::empty_tree(self.object_format());
        self.write_commit(empty, &[], &author, &committer, b"")
    }

    /// The configured upstream of the current branch, as a full ref name
    /// (`branch.<name>.merge` mapped through the remote's fetch refspecs).
    fn configured_upstream_ref(&self) -> Option<String> {
        let branch = self.repo.refs.head_target()?;
        let short = branch.strip_prefix("refs/heads/")?;
        let config = &self.config;
        let b = rgit_remote::BranchConfig::from_config(config, short.as_bytes()).ok()?;
        let remotes = rgit_remote::Remotes::from_config(config).ok()?;
        let up = rgit_remote::upstream_ref(&remotes, Some(self.git_dir()), Some(&b)).ok()?;
        Some(String::from_utf8_lossy(&Vec::<u8>::from(up)).into_owned())
    }

    /// `merge-base --fork-point <upstream> <head>` for the upstream as
    /// given to the rebase (`@{upstream}`: the configured one); `None`
    /// when the reflog knows no fork point.
    pub(super) fn rebase_fork_point(
        &self,
        upstream_arg: &[u8],
        head: ObjectId,
    ) -> Result<Option<ObjectId>> {
        let name = if upstream_arg == b"@{upstream}" || upstream_arg == b"@{u}" {
            match self.configured_upstream_ref() {
                Some(n) => n,
                None => return Ok(None),
            }
        } else {
            let name = String::from_utf8_lossy(upstream_arg).into_owned();
            if rgit_porcelain::refs::ref_matches(&self.repo.refs, &name) > 1 {
                return Err(Error::InvalidArgument {
                    argument: name.clone(),
                    message: format!("ambiguous refname: '{name}'"),
                });
            }
            rgit_porcelain::refs::full_ref_name(&self.repo.refs, &name)
        };
        let reflog = rgit_refs::reflog::FilesReflog::new(
            self.git_dir(),
            self.common_dir(),
            self.object_format(),
        )
        .read_raw(&name)
        .ok()
        .flatten()
        .unwrap_or_default();
        rgit_porcelain::history::fork_point(
            self.repo.refs.resolve(&name),
            &reflog,
            self.object_format(),
            &head,
            |c| self.read_kind(c, rgit_object::ObjectKind::Commit).is_ok(),
            |a, b| self.is_ancestor(a, b),
        )
    }

    /// `--update-refs`: `todo` with an `update-ref` command after each
    /// commit other local branches point to (not those checked out in
    /// another worktree, nor `branch`, the one being rebased).
    pub(super) fn with_update_refs(
        &self,
        todo: &RebaseTodo,
        branch: Option<&str>,
    ) -> Result<Vec<RebaseCommand>> {
        let mut list = self.todo_text(todo)?;
        let worktrees = rgit_porcelain::worktrees::list(&self.setup, false);
        update_refs::add_commands(
            &mut list,
            self.repo.refs.list("refs/heads/"),
            branch.unwrap_or("HEAD"),
            |n| {
                rgit_porcelain::worktrees::checked_out(&worktrees, n, true)
                    .map(|w| w.path.display().to_string())
            },
            |_, _| String::new(),
        );
        Ok(list
            .items()
            .filter_map(super::sequence::command_of)
            .collect())
    }
}
