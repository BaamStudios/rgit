// SPDX-License-Identifier: MIT
//! A set-up repository for plumbing that lists trees and the index:
//! [`crate::repo_objects::Repo`] (configuration, object database with
//! packs and alternates) plus revision lookup, abbreviations and output
//! settings.

use std::cell::{OnceCell, RefCell};
use std::ops::{Deref, DerefMut};

use std::path::PathBuf;
use std::rc::Rc;

use rgit_hash::{HashKind, ObjectId, Prefix};
use rgit_index::{Index, Time};
use rgit_object::{Object, ObjectKind};
use rgit_odb::ObjectDatabase;
use rgit_worktree::stat::{CheckStat, Checker, StatOptions, index_mtime};

use crate::convert::Converter;
use crate::repo::{self, Mode};
use crate::repo_objects;
use crate::revision::Resolver;
use crate::{Context, Die};

/// Shortest abbreviation git prints.
pub const MIN_ABBREV: usize = 4;

/// The pathspec switches from the environment and the global options.
pub fn pathspec_globals(ctx: &Context) -> rgit_pathspec::GlobalFlags {
    let mut g = rgit_pathspec::GlobalFlags::from_env().unwrap_or_default();
    g.literal |= ctx.literal_pathspecs;
    g.glob |= ctx.glob_pathspecs;
    g.noglob |= ctx.noglob_pathspecs;
    g.icase |= ctx.icase_pathspecs;
    g
}

/// The commit checked out in the submodule (or nested repository) at the
/// directory `dir`: its `.git` directory or `gitdir:` file, then `HEAD`.
pub fn submodule_head(dir: &std::path::Path, hash: HashKind) -> Option<rgit_hash::ObjectId> {
    use rgit_refs::RefStore;
    let dot_git = dir.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    let git_dir = if meta.is_dir() {
        dot_git
    } else {
        let data = std::fs::read(&dot_git).ok()?;
        let rest = data.strip_prefix(b"gitdir:")?;
        let target = std::str::from_utf8(rest).ok()?.trim();
        dir.join(target)
    };
    rgit_refs::files::FilesStore::new(git_dir, hash)
        .resolve_oid("HEAD")
        .ok()
        .flatten()
}

/// Whether the nested repository at `dir` has a commit checked out but
/// uses another object format than `hash`: its commit cannot be recorded
/// in a gitlink.
pub fn submodule_of_other_hash(dir: &std::path::Path, hash: HashKind) -> bool {
    let other = match hash {
        HashKind::Sha1 => HashKind::Sha256,
        HashKind::Sha256 => HashKind::Sha1,
    };
    submodule_head(dir, other).is_some()
}

/// A repository opened by a command.
pub struct Repo {
    inner: repo_objects::Repo,
    auto_abbrev: OnceCell<usize>,
    converter: OnceCell<Rc<Converter>>,
    /// Trees read last (see [`Repo::read_tree_data`]).
    trees: RefCell<crate::objects::Recent>,
    /// [`Repo::read_index`] added or removed the untracked cache
    /// (`core.untrackedCache`), so the index wants to be written.
    pub untracked_toggled: std::cell::Cell<bool>,
    /// [`Repo::read_index`] converted a full index to a sparse one or
    /// expanded a sparse one (`index.sparse`), so the index wants to be
    /// written.
    pub sparse_converted: std::cell::Cell<bool>,
    /// [`Repo::read_index`] changed the file system monitor data (a new
    /// token, the extension added or dropped), so the index wants to be
    /// written.
    pub fsmonitor_changed: std::cell::Cell<bool>,
    /// The paths the file system monitor reported since the index was read:
    /// a command that finds them unchanged does not vouch for them again.
    pub fsmonitor_reported: std::cell::RefCell<std::collections::HashSet<Vec<u8>>>,
    /// [`Repo::read_index`] found an index that is split while
    /// `core.splitIndex` is false, or whole while it is true: the next
    /// write changes its form, so the index wants to be written
    /// (git-update-index(1), "SPLIT INDEX").
    pub split_toggled: std::cell::Cell<bool>,
}

impl Deref for Repo {
    type Target = repo_objects::Repo;

    fn deref(&self) -> &repo_objects::Repo {
        &self.inner
    }
}

impl DerefMut for Repo {
    fn deref_mut(&mut self) -> &mut repo_objects::Repo {
        &mut self.inner
    }
}

/// With `core.precomposeUnicode` in effect, the directories of the
/// repository are spelled in precomposed form as well: the system reports
/// the current directory as it is stored (often decomposed), while the
/// arguments were converted, and paths given on the command line are
/// compared with these to find their place in the work tree.
fn precompose_setup(setup: &mut rgit_repo::Setup) {
    use std::borrow::Cow;
    if !rgit_worktree::precompose::enabled() {
        return;
    }
    fn nfc(text: &std::ffi::OsStr) -> Option<String> {
        match rgit_worktree::precompose::to_nfc(text.as_encoded_bytes()) {
            Cow::Owned(bytes) => String::from_utf8(bytes).ok(),
            Cow::Borrowed(_) => None,
        }
    }
    let paths = [
        Some(&mut setup.git_dir),
        Some(&mut setup.common_dir),
        setup.work_tree.as_mut(),
        Some(&mut setup.cwd),
        Some(&mut setup.original_cwd),
    ];
    for path in paths.into_iter().flatten() {
        if let Some(composed) = nfc(path.as_os_str()) {
            *path = PathBuf::from(composed);
        }
    }
    if let Some(prefix) = setup.prefix.as_mut() {
        if let Some(composed) = nfc(prefix) {
            *prefix = composed.into();
        }
    }
}

impl Repo {
    /// Set up the repository and open its configuration and objects.
    pub fn open(ctx: &Context, mode: Mode) -> Result<Repo, Die> {
        let setup = repo::setup(ctx, mode)?;
        let mut inner = repo_objects::Repo::open(ctx, setup)?;
        crate::index_config::apply_max_path_len(&inner.config)?;
        crate::index_config::apply_path_protection(&inner.config);
        crate::index_config::apply_unset_env_vars(&inner.config);
        crate::index_config::apply_precompose_unicode(&inner.config);
        crate::index_config::apply_hide_dot_files(&inner.config);
        precompose_setup(&mut inner.setup);
        let repo = Repo {
            inner,
            auto_abbrev: OnceCell::new(),
            converter: OnceCell::new(),
            trees: RefCell::new(crate::objects::Recent::new(4096, 16 << 20)),
            untracked_toggled: std::cell::Cell::new(false),
            sparse_converted: std::cell::Cell::new(false),
            fsmonitor_changed: std::cell::Cell::new(false),
            fsmonitor_reported: std::cell::RefCell::default(),
            split_toggled: std::cell::Cell::new(false),
        };
        crate::sparse_index::install(&repo);
        Ok(repo)
    }

    /// Open the repository of an existing `setup` (e.g. one a command
    /// just created).
    pub fn from_setup(ctx: &Context, setup: rgit_repo::Setup) -> Result<Repo, Die> {
        let mut inner = repo_objects::Repo::open(ctx, setup)?;
        crate::index_config::apply_max_path_len(&inner.config)?;
        crate::index_config::apply_path_protection(&inner.config);
        crate::index_config::apply_unset_env_vars(&inner.config);
        crate::index_config::apply_precompose_unicode(&inner.config);
        crate::index_config::apply_hide_dot_files(&inner.config);
        precompose_setup(&mut inner.setup);
        let repo = Repo {
            inner,
            auto_abbrev: OnceCell::new(),
            converter: OnceCell::new(),
            trees: RefCell::new(crate::objects::Recent::new(4096, 16 << 20)),
            untracked_toggled: std::cell::Cell::new(false),
            sparse_converted: std::cell::Cell::new(false),
            fsmonitor_changed: std::cell::Cell::new(false),
            fsmonitor_reported: std::cell::RefCell::default(),
            split_toggled: std::cell::Cell::new(false),
        };
        crate::sparse_index::install(&repo);
        Ok(repo)
    }

    /// Like [`Repo::open`], `None` outside a repository (`RUN_SETUP_GENTLY`).
    pub fn open_gently(ctx: &Context) -> Result<Option<Repo>, Die> {
        let Some(setup) = repo::setup_gently(ctx)? else {
            return Ok(None);
        };
        let repo = Repo {
            inner: repo_objects::Repo::open(ctx, setup)?,
            auto_abbrev: OnceCell::new(),
            converter: OnceCell::new(),
            trees: RefCell::new(crate::objects::Recent::new(4096, 16 << 20)),
            untracked_toggled: std::cell::Cell::new(false),
            sparse_converted: std::cell::Cell::new(false),
            fsmonitor_changed: std::cell::Cell::new(false),
            fsmonitor_reported: std::cell::RefCell::default(),
            split_toggled: std::cell::Cell::new(false),
        };
        crate::sparse_index::install(&repo);
        Ok(Some(repo))
    }

    /// The content of tree `id` (the empty tree even when it is not
    /// stored), `None` when it is missing, unreadable or not a tree.
    /// Trees read last are kept: comparing the trees of a series of
    /// commits reads most of them twice.
    pub fn read_tree_data(&self, id: &ObjectId) -> Option<Rc<[u8]>> {
        if let Some((_, data)) = self.trees.borrow_mut().get(id) {
            return Some(data);
        }
        match self.inner.odb.read(id) {
            Ok(Some(raw)) if raw.kind == ObjectKind::Tree => {
                let data: Rc<[u8]> = raw.data.into();
                self.trees
                    .borrow_mut()
                    .insert(*id, ObjectKind::Tree, data.clone());
                Some(data)
            }
            _ => None,
        }
    }

    /// The object database (loose objects, packs, alternates).
    pub fn odb(&self) -> &ObjectDatabase {
        &self.inner.odb
    }

    /// Resolve an object name (`gitrevisions(7)`); `None` when it does not
    /// name an object. Errors git reports on the way (`expected tree type,
    /// ...`) are printed.
    pub fn resolve(&mut self, name: &str) -> Option<ObjectId> {
        Resolver::new(&mut self.inner)
            .resolve(name)
            .ok()
            .map(|r| r.oid)
    }

    /// Resolve an object name with the tree entry mode and the path a
    /// `<tree-ish>:<path>` or `:<path>` name gives.
    pub fn resolve_entry(&mut self, name: &str) -> Option<(ObjectId, Option<u32>, Option<String>)> {
        let mut r = Resolver::new(&mut self.inner);
        let resolved = r.resolve(name).ok()?;
        let path = r.object_path(name);
        Some((resolved.oid, resolved.mode, path))
    }

    /// Why `name` does not resolve, when git says more than "ambiguous
    /// argument" (`path 'x' does not exist in 'HEAD'`).
    pub fn resolve_diagnosis(&mut self, name: &str) -> Option<String> {
        match Resolver::new(&mut self.inner).resolve(name) {
            Err(crate::revision::Failure::Missing { diagnosis }) => diagnosis,
            Err(crate::revision::Failure::Fatal(m)) => Some(m),
            _ => None,
        }
    }

    /// The type of an object, `None` if it is missing.
    pub fn object_kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        self.odb().header(id).ok().flatten().map(|h| h.kind)
    }

    /// Resolve `name` to an object of type `kind`; an ambiguous short id
    /// is narrowed to the candidates that peel to `kind`.
    pub fn resolve_as(&mut self, name: &str, kind: ObjectKind) -> Option<ObjectId> {
        let mut r = Resolver::new(&mut self.inner);
        r.want = Some(kind);
        let id = r.resolve(name).ok()?.oid;
        r.peel_to(id, kind, None)
    }

    /// Peel tags and commits down to an object of type `kind`.
    pub fn peel_to(&mut self, id: ObjectId, kind: ObjectKind) -> Option<ObjectId> {
        Resolver::new(&mut self.inner).peel_to(id, kind, None)
    }

    /// Read and parse an object.
    pub fn read_object(&self, id: &ObjectId) -> Option<Object> {
        self.inner.odb.read_object(id).ok().flatten()
    }

    /// The current directory relative to the top of the work tree, with a
    /// trailing `/`, or empty.
    pub fn prefix(&self) -> Vec<u8> {
        self.setup
            .prefix
            .as_ref()
            .map(|p| p.as_encoded_bytes().to_vec())
            .unwrap_or_default()
    }

    /// A command line path relative to the current directory (or absolute)
    /// as a path relative to the top of the work tree: `.` and empty
    /// components dropped, `..` resolved, a trailing `/` kept. The error is
    /// the path when it lies outside the work tree.
    pub fn prefix_path(&self, arg: &[u8]) -> Result<Vec<u8>, ()> {
        let mut full: Vec<u8> = Vec::new();
        // On Windows `\` separates directories as well and a drive letter
        // starts an absolute path (`C:/work/tree/file`).
        let typed: Vec<u8> = if cfg!(windows) {
            arg.iter()
                .map(|&b| if b == b'\\' { b'/' } else { b })
                .collect()
        } else {
            arg.to_vec()
        };
        let arg = typed.as_slice();
        if arg.first() == Some(&b'/') || rgit_fs::path::drive_prefix_len(arg) == 2 {
            let top = self
                .setup
                .work_tree
                .as_ref()
                .map(|w| w.as_os_str().as_encoded_bytes().to_vec())
                .ok_or(())?;
            let top: Vec<u8> = if cfg!(windows) {
                top.iter()
                    .map(|&b| if b == b'\\' { b'/' } else { b })
                    .collect()
            } else {
                top
            };
            // A Windows path differs in case only at most: `c:/x` is `C:/x`.
            let same = arg.len() >= top.len()
                && if cfg!(windows) {
                    arg[..top.len()].eq_ignore_ascii_case(&top)
                } else {
                    arg[..top.len()] == top[..]
                };
            if !same {
                return Err(());
            }
            let rest = &arg[top.len()..];
            if !(rest.is_empty() || rest.starts_with(b"/")) {
                return Err(());
            }
            full.extend_from_slice(rest);
        } else {
            full.extend_from_slice(&self.prefix());
            full.extend_from_slice(arg);
        }
        let trailing = full.ends_with(b"/") && !full.is_empty();
        let mut parts: Vec<&[u8]> = Vec::new();
        for c in full.split(|&b| b == b'/') {
            match c {
                b"" | b"." => {}
                b".." => {
                    parts.pop().ok_or(())?;
                }
                c => parts.push(c),
            }
        }
        let mut out = parts.join(&b'/');
        if trailing && !out.is_empty() {
            out.push(b'/');
        }
        Ok(out)
    }

    fn config_bool(&self, key: &str, default: bool) -> bool {
        self.config.bool(key).ok().flatten().unwrap_or(default)
    }

    /// What stat comparisons trust (`core.trustCtime`, `core.checkStat`,
    /// `core.fileMode`, `core.symlinks`).
    pub fn stat_options(&self) -> StatOptions {
        let check_stat = match self.config.string("core.checkstat") {
            Ok(Some(v)) => CheckStat::from_config(v.as_ref()).unwrap_or_default(),
            _ => CheckStat::default(),
        };
        StatOptions {
            trust_ctime: self.config_bool("core.trustctime", true),
            check_stat,
            file_mode: self.config_bool("core.filemode", true),
            symlinks: self.config_bool("core.symlinks", true),
            fsmonitor: crate::fsmonitor::enabled(self),
            ..StatOptions::default()
        }
    }

    /// Lock options for writing the index: permissions follow
    /// `core.sharedRepository`.
    pub fn index_lock_options(&self) -> rgit_fs::LockOptions {
        rgit_fs::LockOptions::new().shared(crate::refs_support::shared_repository(&self.config))
    }

    /// The index file (`$GIT_INDEX_FILE` or `<git-dir>/index`).
    pub fn index_path(&self) -> PathBuf {
        rgit_index::index_path(&self.setup.git_dir)
    }

    /// Read the index; also returns the index file's mtime for the racy-git
    /// check.
    pub fn read_index(&self) -> Result<(Index, Option<Time>), Die> {
        self.read_index_with(false)
    }

    /// [`Repo::read_index`] for the commands that work on a sparse index
    /// (Documentation/technical/sparse-index.adoc): while the index is
    /// sparse in git's sense its sparse directory entries stay in memory
    /// (mode `040000`, path with trailing `/`) instead of being expanded
    /// into the files of their trees. Callers expand with
    /// [`crate::sparse_index::expand`] (in memory only; git's notion of
    /// a sparse index stays) before work that needs every file entry.
    pub fn read_index_sparse(&self) -> Result<(Index, Option<Time>), Die> {
        self.read_index_with(true)
    }

    /// The error for reading the index file failing with `e`: git's lines,
    /// the last one ends the command.
    pub(crate) fn index_error(&self, e: &rgit_index::Error) -> Die {
        let path = self.index_path();
        let mut lines = e.report(&path.display().to_string());
        let last = lines.pop().unwrap_or_default();
        for l in lines {
            eprintln!("{l}");
        }
        match last.strip_prefix("fatal: ") {
            Some(m) => Die::Fatal(m.to_owned()),
            None => Die::Error(
                last.strip_prefix("error: ").unwrap_or(&last).to_owned(),
                128,
            ),
        }
    }

    fn read_index_with(&self, keep_sparse: bool) -> Result<(Index, Option<Time>), Die> {
        let path = self.index_path();
        let mtime = index_mtime(&path).ok().flatten();
        let mut opts = crate::index_config::read_options(&self.config);
        opts.keep_sparse = keep_sparse;
        let mut index = Index::read_file_in(&path, self.hash, &opts, Some(&self.setup.git_dir))
            .map_err(|e| self.index_error(&e))?;
        if keep_sparse {
            crate::sparse_index::before_sparse_read(&mut index);
        }
        if crate::index_config::apply_untracked_setting(
            &self.config,
            self.setup.work_tree.as_deref(),
            &mut index,
        ) {
            self.untracked_toggled.set(true);
        }
        if crate::sparse_index::after_read(&mut index) {
            self.sparse_converted.set(true);
        }
        crate::fsmonitor::after_read(self, &mut index);
        if crate::index_config::split_setting(&self.config)
            .is_some_and(|on| on != index.shared_index().is_some())
        {
            self.split_toggled.set(true);
        }
        // Skip-worktree entries whose files are present after all
        // (config/sparse.adoc, sparse.expectFilesOutsideOfPatterns).
        if let Some(wt) = &self.setup.work_tree {
            if index.entries().iter().any(|e| e.flags.skip_worktree) {
                let root = self.setup.cwd.join(wt);
                crate::sparse::clear_present(&self.config, &root, &mut index);
            }
        }
        if keep_sparse {
            crate::sparse_index::after_sparse_read(self, &mut index)?;
        }
        Ok((index, mtime))
    }

    /// `core.ignoreCase`: the work tree's file system folds case, so paths
    /// that differ only in case name the same file (git-config(1)).
    pub fn ignore_case(&self) -> bool {
        self.config
            .bool("core.ignorecase")
            .ok()
            .flatten()
            .unwrap_or(false)
    }

    /// The top of the work tree, or git's error for commands that need one.
    pub fn work_tree(&self) -> Result<PathBuf, Die> {
        self.setup
            .require_work_tree()
            .map(|p| p.to_path_buf())
            .map_err(repo::die)
    }

    /// A checker comparing index entries with the work tree, converting
    /// work tree files with [`Repo::converter`].
    pub fn checker(&self, index_mtime: Option<Time>) -> Result<Checker, Die> {
        let checker = Checker::new(
            self.work_tree()?,
            self.hash,
            self.stat_options(),
            index_mtime,
        );
        Ok(checker.with_filter(self.converter()?))
    }

    /// The conversion of work tree files into blobs (line endings,
    /// `ident`, `working-tree-encoding`), created on first use.
    ///
    /// # Errors
    /// Invalid `core.autocrlf` or `core.safecrlf`.
    pub fn converter(&self) -> Result<Rc<Converter>, Die> {
        if let Some(c) = self.converter.get() {
            return Ok(c.clone());
        }
        let c = Rc::new(Converter::worktree(self)?);
        let _ = self.converter.set(c.clone());
        Ok(c)
    }

    /// Makes [`Repo::converter`] read `.gitattributes` from the work tree
    /// only, for commands that compare commits without reading the index
    /// (`log`, `show`, `diff <commit> <commit>`): git has no index loaded
    /// there, so an index copy of a `.gitattributes` file missing from the
    /// work tree does not count. Does nothing once the converter exists.
    ///
    /// # Errors
    /// Invalid `core.autocrlf` or `core.safecrlf`.
    pub fn attributes_without_index(&self) -> Result<(), Die> {
        if self.converter.get().is_none() {
            let _ = self.converter.set(Rc::new(Converter::without_index(self)?));
        }
        Ok(())
    }

    /// `core.quotePath` (default true).
    pub fn quote_path(&self) -> bool {
        self.config
            .bool("core.quotepath")
            .ok()
            .flatten()
            .unwrap_or(true)
    }

    /// The default abbreviation length: `core.abbrev`, else computed from
    /// the number of objects.
    pub fn default_abbrev(&self) -> usize {
        *self
            .auto_abbrev
            .get_or_init(|| crate::revision::default_abbrev(&self.inner))
    }

    /// `id` abbreviated to at least `len` digits (full when `len` is 0 or
    /// at least the full length), unique among all objects.
    pub fn abbrev(&self, id: &ObjectId, len: usize) -> String {
        let hex = id.to_hex();
        if len == 0 || len >= hex.len() {
            return hex;
        }
        let mut len = len.max(MIN_ABBREV);
        while len < hex.len() {
            let Ok(prefix) = Prefix::new(*id, len) else {
                break;
            };
            let mut other = false;
            for store in self.odb().stores() {
                let _ = store.for_each_prefix_match(&prefix, &mut |o| other |= o != *id);
                if other {
                    break;
                }
            }
            if !other {
                break;
            }
            len += 1;
        }
        hex[..len].to_string()
    }
}
