// SPDX-License-Identifier: MIT
//! Configuration (git-config(1)): [`Repository::config`] reads the
//! values the handle was opened with, [`Repository::config_mut`] changes
//! one file.

use std::path::{Path, PathBuf};

use bstr::{BStr, BString, ByteSlice};
use rgit_config::edit::ValuePattern;
use rgit_config::write::{self, WriteError};
use rgit_config::{ConfigSet, EditError, IntWidth, Origin, SetRequest, sources};
use rgit_fs::{LockOptions, Timeout};

use crate::repository::Env;
use crate::{Error, Repository, Result, messages};

/// Where a configuration value comes from, or which file
/// [`Repository::config_mut`] changes. The scopes of git-config(1),
/// "FILES" and "SCOPES".
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ConfigScope {
    /// The system file: `GIT_CONFIG_SYSTEM`, or `/etc/gitconfig`.
    System,
    /// The user's file: `GIT_CONFIG_GLOBAL`, `~/.gitconfig` or
    /// `$XDG_CONFIG_HOME/git/config`.
    Global,
    /// The repository's `config`.
    Local,
    /// `config.worktree` of the work tree the handle was opened in (with
    /// `extensions.worktreeConfig`; otherwise the same file as
    /// [`ConfigScope::Local`]).
    Worktree,
    /// [`OpenOptions::config_override`](crate::OpenOptions::config_override)
    /// and the `GIT_CONFIG_COUNT` variables of the environment.
    Command,
    /// Anything else (`.gitmodules` and other special sources). Never
    /// returned for a value read through [`Repository::config`] today.
    Other,
}

impl ConfigScope {
    fn from_plumbing(scope: rgit_config::Scope) -> ConfigScope {
        match scope {
            rgit_config::Scope::System => ConfigScope::System,
            rgit_config::Scope::Global => ConfigScope::Global,
            rgit_config::Scope::Local => ConfigScope::Local,
            rgit_config::Scope::Worktree => ConfigScope::Worktree,
            rgit_config::Scope::Command => ConfigScope::Command,
            _ => ConfigScope::Other,
        }
    }

    /// The name `git config --show-scope` prints (`system`, `global`,
    /// `local`, `worktree`, `command`; `unknown` for
    /// [`ConfigScope::Other`]).
    ///
    /// ```
    /// assert_eq!(rgit::ConfigScope::Local.as_str(), "local");
    /// ```
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ConfigScope::System => "system",
            ConfigScope::Global => "global",
            ConfigScope::Local => "local",
            ConfigScope::Worktree => "worktree",
            ConfigScope::Command => "command",
            ConfigScope::Other => "unknown",
        }
    }
}

impl std::fmt::Display for ConfigScope {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The configuration of a repository, as it was when the handle was
/// opened: system, global, local and worktree files, `include.path` and
/// `includeIf` followed, and the overrides of
/// [`OpenOptions::config_override`](crate::OpenOptions::config_override)
/// last. Later values win, as in git.
///
/// A borrowed view: getting it costs nothing, and the values are not
/// copied. Changes made with [`Repository::config_mut`] are seen by
/// handles opened afterwards.
///
/// Variable names are `section.key` or `section.subsection.key`; section
/// and key are matched without regard to case, the subsection exactly
/// (git-config(1), "Syntax"). A name that is not valid has no value.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// let repo = rgit::Repository::open(".")?;
/// let config = repo.config();
/// let bare = config.bool("core.bare")?.unwrap_or(false);
/// let window = config.int("pack.windowMemory")?; // "1g" is 1073741824
/// let name = config.string("user.name")?;
/// for url in config.values("remote.origin.fetch") {
///     println!("{:?}", url);
/// }
/// # let _ = (bare, window, name);
/// # Ok(())
/// # }
/// ```
#[derive(Clone, Copy)]
pub struct Config<'r> {
    set: &'r ConfigSet,
    env: &'r Env,
}

impl std::fmt::Debug for Config<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("entries", &self.set.len())
            .finish_non_exhaustive()
    }
}

impl<'r> Config<'r> {
    /// The effective (last) entry of variable `name`, `None` if it is not
    /// set.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// if let Some(entry) = repo.config().get("user.email") {
    ///     println!("{} from {}", entry.name(), entry.scope());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn get(&self, name: impl AsRef<[u8]>) -> Option<ConfigEntry<'r>> {
        let env = self.env;
        self.set.get(name).map(|inner| ConfigEntry { inner, env })
    }

    /// The value of `name` as a string (`git config --get`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let editor = repo.config().string("core.editor")?.unwrap_or_default();
    /// # let _ = editor;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Config`] if the variable is set without a value
    /// (`[core] editor`), which is not a string.
    pub fn string(&self, name: impl AsRef<[u8]>) -> Result<Option<&'r BStr>> {
        self.set.string(name).map_err(Error::config)
    }

    /// The value of `name` as a boolean (`--type=bool`): `true`, `yes`,
    /// `on`, a number other than 0 or no value at all are true; `false`,
    /// `no`, `off`, `0` and the empty string are false.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let ignore_case = repo.config().bool("core.ignoreCase")?.unwrap_or(false);
    /// # let _ = ignore_case;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Config`] with git's message for any other value.
    pub fn bool(&self, name: impl AsRef<[u8]>) -> Result<Option<bool>> {
        self.set.bool(name).map_err(Error::config)
    }

    /// The value of `name` as a 64-bit integer (`--type=int`), with git's
    /// unit suffixes `k`, `m` and `g` (any case) for 1024, 1024² and
    /// 1024³.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// // core.bigFileThreshold = 512m
    /// let limit = repo.config().int("core.bigFileThreshold")?.unwrap_or(512 << 20);
    /// # let _ = limit;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Config`] with git's message (`bad numeric config value`)
    /// for text that is not a number, an unknown unit or a value out of
    /// range.
    pub fn int(&self, name: impl AsRef<[u8]>) -> Result<Option<i64>> {
        self.set.int64(name).map_err(Error::config)
    }

    /// The value of `name` as a path (`--type=path`): a leading `~/` or
    /// `~user/` is expanded through the environment of the handle, and
    /// `%(prefix)/` is resolved. A path written as `:(optional)<path>`
    /// that does not exist counts as unset, so an earlier value of the
    /// variable applies, as in git.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// if let Some(file) = repo.config().path("core.excludesFile")? {
    ///     println!("{}", file.display());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Config`] for a value without text or a `~user` that does
    /// not exist.
    pub fn path(&self, name: impl AsRef<[u8]>) -> Result<Option<PathBuf>> {
        self.set.path(name, self.env).map_err(Error::config)
    }

    /// Every value of the multi-valued variable `name`, oldest first
    /// (`git config --get-all`). `None` stands for an entry without a
    /// value (`[section] key`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let refspecs: Vec<_> = repo.config().values("remote.origin.fetch").flatten().collect();
    /// # let _ = refspecs;
    /// # Ok(())
    /// # }
    /// ```
    pub fn values(&self, name: impl AsRef<[u8]>) -> impl Iterator<Item = Option<&'r BStr>> + 'r {
        self.set
            .get_all(BString::from(name.as_ref()))
            .map(|e| e.value.as_ref().map(|v| v.as_bstr()))
    }

    /// Every entry of the multi-valued variable `name`, oldest first, with
    /// where it comes from.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for entry in repo.config().get_all("include.path") {
    ///     println!("{:?} ({})", entry.value(), entry.scope());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn get_all(&self, name: impl AsRef<[u8]>) -> impl Iterator<Item = ConfigEntry<'r>> + 'r {
        let env = self.env;
        self.set
            .get_all(BString::from(name.as_ref()))
            .map(move |inner| ConfigEntry { inner, env })
    }

    /// All entries in reading order (`git config --list`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for entry in repo.config().entries() {
    ///     println!("{}={:?}", entry.name(), entry.value());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn entries(&self) -> impl Iterator<Item = ConfigEntry<'r>> + 'r {
        let env = self.env;
        self.set
            .entries()
            .iter()
            .map(move |inner| ConfigEntry { inner, env })
    }

    /// The entries of one section in reading order: `section("core",
    /// None)` gives `core.*`, `section("remote", Some("origin"))` gives
    /// `remote.origin.*`. The section name is matched without regard to
    /// case, the subsection exactly.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for entry in repo.config().section("remote", Some("origin")) {
    ///     println!("{} = {:?}", entry.key(), entry.value());
    /// }
    /// # Ok(())
    /// # }
    /// ```
    pub fn section<'a>(
        &self,
        section: &'a str,
        subsection: Option<&'a str>,
    ) -> impl Iterator<Item = ConfigEntry<'r>> + 'a
    where
        'r: 'a,
    {
        self.entries().filter(move |e| {
            let (s, sub, _) = rgit_config::key::split_canonical(e.inner.name.as_bstr());
            s.eq_ignore_ascii_case(section.as_bytes())
                && sub.map(|b| b.as_bytes()) == subsection.map(str::as_bytes)
        })
    }

    /// The distinct subsections of `section` in the order they first
    /// appear: the remote names for `remote`, the branch names for
    /// `branch`.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for remote in repo.config().subsections("remote") {
    ///     println!("{remote}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn subsections(&self, section: &str) -> Vec<BString> {
        self.set.subsections(section)
    }
}

/// One assignment of a configuration variable, with where it comes from;
/// borrowed from the [`Config`] it was read from.
#[derive(Clone, Copy)]
pub struct ConfigEntry<'r> {
    inner: &'r rgit_config::Entry,
    env: &'r Env,
}

impl std::fmt::Debug for ConfigEntry<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConfigEntry")
            .field("name", &self.name())
            .field("value", &self.value())
            .field("scope", &self.scope())
            .finish()
    }
}

impl<'r> ConfigEntry<'r> {
    /// The full name in canonical form: section and key in lower case,
    /// the subsection as written (`remote.origin.url`).
    #[must_use]
    pub fn name(&self) -> &'r BStr {
        self.inner.name.as_bstr()
    }

    /// The section of [`ConfigEntry::name`], lower case.
    #[must_use]
    pub fn section(&self) -> &'r BStr {
        rgit_config::key::split_canonical(self.inner.name.as_bstr()).0
    }

    /// The subsection of [`ConfigEntry::name`], if there is one.
    #[must_use]
    pub fn subsection(&self) -> Option<&'r BStr> {
        rgit_config::key::split_canonical(self.inner.name.as_bstr()).1
    }

    /// The key of [`ConfigEntry::name`] (after the last dot), lower case.
    #[must_use]
    pub fn key(&self) -> &'r BStr {
        rgit_config::key::split_canonical(self.inner.name.as_bstr()).2
    }

    /// The raw value; `None` for an entry without one (`[section] key`),
    /// which counts as true for a boolean.
    #[must_use]
    pub fn value(&self) -> Option<&'r BStr> {
        self.inner.value.as_ref().map(|v| v.as_bstr())
    }

    /// The scope of the file (or the command line) the entry was read
    /// from.
    #[must_use]
    pub fn scope(&self) -> ConfigScope {
        ConfigScope::from_plumbing(self.inner.source.scope)
    }

    /// The file the entry was read from (an included file for an entry
    /// found through `include.path`); `None` for the command line.
    #[must_use]
    pub fn file(&self) -> Option<&'r Path> {
        match &self.inner.source.origin {
            Origin::File(p) => Some(p),
            _ => None,
        }
    }

    /// The line in [`ConfigEntry::file`], counted from 1; 0 for the
    /// command line.
    #[must_use]
    pub fn line(&self) -> usize {
        self.inner.line
    }

    /// The value as a string; see [`Config::string`].
    ///
    /// # Errors
    /// [`Error::Config`] for an entry without a value.
    pub fn string(&self) -> Result<&'r BStr> {
        self.inner.string().map_err(Error::config)
    }

    /// The value as a boolean; see [`Config::bool`].
    ///
    /// # Errors
    /// [`Error::Config`] with git's message for a value that is not one.
    pub fn bool(&self) -> Result<bool> {
        self.inner.bool().map_err(Error::config)
    }

    /// The value as a 64-bit integer with unit suffixes; see
    /// [`Config::int`].
    ///
    /// # Errors
    /// [`Error::Config`] with git's message for a value that is not one.
    pub fn int(&self) -> Result<i64> {
        self.inner.int(IntWidth::I64).map_err(Error::config)
    }

    /// The value as a path; see [`Config::path`]. `None` for a missing
    /// `:(optional)` path.
    ///
    /// # Errors
    /// [`Error::Config`] for a value that cannot be expanded.
    pub fn path(&self) -> Result<Option<PathBuf>> {
        self.inner.path(self.env).map_err(Error::config)
    }
}

/// Changes one configuration file the way `git config` does: the file is
/// locked (`<file>.lock`, waiting up to `core.configLockTimeout`), edited
/// in place keeping comments, layout and the spelling of everything else,
/// and replaced in one rename. Each call is one such edit.
///
/// Made by [`Repository::config_mut`]. The [`Config`] of open handles
/// does not change; open the repository again to read the new values.
///
/// ```
/// # fn main() -> rgit::Result<()> {
/// # let dir = tempfile::tempdir().unwrap();
/// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new()
///     .open_options(rgit::OpenOptions::isolated()))?;
/// let editor = repo.config_mut(rgit::ConfigScope::Local)?;
/// editor.set("user.name", "A U Thor")?;
/// editor.add("remote.origin.fetch", "+refs/heads/*:refs/remotes/origin/*")?;
/// assert!(editor.unset("user.name")?);
/// assert!(!editor.unset("user.name")?);
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub struct ConfigEditor {
    path: PathBuf,
    lock: LockOptions,
}

impl ConfigEditor {
    /// The file this editor changes.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let file = repo.config_mut(rgit::ConfigScope::Local)?.file().to_path_buf();
    /// assert!(file.ends_with("config"));
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn file(&self) -> &Path {
        &self.path
    }

    fn edit(
        &self,
        key: &[u8],
        value: Option<&[u8]>,
        pattern: &ValuePattern,
        all: bool,
    ) -> Result<bool> {
        let request = SetRequest {
            key,
            value,
            pattern,
            all,
            comment: None,
        };
        match write::set_in_file(&self.path, &self.lock, &request) {
            Ok(()) => Ok(true),
            Err(WriteError::Edit {
                source: EditError::NothingToUnset,
                ..
            }) => Ok(false),
            Err(e) => Err(write_error(&e)),
        }
    }

    /// Set `key` to `value` (`git config set <key> <value>`): the existing
    /// line is changed, or a new one is added to the section (which is
    /// created at the end of the file if needed). A file that does not
    /// exist is created.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.config_mut(rgit::ConfigScope::Local)?.set("core.autocrlf", "input")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Config`] with git's message: an invalid key, a variable
    /// with several values (use [`ConfigEditor::set_all`]), a file that
    /// does not parse or cannot be locked or written.
    pub fn set(&self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()> {
        self.edit(
            key.as_ref(),
            Some(value.as_ref()),
            &ValuePattern::Any,
            false,
        )
        .map(drop)
    }

    /// Replace every value of the multi-valued `key` by one `value`
    /// (`git config set --all`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.config_mut(rgit::ConfigScope::Local)?
    ///     .set_all("remote.origin.fetch", "+refs/heads/main:refs/remotes/origin/main")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`ConfigEditor::set`], without the error for several values.
    pub fn set_all(&self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()> {
        self.edit(key.as_ref(), Some(value.as_ref()), &ValuePattern::Any, true)
            .map(drop)
    }

    /// Add one more value to `key`, keeping the others (`git config set
    /// --append`, `git config --add`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.config_mut(rgit::ConfigScope::Global)?.add("safe.directory", "/srv/git/project.git")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`ConfigEditor::set`].
    pub fn add(&self, key: impl AsRef<[u8]>, value: impl AsRef<[u8]>) -> Result<()> {
        self.edit(
            key.as_ref(),
            Some(value.as_ref()),
            &ValuePattern::Never,
            false,
        )
        .map(drop)
    }

    /// Remove `key` (`git config unset <key>`). Returns whether the file
    /// had it; a section left empty is removed with it.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let removed = repo.config_mut(rgit::ConfigScope::Local)?.unset("core.editor")?;
    /// # let _ = removed;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`ConfigEditor::set`]; a variable with several values is an
    /// error (use [`ConfigEditor::unset_all`]).
    pub fn unset(&self, key: impl AsRef<[u8]>) -> Result<bool> {
        self.edit(key.as_ref(), None, &ValuePattern::Any, false)
    }

    /// Remove every value of `key` (`git config unset --all`). Returns
    /// whether the file had any.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.config_mut(rgit::ConfigScope::Local)?.unset_all("remote.origin.fetch")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`ConfigEditor::set`].
    pub fn unset_all(&self, key: impl AsRef<[u8]>) -> Result<bool> {
        self.edit(key.as_ref(), None, &ValuePattern::Any, true)
    }

    /// Remove a whole section with all its entries
    /// (`git config remove-section`); `name` is `section` or
    /// `section.subsection`.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.config_mut(rgit::ConfigScope::Local)?.remove_section("remote.upstream")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Config`] with git's message when there is no such section
    /// or the file cannot be locked, parsed or written.
    pub fn remove_section(&self, name: impl AsRef<[u8]>) -> Result<()> {
        write::rename_section_in_file(&self.path, &self.lock, name.as_ref(), None)
            .map_err(|e| write_error(&e))
    }
}

/// A failed edit as an [`Error::Config`] with git's message (the fatal
/// line where git has one, else the error line).
fn write_error(e: &WriteError) -> Error {
    let report = e.report();
    let message = report
        .iter()
        .rev()
        .find(|(level, _)| *level == rgit_config::Level::Fatal)
        .or_else(|| report.last())
        .map_or_else(|| e.to_string(), |(_, text)| text.clone());
    Error::Config { message }
}

impl Repository {
    /// The configuration the handle was opened with.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let abbrev = repo.config().int("core.abbrev")?;
    /// # let _ = abbrev;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn config(&self) -> Config<'_> {
        Config {
            set: &self.config,
            env: &*self.env,
        }
    }

    /// An editor for the configuration file of `scope`, as
    /// `git config --system`, `--global`, `--local` or `--worktree`
    /// chooses it; the environment of the handle decides where the system
    /// and global files are.
    ///
    /// [`ConfigScope::Worktree`] is `config.worktree` of this work tree
    /// when `extensions.worktreeConfig` is set, and the repository's
    /// `config` when it is not and there are no linked work trees.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.config_mut(rgit::ConfigScope::Local)?.set("core.fileMode", "false")?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Config`] when there is no file for the scope: `HOME` is
    /// not set for [`ConfigScope::Global`], [`ConfigScope::Worktree`]
    /// with linked work trees but without `extensions.worktreeConfig`, or
    /// a scope that is not a file ([`ConfigScope::Command`],
    /// [`ConfigScope::Other`]).
    pub fn config_mut(&self, scope: ConfigScope) -> Result<ConfigEditor> {
        let env: &Env = &*self.env;
        let local = || rgit_fs::path::join(&self.setup.common_dir, "config");
        // The files of the repository take its `core.sharedRepository`; the
        // user's and the system's configuration are no part of it.
        let shared = match scope {
            ConfigScope::Local | ConfigScope::Worktree => self.repo.shared(),
            _ => rgit_fs::SharedRepository::Umask,
        };
        let path = match scope {
            ConfigScope::System => sources::system_config_file(env),
            ConfigScope::Global => {
                sources::global_config_file(env).ok_or_else(|| Error::Config {
                    message: messages::HOME_NOT_SET.into(),
                })?
            }
            ConfigScope::Local => local(),
            ConfigScope::Worktree => {
                if sources::worktree_config_enabled_in(&self.setup.common_dir) {
                    rgit_fs::path::join(&self.setup.git_dir, "config.worktree")
                } else if has_linked_worktrees(&self.setup.common_dir) {
                    return Err(Error::Config {
                        message: messages::WORKTREE_MULTIPLE.into(),
                    });
                } else {
                    local()
                }
            }
            ConfigScope::Command | ConfigScope::Other => {
                return Err(Error::Config {
                    message: messages::not_a_config_file(scope.as_str()),
                });
            }
        };
        let timeout = self
            .config
            .int("core.configLockTimeout")
            .ok()
            .flatten()
            .map_or(Timeout::CONFIG_DEFAULT, Timeout::from_millis);
        Ok(ConfigEditor {
            path,
            lock: LockOptions::new(shared).timeout(timeout),
        })
    }
}

/// Whether `worktrees/` holds linked work trees.
fn has_linked_worktrees(common_dir: &Path) -> bool {
    std::fs::read_dir(common_dir.join("worktrees")).is_ok_and(|mut d| d.next().is_some())
}
