// SPDX-License-Identifier: MIT
//! `git diff-index` (Documentation/git-diff-index.adoc): a tree against the
//! index (`--cached`) or the work tree, `--merge-base`. No `-m`.

use rgit_object::ObjectKind;

use crate::diff::collect::{self, WorkTree};
use crate::diff::output::Output;
use crate::diff::{self, options::usage_exit};
use crate::messages::diff as msg;
use crate::prelude::*;
use crate::repo::Mode;
use crate::repository::Repo;

fn usage() -> Die {
    usage_exit(format!("{}{}", msg::DIFF_INDEX_USAGE, msg::COMMON_OPTIONS))
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    if let Some(code) = diff::help(argv, &format!("{}{}", msg::DIFF_INDEX_USAGE, msg::COMMON_OPTIONS)) {
        return Ok(code);
    }
    let mut cached = false;
    let mut merge_base = false;
    // `-m`: files missing from the work tree count as unchanged.
    let mut missing_unchanged = false;
    let parsed = diff::parse_args(
        &argv[1..],
        |a| match a {
            "--cached" => {
                cached = true;
                Ok(true)
            }
            "--merge-base" => {
                merge_base = true;
                Ok(true)
            }
            "-m" => {
                missing_unchanged = true;
                Ok(true)
            }
            _ => Ok(false),
        },
        |_| usage(),
    )?;
    let mut opts = parsed.opts;
    let mut args = parsed.args;
    if args.is_empty() || parsed.dashdash_at == Some(0) {
        return Err(usage());
    }
    let formats = opts.formats(false)?;
    let mut repo = Repo::open(ctx, Mode::RequiredQuiet)?;
    let spec = args.remove(0);
    // One tree-ish only: a second revision is a usage error.
    let paths_end = parsed.dashdash_at.map_or(args.len(), |d| d - 1);
    if spec.contains("..") || args[..paths_end].first().is_some_and(|a| repo.resolve(a).is_some()) {
        return Err(usage());
    }
    diff::verify_paths(&repo, &args[..paths_end])?;
    let mut id = repo
        .resolve(&spec)
        .ok_or_else(|| Die::Fatal(crate::messages::ambiguous_argument(&spec)))?;
    if merge_base {
        let head = repo
            .resolve("HEAD")
            .ok_or_else(|| Die::Fatal(msg::NO_MERGE_BASE_FOUND.to_owned()))?;
        id = diff::single_merge_base(ctx, &mut repo, id, head)?;
    }
    let tree = repo
        .peel_to(id, ObjectKind::Tree)
        .ok_or_else(|| Die::Fatal(msg::bad_tree_object(&spec)))?;
    opts.resolve_objects(&mut repo)?;
    let pathspec = diff::pathspec(ctx, &repo, &args)?;
    let depth = diff::index_max_depth(&repo, &opts, diff::DepthSide::Index)?;
    let (pathspec, attr_filter) = diff::attr_split(ctx, &mut repo, pathspec)?;
    let repo = repo;
    // Sparse directory entries holding what `tree` has there are skipped
    // by the comparison.
    let (mut index, mtime) = repo.read_index_sparse()?;
    crate::sparse_index::expand_unless_same(&repo, &mut index, Some(tree))?;
    let index = index;
    let pairs = if cached {
        // Intent-to-add entries are empty files here unless
        // `--ita-invisible-in-index` hides them.
        let ita_invisible = opts.ita_invisible == Some(true);
        collect::index(&repo, &tree, &index, &pathspec, None, ita_invisible)?
    } else {
        let root = repo.work_tree()?;
        let checker = repo.checker(mtime)?;
        let submodules =
            crate::submodules::IgnoreRules::for_index(&repo, &index, opts.ignore_submodules()?, false)?;
        let wt = WorkTree {
            root: &root,
            checker: &checker,
            hash: repo.hash,
            submodules: &crate::diff::Submodules::new(submodules.as_ref(), repo.hash),
            dirty: Default::default(),
            stat_only: Default::default(),
            preload: crate::commands::status::preload_threads(&repo),
        };
        let mut pairs = collect::index(&repo, &tree, &index, &pathspec, Some(&wt), false)?;
        if missing_unchanged {
            // A deleted work tree file is its index entry.
            pairs.retain_mut(|p| {
                if p.new.is_some() || p.unmerged {
                    return true;
                }
                let Some(e) = index
                    .entries()
                    .iter()
                    .find(|e| e.path() == &p.path[..] && e.stage() == rgit_index::Stage::MERGED)
                else {
                    return true;
                };
                let side = collect::Side {
                    mode: e.mode.0,
                    oid: e.id,
                    file: None,
                };
                let same = p
                    .old
                    .as_ref()
                    .is_some_and(|o| o.oid == side.oid && o.mode == side.mode);
                p.new = Some(side);
                !same
            });
        }
        pairs
    };
    let mut pairs = if opts.copies_harder {
        collect::with_unmodified(pairs, collect::tree_files(&repo, &tree, &pathspec)?)
    } else {
        pairs
    };
    crate::submodules::IgnoreRules::drop_ignored(&repo, &mut pairs, opts.ignore_submodules()?, false)?;
    diff::attr_retain(&repo, &mut pairs, attr_filter)?;
    diff::retain_max_depth(&mut pairs, &pathspec, depth);
    let mut out = Output::new(Some(&repo), repo.hash, &opts, formats, false)?;
    out.set_color(&opts)?;
    let (bytes, changed) = out.render(pairs)?;
    Ok(out.finish(&bytes, changed, &opts))
}
