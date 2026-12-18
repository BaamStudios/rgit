// SPDX-License-Identifier: MIT
//! `git sparse-checkout` (Documentation/git-sparse-checkout.adoc,
//! config/core.adoc `core.sparseCheckout*`, config/sparse.adoc): the
//! subcommands `init`, `list`, `set`, `add`, `reapply`, `disable`,
//! `check-rules` and `clean`, in cone and non-cone mode.
//!
//! The settings go to the worktree's `config.worktree`;
//! `extensions.worktreeConfig` is turned on first. The patterns are
//! written to `$GIT_DIR/info/sparse-checkout` of the worktree through a
//! lock file, after the work tree was brought in line with them
//! ([`rgit_unpack::reapply_sparse`]): paths leaving the checkout are
//! removed when up to date, paths entering it are written, everything
//! else is reported as a warning. In cone mode, directories outside the
//! cone that only hold ignored files are removed as well.
//!
//! `--[no-]sparse-index` sets `index.sparse`; the index is then written as
//! a sparse index (crate::sparse_index) or in full.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use rgit_fs::LockFile;
use rgit_index::Index;
use rgit_unpack::Worktree;
use rgit_worktree::ignore::Excludes;
use rgit_worktree::sparse::Sparse;
use rgit_worktree::stat::smudge_racy_entries;

use crate::messages::sparse_checkout as msg;
use crate::prelude::*;
use crate::repo::Mode;
use crate::repository::Repo;
use crate::sparse as shared;
use rgit_porcelain::sparse_checkout::{self as porcelain, os_path, sparse_dirs};

const SUBCOMMANDS: &[&str] = &[
    "init",
    "list",
    "set",
    "add",
    "reapply",
    "disable",
    "check-rules",
    "clean",
];

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut parser = Parser::new(
        msg::USAGE,
        SUBCOMMANDS.iter().map(|s| Opt::subcommand(s)).collect(),
    );
    let parsed = parser.parse(argv)?;
    drop(parser);
    let args = parsed.args;
    match parsed.subcommand.as_deref() {
        Some("init") => init(ctx, &args),
        Some("list") => list(ctx, &args),
        Some("set") => set_or_add(ctx, &args, false),
        Some("add") => set_or_add(ctx, &args, true),
        Some("reapply") => reapply(ctx, &args),
        Some("disable") => disable(ctx, &args),
        Some("check-rules") => check_rules(ctx, &args),
        Some("clean") => clean(ctx, &args),
        _ => Err(Die::Output(Parser::new(msg::USAGE, Vec::new()).usage_error())),
    }
}

/// The repository with a work tree (`this operation must be run in a work
/// tree` otherwise); outside a repository the worktree counts as not
/// sparse and `not_sparse` is the error.
fn open_worktree(ctx: &Context, not_sparse: &str) -> Result<Repo, Die> {
    match Repo::open_gently(ctx)? {
        Some(repo) => {
            repo.work_tree()?;
            Ok(repo)
        }
        None => Err(Die::Fatal(not_sparse.to_owned())),
    }
}

fn root(repo: &Repo) -> Result<PathBuf, Die> {
    Ok(repo.setup.cwd.join(repo.work_tree()?))
}

/// Reads the sparse-checkout file; `None` when it does not exist.
fn read_file(repo: &Repo) -> Option<Vec<u8>> {
    std::fs::read(shared::file_path(repo)).ok()
}

fn lossy(b: &[u8]) -> String {
    rgit_bstr::from_bytes(b).into_owned()
}

/// `path` quoted like `ls-tree` (with `core.quotePath`).
fn quoted(repo: &Repo, path: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    crate::quote::write_quoted(&mut out, path, repo.quote_path());
    out
}

// ----- configuration -------------------------------------------------

/// Writes `core.sparseCheckout`, `core.sparseCheckoutCone` and (when given)
/// `index.sparse` to the worktree configuration.
fn write_config(repo: &Repo, enabled: bool, cone: bool, sparse_index: Option<bool>) -> Result<(), Die> {
    porcelain::write_config(
        &repo.setup.common_dir,
        &repo.setup.git_dir,
        &repo.config,
        repo.shared(),
        enabled,
        cone,
        sparse_index,
    )
    .map_err(|e| {
        crate::repo_objects::print_diagnostics(&e.diagnostics);
        match e.fatal {
            Some(m) => Die::Fatal(m),
            None => Die::Exit(1),
        }
    })
}

/// The `--[no-]sparse-index` value (`-1` when not given).
fn tri(v: i32) -> Option<bool> {
    (v >= 0).then_some(v > 0)
}

// ----- work tree update ------------------------------------------------

/// Brings the index and work tree in line with `sparse`. Nothing happens
/// without an index file (an unborn checkout). `sparse_index`: the new
/// `index.sparse` when it changes. Returns the exit code.
fn update_worktree(repo: &Repo, sparse: &Sparse, sparse_index: Option<bool>) -> Result<(), Die> {
    let index_path = repo.setup.cwd.join(repo.index_path());
    if !index_path.exists() {
        return Ok(());
    }
    let root = root(repo)?;
    let lock = LockFile::acquire(&index_path, &repo.index_lock_options())
        .map_err(|e| Die::from_error(&e))?;
    // Sparse directories that stay outside the checkout stay as they are.
    let (mut index, mtime) = repo.read_index_sparse()?;
    let si = crate::sparse_index::test_env()
        .or(sparse_index)
        .unwrap_or_else(|| crate::sparse_index::configured(&repo.config));
    // Directories that leave the checkout are collapsed again from their
    // files, which then need to be there for the sparse directories below.
    let collapsing = |index: &rgit_index::Index| {
        index.entries().iter().any(|e| {
            !e.mode.is_dir() && {
                let dir = e
                    .path()
                    .iter()
                    .rposition(|&b| b == b'/')
                    .map_or(&b""[..], |n| &e.path()[..n]);
                !dir.is_empty()
                    && sparse.dir_match(dir) == Some(rgit_worktree::sparse::DirMatch::Excluded)
            }
        })
    };
    if index.is_sparse() && (!(si && sparse.is_cone()) || collapsing(&index)) {
        crate::sparse_index::expand(repo, &mut index)?;
    } else if index.is_sparse() {
        let outside = |dir: &[u8]| {
            let bare = dir.strip_suffix(b"/").unwrap_or(dir);
            sparse.dir_match(bare) == Some(rgit_worktree::sparse::DirMatch::Excluded)
        };
        crate::sparse_index::expand_where(repo, &mut index, &|d| !outside(d))?;
    }
    // The settings may have just been turned on.
    if !repo
        .config
        .bool("sparse.expectfilesoutsideofpatterns")
        .ok()
        .flatten()
        .unwrap_or(false)
    {
        shared::clear_present_files(&root, &mut index);
    }
    let checker = repo.checker(mtime)?;
    let wt = Worktree {
        root: &root,
        checker: &checker,
        sink: &crate::callbacks::stderr_sink(),
    };
    let plan = rgit_unpack::reapply_sparse(repo.odb(), &index, &wt, sparse)
        .map_err(crate::commands::read_tree::unpack_failed)?;
    // Directories may have left the checkout: collapse them again.
    crate::sparse_index::unpacked();
    let conv = crate::convert::Converter::checkout(repo, plan.index())?;
    let applied = plan.apply(repo.odb(), &wt, &conv);
    shared::print_warnings(&applied.sparse_warnings, true);
    let mut index = applied.index;
    if let Some(reference) = mtime {
        let _ = smudge_racy_entries(&mut index, reference, &checker);
    }
    // The index is written for the new patterns and setting.
    crate::sparse_index::set_patterns(
        repo,
        (si && sparse.is_cone()).then(|| sparse.clone()),
    );
    crate::switch_branch::write_index(repo, &index, lock)?;
    for e in &applied.errors {
        eprintln!("error: {e}");
    }
    if sparse.is_cone() {
        remove_ignored_dirs(repo, &root, &index, sparse);
    }
    Ok(())
}

fn excludes(repo: &Repo, root: &Path) -> Excludes {
    crate::commands::add::build_excludes(repo, root)
}

/// Cone mode: removes the directories outside the cone that only hold
/// ignored files, and warns about those with other untracked files.
fn remove_ignored_dirs(repo: &Repo, root: &Path, index: &Index, sparse: &Sparse) {
    let mut ex = excludes(repo, root);
    porcelain::remove_ignored_dirs(root, index, sparse, &mut ex, repo.ignore_case(), &mut |w| {
        eprintln!("warning: {w}");
    });
}

/// Takes the lock on the sparse-checkout file (creating `info/`).
fn lock_file(repo: &Repo) -> Result<LockFile, Die> {
    let path = shared::file_path(repo);
    if let Some(dir) = path.parent() {
        let _ = rgit_fs::create_dir_all_shared(dir, repo.shared());
    }
    LockFile::acquire(&path, &repo.index_lock_options()).map_err(|e| Die::from_error(&e))
}

/// Updates the work tree for `data` and writes it as the new
/// sparse-checkout file (`sparse_index`: the new `index.sparse`, if set).
fn write_patterns(
    repo: &Repo,
    data: &[u8],
    cone: bool,
    sparse_index: Option<bool>,
) -> Result<(), Die> {
    let mut lock = lock_file(repo)?;
    let sparse = shared::parse(data, cone, shared::ignore_case(&repo.config));
    update_worktree(repo, &sparse, sparse_index)?;
    lock.write_all(data).map_err(|e| Die::from_error(&e))?;
    lock.commit().map_err(|e| Die::from_error(&e))?;
    Ok(())
}

/// `clone --sparse`: turns on a cone-mode sparse checkout of the top
/// level files before the initial checkout and returns its patterns.
pub fn init_for_clone(repo: &Repo) -> Result<Sparse, Die> {
    write_config(repo, true, true, None)?;
    let data = porcelain::DEFAULT_PATTERNS;
    let mut lock = lock_file(repo)?;
    lock.write_all(data).map_err(|e| Die::from_error(&e))?;
    lock.commit().map_err(|e| Die::from_error(&e))?;
    Ok(shared::parse(data, true, shared::ignore_case(&repo.config)))
}

// ----- subcommands -------------------------------------------------------

fn init(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let cone = Cell::new(-1);
    let sparse_index = Cell::new(-1);
    let mut parser = Parser::new(
        msg::USAGE_INIT,
        vec![
            Opt::bool(None, "cone", &cone, msg::HELP_CONE),
            Opt::bool(None, "sparse-index", &sparse_index, msg::HELP_SPARSE_INDEX),
        ],
    );
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(Die::Output(parser.usage_error()));
    }
    drop(parser);
    let repo = Repo::open(ctx, Mode::Required)?;
    repo.work_tree()?;
    let cone = decide_cone(&repo, cone.get());
    write_config(&repo, true, cone, tri(sparse_index.get()))?;
    let data = match read_file(&repo) {
        Some(d) => d,
        None => porcelain::DEFAULT_PATTERNS.to_vec(),
    };
    write_patterns(&repo, &data, cone, tri(sparse_index.get()))?;
    Ok(0)
}

/// The mode of `set`/`init`/`reapply`: the flag, else the current setting
/// while sparse, else cone mode.
fn decide_cone(repo: &Repo, flag: i32) -> bool {
    porcelain::decide_cone(&repo.config, tri(flag))
}

fn list(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let repo = open_worktree(ctx, msg::NOT_SPARSE)?;
    if !shared::enabled(&repo.config) {
        return Err(Die::Fatal(msg::NOT_SPARSE.into()));
    }
    let mut parser = Parser::new(msg::USAGE_LIST, Vec::new());
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(Die::Output(parser.usage_error()));
    }
    let Some(data) = read_file(&repo) else {
        eprintln!("warning: {}", msg::NOT_SPARSE_NO_FILE);
        return Ok(0);
    };
    let cone = shared::cone_config(&repo.config).unwrap_or(false);
    let sparse = shared::parse(&data, cone, false);
    drop(sparse);
    let mut out = Vec::new();
    match porcelain::listed(&data, cone) {
        porcelain::Listed::Dirs(dirs) => {
            for d in dirs {
                out.extend_from_slice(&quoted(&repo, &d));
                out.push(b'\n');
            }
        }
        porcelain::Listed::Patterns(lines) => {
            for line in lines {
                out.extend_from_slice(&line);
                out.push(b'\n');
            }
        }
    }
    let _ = rgit_fs::stdio::stdout().write_all(&out);
    Ok(0)
}

/// Reads newline-separated arguments from stdin (C-style quoted ones
/// unquoted when `unquote`).
fn stdin_lines(unquote: bool) -> Vec<Vec<u8>> {
    let mut data = Vec::new();
    let _ = std::io::stdin().read_to_end(&mut data);
    let mut out = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        if unquote && line.first() == Some(&b'"') {
            if let Some(u) = crate::quote::c_unquote(line) {
                out.push(u);
                continue;
            }
        }
        out.push(line.to_vec());
    }
    out
}

/// A cone-mode argument unquoted (when it starts with `"`).
fn unquoted(arg: &[u8]) -> Vec<u8> {
    if arg.first() == Some(&b'"') {
        crate::quote::c_unquote(arg).unwrap_or_else(|| arg.to_vec())
    } else {
        arg.to_vec()
    }
}

fn set_or_add(ctx: &mut Context, argv: &[String], add: bool) -> CmdResult {
    let cone = Cell::new(-1);
    let sparse_index = Cell::new(-1);
    let skip_checks = Cell::new(false);
    let use_stdin = Cell::new(false);
    let repo_for_add = if add {
        let repo = open_worktree(ctx, msg::NO_SPARSE_TO_ADD)?;
        if !shared::enabled(&repo.config) {
            return Err(Die::Fatal(msg::NO_SPARSE_TO_ADD.into()));
        }
        Some(repo)
    } else {
        None
    };
    let mut opts = Vec::new();
    if !add {
        opts.push(Opt::bool(None, "cone", &cone, msg::HELP_CONE));
        opts.push(Opt::bool(None, "sparse-index", &sparse_index, msg::HELP_SPARSE_INDEX));
    }
    opts.push(Opt::flag(None, "skip-checks", &skip_checks, msg::HELP_SKIP_CHECKS).noneg());
    if add {
        opts.push(Opt::flag(None, "stdin", &use_stdin, msg::HELP_STDIN));
    } else {
        opts.push(Opt::flag(None, "stdin", &use_stdin, msg::HELP_STDIN).noneg());
    }
    let mut parser = Parser::new(if add { msg::USAGE_ADD } else { msg::USAGE_SET }, opts);
    let args = parser.parse(argv)?.args;
    drop(parser);
    let repo = match repo_for_add {
        Some(r) => r,
        None => {
            let r = Repo::open(ctx, Mode::Required)?;
            r.work_tree()?;
            r
        }
    };
    let cone = if add {
        shared::cone_config(&repo.config).unwrap_or(true)
    } else {
        decide_cone(&repo, cone.get())
    };
    let raw: Vec<Vec<u8>> = if use_stdin.get() {
        stdin_lines(cone)
    } else {
        args.iter().map(|a| crate::argv::bytes(a)).collect()
    };
    let prefix = repo.prefix();
    let (index, _) = repo.read_index()?;
    let raw: Vec<Vec<u8>> = if cone {
        raw.iter().map(|a| unquoted(a)).collect()
    } else {
        raw
    };
    let change = porcelain::Change {
        add,
        cone,
        skip_checks: skip_checks.get(),
        prefix: &prefix,
    };
    let existing = if add { read_file(&repo) } else { None };
    let data = porcelain::new_patterns(&change, &index, existing.as_deref(), &raw, &mut |w| {
        eprintln!("warning: {w}");
    })
    .map_err(|e| {
        // The extension is on before the arguments are checked.
        let cwd = &repo.setup.cwd;
        let _ = porcelain::worktree_config(
            &cwd.join(&repo.setup.common_dir),
            &cwd.join(&repo.setup.git_dir),
            &repo.config,
            repo.shared(),
        );
        Die::from_error(&e)
    })?;
    drop(index);
    if !add {
        write_config(&repo, true, cone, tri(sparse_index.get()))?;
    }
    write_patterns(&repo, &data, cone, tri(sparse_index.get()))?;
    Ok(0)
}

fn reapply(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let repo = open_worktree(ctx, msg::MUST_BE_SPARSE_REAPPLY)?;
    if !shared::enabled(&repo.config) {
        return Err(Die::Fatal(msg::MUST_BE_SPARSE_REAPPLY.into()));
    }
    let cone = Cell::new(-1);
    let sparse_index = Cell::new(-1);
    let mut parser = Parser::new(
        msg::USAGE_REAPPLY,
        vec![
            Opt::bool(None, "cone", &cone, msg::HELP_CONE),
            Opt::bool(None, "sparse-index", &sparse_index, msg::HELP_SPARSE_INDEX),
        ],
    );
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(Die::Output(parser.usage_error()));
    }
    drop(parser);
    let cone_mode = decide_cone(&repo, cone.get());
    if cone.get() >= 0 || sparse_index.get() >= 0 {
        write_config(&repo, true, cone_mode, tri(sparse_index.get()))?;
    }
    let data = read_file(&repo).unwrap_or_default();
    let sparse = shared::parse(&data, cone_mode, shared::ignore_case(&repo.config));
    update_worktree(&repo, &sparse, tri(sparse_index.get()))?;
    Ok(0)
}

fn disable(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut parser = Parser::new(msg::USAGE_DISABLE, Vec::new());
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(Die::Output(parser.usage_error()));
    }
    drop(parser);
    let repo = Repo::open(ctx, Mode::Required)?;
    repo.work_tree()?;
    let (all, _) = Sparse::parse(b"/*\n", false, false);
    let _lock = lock_file(&repo)?;
    // The index is read without the sparse index already.
    crate::sparse_index::set_patterns(&repo, None);
    update_worktree(&repo, &all, Some(false))?;
    write_config(&repo, false, false, Some(false))?;
    Ok(0)
}

fn check_rules(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let nul = Cell::new(false);
    let skip_checks = Cell::new(false);
    let cone = Cell::new(-1);
    let rules_file = RefCell::new(None::<String>);
    let mut parser = Parser::new(
        msg::USAGE_CHECK_RULES,
        vec![
            Opt::flag('z', None, &nul, msg::HELP_Z),
            Opt::flag(None, "skip-checks", &skip_checks, msg::HELP_SKIP_CHECKS).hidden(),
            Opt::bool(None, "cone", &cone, msg::HELP_RULES_CONE),
            Opt::string(None, "rules-file", &rules_file, msg::ARGH_FILE, msg::HELP_RULES_FILE),
        ],
    );
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(Die::Output(parser.usage_error()));
    }
    drop(parser);
    let repo = Repo::open(ctx, Mode::Required)?;
    let icase = shared::ignore_case(&repo.config);
    let sparse = match rules_file.into_inner() {
        Some(f) => {
            let path = repo.setup.original_cwd.join(&f);
            let data = std::fs::read(&path)
                .map_err(|_| Die::Fatal(msg::unable_to_load(&path.display().to_string())))?;
            if cone.get() == 0 {
                shared::parse(&data, false, icase)
            } else {
                let dirs: Vec<Vec<u8>> = data
                    .split(|&b| b == b'\n')
                    .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
                    .filter(|l| !l.is_empty())
                    .map(|l| porcelain::cone_dir(b"", &unquoted(l)))
                    .collect();
                Sparse::from_cone_dirs(&dirs, icase)
            }
        }
        None => {
            let data = read_file(&repo).unwrap_or_default();
            shared::parse(&data, decide_cone(&repo, cone.get()), icase)
        }
    };
    let mut input = Vec::new();
    let _ = std::io::stdin().lock().read_to_end(&mut input);
    let sep = if nul.get() { b'\0' } else { b'\n' };
    let mut out = Vec::new();
    let mut items: Vec<&[u8]> = input.split(|&b| b == sep).collect();
    if items.last().is_some_and(|l| l.is_empty()) {
        items.pop();
    }
    for item in items {
        let path = if !nul.get() && item.first() == Some(&b'"') {
            crate::quote::c_unquote(item).unwrap_or_else(|| item.to_vec())
        } else {
            item.to_vec()
        };
        if sparse.includes(&path) {
            if nul.get() {
                out.extend_from_slice(&path);
                out.push(0);
            } else {
                out.extend_from_slice(&quoted(&repo, &path));
                out.push(b'\n');
            }
        }
    }
    let _ = rgit_fs::stdio::stdout().write_all(&out);
    Ok(0)
}

fn clean(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let repo = open_worktree(ctx, msg::MUST_BE_SPARSE_CLEAN)?;
    if !shared::enabled(&repo.config) {
        return Err(Die::Fatal(msg::MUST_BE_SPARSE_CLEAN.into()));
    }
    let dry_run = Cell::new(false);
    let force = Cell::new(false);
    let verbose = Cell::new(false);
    let mut parser = Parser::new(
        msg::USAGE_CLEAN,
        vec![
            Opt::flag('n', "dry-run", &dry_run, msg::HELP_DRY_RUN),
            Opt::flag('f', "force", &force, msg::HELP_FORCE),
            Opt::flag('v', "verbose", &verbose, msg::HELP_VERBOSE),
        ],
    );
    let args = parser.parse(argv)?.args;
    if !args.is_empty() {
        return Err(Die::Output(parser.usage_error()));
    }
    drop(parser);
    if !shared::cone_config(&repo.config).unwrap_or(false) {
        return Err(Die::Fatal(msg::MUST_BE_CONE_CLEAN.into()));
    }
    let require_force = repo
        .config
        .bool("clean.requireforce")
        .ok()
        .flatten()
        .unwrap_or(true);
    if require_force && !force.get() && !dry_run.get() {
        return Err(Die::Fatal(msg::REFUSING_TO_CLEAN.into()));
    }
    let data = read_file(&repo).unwrap_or_default();
    let sparse = shared::parse(&data, true, shared::ignore_case(&repo.config));
    if !sparse.is_cone() {
        return Err(Die::Fatal(msg::MUST_BE_CONE_CLEAN.into()));
    }
    let (index, _) = repo.read_index()?;
    if index.has_conflicts() {
        return Err(Die::Fatal(msg::SPARSE_INDEX_CONFLICTS.into()));
    }
    let root = root(&repo)?;
    let prefix = repo.prefix();
    let mut out = String::new();
    for dir in sparse_dirs(&index, &sparse) {
        let full = os_path(&root, &dir);
        if !std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir()) {
            continue;
        }
        let mut shown_dir = dir.clone();
        shown_dir.push(b'/');
        let shown = |p: &[u8]| lossy(&crate::quote::relative_to(p, &prefix));
        if verbose.get() {
            let mut files = Vec::new();
            list_files(&root, &dir, &mut files);
            for f in files {
                let line = if dry_run.get() {
                    msg::would_remove(&shown(&f))
                } else {
                    msg::removing(&shown(&f))
                };
                out.push_str(&line);
                out.push('\n');
            }
        } else {
            let line = if dry_run.get() {
                msg::would_remove(&shown(&shown_dir))
            } else {
                msg::removing(&shown(&shown_dir))
            };
            out.push_str(&line);
            out.push('\n');
        }
        if !dry_run.get() && std::fs::remove_dir_all(&full).is_err() {
            eprintln!("warning: {}", msg::failed_to_remove(&lossy(&dir)));
        }
    }
    print!("{out}");
    Ok(0)
}

/// Every file below `dir`, sorted, depth first.
fn list_files(root: &Path, dir: &[u8], out: &mut Vec<Vec<u8>>) {
    let Ok(rd) = std::fs::read_dir(os_path(root, dir)) else {
        return;
    };
    let mut names: Vec<(Vec<u8>, bool)> = rd
        .flatten()
        .map(|e| {
            let is_dir = e.file_type().is_ok_and(|t| t.is_dir());
            (crate::index_config::precompose().file_name(&e.file_name()), is_dir)
        })
        .collect();
    names.sort();
    for (name, is_dir) in names {
        let mut rel = dir.to_vec();
        rel.push(b'/');
        rel.extend_from_slice(&name);
        if is_dir {
            list_files(root, &rel, out);
        } else {
            out.push(rel);
        }
    }
}
