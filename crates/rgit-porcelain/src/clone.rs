// SPDX-License-Identifier: MIT
//! Pieces of `git clone` past the fetch: the configuration of the branch
//! that is checked out, and the initial checkout of a fresh work tree
//! through the unpack machinery (`rgit_unpack`, as `read-tree -u`).

use std::path::Path;

use rgit_config::ConfigSet;
use rgit_hash::ObjectId;
use rgit_index::Index;
use rgit_odb::ObjectDatabase;
use rgit_progress::Meters;
use rgit_progress::callback::Sink;
use rgit_worktree::stat::{Checker, StatOptions};

use crate::worktree_content::Converter;
use crate::{Error, Result};

/// The configuration of the local branch `full` (`refs/heads/<name>`)
/// that tracks the same branch of remote `origin`: `branch.<name>.remote`,
/// `branch.<name>.merge`, and `branch.<name>.rebase` when
/// `branch.autoSetupRebase` is `always` or `remote`. Keys and values in
/// the order git writes them.
pub fn branch_config(config: &ConfigSet, origin: &str, full: &str) -> Vec<(String, String)> {
    let short = full.strip_prefix("refs/heads/").unwrap_or(full);
    let mut out = vec![
        (format!("branch.{short}.remote"), origin.to_owned()),
        (format!("branch.{short}.merge"), full.to_owned()),
    ];
    let rebase = config
        .string("branch.autosetuprebase")
        .ok()
        .flatten()
        .is_some_and(|v| {
            let v = v.to_string();
            v == "always" || v == "remote"
        });
    if rebase {
        out.push((format!("branch.{short}.rebase"), "true".to_owned()));
    }
    out
}

/// Where an initial checkout writes.
#[derive(Debug, Clone, Copy)]
pub struct Checkout<'a> {
    /// The configuration (conversions, filters).
    pub config: &'a ConfigSet,
    /// The attribute files ([`crate::worktree_content::attribute_options`]).
    pub attr_options: &'a rgit_attr::Options,
    /// The objects.
    pub odb: &'a ObjectDatabase,
    /// The top of the (empty) work tree.
    pub work_tree: &'a Path,
    /// The git directory.
    pub git_dir: &'a Path,
    /// The index file to write.
    pub index_path: &'a Path,
    /// `core.symlinks` and the other stat settings.
    pub stat: StatOptions,
}

/// Smudges blobs with a [`Converter`]; the first failure is kept.
struct Smudge<'a>(
    &'a Converter<&'a ObjectDatabase, Box<Index>>,
    std::cell::RefCell<Option<Error>>,
);

impl rgit_unpack::Filter for Smudge<'_> {
    fn to_worktree(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Vec<u8> {
        match self.0.to_worktree(path, data, Some(id)) {
            Ok(d) => d,
            Err(e) => {
                self.1.borrow_mut().get_or_insert(e);
                Vec::new()
            }
        }
    }
}

/// Check out `tree` into the empty work tree of `target` and write the
/// index, like the checkout of `git clone`: every file is written (with
/// the conversions of the attributes in `tree`), the meters `Updating
/// files` go to `meters`, and the messages of entries that could not be
/// written (returned too) and of the filters go to `sink`.
///
/// # Errors
///
/// The tree cannot be read, a `required` filter failed, or the index
/// cannot be written.
pub fn initial_checkout(
    target: &Checkout<'_>,
    tree: ObjectId,
    meters: &Meters,
    sink: &Sink,
) -> Result<Vec<String>> {
    use rgit_unpack::{Merge, Options, Worktree};
    let hash = target.odb.hash_kind();
    let old = Index::new(hash);
    let checker = Checker::new(target.work_tree, hash, target.stat, None);
    let wt = Worktree {
        root: target.work_tree,
        checker: &checker,
        sink,
    };
    let mut opts = Options {
        reset: true,
        update: true,
        initial_checkout: true,
        ..Options::default()
    };
    let plan = rgit_unpack::plan(target.odb, &old, &Merge::OneWay(tree), Some(&wt), &mut opts)
        .map_err(|e| Error::fatal(e.to_string()))?;
    let converter = Converter::new(
        target.config,
        target.attr_options,
        Some(target.work_tree.to_path_buf()),
        target.git_dir,
        target.odb,
        // The planned index (once per clone): the converter keeps it
        // for its `text=auto` lookups, the plan is consumed below.
        Some(Box::new(plan.index().clone())),
        rgit_attr::Order::IndexFirst,
    )?;
    let smudge = Smudge(&converter, std::cell::RefCell::new(None));
    let applied = plan
        .detect_collisions()
        .apply_with_progress(target.odb, &wt, &smudge, meters);
    converter.finish();
    for d in converter.take_diagnostics() {
        sink.message(
            match d.level {
                crate::Level::Hint => rgit_progress::callback::Level::Hint,
                crate::Level::Warning => rgit_progress::callback::Level::Warning,
                _ => rgit_progress::callback::Level::Error,
            },
            &d.text,
        );
    }
    if let Some(e) = smudge.1.into_inner() {
        return Err(e);
    }
    for e in &applied.errors {
        sink.error(e);
    }
    applied
        .index
        .write_file(
            target.index_path,
            &rgit_fs::LockOptions::default(),
            &rgit_index::WriteOptions::default(),
        )
        .map_err(|e| Error::fatal(e.to_string()))?;
    Ok(applied.errors)
}
