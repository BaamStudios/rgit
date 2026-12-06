// SPDX-License-Identifier: MIT
//! `git submodule foreach`, `sync` and `deinit` for the facade.

use std::path::{Path, PathBuf};

use bstr::BString;
use rgit_fs::path::JoinGit as _;
use rgit_hash::ObjectId;
use rgit_porcelain::messages::submodule as msg;
use rgit_porcelain::submodule as core;

use crate::{ConfigScope, Error, Repository, Result};

/// A submodule [`Repository::submodule_foreach`] visits.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct SubmoduleVisit {
    /// Its name (`$name`).
    pub name: String,
    /// Its path in its superproject (`$sm_path`).
    pub sm_path: String,
    /// Its path from the top superproject (`$displaypath`), the same as
    /// `sm_path` unless recursing.
    pub display_path: String,
    /// The commit its superproject records (`$sha1`).
    pub recorded: ObjectId,
    /// The top of its superproject's work tree (`$toplevel`).
    pub toplevel: PathBuf,
}

/// The `../` that lead from a submodule at `path` back to the top of its
/// superproject.
fn up_path(path: &str) -> String {
    "../".repeat(path.split('/').filter(|c| !c.is_empty()).count())
}

impl Repository {
    /// Call `f` for every populated, active submodule, in index order
    /// (`git submodule foreach`), with the facts git exports to the
    /// command and the submodule opened as a repository. With
    /// `recursive` the submodules of each submodule follow it (depth
    /// first, after the submodule itself). An error of `f` stops the walk
    /// and is returned.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/srv/checkout")?;
    /// repo.submodule_foreach(true, &mut |visit, sub| {
    ///     println!("Entering '{}' at {:?}", visit.display_path, sub.head()?.id());
    ///     Ok(())
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::BareRepository`] without a work tree, a submodule that
    /// cannot be opened, or the error of `f`.
    pub fn submodule_foreach(
        &self,
        recursive: bool,
        f: &mut dyn FnMut(&SubmoduleVisit, &Repository) -> Result<()>,
    ) -> Result<()> {
        self.foreach_below("", recursive, f)
    }

    fn foreach_below(
        &self,
        prefix: &str,
        recursive: bool,
        f: &mut dyn FnMut(&SubmoduleVisit, &Repository) -> Result<()>,
    ) -> Result<()> {
        let (top, list, gm) = self.modules(&[])?;
        let config = self.fresh_config()?;
        let open = self.nested_open_options();
        for m in list.iter().filter(|m| !m.unmerged) {
            let dir = top.join(&m.path);
            if !rgit_submodule::gitdir::is_populated(&dir) {
                continue;
            }
            let name = gm.name_for_path(&m.path).unwrap_or_else(|| m.path.clone());
            if !rgit_submodule::is_active(&config, name.as_bytes(), m.path.as_bytes()) {
                continue;
            }
            let sub = open.open(&dir)?;
            let visit = SubmoduleVisit {
                name,
                sm_path: m.path.clone(),
                display_path: format!("{prefix}{}", m.path),
                recorded: m.oid,
                toplevel: top.clone(),
            };
            f(&visit, &sub)?;
            if recursive {
                sub.foreach_below(&format!("{}/", visit.display_path), true, f)?;
            }
        }
        Ok(())
    }

    /// Copy the URLs of `.gitmodules` into the configuration again (`git
    /// submodule sync`): `submodule.<name>.url` of every initialised
    /// submodule below `paths` (all when empty), and the URL of the
    /// default remote of a populated submodule. Relative URLs are
    /// resolved like [`Repository::submodule_init`] does (from the
    /// submodule's side for its remote). Returns the paths synchronised.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/srv/checkout")?;
    /// for path in repo.submodule_sync(&[], false)? {
    ///     println!("Synchronizing submodule url for '{path}'");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::BareRepository`] without a work tree, a relative URL that
    /// cannot be resolved, a configuration that cannot be written.
    pub fn submodule_sync(&self, paths: &[&str], recursive: bool) -> Result<Vec<String>> {
        let paths: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
        let (top, list, gm) = self.modules(&paths)?;
        let config = self.fresh_config()?;
        let head = match rgit_refs::RefStore::read_raw(&self.refs, "HEAD") {
            Ok(Some(rgit_refs::Target::Symbolic(t))) => Some(t),
            _ => None,
        };
        let base = match core::url_base(&config, head.as_deref(), &top) {
            Ok(u) | Err((u, _)) => u,
        };
        let open = self.nested_open_options();
        let mut done = Vec::new();
        for m in list.iter().filter(|m| !m.unmerged) {
            let Some(name) = gm.name_for_path(&m.path) else {
                continue;
            };
            let Some(url) = gm.get(&name, "url") else {
                continue;
            };
            let invalid = |e: rgit_porcelain::Error| Error::InvalidArgument {
                argument: url.clone(),
                message: e.to_string(),
            };
            let relative = rgit_submodule::is_relative_url(url.as_bytes());
            let (super_url, sub_url) = if relative {
                (
                    core::resolve_relative_url(&url, &base, None).map_err(invalid)?,
                    core::resolve_relative_url(&url, &base, Some(&up_path(&m.path)))
                        .map_err(invalid)?,
                )
            } else {
                (url.clone(), url.clone())
            };
            // Only initialised submodules get the new URL.
            if core::get_string(&config, &format!("submodule.{name}.url")).is_some() {
                self.config_mut(ConfigScope::Local)?
                    .set(format!("submodule.{name}.url"), &super_url)?;
            }
            done.push(m.path.clone());
            let dir = top.join(&m.path);
            if !rgit_submodule::gitdir::is_populated(&dir) {
                continue;
            }
            let sub = open.open(&dir)?;
            let sub_config = sub.fresh_config()?;
            let sub_head = match rgit_refs::RefStore::read_raw(&sub.refs, "HEAD") {
                Ok(Some(rgit_refs::Target::Symbolic(t))) => Some(t),
                _ => None,
            };
            let remote = core::default_remote(&sub_config, sub_head.as_deref());
            sub.config_mut(ConfigScope::Local)?
                .set(format!("remote.{remote}.url"), &sub_url)?;
            if recursive {
                for p in sub.submodule_sync(&[], true)? {
                    done.push(format!("{}/{p}", m.path));
                }
            }
        }
        Ok(done)
    }

    /// Unregister the submodules below `paths` (`git submodule deinit`;
    /// every submodule when `paths` is empty, git's `--all`): empty their
    /// work trees (the repositories stay below `modules/`; one inside
    /// the work tree is moved there first) and remove their
    /// `submodule.<name>` section from the configuration. Returns the
    /// paths deinitialised.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/srv/checkout")?;
    /// repo.submodule_deinit(&["vendor/lib"], false)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Refused`] for a submodule with local modifications unless
    /// `force`; [`Error::Io`] when the work tree cannot be emptied.
    pub fn submodule_deinit(&self, paths: &[&str], force: bool) -> Result<Vec<BString>> {
        let paths: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
        let (top, list, gm) = self.modules(&paths)?;
        let open = self.nested_open_options();
        let mut done = Vec::new();
        for m in list.iter().filter(|m| !m.unmerged) {
            let name = gm.name_for_path(&m.path).unwrap_or_else(|| m.path.clone());
            let dir = top.join(&m.path);
            if rgit_submodule::gitdir::is_populated(&dir) {
                if !force {
                    let sub = open.open(&dir)?;
                    let status = sub.status(
                        crate::StatusOptions::new().untracked_files(crate::UntrackedFiles::No),
                    )?;
                    if !status.is_clean() {
                        return Err(Error::Refused {
                            message: msg::local_modifications(&m.path),
                            diagnostics: Vec::new(),
                        });
                    }
                }
                // A repository inside the work tree moves below
                // `modules/` first.
                if dir.join(".git").is_dir() {
                    let target = self.module_git_dir(&name, &top)?;
                    core::relocate_git_dir(&dir, &target).map_err(|e| Error::Refused {
                        message: e.to_string(),
                        diagnostics: Vec::new(),
                    })?;
                }
                clear_dir(&dir)?;
            }
            let config = self.fresh_config()?;
            if config
                .entries()
                .iter()
                .any(|e| e.name.starts_with(format!("submodule.{name}.").as_bytes()))
            {
                self.config_mut(ConfigScope::Local)?
                    .remove_section(format!("submodule.{name}"))?;
            }
            done.push(BString::from(m.path.as_str()));
        }
        Ok(done)
    }

    /// The git directory of submodule `name` below the common directory:
    /// `modules/<name>`, or with `extensions.submodulePathConfig` its
    /// `submodule.<name>.gitdir` (assigned when missing).
    pub(super) fn module_git_dir(&self, name: &str, top: &Path) -> Result<PathBuf> {
        let config = self.fresh_config()?;
        if !self.setup.format.submodule_path_config {
            return Ok(rgit_submodule::gitdir::modules_dir(
                self.common_dir(),
                name.as_bytes(),
            ));
        }
        if let Some(v) = core::get_string(&config, &format!("submodule.{name}.gitdir")) {
            return Ok(rgit_submodule::gitdir::resolve_configured(
                top,
                v.as_bytes(),
            ));
        }
        // The first candidate no other submodule uses.
        // Joined with `/`, as git records the value on Windows too.
        let modules = self.common_dir().join_git("modules");
        let used: Vec<PathBuf> = config
            .entries()
            .iter()
            .filter(|e| e.name.starts_with(b"submodule.") && e.name.ends_with(b".gitdir"))
            .filter_map(|e| e.value.as_ref())
            .map(|v| rgit_submodule::gitdir::resolve_configured(top, v))
            .collect();
        let candidates = rgit_submodule::gitdir::candidates(name.as_bytes());
        let pick = candidates
            .iter()
            .map(|c| modules.join_git(String::from_utf8_lossy(c).as_ref()))
            .find(|p| !(p.join("HEAD").is_file() && used.contains(p)))
            .unwrap_or_else(|| {
                let id = rgit_hash::hash_object(self.object_format(), "blob", name.as_bytes())
                    .unwrap_or_else(|_| ObjectId::null(self.object_format()));
                modules.join_git(id.to_hex())
            });
        let value = rgit_fs::path::to_slash(pick.strip_prefix(top).unwrap_or(&pick).to_path_buf())
            .to_string_lossy()
            .into_owned();
        self.config_mut(ConfigScope::Local)?
            .set(format!("submodule.{name}.gitdir"), &value)?;
        Ok(pick)
    }
}

/// Remove everything inside `dir`, keeping the directory.
fn clear_dir(dir: &Path) -> Result<()> {
    let entries = std::fs::read_dir(dir).map_err(|e| Error::io(dir, e))?;
    for e in entries.flatten() {
        let p = e.path();
        let removed = if e.file_type().is_ok_and(|t| t.is_dir()) {
            std::fs::remove_dir_all(&p)
        } else {
            std::fs::remove_file(&p)
        };
        removed.map_err(|err| Error::io(&p, err))?;
    }
    Ok(())
}
