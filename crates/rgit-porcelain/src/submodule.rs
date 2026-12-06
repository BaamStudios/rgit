// SPDX-License-Identifier: MIT
//! Facts about nested repositories (submodules) read from their files.

use std::path::Path;

use rgit_hash::{HashKind, ObjectId};
use rgit_refs::RefStore;

/// The commit checked out in the submodule (or nested repository) at the
/// directory `dir`: its `.git` directory or `gitdir:` file, then `HEAD`.
/// `None` when there is none or it cannot be read.
pub fn submodule_head(dir: &Path, hash: HashKind) -> Option<ObjectId> {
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
pub fn submodule_of_other_hash(dir: &Path, hash: HashKind) -> bool {
    let other = match hash {
        HashKind::Sha1 => HashKind::Sha256,
        HashKind::Sha256 => HashKind::Sha1,
    };
    submodule_head(dir, other).is_some()
}

/// The state of a submodule's work tree against the commit recorded in
/// the superproject.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WtState {
    /// The commit checked out in the submodule, if it is populated.
    pub head: Option<ObjectId>,
    /// `HEAD` differs from the recorded commit.
    pub new_commits: bool,
    /// Tracked files are modified or staged (or a nested submodule is).
    pub modified: bool,
    /// There are untracked files.
    pub untracked: bool,
}

impl WtState {
    /// Modified or untracked content.
    pub fn dirty(&self) -> bool {
        self.modified || self.untracked
    }

    /// Anything to report.
    pub fn changed(&self) -> bool {
        self.new_commits || self.dirty()
    }
}

// The core of `git submodule` (status, init, sync, absorbgitdirs, the
// clone's git directory), shared by `rgit submodule` and the facade's
// submodule API.

use std::path::{Component, PathBuf};

use bstr::ByteSlice;
use rgit_config::{ConfigSet, Origin, Scope, SetRequest, ValuePattern};
use rgit_fs::path::JoinGit as _;

use crate::{Error, Result};

/// A string value of `config`; the last one wins.
pub fn get_string(config: &ConfigSet, key: &str) -> Option<String> {
    config
        .get_all(key.as_bytes())
        .last()
        .and_then(|e| e.value.as_ref())
        .map(|v| v.to_str_lossy().into_owned())
}

/// One submodule of the index (a gitlink).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Module {
    /// Path relative to the top of the work tree.
    pub path: String,
    /// The recorded commit (all zeroes when unmerged).
    pub oid: ObjectId,
    /// The gitlink has conflict stages.
    pub unmerged: bool,
}

/// The gitlinks among `entries` (index order), one per path; one with
/// conflict stages is unmerged with the null id.
pub fn gitlinks<'a>(
    entries: impl Iterator<Item = &'a rgit_index::Entry>,
    hash: HashKind,
) -> Vec<Module> {
    let mut out: Vec<Module> = Vec::new();
    for e in entries {
        if !e.mode.is_gitlink() {
            continue;
        }
        let path = e.path().to_str_lossy().into_owned();
        let unmerged = e.stage() != rgit_index::Stage::MERGED;
        if let Some(last) = out.last_mut()
            && last.path == path
        {
            last.unmerged = true;
            last.oid = ObjectId::null(hash);
            continue;
        }
        out.push(Module {
            path,
            oid: if unmerged { ObjectId::null(hash) } else { e.id },
            unmerged,
        });
    }
    out
}

/// The `submodule.<name>.*` entries of `.gitmodules`.
#[derive(Debug, Clone, Default)]
pub struct Gitmodules {
    /// The parsed file.
    pub config: ConfigSet,
}

impl Gitmodules {
    /// Parse the contents of a `.gitmodules` file (`None` or text that
    /// does not parse: empty).
    pub fn parse(data: Option<&[u8]>, file: PathBuf) -> Gitmodules {
        let config = data
            .and_then(|d| rgit_config::parse_bytes(d, Origin::File(file), Scope::Submodule).ok())
            .unwrap_or_default();
        Gitmodules { config }
    }

    /// The value of `submodule.<name>.<key>`; a `path` or `url` that
    /// would be taken for an option is ignored.
    pub fn get(&self, name: &str, key: &str) -> Option<String> {
        get_string(&self.config, &format!("submodule.{name}.{key}")).filter(|v| {
            !(matches!(key, "path" | "url") && rgit_submodule::looks_like_option(v.as_bytes()))
        })
    }

    /// git's warnings about `path` and `url` values that would be taken
    /// for options (`warning: `), one per value.
    pub fn option_like_warnings(&self) -> Vec<String> {
        let mut out = Vec::new();
        for name in self.config.subsections("submodule") {
            let name = name.to_str_lossy().into_owned();
            for key in ["path", "url"] {
                let Some(v) = get_string(&self.config, &format!("submodule.{name}.{key}")) else {
                    continue;
                };
                if rgit_submodule::looks_like_option(v.as_bytes()) {
                    out.push(rgit_submodule::messages::looks_like_option(
                        name.as_bytes().as_bstr(),
                        key,
                        v.as_bytes().as_bstr(),
                    ));
                }
            }
        }
        out
    }

    /// The name of the submodule at `path` (the last entry wins).
    pub fn name_for_path(&self, path: &str) -> Option<String> {
        let mut found = None;
        for name in self.config.subsections("submodule") {
            let name = name.to_str_lossy().into_owned();
            if self.get(&name, "path").as_deref() == Some(path)
                && rgit_submodule::check_name(name.as_bytes())
            {
                found = Some(name);
            }
        }
        found
    }

    /// The path recorded for `name`.
    pub fn path_for_name(&self, name: &str) -> Option<String> {
        self.get(name, "path")
    }
}

/// What `git submodule status` says about a submodule (its first
/// column).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// `U`: the gitlink has conflicts.
    Unmerged,
    /// `-`: not active or not populated.
    Uninitialized,
    /// ` `: the recorded commit is checked out.
    Current,
    /// `+`: another commit is checked out.
    Modified,
}

impl State {
    /// The status column.
    pub fn marker(self) -> char {
        match self {
            State::Unmerged => 'U',
            State::Uninitialized => '-',
            State::Current => ' ',
            State::Modified => '+',
        }
    }
}

/// The state of submodule `name` (`m`, work tree `dir`) and the commit
/// checked out in it, for the configuration `config`.
pub fn state(
    config: &ConfigSet,
    name: &str,
    m: &Module,
    dir: &Path,
    hash: HashKind,
) -> (State, Option<ObjectId>) {
    if m.unmerged {
        return (State::Unmerged, None);
    }
    if !rgit_submodule::is_active(config, name.as_bytes(), m.path.as_bytes())
        || !rgit_submodule::gitdir::is_populated(dir)
    {
        return (State::Uninitialized, None);
    }
    let head = submodule_head(dir, hash);
    if head == Some(m.oid) {
        (State::Current, head)
    } else {
        (State::Modified, head)
    }
}

/// The remote of the current branch (`head_target`, a full ref name),
/// else the only remote, else `origin`.
pub fn default_remote(config: &ConfigSet, head_target: Option<&str>) -> String {
    if let Some(branch) = head_target.and_then(|t| t.strip_prefix("refs/heads/"))
        && let Some(r) = config
            .string(crate::branch::config_key(branch, "remote"))
            .ok()
            .flatten()
            .map(|v| rgit_bstr::from_bytes(v).into_owned())
    {
        return r;
    }
    let remotes = config.subsections("remote");
    if remotes.len() == 1 {
        return remotes[0].to_str_lossy().into_owned();
    }
    "origin".to_owned()
}

/// The base of relative submodule URLs: the URL of the default remote
/// (`Ok`), else the work tree in git's `/` form (`Err`, git warns then
/// with [`messages::submodule::no_remote_url`](crate::messages::submodule::no_remote_url)
/// and the remote's name, the second value).
pub fn url_base(
    config: &ConfigSet,
    head_target: Option<&str>,
    work_tree: &Path,
) -> std::result::Result<String, (String, String)> {
    let remote = default_remote(config, head_target);
    match get_string(config, &format!("remote.{remote}.url")) {
        Some(u) => Ok(u),
        None => Err((
            rgit_fs::path::to_slash(work_tree.to_path_buf())
                .to_string_lossy()
                .into_owned(),
            remote,
        )),
    }
}

/// Resolve the relative URL `rel` against `base`; a relative local `base`
/// keeps the result relative, with `up_path` in front.
///
/// # Errors
///
/// `base` has too few components (git's message).
pub fn resolve_relative_url(rel: &str, base: &str, up_path: Option<&str>) -> Result<String> {
    rgit_submodule::resolve_relative_url(
        up_path.map(str::as_bytes),
        base.as_bytes(),
        rel.as_bytes(),
    )
    .map(|u| u.to_str_lossy().into_owned())
    .map_err(|e| Error::fatal(e.to_string()))
}

/// What `git submodule init` writes for one submodule ([`init_plan`]).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InitPlan {
    /// Set `submodule.<name>.active` (nothing else marks it active).
    pub activate: bool,
    /// The URL for `submodule.<name>.url` (not configured yet), relative
    /// URLs not yet resolved.
    pub url: Option<String>,
    /// The mode for `submodule.<name>.update` (from `.gitmodules`, not
    /// configured yet).
    pub update: Option<String>,
    /// No URL is configured and `.gitmodules` has none: after marking it
    /// active (as git does), initialising fails with
    /// [`messages::submodule::no_url_found`](crate::messages::submodule::no_url_found).
    pub missing_url: bool,
}

/// What initialising submodule `name` at `path` writes into the
/// configuration `config`, from `.gitmodules` `gm`.
///
/// # Errors
///
/// A command as update mode in `.gitmodules` (git's message).
pub fn init_plan(config: &ConfigSet, gm: &Gitmodules, name: &str, path: &str) -> Result<InitPlan> {
    if gm.get(name, "update").is_some_and(|u| u.starts_with('!')) {
        return Err(Error::fatal(msg::invalid_update_value(name)));
    }
    let mut plan = InitPlan {
        activate: !rgit_submodule::is_active(config, name.as_bytes(), path.as_bytes()),
        ..InitPlan::default()
    };
    if get_string(config, &format!("submodule.{name}.url")).is_none() {
        plan.url = gm.get(name, "url");
        plan.missing_url = plan.url.is_none();
    }
    if get_string(config, &format!("submodule.{name}.update")).is_none() {
        plan.update = gm.get(name, "update");
    }
    Ok(plan)
}

use crate::messages::submodule as msg;

/// Write `key` into the configuration file `path` (`None` unsets every
/// value; nothing to unset is fine).
///
/// # Errors
///
/// The file cannot be written.
pub fn set_in_file(path: &Path, key: &str, value: Option<&str>) -> Result<()> {
    // Names that are not UTF-8 go into the file as their raw bytes.
    let key = rgit_bstr::to_bytes(key);
    let raw = value.map(rgit_bstr::to_bytes);
    let req = SetRequest {
        key: &key,
        value: raw.as_deref(),
        pattern: &ValuePattern::Any,
        all: value.is_none(),
        comment: None,
    };
    match rgit_config::write::set_in_file(path, &Default::default(), &req) {
        Ok(()) => Ok(()),
        Err(_) if value.is_none() => Ok(()),
        Err(e) => Err(Error::fatal(e.to_string())),
    }
}

/// Drop `.` and `..` components of `p` lexically (`p` should be
/// absolute; nothing here looks at the current directory).
pub fn normalize(p: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    rgit_fs::path::to_slash(out)
}

/// The real path of `p` when it exists, else `p` normalized
/// ([`normalize`]).
pub fn real(p: &Path) -> PathBuf {
    rgit_fs::path::canonicalize(p).unwrap_or_else(|_| normalize(p))
}

/// The configuration of the submodule repository with git directory
/// `git_dir`.
pub fn sub_config(git_dir: &Path) -> ConfigSet {
    std::fs::read(git_dir.join_git("config"))
        .ok()
        .and_then(|d| {
            rgit_config::parse_bytes(&d, Origin::File(git_dir.join_git("config")), Scope::Local)
                .ok()
        })
        .unwrap_or_default()
}

/// Connect a work tree and a git directory: a `.git` file in the work tree
/// pointing at the git directory and `core.worktree` pointing back, both
/// relative. Both paths should be absolute.
///
/// # Errors
///
/// A file cannot be written.
pub fn connect(work_tree: &Path, git_dir: &Path) -> Result<()> {
    let wt = real(work_tree);
    let gd = real(git_dir);
    let to_git = rgit_fs::path::relative(&gd, &wt);
    let to_wt = rgit_fs::path::relative(&wt, &gd);
    std::fs::write(
        work_tree.join_git(".git"),
        format!("gitdir: {}\n", to_git.to_string_lossy()),
    )
    .map_err(|e| Error::fatal(e.to_string()))?;
    set_in_file(
        &git_dir.join_git("config"),
        "core.worktree",
        Some(&to_wt.to_string_lossy()),
    )
}

/// Move the `.git` directory of the work tree `dir` to `target` and
/// connect them (`git submodule absorbgitdirs` for one submodule).
///
/// # Errors
///
/// The directory cannot be moved or the files written.
pub fn relocate_git_dir(dir: &Path, target: &Path) -> Result<()> {
    move_git_dir(&dir.join_git(".git"), target)?;
    connect(dir, target)
}

/// Move the git directory `from` to `target`. The git directories of
/// nested submodules below its `modules/` move along; their work trees are
/// connected again.
///
/// # Errors
///
/// The directory cannot be moved or the files written.
pub fn move_git_dir(from: &Path, target: &Path) -> Result<()> {
    let mut nested = Vec::new();
    nested_git_dirs(&from.join_git("modules"), &mut nested);
    let nested: Vec<(PathBuf, PathBuf)> = nested
        .into_iter()
        .filter_map(|g| {
            let wt = get_string(&sub_config(&g), "core.worktree")?;
            let wt = normalize(&g.join_git(wt));
            let rel = g.strip_prefix(from).ok()?.to_path_buf();
            Some((rel, wt))
        })
        .collect();
    if let Some(parent) = target.parent() {
        std::fs::create_dir_all(parent).map_err(|e| Error::fatal(e.to_string()))?;
    }
    std::fs::rename(from, target).map_err(|e| Error::fatal(e.to_string()))?;
    for (rel, wt) in nested {
        if wt.join_git(".git").is_file() {
            connect(&wt, &target.join_git(rel))?;
        }
    }
    Ok(())
}

/// Every git directory below `dir` (submodules of submodules included).
fn nested_git_dirs(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
        let p = e.path();
        if !p.is_dir() {
            continue;
        }
        if p.join_git("HEAD").is_file() && p.join_git("config").is_file() {
            out.push(p.clone());
            nested_git_dirs(&p.join_git("modules"), out);
        } else {
            // Names with slashes are nested directories.
            nested_git_dirs(&p, out);
        }
    }
}
