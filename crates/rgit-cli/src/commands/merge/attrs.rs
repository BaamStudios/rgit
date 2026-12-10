// SPDX-License-Identifier: MIT
//! Merge attributes and drivers of a repository for `rgit-merge`
//! (gitattributes(5) "Performing a three-way merge", config/merge.adoc):
//! the `merge` attribute (`text`, `binary`, `union`, a custom driver, or
//! unset), `merge.default`, `conflict-marker-size`, custom drivers
//! (`merge.<driver>.driver` with `%O %A %B %L %P %S %X %Y`, run by the
//! shell in the top of the work tree on temporary files) and their
//! `merge.<driver>.recursive` driver for inner merges, and the
//! renormalization of `merge.renormalize`.
//!
//! Attributes come from the work tree's `.gitattributes`, with the
//! index's copies as the fall-back. The drivers live in
//! [`rgit_porcelain::merge::drivers`]; this opens them the command
//! line's way.

use std::rc::Rc;

use rgit_hash::ObjectId;
use rgit_merge::PathMerge;
use rgit_porcelain::merge::drivers::{self, Host};

use crate::convert::Converter;
use crate::repository::Repo;

/// The merge attributes and drivers of a repository.
pub(crate) struct RepoPathMerge;

impl RepoPathMerge {
    /// The merge attributes of `repo`; `renormalize` prepares the
    /// conversion of `merge.renormalize`, which also takes the
    /// `.gitattributes` files of `theirs` (a tree) where the index has
    /// none, so that attributes the other side adds apply.
    pub(crate) fn open(
        ctx: &crate::Context,
        repo: &Repo,
        renormalize: bool,
        theirs: Option<&ObjectId>,
        attr_tree: Option<Option<ObjectId>>,
    ) -> Result<Rc<dyn PathMerge>, crate::Die> {
        // Without renormalizing, the attributes of the checkout are what
        // counts: sparse directories stay as they are.
        Self::open_with(ctx, repo, renormalize, theirs, attr_tree, !renormalize)
    }

    /// [`RepoPathMerge::open`] for paths in the checkout only: the
    /// sparse directories of the index are not expanded, so the
    /// attributes files inside them are not found.
    pub(crate) fn open_sparse(
        ctx: &crate::Context,
        repo: &Repo,
    ) -> Result<Rc<dyn PathMerge>, crate::Die> {
        Self::open_with(ctx, repo, false, None, None, true)
    }

    fn open_with(
        ctx: &crate::Context,
        repo: &Repo,
        renormalize: bool,
        theirs: Option<&ObjectId>,
        attr_tree: Option<Option<ObjectId>>,
        keep_sparse: bool,
    ) -> Result<Rc<dyn PathMerge>, crate::Die> {
        let root = match &repo.setup.work_tree {
            Some(w) => repo.setup.cwd.join(w),
            None => repo.setup.cwd.join(&repo.setup.git_dir),
        };
        let paths = crate::index_config::path_options();
        let (mut index, _) = if keep_sparse {
            repo.read_index_sparse()?
        } else {
            repo.read_index()?
        };
        if renormalize {
            if let Some(tree) = theirs {
                drivers::add_attribute_files(repo.odb(), paths, &mut index, tree);
            }
        }
        let attrs = drivers::merge_attributes(
            repo.odb(),
            &crate::attributes::options(repo),
            paths,
            repo.setup.work_tree.as_ref().map(|w| repo.setup.cwd.join(w)),
            &index,
            attr_tree,
        );
        let renormalize: Option<drivers::Renormalize> = if renormalize {
            let c = Converter::checkout(repo, &index)?;
            c.set_renormalize();
            let hash = repo.hash;
            Some(Box::new(move |path: &[u8], data: Vec<u8>| {
                let id = ObjectId::null(hash);
                let wt = c.to_worktree(path, &id, data);
                c.to_git(path, wt.clone(), rgit_convert::Options::QUIET)
                    .unwrap_or(wt)
            }))
        } else {
            None
        };
        let host = Host {
            env: ctx.child_env(),
            child_env: rgit_config::ChildEnv::inherit(),
            renormalize,
            open_odb: Box::new(|objects, hash| {
                crate::odb_env::open_with_packs(objects, hash, rgit_odb::LooseOptions::default())
            }),
            warn: Box::new(|line| eprintln!("{line}")),
            before_run: Box::new(|| {
                use std::io::Write as _;
                let _ = rgit_fs::stdio::stdout().flush();
            }),
        };
        Ok(Rc::new(drivers::RepoPathMerge::new(
            repo.config.clone(),
            root,
            repo.hash,
            attrs,
            host,
        )))
    }
}
