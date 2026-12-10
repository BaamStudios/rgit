// SPDX-License-Identifier: MIT
//! `git write-tree` (Documentation/git-write-tree.adoc): create a tree
//! object from the index. The tree building lives in `rgit-commit`.

use rgit_commit::{WriteTreeError, WriteTreeOptions};
use rgit_hash::ObjectId;
use rgit_index::Index;

use crate::messages::write_tree as msg;
use crate::prelude::*;
use crate::repo::Mode;
use crate::repository::Repo;

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let missing_ok = Cell::new(false);
    let prefix = RefCell::new(None);
    let mut parser = Parser::new(
        msg::WRITE_TREE_USAGE,
        vec![
            Opt::flag(None, "missing-ok", &missing_ok, msg::HELP_MISSING_OK),
            Opt::string(None, "prefix", &prefix, "<prefix>/", msg::HELP_PREFIX).literal_argh(),
        ],
    );
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(parser.usage_error().into());
    }
    drop(parser);
    let repo = Repo::open(ctx, Mode::Required)?;
    let prefix = prefix.into_inner();
    let oid = if prefix.is_none() {
        write_tree_and_cache(&repo, missing_ok.get())?
    } else {
        let (index, _) = repo.read_index_sparse()?;
        write_tree(&repo, &index, missing_ok.get(), prefix.as_deref())?
    };
    println!("{oid}");
    Ok(0)
}

/// Writes the trees of the whole index and records them in its cache tree
/// (written back when it changed and the index can be locked), as git does.
fn write_tree_and_cache(repo: &Repo, missing_ok: bool) -> Result<ObjectId, Die> {
    let index_path = repo.setup.cwd.join(repo.index_path());
    let lock = rgit_fs::LockFile::acquire(&index_path, &repo.index_lock_options()).ok();
    let (mut index, _) = repo.read_index_sparse()?;
    // Check and report like a plain write first.
    let oid = write_tree(repo, &index, missing_ok, None)?;
    let opts = WriteTreeOptions {
        missing_ok,
        prefix: None,
    };
    let cache = rgit_commit::write_tree_cached(repo.odb(), &index, &opts)
        .ok()
        .and_then(|(_, c)| c);
    if let Some(lock) = lock {
        if cache.is_some() && index.cache_tree() != cache.as_ref() {
            index.set_cache_tree(cache);
            let _ = crate::switch_branch::write_index(repo, &index, lock);
        }
    }
    Ok(oid)
}

/// Write the trees for `index` (or its `prefix` subdirectory) to the
/// object database and return the top tree's id; problems are reported
/// the way `git write-tree` reports them.
pub fn write_tree(
    repo: &Repo,
    index: &Index,
    missing_ok: bool,
    prefix: Option<&str>,
) -> Result<ObjectId, Die> {
    write_tree_or(repo, index, missing_ok, prefix, || {
        Die::Fatal(msg::ERROR_BUILDING_TREES.into())
    })
}

/// [`write_tree`] with the caller's final complaint when the trees cannot
/// be built (`commit` says `error: Error building trees`).
pub fn write_tree_or(
    repo: &Repo,
    index: &Index,
    missing_ok: bool,
    prefix: Option<&str>,
    failed: impl Fn() -> Die,
) -> Result<ObjectId, Die> {
    let opts = WriteTreeOptions { missing_ok, prefix };
    rgit_commit::write_tree(repo.odb(), index, &opts).map_err(|e| match e {
        WriteTreeError::Unmerged(paths) => {
            for p in paths {
                eprintln!("{}", msg::unmerged(&String::from_utf8_lossy(&p)));
            }
            failed()
        }
        WriteTreeError::DirectoryFile(pairs) => {
            for (file, below) in pairs {
                eprintln!(
                    "{}",
                    msg::both_file_and_dir(
                        &String::from_utf8_lossy(&file),
                        &String::from_utf8_lossy(&below)
                    )
                );
            }
            failed()
        }
        WriteTreeError::MissingObject { mode, id, path } => {
            eprintln!(
                "error: {}",
                msg::invalid_object(mode, &id.to_hex(), &String::from_utf8_lossy(&path))
            );
            failed()
        }
        WriteTreeError::PrefixNotFound(p) => Die::Fatal(msg::prefix_not_found(&p)),
        WriteTreeError::BadMode => failed(),
        WriteTreeError::Odb(e) => {
            for line in e.git_lines() {
                eprintln!("error: {line}");
            }
            failed()
        }
    })
}
