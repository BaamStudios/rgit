// SPDX-License-Identifier: MIT
//! The worktrees of a repository (`git-worktree(1)`, DETAILS;
//! `gitrepository-layout(5)`, `worktrees/<id>/`): the main worktree and the
//! linked ones registered in `$GIT_COMMON_DIR/worktrees/<id>`, with their
//! `HEAD`, lock and prune state, and the branches they have checked out
//! (which `switch`, `checkout`, `branch` and `worktree add` refuse to touch
//! elsewhere).

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use rgit_fs::path::JoinGit as _;
use rgit_hash::{HashKind, ObjectId};
use rgit_refs::files::FilesStore;
use rgit_refs::{RefStore, Target};
use rgit_repo::Setup;

/// One worktree.
#[derive(Debug, Clone)]
pub struct Worktree {
    /// The name below `worktrees/`; `None` for the main worktree.
    pub id: Option<String>,
    /// The top of the work tree (the common directory of a bare main
    /// repository), absolute.
    pub path: PathBuf,
    /// The worktree's git directory, absolute.
    pub git_dir: PathBuf,
    /// The main worktree of a bare repository.
    pub bare: bool,
    /// What `HEAD` resolves to (`None`: unborn or unreadable).
    pub head: Option<ObjectId>,
    /// The ref `HEAD` points to, when symbolic.
    pub head_ref: Option<String>,
    /// `HEAD` cannot be read.
    pub head_broken: bool,
    /// The worktree the command runs in.
    pub current: bool,
}

impl Worktree {
    pub fn is_main(&self) -> bool {
        self.id.is_none()
    }

    /// The reason in `locked` (possibly empty) if the worktree is locked.
    pub fn lock_reason(&self) -> Option<String> {
        self.id.as_ref()?;
        lock_reason(&self.git_dir)
    }
}

/// The reason in `<admin>/locked` (possibly empty), if it exists.
pub fn lock_reason(admin: &Path) -> Option<String> {
    let data = std::fs::read(admin.join("locked")).ok()?;
    let mut s = String::from_utf8_lossy(&data).into_owned();
    if s.ends_with('\n') {
        s.pop();
    }
    Some(s)
}

/// The main worktree's top for the common directory `common` (absolute):
/// its parent when it is a `.git` directory, else the directory itself.
pub fn main_path(common: &Path) -> PathBuf {
    if common.file_name().is_some_and(|n| n == ".git") {
        if let Some(p) = common.parent() {
            return p.to_path_buf();
        }
    }
    common.to_path_buf()
}

/// The `.git` file a linked worktree's `gitdir` names (absolute), if it
/// can be read.
pub fn gitdir_target(admin: &Path) -> Option<PathBuf> {
    let data = std::fs::read(admin.join("gitdir")).ok()?;
    let text = String::from_utf8_lossy(&data);
    let text = text.trim_end_matches(['\n', '\r']);
    if text.is_empty() {
        return None;
    }
    Some(rgit_repo::path::normalize(&admin.join(text)))
}

/// The work tree a linked worktree's `gitdir` names.
fn linked_path(admin: &Path) -> Option<PathBuf> {
    let target = gitdir_target(admin)?;
    Some(main_path(&target))
}

/// The real path of `p` (symbolic links resolved where it exists).
pub fn real(p: &Path) -> PathBuf {
    rgit_repo::path::real_path_lossy(p, Path::new("/"))
}

fn read_head(
    common: &Path,
    admin: &Path,
    kind: HashKind,
) -> (Option<ObjectId>, Option<String>, bool) {
    let store = FilesStore::new(common, kind).with_worktree(admin);
    match store.read_raw("HEAD") {
        Ok(Some(Target::Object(oid))) => (Some(oid), None, false),
        // A HEAD that points at something that is no reference name is
        // broken, not on a branch.
        Ok(Some(Target::Symbolic(name)))
            if !rgit_refs::name::is_valid_refname(
                &rgit_bstr::to_bytes(&name),
                rgit_refs::name::RefNameFlags::ONELEVEL,
            ) =>
        {
            (None, None, true)
        }
        Ok(Some(Target::Symbolic(name))) => {
            let oid = store.resolve(&name).ok().flatten().and_then(|r| r.oid);
            (oid, Some(name), false)
        }
        Ok(None) => (None, None, false),
        Err(_) => (None, None, true),
    }
}

/// All worktrees: the main one first, then the linked ones sorted by path.
/// Linked entries whose `gitdir` cannot be read are left out.
pub fn list(setup: &Setup, bare_main: bool) -> Vec<Worktree> {
    let kind = setup.format.object_format;
    let common = setup.absolute_common_dir();
    let own = real(&setup.absolute_git_dir());
    let mut out = Vec::new();
    let (head, head_ref, head_broken) = read_head(&common, &common, kind);
    out.push(Worktree {
        id: None,
        path: main_path(&common),
        git_dir: common.clone(),
        bare: bare_main,
        head,
        head_ref,
        head_broken,
        current: real(&common) == own,
    });
    let mut linked = Vec::new();
    for id in linked_ids(&common) {
        let admin = rgit_fs::path::join(rgit_fs::path::join(&common, "worktrees"), &id);
        if !admin.is_dir() {
            continue;
        }
        let Some(path) = linked_path(&admin) else {
            continue;
        };
        let (head, head_ref, head_broken) = read_head(&common, &admin, kind);
        linked.push(Worktree {
            id: Some(id),
            path,
            current: real(&admin) == own,
            git_dir: admin,
            bare: false,
            head,
            head_ref,
            head_broken,
        });
    }
    linked.sort_by(|a, b| a.path.cmp(&b.path));
    out.extend(linked);
    out
}

/// The names below `worktrees/`, sorted.
pub fn linked_ids(common: &Path) -> Vec<String> {
    let mut ids = linked_ids_unsorted(common);
    ids.sort();
    ids
}

/// The names below `worktrees/` in directory order.
pub fn linked_ids_unsorted(common: &Path) -> Vec<String> {
    std::fs::read_dir(common.join("worktrees"))
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Whether `main_config` says the main worktree is bare.
pub fn main_is_bare(setup: &Setup, config: &rgit_config::ConfigSet) -> bool {
    if setup.git_dir == setup.common_dir {
        return setup.is_bare();
    }
    // With `extensions.worktreeConfig` the main worktree's own
    // `config.worktree` may say so (git-worktree(1), CONFIGURATION FILE).
    if setup.format.worktree_config {
        let file = setup.common_dir.join("config.worktree");
        if let Ok(data) = std::fs::read(&file) {
            let own = rgit_config::parse_bytes(
                &data,
                rgit_config::Origin::File(file),
                rgit_config::Scope::Worktree,
            );
            if let Some(bare) = own
                .ok()
                .and_then(|set| set.bool("core.bare").ok().flatten())
            {
                return bare;
            }
        }
    }
    config.bool("core.bare").ok().flatten().unwrap_or(false)
}

/// Why the linked worktree `admin` can be pruned, if it can: the messages
/// `git worktree prune -v` and `list -v` show. A missing work tree only
/// counts when the worktree's `index` is older than `expire`.
pub fn prune_reason(admin: &Path, expire: Option<SystemTime>) -> Option<&'static str> {
    use crate::messages::worktree as msg;
    if !admin.is_dir() {
        return Some(msg::PRUNE_NOT_DIR);
    }
    if admin.join("locked").exists() {
        return None;
    }
    let file = admin.join("gitdir");
    if !file.exists() {
        return Some(msg::PRUNE_NO_GITDIR);
    }
    let data = match std::fs::read(&file) {
        Ok(d) => d,
        Err(_) => return Some(msg::PRUNE_UNREADABLE_GITDIR),
    };
    let text = String::from_utf8_lossy(&data);
    let text = text.trim_end_matches(['\n', '\r']);
    if text.is_empty() {
        return Some(msg::PRUNE_INVALID_GITDIR);
    }
    let target = admin.join(text);
    if target.exists() {
        return None;
    }
    if let Some(expire) = expire {
        let fresh = std::fs::metadata(admin.join("index"))
            .and_then(|m| m.modified())
            .is_ok_and(|t| t > expire);
        if fresh {
            return None;
        }
    }
    Some(msg::PRUNE_NONEXISTENT)
}

/// The worktree (other than the current one unless `include_current`)
/// that has `refname` checked out, or is rebasing or bisecting it.
pub fn checked_out<'a>(
    worktrees: &'a [Worktree],
    refname: &str,
    include_current: bool,
) -> Option<&'a Worktree> {
    worktrees.iter().find(|wt| {
        if wt.bare || (wt.current && !include_current) {
            return false;
        }
        if wt.head_ref.as_deref() == Some(refname) {
            return true;
        }
        busy_with(&wt.git_dir, refname)
    })
}

/// What works on `refname` in the current worktree of `setup`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Busy {
    Rebase,
    Bisect,
}

/// Whether a rebase or bisect in the current worktree of `setup` works
/// on `refname`.
pub fn busy_here(setup: &Setup, refname: &str) -> Option<Busy> {
    let git_dir = setup.cwd.join(&setup.git_dir);
    if !busy_with(&git_dir, refname) {
        return None;
    }
    let rebase = ["rebase-merge", "rebase-apply"].iter().any(|d| {
        std::fs::read_to_string(git_dir.join(d).join("head-name"))
            .is_ok_and(|s| s.trim_end() == refname)
    }) || updated_by_rebase(&git_dir, refname);
    Some(if rebase { Busy::Rebase } else { Busy::Bisect })
}

/// Whether the rebase in `git_dir` will update `refname` (`--update-refs`:
/// the first of every three lines of `rebase-merge/update-refs`).
fn updated_by_rebase(git_dir: &Path, refname: &str) -> bool {
    std::fs::read_to_string(git_dir.join("rebase-merge/update-refs"))
        .is_ok_and(|s| s.lines().step_by(3).any(|l| l.trim_end() == refname))
}

/// Whether a rebase or bisect in `git_dir` works on `refname`.
fn busy_with(git_dir: &Path, refname: &str) -> bool {
    let read = |p: PathBuf| {
        std::fs::read_to_string(p)
            .ok()
            .map(|s| s.trim_end().to_string())
    };
    for dir in ["rebase-merge", "rebase-apply"] {
        if read(git_dir.join(dir).join("head-name")).as_deref() == Some(refname) {
            return true;
        }
    }
    if updated_by_rebase(git_dir, refname) {
        return true;
    }
    match (
        read(git_dir.join("BISECT_START")),
        refname.strip_prefix("refs/heads/"),
    ) {
        (Some(b), Some(short)) => b == short,
        _ => false,
    }
}

/// The worktree other than the current one that has `refname` checked
/// out, for the commands of `setup`.
pub fn checked_out_elsewhere(
    setup: &Setup,
    config: &rgit_config::ConfigSet,
    refname: &str,
) -> Option<PathBuf> {
    let all = list(setup, main_is_bare(setup, config));
    checked_out(&all, refname, false).map(|w| w.path.clone())
}

/// The worktree in which a rebase works on `refname`, if any.
pub fn rebasing(setup: &Setup, refname: &str) -> Option<PathBuf> {
    list(setup, false).into_iter().find_map(|w| {
        let rebasing = ["rebase-merge", "rebase-apply"].iter().any(|d| {
            std::fs::read_to_string(w.git_dir.join(d).join("head-name"))
                .is_ok_and(|s| s.trim_end() == refname)
        });
        rebasing.then_some(w.path)
    })
}

/// The final component of `path` (git names the branch and the admin
/// directory after it).
pub fn basename(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// A name for `worktrees/<id>` of the work tree `path`: the base name,
/// with a number appended while it is taken.
pub fn new_id(common: &Path, path: &Path) -> String {
    let mut base = sanitize_id(&basename(path));
    if base.is_empty() {
        base = "worktree".into();
    }
    let dir = common.join_git("worktrees");
    if !dir.join_git(&base).exists() {
        return base;
    }
    let mut n = 1;
    loop {
        let id = format!("{base}{n}");
        if !dir.join_git(&id).exists() {
            return id;
        }
        n += 1;
    }
}

/// The base name made a valid ref name component, the way git names the
/// admin directory: characters a ref cannot hold and a leading dot
/// become `-`, runs of dots collapse, `@{` loses its brace and trailing
/// `.lock` goes.
fn sanitize_id(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        let prev = out.chars().last();
        let bad = c.is_ascii_control() || " ~^:?*[\\".contains(c);
        if bad || (c == '.' && prev.is_none()) || (c == '{' && prev == Some('@')) {
            out.push('-');
        } else if c == '.' && prev == Some('.') {
            continue;
        } else {
            out.push(c);
        }
    }
    while let Some(stripped) = out.strip_suffix(".lock") {
        out = stripped.to_string();
    }
    out
}

/// Writes the two links between the admin directory `admin` and the work
/// tree `wt`: `<admin>/gitdir` and `<wt>/.git`, relative to each other
/// with `relative`.
///
/// # Errors
/// The file that could not be written, with the reason.
pub fn write_links(
    admin: &Path,
    wt: &Path,
    relative: bool,
) -> Result<(), (PathBuf, std::io::Error)> {
    let admin = real(admin);
    let wt = real(wt);
    let dot_git = wt.join_git(".git");
    let (to_admin, to_wt) = if relative {
        (
            rgit_fs::path::relative(&admin, &wt),
            rgit_fs::path::relative(&dot_git, &admin),
        )
    } else {
        (admin.clone(), dot_git.clone())
    };
    let write = |path: PathBuf, data: String| std::fs::write(&path, data).map_err(|e| (path, e));
    write(dot_git, format!("gitdir: {}\n", to_admin.display()))?;
    write(admin.join_git("gitdir"), format!("{}\n", to_wt.display()))
}

/// The linked worktrees of `common` that `git worktree prune` removes,
/// with the reason `-v` shows, in git's order: the stale ones (see
/// [`prune_reason`]) in directory order, then of the remaining ones
/// sharing a path (with each other or the main worktree) all but the
/// first, sorted by path and id.
///
/// ```no_run
/// let common = std::path::Path::new("/srv/repo/.git");
/// for (id, reason) in rgit_porcelain::worktrees::prunable(common, None) {
///     println!("Removing worktrees/{id}: {reason}");
/// }
/// ```
#[must_use]
pub fn prunable(common: &Path, expire: Option<SystemTime>) -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    let mut valid: Vec<(PathBuf, String)> = Vec::new();
    for id in linked_ids_unsorted(common) {
        let admin = common.join_git("worktrees").join_git(&id);
        if let Some(reason) = prune_reason(&admin, expire) {
            out.push((id, reason));
        } else if !admin.join_git("locked").exists() {
            if let Some(target) = gitdir_target(&admin) {
                valid.push((real(&main_path(&target)), id));
            }
        }
    }
    // Which duplicate stays does not depend on the directory order.
    valid.sort_by(|a, b| {
        a.0.as_os_str()
            .as_encoded_bytes()
            .cmp(b.0.as_os_str().as_encoded_bytes())
            .then_with(|| rgit_bstr::cmp(&a.1, &b.1))
    });
    let main = real(&main_path(common));
    let mut previous: Option<&PathBuf> = None;
    for (path, id) in &valid {
        if *path == main || previous == Some(path) {
            out.push((id.clone(), crate::messages::worktree::PRUNE_DUPLICATE));
        }
        previous = Some(path);
    }
    out
}

/// Remove the worktrees [`prunable`] names (their administrative
/// directories) and then an empty `worktrees` directory; returns them.
///
/// ```no_run
/// let three_months = std::time::Duration::from_secs(90 * 86400);
/// let expire = std::time::SystemTime::now() - three_months;
/// let pruned = rgit_porcelain::worktrees::prune(std::path::Path::new("/srv/repo/.git"), Some(expire));
/// println!("{} stale work trees pruned", pruned.len());
/// ```
pub fn prune(common: &Path, expire: Option<SystemTime>) -> Vec<(String, &'static str)> {
    let doomed = prunable(common, expire);
    for (id, _) in &doomed {
        let admin = common.join_git("worktrees").join_git(id);
        if admin.is_dir() {
            let _ = std::fs::remove_dir_all(&admin);
        } else {
            let _ = std::fs::remove_file(&admin);
        }
    }
    prune_worktrees_dir(common);
    doomed
}

/// Removes `$GIT_COMMON_DIR/worktrees` when it is empty.
pub fn prune_worktrees_dir(common: &Path) {
    let _ = std::fs::remove_dir(common.join_git("worktrees"));
}

/// The branches a fetch must not update: those checked out in a work tree
/// of the repository (including one being rebased or bisected), with the
/// work tree's path.
pub fn checked_out_branches(
    setup: &Setup,
    config: &rgit_config::ConfigSet,
) -> Vec<(String, PathBuf)> {
    let bare_main = main_is_bare(setup, config);
    let mut out = Vec::new();
    for wt in list(setup, bare_main) {
        if wt.bare {
            continue;
        }
        if let Some(r) = &wt.head_ref {
            out.push((r.clone(), wt.path.clone()));
        }
        let read = |p: PathBuf| {
            std::fs::read_to_string(p)
                .ok()
                .map(|s| s.trim_end().to_owned())
        };
        for dir in ["rebase-merge", "rebase-apply"] {
            if let Some(r) = read(wt.git_dir.join(dir).join("head-name"))
                && r.starts_with("refs/")
            {
                out.push((r, wt.path.clone()));
            }
        }
        if let Some(b) = read(wt.git_dir.join("BISECT_START")) {
            out.push((format!("refs/heads/{b}"), wt.path.clone()));
        }
    }
    out
}

/// Whether `worktree add` writes the links relative to each other:
/// `given` (`--[no-]relative-paths`), else `worktree.useRelativePaths`.
///
/// ```
/// let config = rgit_config::ConfigSet::new();
/// assert!(!rgit_porcelain::worktrees::use_relative(&config, None));
/// assert!(rgit_porcelain::worktrees::use_relative(&config, Some(true)));
/// ```
#[must_use]
pub fn use_relative(config: &rgit_config::ConfigSet, given: Option<bool>) -> bool {
    given.unwrap_or_else(|| {
        config
            .bool("worktree.userelativepaths")
            .ok()
            .flatten()
            .unwrap_or(false)
    })
}

/// Relative links need `extensions.relativeWorktrees` and repository
/// format version 1: sets both in `<common>/config` unless the extension
/// is on already (`config`).
///
/// # Errors
/// The configuration file cannot be written.
pub fn enable_relative_extension(
    common: &Path,
    config: &rgit_config::ConfigSet,
    shared: rgit_fs::SharedRepository,
) -> crate::Result<()> {
    if config
        .bool("extensions.relativeworktrees")
        .ok()
        .flatten()
        .unwrap_or(false)
    {
        return Ok(());
    }
    let file = common.join_git("config");
    crate::submodule::set_in_file(&file, shared, "core.repositoryformatversion", Some("1"))?;
    crate::submodule::set_in_file(&file, shared, "extensions.relativeWorktrees", Some("true"))
}

/// With `extensions.worktreeConfig` (`enabled`), the new worktree at
/// `admin` starts with the main worktree's `config.worktree`, without
/// `core.bare` and `core.worktree`. Nothing happens without that file.
///
/// # Errors
/// The file that could not be written, with the reason.
pub fn copy_worktree_config(
    enabled: bool,
    common: &Path,
    admin: &Path,
    shared: rgit_fs::SharedRepository,
) -> Result<(), (PathBuf, std::io::Error)> {
    if !enabled {
        return Ok(());
    }
    let Ok(data) = std::fs::read(common.join_git("config.worktree")) else {
        return Ok(());
    };
    let dst = admin.join_git("config.worktree");
    std::fs::write(&dst, data).map_err(|e| (dst.clone(), e))?;
    for key in ["core.bare", "core.worktree"] {
        // Not set is fine.
        let _ = crate::submodule::set_in_file(&dst, shared, key, None);
    }
    Ok(())
}

/// In a sparse checkout (`enabled`) the new worktree at `admin` starts
/// with the patterns of `file` (the current worktree's
/// `info/sparse-checkout`). Nothing happens without that file.
///
/// # Errors
/// The directory or file that could not be made, with the reason.
pub fn copy_sparse_checkout(
    enabled: bool,
    file: &Path,
    admin: &Path,
) -> Result<(), (PathBuf, std::io::Error)> {
    if !enabled {
        return Ok(());
    }
    let Ok(data) = std::fs::read(file) else {
        return Ok(());
    };
    let info = admin.join_git("info");
    std::fs::create_dir_all(&info).map_err(|e| (info.clone(), e))?;
    let dst = info.join_git("sparse-checkout");
    std::fs::write(&dst, data).map_err(|e| (dst, e))
}
