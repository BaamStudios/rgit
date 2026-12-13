// SPDX-License-Identifier: MIT
//! Where submodules keep their git directories, and the changes `git rm`
//! and `git mv` make to them: absorbing an embedded `.git` directory into
//! `$GIT_COMMON_DIR/modules/<name>`, removing a submodule's section from
//! `.gitmodules`, and pointing a moved submodule at its git directory again.
//!
//! The command line and the facade share these steps. Messages git
//! prints on the way are handed to a `report` callback.

use std::path::{Path, PathBuf};

use rgit_config::write::set_in_file;
use rgit_config::{SetRequest, ValuePattern};
use rgit_fs::path::JoinGit as _;
use rgit_index::{Entry, Mode as EntryMode, Stage};
use rgit_submodule::{Gitmodules, Mode, Origin};

use crate::diff::collect::os_path;
use crate::{Error, Repo, Result};

pub use crate::messages::submodule::{migrating_message, no_gitmodules_section};

/// The git directory of the submodule `name`:
/// `$GIT_COMMON_DIR/modules/<name>`, or `submodule.<name>.gitdir` with
/// `extensions.submodulePathConfig`.
///
/// ```no_run
/// # fn f(repo: &rgit_porcelain::Repo) {
/// let dir = rgit_porcelain::submodule_dirs::module_dir(repo, b"lib");
/// println!("{}", dir.display());
/// # }
/// ```
#[must_use]
pub fn module_dir(repo: &Repo, name: &[u8]) -> PathBuf {
    let git_dir = repo.setup.absolute_git_dir();
    if repo.setup.format.submodule_path_config {
        let key = [b"submodule.", name, b".gitdir"].concat();
        if let Some(v) = repo.config.get(&key).and_then(|e| e.value.clone()) {
            let top = match &repo.setup.work_tree {
                Some(wt) => repo.setup.cwd.join_git(wt),
                None => git_dir.parent().unwrap_or(&git_dir).to_path_buf(),
            };
            return rgit_submodule::gitdir::resolve_configured(&top, &v);
        }
    }
    rgit_submodule::gitdir::modules_dir(&git_dir, name)
}

/// Move an embedded `.git` directory of the submodule at `dir` to
/// [`module_dir`] and leave a `.git` file pointing there (with
/// `core.worktree` set), as `git submodule absorbgitdirs` does. With
/// `shown`, the move is reported under that path (see
/// [`migrating_message`]) and nested submodules are absorbed as well.
///
/// # Errors
/// The directory cannot be moved or the files cannot be written.
///
/// ```no_run
/// # fn f(repo: &rgit_porcelain::Repo) -> rgit_porcelain::Result<()> {
/// use rgit_porcelain::submodule_dirs::absorb_git_dir;
/// let dir = std::path::Path::new("/path/to/checkout/lib");
/// absorb_git_dir(repo, dir, b"lib", Some(b"lib"), &mut |line| eprintln!("{line}"))?;
/// # Ok(())
/// # }
/// ```
pub fn absorb_git_dir(
    repo: &Repo,
    dir: &Path,
    name: &[u8],
    shown: Option<&[u8]>,
    report: &mut dyn FnMut(String),
) -> Result<()> {
    let target = module_dir(repo, name);
    // A relative `dir` counts from where the command runs.
    let dir = &repo.setup.cwd.join_git(dir);
    move_dot_git(dir, &target, shown, repo.shared(), report)?;
    if let Some(p) = shown {
        if let Some(git_dir) = rgit_submodule::gitdir::git_dir_of(dir) {
            absorb_nested(dir, &git_dir, p, repo.shared(), report)?;
        }
    }
    Ok(())
}

/// Absorb the embedded `.git` directories of the submodules nested in the
/// submodule at `dir` (git directory `git_dir`, shown as `shown`) into
/// `<git_dir>/modules/<name>`, recursively.
fn absorb_nested(
    dir: &Path,
    git_dir: &Path,
    shown: &[u8],
    shared: rgit_fs::SharedRepository,
    report: &mut dyn FnMut(String),
) -> Result<()> {
    let file = dir.join_git(rgit_submodule::GITMODULES);
    let Ok(data) = std::fs::read(&file) else {
        return Ok(());
    };
    let origin = Origin::File(file.to_string_lossy().into_owned());
    let Ok((gm, _)) = Gitmodules::parse(&data, &origin, Mode::Current) else {
        return Ok(());
    };
    for sub in gm.iter() {
        let Some(path) = sub.path.as_ref() else {
            continue;
        };
        let sub_dir = os_path(dir, path);
        let mut sub_shown = shown.to_vec();
        sub_shown.push(b'/');
        sub_shown.extend_from_slice(path);
        let target = rgit_submodule::gitdir::modules_dir(git_dir, &sub.name);
        move_dot_git(&sub_dir, &target, Some(&sub_shown), shared, report)?;
        if let Some(g) = rgit_submodule::gitdir::git_dir_of(&sub_dir) {
            absorb_nested(&sub_dir, &g, &sub_shown, shared, report)?;
        }
    }
    Ok(())
}

/// Move `<dir>/.git` (when it is a directory) to `target`, leaving a `.git`
/// file and `core.worktree` behind.
fn move_dot_git(
    dir: &Path,
    target: &Path,
    shown: Option<&[u8]>,
    shared: rgit_fs::SharedRepository,
    report: &mut dyn FnMut(String),
) -> Result<()> {
    let dot_git = dir.join_git(".git");
    if !std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_dir()) {
        return Ok(());
    }
    let from = rgit_repo::path::normalize(&dot_git);
    let to = rgit_repo::path::normalize(target);
    if let Some(p) = shown {
        report(migrating_message(
            &String::from_utf8_lossy(p),
            &from.to_string_lossy(),
            &to.to_string_lossy(),
        ));
    }
    if let Some(parent) = target.parent() {
        // `modules/` itself gets the `core.sharedRepository` permissions;
        // the git directory moved there keeps its own.
        rgit_fs::create_dir_all_shared(parent, shared).map_err(|e| Error::fatal(e.to_string()))?;
    }
    std::fs::rename(&dot_git, target).map_err(|e| {
        Error::fatal(crate::messages::submodule::could_not_migrate(
            &from.to_string_lossy(),
            &to.to_string_lossy(),
            &rgit_messages::strerror(&e),
        ))
    })?;
    let dir = rgit_repo::path::normalize(dir);
    let target = rgit_repo::path::normalize(target);
    let rel = rgit_fs::path::relative(&target, &dir);
    std::fs::write(&dot_git, format!("gitdir: {}\n", rel.display()))
        .map_err(|e| Error::fatal(e.to_string()))?;
    let wt = rgit_fs::path::relative(&dir, &target)
        .to_string_lossy()
        .into_owned();
    let req = SetRequest {
        key: b"core.worktree",
        value: Some(wt.as_bytes()),
        pattern: &ValuePattern::Any,
        all: false,
        comment: None,
    };
    set_in_file(
        &target.join_git("config"),
        &rgit_fs::LockOptions::outside_repository(),
        &req,
    )
    .map_err(|e| Error::fatal(e.to_string()))
}

/// Remove `[submodule "<name>"]` from the `.gitmodules` of the work tree
/// `root`; whether there was one.
#[must_use]
pub fn remove_section(root: &Path, name: &[u8]) -> bool {
    let file = root.join_git(rgit_submodule::GITMODULES);
    if !file.exists() {
        return false;
    }
    let mut section = b"submodule.".to_vec();
    section.extend_from_slice(name);
    rgit_config::write::rename_section_in_file(
        &file,
        &rgit_fs::LockOptions::outside_repository(),
        &section,
        None,
    )
    .is_ok()
}

/// The index entry of the `.gitmodules` of the work tree `root` as it is
/// now (its blob written to `odb`), for staging after an edit.
///
/// # Errors
/// The file cannot be read or the blob cannot be written.
pub fn gitmodules_entry(odb: &rgit_odb::ObjectDatabase, root: &Path) -> Result<Entry> {
    let file = root.join_git(rgit_submodule::GITMODULES);
    let data = std::fs::read(&file).map_err(|e| Error::fatal(e.to_string()))?;
    let id = odb
        .write(rgit_object::ObjectKind::Blob, &data)
        .map_err(|e| Error::fatal(e.to_string()))?;
    let mut e = Entry::new(b".gitmodules".to_vec(), Stage::MERGED, EntryMode::FILE, id);
    if let Ok(m) = std::fs::symlink_metadata(&file) {
        e.stat = rgit_worktree::stat::stat_from_metadata(&m);
    }
    Ok(e)
}

/// After `git mv` moved the submodule at `src` to `dst` in the work tree
/// `root`: point its `.git` file and the `core.worktree` of its git
/// directory to the new place, and change its `path` in `.gitmodules`.
/// Returns whether `.gitmodules` changed (the caller stages it, see
/// [`gitmodules_entry`]); a submodule without a section is reported to
/// `warn` ([`no_gitmodules_section`]).
///
/// # Errors
/// `.gitmodules` cannot be written.
pub fn moved(root: &Path, src: &[u8], dst: &[u8], warn: &mut dyn FnMut(String)) -> Result<bool> {
    let root = rgit_repo::path::normalize(root);
    let old_dir = os_path(&root, src);
    let new_dir = os_path(&root, dst);
    let dot_git = new_dir.join_git(".git");
    if std::fs::symlink_metadata(&dot_git).is_ok_and(|m| m.is_file()) {
        if let Ok(data) = std::fs::read(&dot_git) {
            if let Some(rest) = data.strip_prefix(b"gitdir:") {
                let target = String::from_utf8_lossy(rest.trim_ascii()).into_owned();
                let target = Path::new(&target);
                let git_dir = rgit_repo::path::normalize(&if rgit_fs::path::is_absolute(target) {
                    target.to_path_buf()
                } else {
                    old_dir.join_git(target)
                });
                let rel = rgit_fs::path::relative(&git_dir, &new_dir);
                let _ = std::fs::write(&dot_git, format!("gitdir: {}\n", rel.display()));
                let config = git_dir.join_git("config");
                if config.exists() {
                    let wt = rgit_fs::path::relative(&new_dir, &git_dir);
                    let value = wt.to_string_lossy().into_owned();
                    let req = SetRequest {
                        key: b"core.worktree",
                        value: Some(value.as_bytes()),
                        pattern: &ValuePattern::Any,
                        all: false,
                        comment: None,
                    };
                    let _ = set_in_file(&config, &rgit_fs::LockOptions::outside_repository(), &req);
                }
            }
        }
    }
    let file = root.join_git(rgit_submodule::GITMODULES);
    let Ok(data) = std::fs::read(&file) else {
        return Ok(false);
    };
    let origin = Origin::File(file.to_string_lossy().into_owned());
    let Ok((gm, _)) = Gitmodules::parse(&data, &origin, Mode::Current) else {
        return Ok(false);
    };
    let Some(sub) = gm.by_path(src) else {
        warn(no_gitmodules_section(&String::from_utf8_lossy(src)));
        return Ok(false);
    };
    let mut key = b"submodule.".to_vec();
    key.extend_from_slice(&sub.name);
    key.extend_from_slice(b".path");
    let req = SetRequest {
        key: &key,
        value: Some(dst),
        pattern: &ValuePattern::Any,
        all: false,
        comment: None,
    };
    set_in_file(&file, &rgit_fs::LockOptions::outside_repository(), &req)
        .map_err(|e| Error::fatal(e.to_string()))?;
    Ok(true)
}
