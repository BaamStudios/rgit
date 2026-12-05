// SPDX-License-Identifier: MIT
//! `git add` (Documentation/git-add.adoc): new and modified files and
//! removals under the given pathspecs, `-A`, `-u`, `-n`, `-v`, `-f`,
//! `-N`/`--intent-to-add`, `--chmod=(+|-)x`, `--ignore-errors`
//! (`add.ignoreErrors`), `--ignore-missing` (with `--dry-run`),
//! `--pathspec-from-file`/`--pathspec-file-nul`; `--sparse` is accepted.
//! Ignore rules come from rgit-worktree, the index is written with racy
//! entries smudged.
//!
//! Behaviour determined against the reference git (spec gaps, issue #41):
//!
//! - With `-N`, matched tracked files are listed (`add '<path>'`) but not
//!   updated, deleted ones are removed; new files get an empty
//!   intent-to-add entry without being read.
//! - `--chmod` applies to every index entry matched by the pathspecs after
//!   adding, also to unchanged ones; without pathspecs it does nothing.
//!   Symbolic links and submodules fail with `cannot chmod` (exit 255).
//! - A file that cannot be read fails the tracked phase ("updating files
//!   failed") or the new-file phase ("adding files failed"), unless
//!   `--ignore-errors` is given; then the others are added and the exit
//!   code is 1.
//! - An ignored directory is reported (instead of its files) when a
//!   pathspec names it or a path below it. A pathspec that matched nothing
//!   is accepted when it names an existing ignored path; with
//!   `--ignore-missing` a missing path that would be ignored is reported
//!   as ignored and other missing paths are accepted.
//!
//! Regular files go through the content conversion (filter drivers, line
//! endings, `ident`, `working-tree-encoding`, see `crate::convert`).
//!
//! `-p`, `-i` and `-e` are in `crate::interactive`.
//!
//! Not done yet: untracked nested repositories.

use std::path::{Path, PathBuf};

use rgit_index::{AddOptions, Entry, Index, Mode, NameHash, Stage};
use rgit_object::ObjectKind;
use rgit_pathspec::{DirInterest, MatchKind, ParseOptions, Pathspec};
use rgit_worktree::ignore::{Excludes, default_excludes_file};
use rgit_worktree::stat::{
    Checker, Status, mode_from_metadata, smudge_racy_entries, stat_from_metadata,
};

use crate::attributes::PathspecAttrs;
use crate::messages::add as msg;
use crate::prelude::*;
use crate::repo::Mode as RepoMode;
use crate::repository::{self, Repo};

fn lossy(p: &[u8]) -> String {
    String::from_utf8_lossy(p).into_owned()
}

fn os_path(root: &Path, rel: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        root.join(std::ffi::OsStr::from_bytes(rel))
    }
    #[cfg(not(unix))]
    {
        root.join(String::from_utf8_lossy(rel).as_ref())
    }
}

/// Why [`entry_for`] failed.
pub(crate) enum EntryError {
    /// The file could not be read (git's `error:` text).
    Read(String),
    /// A fatal conversion problem (`core.safecrlf=true`, encodings).
    Fatal(Die),
}

impl From<EntryError> for Die {
    fn from(e: EntryError) -> Die {
        match e {
            EntryError::Read(m) => Die::Fatal(m),
            EntryError::Fatal(d) => d,
        }
    }
}

/// Matches `path` against `spec`, evaluating `attr:` magic with `attrs`
/// (without it, `attr:` requirements count as met).
fn spec_match(
    spec: &Pathspec,
    attrs: Option<&RefCell<PathspecAttrs<'_>>>,
    path: &[u8],
    seen: Option<&mut [bool]>,
) -> Option<MatchKind> {
    match attrs {
        Some(a) => spec.match_path_with(path, seen, &mut |p, s| a.borrow_mut().check(p, s)),
        None => match seen {
            Some(seen) => spec.match_path_seen(path, seen),
            None => spec.match_path(path),
        },
    }
}

struct Walk<'a, 'b> {
    root: PathBuf,
    index: &'a Index,
    pathspec: &'a Pathspec,
    attrs: Option<&'a RefCell<PathspecAttrs<'b>>>,
    excludes: Excludes,
    force: bool,
    seen: Vec<bool>,
    found: Vec<(Vec<u8>, bool)>,
    ignored: Vec<Vec<u8>>,
    /// `core.ignoreCase`: the index paths by folded name.
    names: Option<&'a NameHash>,
}

impl Walk<'_, '_> {
    /// Whether a pathspec names the directory `dir` or a path below it.
    fn names_inside(&self, dir: &[u8]) -> bool {
        self.pathspec.items().iter().any(|it| {
            if it.is_exclude() {
                return false;
            }
            let p = it.pattern();
            let p = p.strip_suffix(b"/").unwrap_or(p);
            p == dir || (p.len() > dir.len() && p.starts_with(dir) && p[dir.len()] == b'/')
        })
    }

    /// Whether the index has the file `path` (with `core.ignoreCase`: in
    /// any case).
    fn tracked(&self, path: &[u8]) -> bool {
        !self.index.path_range(path).is_empty() || self.names.is_some_and(|n| n.has_file(path))
    }

    /// Whether the index has entries below directory `path`.
    fn tracked_below(&self, path: &[u8]) -> bool {
        !self.index.dir_range(path).is_empty() || self.names.is_some_and(|n| n.dir(path).is_some())
    }

    /// With `core.ignoreCase`, git reads the leading directory of a
    /// pathspec as it was typed, not as the file system spells it:
    /// `dir/SUB/file` finds `file` in `dir/sub` under the typed name (the
    /// index then keeps the spelling it already has for the directory).
    /// Walks those directories whose spelling the regular walk cannot reach.
    fn walk_typed_directories(&mut self) {
        let mut dirs: Vec<Vec<u8>> = Vec::new();
        for it in self.pathspec.items() {
            if it.is_exclude() {
                continue;
            }
            let literal = &it.pattern()[..it.nowildcard_len().min(it.pattern().len())];
            let Some(slash) = literal.iter().rposition(|&b| b == b'/') else {
                continue;
            };
            let dir = &literal[..=slash];
            if !dirs.iter().any(|d| d == dir) && !self.spelled_as_on_disk(dir) {
                dirs.push(dir.to_vec());
            }
        }
        for dir in dirs {
            self.walk(&dir, false);
        }
    }

    /// Whether every component of `dir` (ending in `/`) is a name its
    /// parent directory lists, so that the regular walk gets there.
    fn spelled_as_on_disk(&self, dir: &[u8]) -> bool {
        let mut at = 0;
        while let Some(len) = dir[at..].iter().position(|&b| b == b'/') {
            let name = &dir[at..at + len];
            let Ok(mut rd) = std::fs::read_dir(os_path(&self.root, &dir[..at])) else {
                return true;
            };
            if !rd.any(|e| {
                e.is_ok_and(|e| crate::index_config::precompose().file_name(&e.file_name()) == name)
            }) {
                return false;
            }
            at += len + 1;
        }
        true
    }

    fn walk(&mut self, dir: &[u8], parent_excluded: bool) {
        let Ok(rd) = std::fs::read_dir(os_path(&self.root, dir)) else {
            return;
        };
        let mut entries: Vec<(Vec<u8>, std::fs::FileType)> = rd
            .flatten()
            .filter_map(|e| {
                let name = crate::index_config::precompose().file_name(&e.file_name());
                Some((name, e.file_type().ok()?))
            })
            .collect();
        entries.sort_by(|a, b| a.0.cmp(&b.0));
        for (name, ft) in entries {
            if name == b".git" {
                continue;
            }
            let mut path = dir.to_vec();
            path.extend_from_slice(&name);
            if ft.is_dir() {
                // A submodule is handled with the tracked files; a tracked
                // file that turned into a directory is walked (adding a
                // file below it replaces the entry).
                if self.index.entries_for_path(&path).iter().any(|e| e.mode.is_gitlink()) {
                    continue;
                }
                if !self.pathspec.is_empty()
                    && self.pathspec.dir_interest(&path) == DirInterest::None
                {
                    continue;
                }
                let excluded = parent_excluded || self.excludes.is_excluded(&path, true);
                let dot_git = os_path(&self.root, &path).join(".git");
                if !self.tracked_below(&path)
                    && std::fs::symlink_metadata(&dot_git).is_ok()
                    && !crate::repo::is_main_git_dir(&dot_git)
                {
                    // An embedded repository: added as a gitlink when a
                    // pathspec names it (not a path inside it).
                    if excluded && !self.force {
                        if self.names_inside(&path) {
                            self.ignored.push(path);
                        }
                        continue;
                    }
                    let mut slashed = path.clone();
                    slashed.push(b'/');
                    if !self.pathspec.is_empty() {
                        let hit = spec_match(self.pathspec, self.attrs, &path, Some(&mut self.seen))
                            .is_some()
                            | spec_match(self.pathspec, self.attrs, &slashed, Some(&mut self.seen))
                                .is_some();
                        if !hit {
                            continue;
                        }
                    }
                    self.found.push((path, true));
                    continue;
                }
                if excluded && !self.force {
                    // Nothing below is added; the directory itself is
                    // reported when a pathspec reaches into it.
                    if self.names_inside(&path) {
                        self.ignored.push(path);
                    }
                    continue;
                }
                path.push(b'/');
                self.walk(&path, excluded);
            } else {
                if self.tracked(&path) {
                    continue;
                }
                let kind = if self.pathspec.is_empty() {
                    Some(MatchKind::Recursive)
                } else {
                    spec_match(self.pathspec, self.attrs, &path, None)
                };
                let Some(kind) = kind else { continue };
                let excluded = parent_excluded || self.excludes.is_excluded(&path, false);
                if excluded && !self.force {
                    if kind == MatchKind::Exact {
                        self.ignored.push(path);
                    }
                    continue;
                }
                if !self.pathspec.is_empty() {
                    let _ = spec_match(self.pathspec, self.attrs, &path, Some(&mut self.seen));
                }
                self.found.push((path, false));
            }
        }
    }
}

pub(crate) fn build_excludes(repo: &Repo, root: &Path) -> Excludes {
    let mut ex = Excludes::new(root.to_path_buf());
    ex.set_ignore_case(repo.config.bool("core.ignorecase").ok().flatten().unwrap_or(false));
    ex.set_per_directory(b".gitignore".to_vec());
    let env = rgit_config::SystemEnv::default();
    let file = match repo.config.path("core.excludesfile", &env) {
        Ok(Some(p)) => Some(p),
        _ => default_excludes_file(|k| std::env::var_os(k)),
    };
    let info = rgit_fs::path::join(&repo.setup.common_dir, "info/exclude");
    ex.add_standard(
        file.as_deref()
            .map(|p| (p, p.as_os_str().as_encoded_bytes().to_vec())),
        (&info, info.as_os_str().as_encoded_bytes().to_vec()),
    );
    ex
}

/// Hash (and unless `dry_run`, store) the work tree file `path` and build
/// its stage-0 entry. Regular files go through the content conversion
/// (`core.safecrlf` applies unless `quiet`). `Err` is git's error text
/// for an unreadable file, or a fatal conversion problem.
pub(crate) fn entry_for(
    repo: &Repo,
    checker: &Checker,
    root: &Path,
    path: &[u8],
    old: Option<&Entry>,
    dry_run: bool,
    quiet: bool,
) -> Result<Option<Entry>, EntryError> {
    let shown = lossy(path);
    let strerror = |e: &std::io::Error| crate::global::strerror(e);
    let read_err = EntryError::Read;
    let Some(meta) = checker
        .lstat(path)
        .map_err(|e| read_err(format!("lstat(\"{shown}\"): {}", strerror(&e))))?
    else {
        return Ok(None);
    };
    let Some(mode) = mode_from_metadata(&meta, checker.options(), old.map(|e| e.mode)) else {
        return Ok(None);
    };
    let full = os_path(root, path);
    let big = if mode.is_file() && crate::large::streams_file(repo.odb(), &meta) {
        let conv = repo.converter().map_err(EntryError::Fatal)?;
        if conv.converts(path) {
            None
        } else {
            let id = crate::large::blob_from_file(repo.odb(), repo.hash, &full, meta.len(), !dry_run)
                .map_err(|e| match e {
                    crate::large::FileError::Read(e) => {
                        read_err(format!("open(\"{shown}\"): {}", strerror(&e)))
                    }
                    crate::large::FileError::Odb(e) => {
                        read_err(crate::messages::objects::insert_failure(&e, &shown))
                    }
                })?;
            Some(id)
        }
    } else {
        None
    };
    let id = if let Some(id) = big {
        id
    } else {
    let data = if meta.file_type().is_symlink() {
        std::fs::read_link(&full)
            .map(|t| t.as_os_str().as_encoded_bytes().to_vec())
            .map_err(|e| read_err(format!("readlink(\"{shown}\"): {}", strerror(&e))))?
    } else {
        let raw = std::fs::read(&full)
            .map_err(|e| read_err(format!("open(\"{shown}\"): {}", strerror(&e))))?;
        if mode.is_file() {
            let conv = repo.converter().map_err(EntryError::Fatal)?;
            let c = conv.conversion(path);
            let opts = if quiet {
                rgit_convert::Options::QUIET
            } else {
                rgit_convert::Options::store(conv.config())
            };
            conv.to_git_with(&c, path, raw, opts)
                .map_err(EntryError::Fatal)?
        } else {
            raw
        }
    };
    if dry_run {
        rgit_hash::hash_object(repo.hash, "blob", &data).map_err(|e| read_err(e.to_string()))?
    } else {
        repo.odb()
            .write(ObjectKind::Blob, &data)
            .map_err(|e| read_err(crate::messages::objects::insert_failure(&e, &shown)))?
    }
    };
    let mut entry = Entry::new(path.to_vec(), Stage::MERGED, mode, id);
    entry.stat = rgit_worktree::stat::stat_at(root, path, &meta);
    if let Some(o) = old {
        entry.flags = o.flags;
        entry.flags.intent_to_add = false;
    }
    Ok(Some(entry))
}

/// The empty intent-to-add entry for the new file `path` (`-N`).
fn intent_entry(repo: &Repo, checker: &Checker, path: &[u8]) -> Result<Option<Entry>, Die> {
    let Ok(Some(meta)) = checker.lstat(path) else {
        return Ok(None);
    };
    let Some(mode) = mode_from_metadata(&meta, checker.options(), None) else {
        return Ok(None);
    };
    let id = rgit_hash::hash_object(repo.hash, "blob", b"").map_err(|e| Die::Fatal(e.to_string()))?;
    let mut entry = Entry::new(path.to_vec(), Stage::MERGED, mode, id);
    entry.flags.intent_to_add = true;
    Ok(Some(entry))
}

pub(crate) fn report_failure(path: &[u8], err: &str) {
    eprintln!("error: {err}");
    eprintln!("error: {}", msg::unable_to_index(&lossy(path)));
}

/// Reads the `--pathspec-from-file` input.
fn read_pathspec_file(name: &str, full: &Path, nul: bool) -> Result<Vec<Vec<u8>>, Die> {
    use std::io::Read;
    let mut data = Vec::new();
    let read = if name == "-" {
        std::io::stdin().read_to_end(&mut data).map(|_| ())
    } else {
        std::fs::File::open(full).and_then(|mut f| f.read_to_end(&mut data).map(|_| ()))
    };
    read.map_err(|e| Die::Fatal(msg::could_not_open(name, &crate::global::strerror(&e))))?;
    rgit_pathspec::parse_pathspec_file(&data, nul).map_err(|e| Die::Fatal(e.to_string()))
}

#[allow(clippy::too_many_lines)]
pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let dry_run = Cell::new(false);
    let verbose = Cell::new(false);
    let force = Cell::new(false);
    let update = Cell::new(false);
    let renormalize = Cell::new(false);
    let intent = Cell::new(false);
    // -A: 1, --no-all / --ignore-removal: 0, neither: -1.
    let all = Cell::new(-1);
    let ignore_errors = Cell::new(-1);
    let ignore_missing = Cell::new(false);
    let sparse = Cell::new(false);
    let refresh_only = Cell::new(false);
    let resolved = Cell::new(false);
    let chmod: RefCell<Option<String>> = RefCell::new(None);
    let from_file: RefCell<Option<String>> = RefCell::new(None);
    let file_nul = Cell::new(false);
    let warn_embedded = Cell::new(true);
    let interactive = Cell::new(false);
    let patch = Cell::new(false);
    let auto_advance = Cell::new(-1);
    let unified = Cell::new(crate::interactive::patch::UNSET);
    let inter_hunk = Cell::new(crate::interactive::patch::UNSET);
    let edit = Cell::new(false);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::flag('n', "dry-run", &dry_run, msg::HELP_DRY_RUN),
            Opt::flag('v', "verbose", &verbose, msg::HELP_VERBOSE),
            Opt::group(""),
            Opt::flag('i', "interactive", &interactive, msg::HELP_INTERACTIVE),
            Opt::flag('p', "patch", &patch, msg::HELP_PATCH),
            Opt::bool(None, "auto-advance", &auto_advance, msg::HELP_AUTO_ADVANCE),
            Opt::integer('U', "unified", &unified, msg::HELP_UNIFIED).noneg(),
            Opt::integer(None, "inter-hunk-context", &inter_hunk, msg::HELP_INTER_HUNK).noneg(),
            Opt::flag('e', "edit", &edit, msg::HELP_EDIT),
            Opt::flag('f', "force", &force, msg::HELP_FORCE),
            Opt::flag('u', "update", &update, msg::HELP_UPDATE),
            Opt::flag(None, "renormalize", &renormalize, msg::HELP_RENORMALIZE),
            Opt::flag(None, "resolved", &resolved, msg::HELP_RESOLVED),
            Opt::flag('N', "intent-to-add", &intent, msg::HELP_INTENT_TO_ADD),
            Opt::bool('A', "all", &all, msg::HELP_ALL),
            Opt::callback(None, "ignore-removal", None, msg::HELP_IGNORE_REMOVAL, |_, neg| {
                all.set(i32::from(neg));
                Ok(())
            })
            .noarg(),
            Opt::flag(None, "refresh", &refresh_only, msg::HELP_REFRESH),
            Opt::bool(None, "ignore-errors", &ignore_errors, msg::HELP_IGNORE_ERRORS),
            Opt::flag(None, "ignore-missing", &ignore_missing, msg::HELP_IGNORE_MISSING),
            Opt::flag(None, "sparse", &sparse, msg::HELP_SPARSE),
            Opt::string(None, "chmod", &chmod, "(+|-)x", msg::HELP_CHMOD).literal_argh(),
            Opt::string(None, "pathspec-from-file", &from_file, "file", msg::HELP_PATHSPEC_FROM_FILE),
            Opt::flag(None, "pathspec-file-nul", &file_nul, msg::HELP_PATHSPEC_FILE_NUL),
            Opt::flag(None, "warn-embedded-repo", &warn_embedded, msg::HELP_NO_WARN_EMBEDDED_REPO)
                .hidden(),
        ],
    );
    let mut args: Vec<Vec<u8>> = parser
        .parse(argv)?
        .args
        .into_iter()
        .map(String::into_bytes)
        .collect();
    drop(parser);
    // --no-all: paths removed from the work tree stay in the index.
    let ignore_removal = all.get() == 0;
    let update_given = update.get();
    let (dry_run, verbose, force, update, intent, all) = (
        dry_run.get(),
        verbose.get(),
        force.get(),
        update.get() || renormalize.get(),
        intent.get(),
        all.get() == 1,
    );
    let renormalize = renormalize.get();
    let chmod = chmod.into_inner();
    let from_file = from_file.into_inner();
    let interactive_mode = patch.get() || interactive.get();
    crate::interactive::patch::check_options(
        interactive_mode,
        unified.get(),
        inter_hunk.get(),
        auto_advance.get() == 0,
        msg::INTERACTIVE,
    )?;
    if interactive_mode {
        if dry_run {
            return Err(Die::Fatal(msg::DRY_RUN_WITH_PATCH.to_owned()));
        }
        if from_file.is_some() {
            return Err(Die::Fatal(msg::FROM_FILE_WITH_PATCH.to_owned()));
        }
    }
    if edit.get() && !interactive_mode && from_file.is_some() {
        return Err(Die::Fatal(msg::FROM_FILE_WITH_EDIT.to_owned()));
    }
    if patch.get() || interactive.get() || edit.get() {
        let repo = Repo::open(ctx, RepoMode::Required)?;
        repo.work_tree()?;
        let pathspec: Vec<String> = args
            .iter()
            .map(|a| String::from_utf8_lossy(a).into_owned())
            .collect();
        if edit.get() && !patch.get() && !interactive.get() {
            return crate::interactive::edit::run(ctx, &repo, &pathspec);
        }
        let mut opts = crate::interactive::Options::new(crate::interactive::Mode::Stage);
        opts.pathspec = pathspec;
        opts.set_context(unified.get(), inter_hunk.get());
        opts.auto_advance = auto_advance.get() != 0;
        if patch.get() {
            crate::interactive::patch::run(ctx, &repo, &opts)?;
            return Ok(0);
        }
        return crate::interactive::menu::run(ctx, &repo, &opts);
    }
    let resolved = resolved.get();
    if resolved && (update_given || all) {
        let mut given = Vec::new();
        if update_given {
            given.push("-u/--update");
        }
        if all {
            given.push("-A/--all");
        }
        given.push("--resolved");
        return Err(Die::Fatal(msg::incompatible(&given)));
    }
    if update && all {
        return Err(Die::Fatal(msg::UPDATE_AND_ALL.to_string()));
    }
    // --resolved: like -u, for the unmerged paths only.
    let update = update || resolved;
    let flip = match chmod.as_deref() {
        None => None,
        Some("+x") => Some('+'),
        Some("-x") => Some('-'),
        Some(other) => return Err(Die::Fatal(msg::bad_chmod(other))),
    };
    if ignore_missing.get() && !dry_run {
        return Err(Die::Fatal(msg::option_requires("--ignore-missing", "--dry-run")));
    }
    if from_file.is_some() && !args.is_empty() {
        return Err(Die::Fatal(msg::FROM_FILE_WITH_ARGS.to_string()));
    }
    if file_nul.get() && from_file.is_none() {
        return Err(Die::Fatal(msg::option_requires(
            "--pathspec-file-nul",
            "--pathspec-from-file",
        )));
    }

    let mut repo = Repo::open(ctx, RepoMode::Required)?;
    let advisor = ctx.advisor(&repo.config)?;
    let root = repo.work_tree()?;
    if let Some(name) = &from_file {
        // A relative file name is relative to the original directory.
        let full = if name == "-" || rgit_fs::path::is_absolute(Path::new(name)) {
            PathBuf::from(name)
        } else {
            os_path(&root, &repo.prefix()).join(name)
        };
        args = read_pathspec_file(name, &full, file_nul.get())?;
    }
    let ignore_errors = match ignore_errors.get() {
        -1 => ["add.ignore-errors", "add.ignoreerrors"]
            .iter()
            .find_map(|k| repo.config.bool(k).ok().flatten())
            .unwrap_or(false),
        v => v != 0,
    };
    if args.is_empty() && !update && !all {
        eprintln!("{}", msg::NOTHING_SPECIFIED);
        advisor
            .advise(Advice::AddEmptyPathspec, msg::HINT_ADD_DOT)
            .map_err(Die::Fatal)?;
        return Ok(0);
    }
    let prefix = repo.prefix();
    let opts = ParseOptions {
        prefix: prefix.clone(),
        root: Some(root.as_os_str().as_encoded_bytes().to_vec()),
        globals: repository::pathspec_globals(ctx),
        implicit_base: rgit_pathspec::ImplicitBase::Top,
        ..Default::default()
    };
    let pathspec = Pathspec::parse(&args, &opts).map_err(|e| Die::Fatal(e.to_string()))?;
    // A pathspec whose literal leading directories pass a symbolic link.
    for item in pathspec.items() {
        let literal = &item.pattern()[..item.nowildcard_len()];
        for (i, _) in literal.iter().enumerate().filter(|(_, b)| **b == b'/') {
            let leading = std::fs::symlink_metadata(os_path(&root, &literal[..i]));
            if leading.is_ok_and(|m| m.file_type().is_symlink()) {
                return Err(Die::Fatal(msg::beyond_symlink(&lossy(item.original()))));
            }
        }
    }
    // `attr:` magic: the attributes of the paths decide (git evaluates them
    // in the work tree, falling back to the index).
    let attr_tree = PathspecAttrs::prepare(ctx, &mut repo, &pathspec)?;
    let repo = repo;
    let (mut index, index_mtime) = repo.read_index_sparse()?;
    // Sparse directory entries are skip-worktree and outside the cone:
    // left alone unless a path inside one is named, or --sparse or
    // case-folding look at their files.
    if refresh_only.get()
        || sparse.get()
        || attr_tree.is_some()
        || (repo.ignore_case() && crate::sparse_index::pathspec_reaches_inside_folded(&index, &pathspec))
        || crate::sparse_index::pathspec_reaches_inside(&index, &pathspec)
    {
        crate::sparse_index::expand(&repo, &mut index)?;
    }
    if refresh_only.get() {
        return refresh(&repo, &advisor, &mut index, index_mtime, &pathspec, sparse.get());
    }
    let attr_index = attr_tree.is_some().then(|| index.clone());
    let attrs = attr_tree
        .zip(attr_index.as_ref())
        .map(|(tree, ix)| RefCell::new(PathspecAttrs::new(&repo, ix, tree)));
    let attrs = attrs.as_ref();
    // Paths inside a submodule belong to the submodule's repository.
    for e in index.entries().iter().filter(|e| e.mode.is_gitlink()) {
        let mut dir = e.path().to_vec();
        dir.push(b'/');
        if prefix.starts_with(&dir) {
            return Err(Die::Fatal(crate::messages::submodule::in_unpopulated(&lossy(e.path()))));
        }
        for item in pathspec.items() {
            let p = item.pattern();
            if p.len() > dir.len() && p.starts_with(&dir) {
                return Err(Die::Fatal(crate::messages::submodule::pathspec_in_submodule(
                    &lossy(item.original()),
                    &lossy(e.path()),
                )));
            }
        }
    }
    // add does not fail over a broken `.gitmodules` (it may be adding the
    // fix); the submodules then have no `ignore` setting.
    let ignore_rules = if index.entries().iter().any(|e| e.mode.is_gitlink()) {
        crate::submodules::IgnoreRules::load(
            &repo,
            Some(&index),
            None,
            false,
            rgit_submodule::Ignore::None,
        )
        .ok()
    } else {
        None
    };
    let checker = repo.checker(index_mtime)?;
    let conv = repo.converter()?;
    if renormalize {
        conv.set_renormalize();
    }
    let mut seen = vec![false; pathspec.items().len()];
    let show = verbose || dry_run;
    // With -N, git stores the empty blob for every file it lists as added
    // (tracked or new), with --dry-run too.
    let write_empty_blob = || {
        repo.odb()
            .write(ObjectKind::Blob, b"")
            .map_err(|e| Die::Fatal(e.to_string()))
    };

    // Paths outside the sparse checkout are left alone without --sparse;
    // pathspecs that only match such paths are reported.
    let outside = crate::sparse::Outside::new(&repo, sparse.get());
    let mut sparse_seen = vec![false; seen.len()];

    // Which pathspecs match tracked paths; checked together with the
    // untracked files before anything is updated or printed.
    if !pathspec.is_empty() {
        for e in index.entries() {
            // With --sparse a skip-worktree entry (no file) matches nothing.
            if e.flags.skip_worktree && e.stage() == Stage::MERGED && sparse.get() {
                continue;
            }
            let slot = if outside.entry(e) {
                &mut sparse_seen
            } else {
                &mut seen
            };
            let _ = spec_match(&pathspec, attrs, e.path(), Some(slot));
        }
    }


    // Then untracked files in directory order.
    let mut found = Vec::new();
    let mut ignored = Vec::new();
    let mut excludes = build_excludes(&repo, &root);
    let mut names = repo.ignore_case().then(|| NameHash::new(&index));
    if !update {
        let mut walk = Walk {
            root: root.clone(),
            index: &index,
            pathspec: &pathspec,
            attrs,
            excludes,
            force,
            seen,
            found: Vec::new(),
            ignored: Vec::new(),
            names: names.as_ref(),
        };
        if walk.names.is_some() {
            walk.walk_typed_directories();
        }
        walk.walk(b"", false);
        for w in walk.excludes.take_warnings() {
            eprintln!("warning: {w}");
        }
        seen = walk.seen;
        found = walk.found;
        ignored = walk.ignored;
        excludes = walk.excludes;
        // New files outside the sparse patterns are not added either.
        if found.iter().any(|(p, _)| outside.path(p)) {
            let (out, kept): (Vec<_>, Vec<_>) =
                found.into_iter().partition(|(p, _)| outside.path(p));
            found = kept;
            let mut dense = vec![false; seen.len()];
            for e in index.entries().iter().filter(|e| !outside.entry(e)) {
                let _ = spec_match(&pathspec, attrs, e.path(), Some(&mut dense));
            }
            for p in found.iter().map(|(p, _)| p).chain(ignored.iter()) {
                let _ = spec_match(&pathspec, attrs, p, Some(&mut dense));
            }
            for (p, _) in &out {
                let mut one = vec![false; seen.len()];
                let _ = spec_match(&pathspec, attrs, p, Some(&mut one));
                for (i, hit) in one.into_iter().enumerate() {
                    if hit && !dense[i] {
                        seen[i] = false;
                        sparse_seen[i] = true;
                    }
                }
            }
        }
    }
    // Only pathspecs that match nothing at all are an error.
    let any_seen: Vec<bool> = seen
        .iter()
        .zip(&sparse_seen)
        .map(|(a, b)| *a || *b)
        .collect();
    for item in pathspec.unmatched(&any_seen) {
        let pattern = item.pattern();
        let path = pattern.strip_suffix(b"/").unwrap_or(pattern);
        let meta = std::fs::symlink_metadata(os_path(&root, pattern)).ok();
        let exists = meta.is_some();
        let is_dir = pattern.len() != path.len() || meta.is_some_and(|m| m.is_dir());
        let is_ignored = !force
            && excludes
                .match_with_leading_dirs(path, is_dir)
                .is_some_and(|m| m.is_excluded());
        if exists {
            continue; // ignored ones were reported by the walk
        }
        if ignore_missing.get() {
            if !exists && is_ignored {
                ignored.push(pattern.to_vec());
            }
            continue;
        }
        return Err(Die::Fatal(rgit_pathspec::messages::did_not_match_any_files(
            item.original(),
        )));
    }
    if update && !resolved {
        // With -u only tracked files count (--resolved does not complain).
        let mut any = false;
        for item in pathspec.unmatched(&any_seen) {
            eprintln!(
                "error: {}",
                rgit_pathspec::messages::did_not_match_known_to_git(item.original())
            );
            any = true;
        }
        if any {
            return Err(Die::Exit(128));
        }
    }

    if resolved {
        refuse_conflict_markers(&repo, &index, &root, &pathspec, attrs, &outside)?;
    }

    // Tracked files, in index order.
    let mut updates: Vec<Entry> = Vec::new();
    let mut removals: Vec<Vec<u8>> = Vec::new();
    let mut failed = false;
    let entries = index.entries();
    for (pos, e) in entries.iter().enumerate() {
        // `sub/` names the submodule `sub` too.
        let slashed = || {
            let mut p = e.path().to_vec();
            p.push(b'/');
            p
        };
        if !pathspec.is_empty()
            && spec_match(&pathspec, attrs, e.path(), None).is_none()
            && !(e.mode.is_gitlink() && spec_match(&pathspec, attrs, &slashed(), None).is_some())
        {
            continue;
        }
        if pathspec.is_empty() && !prefix.is_empty() && !update && !all {
            continue;
        }
        if resolved && e.stage() == Stage::MERGED {
            continue;
        }
        if outside.entry(e) || (e.flags.skip_worktree && e.stage() == Stage::MERGED) {
            continue;
        }
        if e.stage() != Stage::MERGED {
            // An unmerged path, once: the work tree file resolves it. The
            // mode is taken over from stage 2, else the first stage.
            if pos > 0 && entries[pos - 1].path() == e.path() {
                continue;
            }
            let path = e.path();
            let stages = index.entries_for_path(path);
            let base = stages
                .iter()
                .find(|s| s.stage() == Stage::OURS)
                .unwrap_or(e);
            if checker.lstat(path).ok().flatten().is_none() {
                if ignore_removal && !update {
                    return Err(Die::Fatal(msg::unable_to_stat(
                        &lossy(path),
                        // ENOENT
                        &crate::global::strerror(&std::io::Error::from_raw_os_error(2)),
                    )));
                }
                if show {
                    println!("{}", msg::remove(&lossy(path)));
                }
                removals.push(path.to_vec());
                continue;
            }
            // A conflicted submodule: its checked-out commit resolves it.
            let full = os_path(&root, path);
            if !intent
                && full.is_dir()
                && let Some(head) = repository::submodule_head(&full, repo.hash)
            {
                if show {
                    println!("{}", msg::add(&lossy(path)));
                }
                let mut n = Entry::new(path.to_vec(), Stage::MERGED, Mode::GITLINK, head);
                if let Ok(m) = std::fs::symlink_metadata(&full) {
                    n.stat = stat_from_metadata(&m);
                }
                removals.push(path.to_vec());
                updates.push(n);
                continue;
            }
            let resolved = if intent {
                write_empty_blob()?;
                Ok(intent_entry(&repo, &checker, path)?)
            } else {
                entry_for(&repo, &checker, &root, path, Some(base), dry_run, dry_run)
            };
            match resolved {
                Err(EntryError::Fatal(d)) => return Err(d),
                Ok(n) => {
                    if show {
                        println!("{}", msg::add(&lossy(path)));
                    }
                    if let Some(mut n) = n {
                        n.flags = Default::default();
                        if intent {
                            n.flags.intent_to_add = true;
                        }
                        removals.push(path.to_vec());
                        updates.push(n);
                    }
                }
                Err(EntryError::Read(err)) => {
                    report_failure(path, &err);
                    failed = true;
                    if !ignore_errors {
                        return Err(Die::Fatal(msg::UPDATING_FAILED.to_string()));
                    }
                }
            }
            continue;
        }
        if e.mode.is_gitlink() {
            // A tracked submodule: record the commit checked out there.
            let full = os_path(&root, e.path());
            let meta = std::fs::symlink_metadata(&full).ok();
            if meta.as_ref().is_some_and(|m| !m.is_dir()) && !intent {
                // The submodule was replaced by a file: add the file.
                match entry_for(&repo, &checker, &root, e.path(), None, dry_run, dry_run) {
                    Err(EntryError::Fatal(d)) => return Err(d),
                    Ok(n) => {
                        if show {
                            println!("{}", msg::add(&lossy(e.path())));
                        }
                        if let Some(n) = n {
                            updates.push(n);
                        }
                    }
                    Err(EntryError::Read(err)) => {
                        report_failure(e.path(), &err);
                        failed = true;
                        if !ignore_errors {
                            return Err(Die::Fatal(msg::UPDATING_FAILED.to_string()));
                        }
                    }
                }
                continue;
            }
            if !meta.as_ref().is_some_and(std::fs::Metadata::is_dir) {
                if show {
                    println!("{}", msg::remove(&lossy(e.path())));
                }
                removals.push(e.path().to_vec());
                continue;
            }
            if intent {
                write_empty_blob()?;
                if show {
                    println!("{}", msg::add(&lossy(e.path())));
                }
                continue;
            }
            if let Some(head) = repository::submodule_head(&full, repo.hash) {
                let explicit = || {
                    pathspec.items().iter().any(|i| {
                        let p = i.pattern();
                        p.strip_suffix(b"/").unwrap_or(p) == e.path()
                    })
                };
                if head != e.id
                    && ignore_rules
                        .as_ref()
                        .is_some_and(|r| r.for_path(e.path()) == rgit_submodule::Ignore::All)
                    && !(force && explicit())
                {
                    // Only staged when named with --force; named without
                    // it, it is reported.
                    if explicit() {
                        advisor
                            .advise(
                                Advice::AddIgnoredFile,
                                &crate::messages::submodule::skipping_ignored(&lossy(e.path())),
                            )
                            .map_err(Die::Fatal)?;
                    }
                    continue;
                }
                if head != e.id {
                    if show {
                        println!("{}", msg::add(&lossy(e.path())));
                    }
                    let mut n = Entry::new(e.path().to_vec(), Stage::MERGED, Mode::GITLINK, head);
                    if let Some(m) = &meta {
                        n.stat = stat_from_metadata(m);
                    }
                    n.flags = e.flags;
                    updates.push(n);
                }
            } else if repository::submodule_of_other_hash(&full, repo.hash) {
                report_failure(e.path(), msg::DIFFERENT_HASH);
                failed = true;
                if !ignore_errors {
                    return Err(Die::Fatal(msg::UPDATING_FAILED.to_string()));
                }
            }
            continue;
        }
        if intent && e.flags.intent_to_add {
            continue;
        }
        let status = checker
            .check(e)
            .map_err(|err| Die::Fatal(format!("{}: {err}", lossy(e.path()))))?;
        // --renormalize: every tracked file is cleaned afresh.
        let status = match status {
            Status::Unchanged | Status::StatOnly if renormalize => Status::Modified,
            s => s,
        };
        // A tracked file replaced by an embedded repository: the path
        // becomes a gitlink to its checked-out commit.
        let mut embedded = None;
        if matches!(status, Status::Deleted)
            && !(ignore_removal && !update)
            && !e.mode.is_gitlink()
        {
            let full = os_path(&root, e.path());
            if full.is_dir() {
                embedded = repository::submodule_head(&full, repo.hash).map(|h| (full, h));
            }
        }
        match status {
            Status::Deleted if ignore_removal && !update => {}
            Status::Deleted if embedded.is_some() => {
                let Some((full, head)) = embedded.take() else {
                    unreachable!()
                };
                if show {
                    println!("{}", msg::add(&lossy(e.path())));
                }
                let mut n = Entry::new(e.path().to_vec(), Stage::MERGED, Mode::GITLINK, head);
                if let Ok(m) = std::fs::symlink_metadata(&full) {
                    n.stat = stat_from_metadata(&m);
                }
                updates.push(n);
            }
            Status::Deleted => {
                if show {
                    println!("{}", msg::remove(&lossy(e.path())));
                }
                removals.push(e.path().to_vec());
            }
            // A file whose stat data matches is not touched, as in git (but a
            // racily clean one is looked at again).
            _ if intent && !(matches!(status, Status::Unchanged) && !checker.is_racy(e)) => {
                write_empty_blob()?;
                if show {
                    println!("{}", msg::add(&lossy(e.path())));
                }
            }
            // Racily clean files are added again: git converts them with
            // its warnings.
            Status::Unchanged if !(checker.is_racy(e) && conv.converts(e.path())) => {}
            Status::Unchanged | Status::StatOnly => {
                match entry_for(&repo, &checker, &root, e.path(), Some(e), true, dry_run) {
                    Ok(Some(n)) => updates.push(n),
                    Err(EntryError::Fatal(d)) => return Err(d),
                    _ => {}
                }
            }
            Status::Modified | Status::TypeChanged => {
                match entry_for(&repo, &checker, &root, e.path(), Some(e), dry_run, dry_run) {
                    Err(EntryError::Fatal(d)) => return Err(d),
                    Ok(n) => {
                        if show {
                            println!("{}", msg::add(&lossy(e.path())));
                        }
                        if let Some(n) = n {
                            updates.push(n);
                        }
                    }
                    Err(EntryError::Read(err)) => {
                        report_failure(e.path(), &err);
                        failed = true;
                        if !ignore_errors {
                            return Err(Die::Fatal(msg::UPDATING_FAILED.to_string()));
                        }
                    }
                }
            }
        }
    }
    if failed && !ignore_errors {
        return Err(Die::Fatal(msg::UPDATING_FAILED.to_string()));
    }

    let mut add_failed = false;
    let mut hint_shown = false;
    for (path, is_repo) in &found {
        if *is_repo {
            // An embedded repository becomes a gitlink to its HEAD.
            let mut shown = path.clone();
            shown.push(b'/');
            let full = os_path(&root, path);
            let Some(head) = repository::submodule_head(&full, repo.hash) else {
                if repository::submodule_of_other_hash(&full, repo.hash) {
                    report_failure(&shown, msg::DIFFERENT_HASH);
                } else {
                    report_failure(&shown, &msg::no_commit_checked_out(&lossy(&shown)));
                }
                add_failed = true;
                if !ignore_errors {
                    return Err(Die::Fatal(msg::ADDING_FAILED.to_string()));
                }
                continue;
            };
            if warn_embedded.get() {
                eprintln!("warning: {}", msg::embedded_repo(&lossy(path)));
                if !hint_shown {
                    advisor
                        .advise(Advice::AddEmbeddedRepo, &msg::embedded_repo_hint(&lossy(path)))
                        .map_err(Die::Fatal)?;
                }
                hint_shown = true;
            }
            if show {
                println!("{}", msg::add(&lossy(&shown)));
            }
            let mut entry = if intent {
                let id = write_empty_blob()?;
                let mut e = Entry::new(path.clone(), Stage::MERGED, Mode::GITLINK, id);
                e.flags.intent_to_add = true;
                e
            } else {
                let mut e = Entry::new(path.clone(), Stage::MERGED, Mode::GITLINK, head);
                if let Ok(meta) = std::fs::symlink_metadata(&full) {
                    e.stat = stat_from_metadata(&meta);
                }
                e
            };
            entry.flags.assume_valid = false;
            updates.push(entry);
            continue;
        }
        if intent {
            write_empty_blob()?;
            if let Some(n) = intent_entry(&repo, &checker, path)? {
                updates.push(n);
            }
            if show {
                println!("{}", msg::add(&lossy(path)));
            }
            continue;
        }
        match entry_for(&repo, &checker, &root, path, None, dry_run, dry_run) {
            Err(EntryError::Fatal(d)) => return Err(d),
            Ok(n) => {
                // A path the index refuses is reported when it is added.
                let valid = n
                    .as_ref()
                    .is_none_or(|n| rgit_index::verify_path_mode(n.path(), n.mode, &crate::index_config::path_options()));
                if show && valid {
                    println!("{}", msg::add(&lossy(path)));
                }
                if let Some(mut n) = n {
                    // core.ignoreCase: the directory keeps the spelling the
                    // index already has for it.
                    if let Some(names) = names.as_mut() {
                        let spelled = names.adjust_dirname(path);
                        names.insert(&spelled);
                        if spelled != *path {
                            n = n.with_path(spelled);
                        }
                    }
                    updates.push(n);
                }
            }
            Err(EntryError::Read(err)) => {
                report_failure(path, &err);
                add_failed = true;
                if !ignore_errors {
                    return Err(Die::Fatal(msg::ADDING_FAILED.to_string()));
                }
            }
        }
    }
    if add_failed && !ignore_errors {
        return Err(Die::Fatal(msg::ADDING_FAILED.to_string()));
    }
    let mut code = if failed || add_failed { 1 } else { 0 };
    if !ignored.is_empty() {
        eprintln!("{}", msg::IGNORED_HEADER);
        for p in &ignored {
            eprintln!("{}", lossy(p));
        }
        advisor
            .advise(Advice::AddIgnoredFile, msg::IGNORED_HINT)
            .map_err(Die::Fatal)?;
        code = 1;
    }

    let mut changed = !updates.is_empty() || !removals.is_empty();
    if !dry_run {
        for p in removals {
            index.remove_path(&p);
        }
        for e in updates {
            let path = e.path().to_vec();
            match index.add(e, AddOptions {
                paths: crate::index_config::path_options(),
                ok_to_replace: true,
                ..Default::default()
            }) {
                Ok(()) => {}
                // A path the index refuses (e.g. longer than index.maxPathLen).
                Err(rgit_index::AddError::InvalidPath(p)) => {
                    eprintln!("error: {}", msg::invalid_path(&lossy(&p)));
                    eprintln!("error: {}", msg::unable_to_add(&lossy(&p)));
                    return Err(Die::Fatal(msg::ADDING_FAILED.to_string()));
                }
                Err(err) => return Err(Die::Fatal(err.to_string())),
            }
            index.invalidate_path(&path);
        }
    }

    // --chmod: every index entry the pathspecs match.
    if let (Some(flip), false) = (flip, pathspec.is_empty()) {
        let mode = if flip == '+' { Mode::EXECUTABLE } else { Mode::FILE };
        let mut flipped = Vec::new();
        for (pos, e) in index.entries().iter().enumerate() {
            if outside.entry(e) || spec_match(&pathspec, attrs, e.path(), None).is_none() {
                continue;
            }
            if !e.mode.is_file() {
                eprintln!("error: {}", msg::cannot_chmod(flip, &lossy(e.path())));
                code = 255;
            } else if e.mode != mode {
                flipped.push(pos);
            }
        }
        if !dry_run {
            for pos in flipped {
                if let Some(e) = index.entry_mut(pos) {
                    e.mode = mode;
                    let path = e.path().to_vec();
                    index.invalidate_path(&path);
                    changed = true;
                }
            }
        }
    }
    let refused: Vec<Vec<u8>> = pathspec
        .items()
        .iter()
        .zip(seen.iter().zip(&sparse_seen))
        .filter(|(_, (dense, sparse))| **sparse && !**dense)
        .map(|(item, _)| item.original().to_vec())
        .collect();
    if !refused.is_empty() {
        crate::sparse::report_outside(&advisor, &refused)?;
        code = 1;
    }
    if dry_run {
        return Ok(code);
    }
    if changed {
        if let Some(reference) = index_mtime {
            // The entries the command added again are compared with the
            // renormalizing conversion, the others the usual way.
            let _ = rgit_worktree::stat::smudge_racy_entries_with(
                &mut index,
                reference,
                &checker,
                |e| {
                    if renormalize {
                        let added = spec_match(&pathspec, attrs, e.path(), None).is_some();
                        conv.set_renormalize_to(added);
                    }
                },
            );
        }
        let path = repo.setup.cwd.join(repo.index_path());
        let opts = crate::index_config::write_options(&repo.config, &index)?;
        crate::sparse_index::write_file(&index, &path, &repo.index_lock_options(), &opts)
            .map_err(|e| Die::Fatal(e.to_string()))?;
    }
    Ok(code)
}

/// `add --refresh`: refresh the stat data of the entries matching
/// `pathspec` without adding anything; a pathspec matching no entry is an
/// error, one matching only skip-worktree entries is refused (unless
/// `allow_sparse`, `--sparse`).
fn refresh(
    repo: &Repo,
    advisor: &rgit_messages::Advisor,
    index: &mut Index,
    index_mtime: Option<rgit_index::Time>,
    pathspec: &Pathspec,
    allow_sparse: bool,
) -> CmdResult {
    let checker = repo.checker(index_mtime)?;
    let mut seen = vec![false; pathspec.items().len()];
    let mut sparse_seen = vec![false; seen.len()];
    let mut changed = false;
    for pos in 0..index.len() {
        let e = &index.entries()[pos];
        let mut one = vec![false; seen.len()];
        if pathspec.match_path_seen(e.path(), &mut one).is_none() {
            continue;
        }
        let skipped = e.flags.skip_worktree && e.stage() == Stage::MERGED && !allow_sparse;
        let target = if skipped { &mut sparse_seen } else { &mut seen };
        for (s, o) in target.iter_mut().zip(one) {
            *s |= o;
        }
        if skipped
            || e.stage() != Stage::MERGED
            || e.flags.skip_worktree
            || e.flags.assume_valid
            || e.mode.is_gitlink()
        {
            continue;
        }
        if let Ok(Status::StatOnly) = checker.check(e) {
            if let Ok(Some(meta)) = checker.lstat(e.path()) {
                if let Some(entry) = index.entry_mut(pos) {
                    checker.refresh(entry, &meta);
                    changed = true;
                }
            }
        }
    }
    let any_seen: Vec<bool> = seen.iter().zip(&sparse_seen).map(|(a, b)| *a || *b).collect();
    if let Some(item) = pathspec.unmatched(&any_seen).next() {
        return Err(Die::Fatal(rgit_pathspec::messages::did_not_match_any_files(
            item.original(),
        )));
    }
    let refused: Vec<Vec<u8>> = pathspec
        .items()
        .iter()
        .zip(seen.iter().zip(&sparse_seen))
        .filter(|(_, (dense, sparse))| **sparse && !**dense)
        .map(|(item, _)| item.original().to_vec())
        .collect();
    if !refused.is_empty() {
        crate::sparse::report_outside(advisor, &refused)?;
        return Ok(1);
    }
    if changed {
        if let Some(reference) = index_mtime {
            let _ = smudge_racy_entries(index, reference, &checker);
        }
        let path = repo.setup.cwd.join(repo.index_path());
        let opts = crate::index_config::write_options(&repo.config, index)?;
        crate::sparse_index::write_file(index, &path, &repo.index_lock_options(), &opts)
            .map_err(|e| Die::Fatal(e.to_string()))?;
    }
    Ok(0)
}

/// `--resolved`: the unmerged paths the pathspec selects must be free of
/// conflict markers (binary files and deleted ones count as resolved);
/// otherwise nothing is staged and they are listed.
fn refuse_conflict_markers(
    repo: &Repo,
    index: &Index,
    root: &Path,
    pathspec: &Pathspec,
    attrs: Option<&RefCell<PathspecAttrs<'_>>>,
    outside: &crate::sparse::Outside,
) -> Result<(), Die> {
    let mut lookup = crate::attributes::open(repo, index, None, false);
    let size_id = lookup.id(b"conflict-marker-size");
    let mut marked: Vec<&[u8]> = Vec::new();
    for e in index.entries() {
        let path = e.path();
        if e.stage() == Stage::MERGED
            || marked.last() == Some(&path)
            || outside.entry(e)
            || (!pathspec.is_empty() && spec_match(pathspec, attrs, path, None).is_none())
        {
            continue;
        }
        let full = os_path(root, path);
        if !std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_file()) {
            continue;
        }
        let Ok(data) = std::fs::read(&full) else {
            continue;
        };
        if rgit_diff::is_binary(&data) {
            continue;
        }
        let size = match lookup.lookup(path, false).get(size_id) {
            rgit_attr::State::Value(v) => std::str::from_utf8(v)
                .ok()
                .and_then(|v| v.parse().ok())
                .unwrap_or(crate::diff::check::DEFAULT_MARKER_SIZE),
            _ => crate::diff::check::DEFAULT_MARKER_SIZE,
        };
        if crate::diff::check::has_conflict_markers(&data, size) {
            marked.push(path);
        }
    }
    if marked.is_empty() {
        return Ok(());
    }
    let mut text = msg::STILL_HAVE_MARKERS.to_string();
    for p in marked {
        text.push_str("\n\t");
        text.push_str(&lossy(p));
    }
    text.push('\n');
    Err(Die::Fatal(text))
}
