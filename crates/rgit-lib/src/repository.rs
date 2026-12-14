// SPDX-License-Identifier: MIT
//! Opening a repository (ADR 0005, "Repository handle" and "I/O").

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bstr::BString;
use rgit_config::cmdline::Parameter;
use rgit_config::sources::{self, RepoConfig, ScopeFilter};
use rgit_config::{
    CommandLine, ConfigSet, Environment, LoadOptions, MapEnv, OverlayEnv, StaticRepoFacts,
};
use rgit_hash::{HashKind, ObjectId};
use rgit_index::{Index, ReadOptions};
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_refs::files::FilesStore;
use rgit_repo::safe::Owner;
use rgit_repo::{Setup, SetupOptions, StandardProtectedConfig, Support};

use crate::error::{Diagnostic, Level};
use crate::{Error, Result, messages};

/// The environment a repository is opened with; see
/// [`OpenOptions::environment`].
pub(crate) type Env = dyn Environment + Send + Sync;

/// How to open a repository.
///
/// Nothing the library does depends on the current directory or on
/// variables of the process that the caller did not let in: the directory
/// is an argument, and the environment is read through the
/// [`Environment`] given here.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// // Like the `git` command: the user's configuration applies.
/// let repo = rgit::OpenOptions::new().open("/srv/checkout")?;
///
/// // For a server: no environment, no system or user configuration,
/// // settings given explicitly.
/// let repo = rgit::OpenOptions::isolated()
///     .config_override("core.abbrev", Some("12"))
///     .open("/srv/git/project.git")?;
/// # Ok(())
/// # }
/// ```
#[derive(Clone)]
pub struct OpenOptions {
    pub(crate) env: Arc<Env>,
    overrides: Vec<(BString, Option<BString>)>,
    ceiling_dirs: Vec<PathBuf>,
    pub(crate) layout: crate::layout::Layout,
    modes: rgit_config::ModeOverrides,
}

impl std::fmt::Debug for OpenOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenOptions")
            .field("overrides", &self.overrides)
            .field("ceiling_dirs", &self.ceiling_dirs)
            .field("layout", &self.layout)
            .finish_non_exhaustive()
    }
}

impl Default for OpenOptions {
    fn default() -> Self {
        OpenOptions::new()
    }
}

impl OpenOptions {
    /// Options that read the system and user configuration through the
    /// environment of the process (`HOME`, `XDG_CONFIG_HOME`,
    /// `GIT_CONFIG_*`), as the `git` command does.
    ///
    /// The variables that select a repository for the `git` command
    /// (`GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, ...) are not read:
    /// in a library the repository is the one the caller names.
    #[must_use]
    pub fn new() -> OpenOptions {
        OpenOptions {
            env: Arc::new(rgit_config::SystemEnv::default()),
            overrides: Vec::new(),
            ceiling_dirs: Vec::new(),
            layout: crate::layout::Layout::default(),
            modes: rgit_config::ModeOverrides::default(),
        }
    }

    /// Options that read nothing but the repository: an empty
    /// environment, no system configuration or attributes and no user
    /// configuration.
    /// The choice for servers and for tests.
    ///
    /// Without user configuration there is no `safe.directory` either, so
    /// a repository owned by another user is refused unless it is allowed
    /// with [`OpenOptions::config_override`].
    #[must_use]
    pub fn isolated() -> OpenOptions {
        OpenOptions::new().environment(MapEnv::new([
            ("GIT_CONFIG_NOSYSTEM", "1"),
            ("GIT_ATTR_NOSYSTEM", "1"),
        ]))
    }

    /// Read environment variables and home directories through `env`
    /// instead of the process ([`MapEnv`] holds a fixed set).
    #[must_use]
    pub fn environment(mut self, env: impl Environment + Send + Sync + 'static) -> OpenOptions {
        self.env = Arc::new(env);
        self
    }

    /// Set the variable `name` to `value` in the environment of the
    /// handle: what the library reads (`HOME`, `GIT_CONFIG_*`, `TZ`, ...)
    /// and what the programs it starts get (hooks, filter drivers,
    /// credential helpers, signing programs, merge drivers, textconv,
    /// transport helpers). The environment of the process is not changed.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// let dir = tempfile::tempdir().unwrap();
    /// let repo = rgit::Repository::init(
    ///     dir.path(),
    ///     rgit::InitOptions::new().open_options(rgit::OpenOptions::isolated()),
    /// )?;
    /// let repo = rgit::OpenOptions::isolated()
    ///     .env_var("PATH", "/usr/bin:/bin")
    ///     .env_var("TZ", "UTC")
    ///     .open(repo.work_dir().unwrap())?;
    /// # let _ = repo;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn env_var(self, name: impl Into<String>, value: impl Into<OsString>) -> OpenOptions {
        let (name, value) = (name.into(), value.into());
        self.overlay(|o| {
            o.set(name, value);
        })
    }

    /// Remove the variable `name` from the environment of the handle (see
    /// [`OpenOptions::env_var`]): neither the library nor the programs it
    /// starts see it.
    ///
    /// ```
    /// let options = rgit::OpenOptions::new().env_remove("GIT_ASKPASS");
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn env_remove(self, name: impl Into<String>) -> OpenOptions {
        let name = name.into();
        self.overlay(|o| {
            o.remove(name);
        })
    }

    fn overlay(mut self, change: impl FnOnce(&mut OverlayEnv<Arc<Env>>)) -> OpenOptions {
        let mut overlay = OverlayEnv::new(Arc::clone(&self.env));
        change(&mut overlay);
        self.env = Arc::new(overlay);
        self
    }

    /// Set a configuration value that wins over every file, like
    /// `git -c <key>=<value>`. `None` is the value-less form (true for a
    /// boolean).
    #[must_use]
    pub fn config_override(
        mut self,
        key: impl AsRef<[u8]>,
        value: Option<impl AsRef<[u8]>>,
    ) -> OpenOptions {
        self.overrides.push((
            key.as_ref().into(),
            value.as_ref().map(|v| v.as_ref().into()),
        ));
        self
    }

    /// rgit's correctness mode for this handle (docs/modes/correctness.md):
    /// [`Correctness::Git`](crate::Correctness::Git) behaves exactly like
    /// git, [`Correctness::Strict`](crate::Correctness::Strict) as git's
    /// test suite says git should where git does not. Wins over
    /// `RGIT_CORRECTNESS` and `rgit.correctness`.
    ///
    /// ```
    /// let opts = rgit::OpenOptions::isolated().correctness(rgit::Correctness::Strict);
    /// # let _ = opts;
    /// ```
    #[must_use]
    pub fn correctness(mut self, mode: crate::Correctness) -> OpenOptions {
        self.modes.correctness = Some(mode);
        self
    }

    /// rgit's performance profile for this handle
    /// (docs/modes/performance.md): more memory and threads, never a
    /// different result ([`Profile::Max`](crate::Profile::Max) also skips
    /// flushes to disk configured in the repository). Wins over
    /// `RGIT_PERFORMANCE` and `rgit.performance`; the individual knobs
    /// `rgit.performance.<knob>` of the configuration still apply.
    ///
    /// ```
    /// let opts = rgit::OpenOptions::isolated().performance(rgit::Profile::Fast);
    /// # let _ = opts;
    /// ```
    #[must_use]
    pub fn performance(mut self, profile: crate::Profile) -> OpenOptions {
        self.modes.profile = Some(profile);
        self
    }

    /// A directory [`OpenOptions::discover`] does not search in or above
    /// (git's `GIT_CEILING_DIRECTORIES`). Can be given several times.
    #[must_use]
    pub fn ceiling_dir(mut self, dir: impl Into<PathBuf>) -> OpenOptions {
        self.ceiling_dirs.push(dir.into());
        self
    }

    /// Open the repository at `path`: the top of a work tree, its `.git`
    /// directory, or a bare repository. Directories above `path` are not
    /// searched.
    ///
    /// A relative `path` is resolved against the current directory once,
    /// here; nothing depends on the current directory afterwards.
    ///
    /// # Errors
    /// [`Error::NotARepository`] if there is none, [`Error::Open`] if it
    /// cannot be used, [`Error::Config`] for unreadable configuration.
    pub fn open(&self, path: impl AsRef<Path>) -> Result<Repository> {
        self.open_at(path.as_ref(), false)
    }

    /// Open the repository `path` lies in: `path` itself or the nearest
    /// directory above it that is one, as the `git` command finds its
    /// repository from the current directory.
    ///
    /// # Errors
    /// As [`OpenOptions::open`].
    pub fn discover(&self, path: impl AsRef<Path>) -> Result<Repository> {
        self.open_at(path.as_ref(), true)
    }

    pub(crate) fn command_line(&self) -> CommandLine {
        CommandLine {
            parameters: self
                .overrides
                .iter()
                .map(|(key, value)| Parameter {
                    key: key.clone(),
                    value: value.clone(),
                })
                .collect(),
        }
    }

    fn open_at(&self, path: &Path, search: bool) -> Result<Repository> {
        let absolute = std::path::absolute(path).map_err(|e| Error::io(path, e))?;
        let mut start = rgit_fs::path::canonicalize(&absolute)
            .map(rgit_fs::path::to_slash)
            .map_err(|e| Error::io(path, e))?;
        if !search && start.file_name().is_some_and(|n| n == ".git") && start.is_dir() {
            // The `.git` directory of a work tree: open the repository it
            // belongs to (a bare repository of that name is still found,
            // its `core.bare` says so).
            if let Some(parent) = start.parent() {
                start = parent.to_path_buf();
            }
        }
        let ceiling_dirs: Option<OsString> = if search {
            std::env::join_paths(&self.ceiling_dirs)
                .ok()
                .filter(|joined| !joined.is_empty())
        } else {
            start.parent().map(|p| p.as_os_str().to_os_string())
        };
        let env: &dyn Environment = &*self.env;
        let options = SetupOptions {
            cwd: start.clone(),
            git_dir: None,
            work_tree: self.layout.work_tree(&start),
            common_dir: None,
            object_dir: self.layout.object_dir(&start),
            ceiling_dirs,
            across_filesystem: false,
            implicit_work_tree: true,
            owner: Owner::current(env),
            support: Support::default(),
            // Like the other repository variables, `GIT_REFERENCE_BACKEND`
            // is not read here.
            ref_backend: None,
        };
        let mut protected = StandardProtectedConfig::new(env, self.command_line());
        let setup = match rgit_repo::discover(&options, &mut protected) {
            Ok(Ok(setup)) => setup,
            Ok(Err(not_found)) => {
                return Err(Error::NotARepository {
                    path: path.to_path_buf(),
                    message: rgit_repo::Error::NotFound(not_found).to_string(),
                });
            }
            Err(e) => return Err(open_error(path, &e)),
        };
        Repository::from_setup(
            setup,
            Arc::clone(&self.env),
            &self.command_line(),
            &self.layout,
            self.modes,
        )
    }
}

/// The configuration of the repository of `setup` (system, global, local,
/// worktree, then `command_line`), read through `env`.
pub(crate) fn load_config(
    setup: &Setup,
    env: &Env,
    command_line: &CommandLine,
) -> Result<ConfigSet> {
    let branch = rgit_refs::read_head_file(&setup.git_dir)
        .ok()
        .and_then(|head| {
            head.strip_prefix(b"ref: refs/heads/")
                .map(|name| BString::from(name.trim_ascii_end()))
        });
    let facts = StaticRepoFacts {
        git_dir: Some(setup.git_dir.clone()),
        worktree: setup.work_tree.clone(),
        branch,
    };
    let mut config = ConfigSet::new();
    sources::load_standard(
        LoadOptions {
            env,
            repo: Some(&facts),
            includes: true,
        },
        Some(&RepoConfig {
            common_dir: setup.common_dir.clone(),
            git_dir: setup.git_dir.clone(),
            worktree_config: None,
        }),
        command_line,
        ScopeFilter::default(),
        &mut config,
    )
    .map_err(Error::config)?;
    Ok(config)
}

/// A diagnostic of the porcelain handle as one of the facade.
fn diagnostic(d: rgit_porcelain::Diagnostic) -> Diagnostic {
    let level = match d.level {
        rgit_porcelain::Level::Warning => Level::Warning,
        rgit_porcelain::Level::Hint => Level::Hint,
        _ => Level::Error,
    };
    Diagnostic {
        level,
        text: d.text,
    }
}

/// An error of opening the porcelain handle: a configuration value git
/// refuses, or object storage it cannot use (a damaged multi-pack index).
fn porcelain_error(e: rgit_porcelain::Error) -> Error {
    let message = e.to_string();
    match e.kind() {
        rgit_porcelain::ErrorKind::Config(_) | rgit_porcelain::ErrorKind::ConfigValue(_) => {
            Error::Config { message }
        }
        _ => Error::corrupt_message(message),
    }
}

/// A setup error as an [`Error::Open`]: git's last line is the message,
/// the lines before it are the diagnostics.
fn open_error(path: &Path, e: &rgit_repo::Error) -> Error {
    let mut message = e.to_string();
    let mut diagnostics = Vec::new();
    for (level, text) in e.report() {
        match level {
            rgit_config::Level::Fatal => message = text,
            rgit_config::Level::Error => diagnostics.push(Diagnostic {
                level: Level::Error,
                text,
            }),
            rgit_config::Level::Warning => diagnostics.push(Diagnostic::warning(text)),
        }
    }
    Error::Open {
        path: path.to_path_buf(),
        message,
        diagnostics,
    }
}

/// An open repository: the entry point of the library.
///
/// Opening reads the configuration and locates the object database and
/// the references; the index and the work tree are read by the operations
/// that need them, every time they run, so a handle that is kept for long
/// sees what other processes do to the repository.
///
/// A `Repository` can be sent to and shared between threads. Operations
/// take `&self`; two threads can read through the same handle at the same
/// time.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// let repo = rgit::Repository::open(".")?;
/// println!("{}", repo.git_dir().display());
/// if let Some(id) = repo.head()?.id() {
///     println!("HEAD is at {id}");
/// }
/// # Ok(())
/// # }
/// ```
pub struct Repository {
    /// The repository handle shared with the command line: setup,
    /// configuration, object database (with replace refs), references and
    /// the history (shallow commits, grafts, commit-graph).
    pub(crate) repo: rgit_porcelain::Repo,
    // Short names for the parts of `repo` the facade modules use. `odb`
    // and `refs` share their state with `repo` (the same database, the
    // same `packed-refs` cache); `setup` and `config` are copies of the
    // same snapshot, read once at open time.
    pub(crate) setup: Setup,
    pub(crate) config: ConfigSet,
    pub(crate) odb: Arc<ObjectDatabase>,
    pub(crate) refs: FilesStore,
    pub(crate) env: Arc<Env>,
    pub(crate) diagnostics: Arc<Mutex<Vec<Diagnostic>>>,
    /// The configuration overrides it was opened with (read again by the
    /// operations that must see configuration written since).
    pub(crate) command_line: CommandLine,
    /// [`OpenOptions::namespace`].
    pub(crate) namespace: Option<String>,
    /// The `reftable.*` settings below the configuration
    /// ([`OpenOptions::reftable_auto_compaction`]).
    pub(crate) reftable: rgit_refs::reftable::stack::ReftableOptions,
    /// For a reftable repository, a store opened with [`Self::reftable`]
    /// and the configuration: it keeps the stacks of the repository open
    /// with these settings while the handle lives.
    _reftable_store: Option<FilesStore>,
    /// Where the parts of the repository are ([`OpenOptions::index_file`],
    /// ...), for [`Repository::with_index_file`].
    pub(crate) layout: crate::layout::Layout,
}

impl std::fmt::Debug for Repository {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Repository")
            .field("git_dir", &self.setup.git_dir)
            .field("work_dir", &self.setup.work_tree)
            .finish_non_exhaustive()
    }
}

impl Repository {
    /// Options that open another repository (a submodule) through this
    /// handle's environment.
    pub(crate) fn nested_open_options(&self) -> OpenOptions {
        OpenOptions {
            env: Arc::clone(&self.env),
            overrides: Vec::new(),
            ceiling_dirs: Vec::new(),
            layout: Default::default(),
            modes: rgit_config::ModeOverrides {
                correctness: Some(self.repo.modes.correctness),
                profile: Some(self.repo.modes.performance.profile),
            },
        }
    }

    /// [`OpenOptions::open`] with [`OpenOptions::new`].
    ///
    /// ```
    /// let dir = tempfile::tempdir().unwrap();
    /// let err = rgit::OpenOptions::isolated().open(dir.path()).unwrap_err();
    /// assert!(matches!(err, rgit::Error::NotARepository { .. }));
    /// assert!(err.to_string().starts_with("not a git repository"));
    /// assert_eq!(err.exit_code(), 128);
    /// ```
    ///
    /// # Errors
    /// See [`OpenOptions::open`].
    pub fn open(path: impl AsRef<Path>) -> Result<Repository> {
        OpenOptions::new().open(path)
    }

    /// [`OpenOptions::discover`] with [`OpenOptions::new`].
    ///
    /// # Errors
    /// See [`OpenOptions::open`].
    pub fn discover(path: impl AsRef<Path>) -> Result<Repository> {
        OpenOptions::new().discover(path)
    }

    fn from_setup(
        mut setup: Setup,
        env: Arc<Env>,
        command_line: &CommandLine,
        layout: &crate::layout::Layout,
        modes: rgit_config::ModeOverrides,
    ) -> Result<Self> {
        // The library never changes the current directory, so every path
        // it keeps is absolute.
        setup.git_dir = setup.absolute_git_dir();
        setup.common_dir = setup.absolute_common_dir();
        if let Some(top) = &setup.work_tree {
            setup.cwd = top.clone();
        } else {
            setup.cwd = setup.git_dir.clone();
        }
        setup.original_cwd = setup.cwd.clone();
        setup.prefix = None;

        let mut diagnostics: Vec<Diagnostic> = std::mem::take(&mut setup.warnings)
            .into_iter()
            .map(Diagnostic::warning)
            .collect();

        let config = load_config(&setup, &*env, command_line)?;

        // The handle shared with the command line. The objects directory,
        // the index and the graft file are the repository's own: the
        // library does not take `GIT_OBJECT_DIRECTORY`,
        // `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_INDEX_FILE` or
        // `GIT_GRAFT_FILE` from the environment.
        // Unless the caller chose others (`OpenOptions::index_file`, ...).
        let base = setup.cwd.clone();
        let mut options = rgit_porcelain::OpenOptions::new(&*env)
            .config_overrides(command_line.clone())
            .repository_variables(false)
            .modes(modes);
        if let Some(f) = layout.index_file(&base) {
            options = options.index_file(f);
        }
        if let Some(dirs) = layout.object_dirs(&base)? {
            options = options.object_dirs(dirs);
        }
        let mut repo = rgit_porcelain::Repo::open_with_config(setup, config, &options)
            .map_err(porcelain_error)?;
        let work_tree = repo.setup.work_tree.clone();
        layout.export(&base, work_tree.as_deref(), &mut repo.child_env);
        diagnostics.extend(repo.take_diagnostics().into_iter().map(diagnostic));
        diagnostics.extend(
            repo.take_mode_warnings()
                .into_iter()
                .map(|w| diagnostic(rgit_porcelain::Diagnostic::warning(w))),
        );
        let diagnostics = Arc::new(Mutex::new(diagnostics));
        let sink = Arc::clone(&diagnostics);
        // Copies of an object that are skipped because they are damaged:
        // git prints them, the library hands them to the caller.
        if let Some(odb) = repo.odb_mut() {
            odb.set_error_sink(move |e| {
                if let Ok(mut list) = sink.lock() {
                    list.extend(e.skipped_copy_lines().into_iter().map(|text| Diagnostic {
                        level: Level::Error,
                        text,
                    }));
                }
            });
        }
        let reftable = layout.reftable();
        // The stacks of a reftable repository start with the settings of
        // this handle and its configuration, not with defaults a host set
        // for the process (`set_initial_options`): opening a store with
        // options hands them to the stacks, and keeping it keeps them
        // open. A `reftable.*` value outside the format's limits is
        // reported by the first write, as before.
        let reftable_store = (repo.setup.format.ref_storage == rgit_repo::RefStorage::Reftable)
            .then(|| {
                rgit_porcelain::ref_update::ref_store(&repo.setup, &repo.config, reftable).ok()
            })
            .flatten();
        Ok(Repository {
            setup: repo.setup.clone(),
            config: repo.config.clone(),
            odb: Arc::clone(&repo.odb),
            refs: repo.refs.store().clone(),
            repo,
            env,
            diagnostics,
            command_line: command_line.clone(),
            namespace: layout.namespace().map(str::to_owned),
            reftable,
            _reftable_store: reftable_store,
            layout: layout.clone(),
        })
    }

    /// The same repository with the index file `path` (a temporary index,
    /// as `GIT_INDEX_FILE` gives one to a child of the `git` command).
    pub(crate) fn with_index_file(&self, path: &Path) -> Result<Repository> {
        let layout = self.layout.clone().with_index_file(path);
        Repository::from_setup(
            self.setup.clone(),
            Arc::clone(&self.env),
            &self.command_line,
            &layout,
            rgit_config::ModeOverrides {
                correctness: Some(self.repo.modes.correctness),
                profile: Some(self.repo.modes.performance.profile),
            },
        )
    }

    /// `core.sharedRepository` of this repository, read once on first use.
    pub(crate) fn shared(&self) -> rgit_fs::SharedRepository {
        self.repo.shared()
    }

    /// The git directory (`.git`, or the repository itself when it is
    /// bare; the private directory of a linked work tree). Absolute.
    #[must_use]
    pub fn git_dir(&self) -> &Path {
        &self.setup.git_dir
    }

    /// The directory that holds what all work trees of the repository
    /// share (objects, references, `config`). The same as
    /// [`Repository::git_dir`] outside linked work trees. Absolute.
    #[must_use]
    pub fn common_dir(&self) -> &Path {
        &self.setup.common_dir
    }

    /// The top of the work tree; `None` for a bare repository. Absolute.
    #[must_use]
    pub fn work_dir(&self) -> Option<&Path> {
        self.setup.work_tree.as_deref()
    }

    /// Whether the repository has no work tree.
    #[must_use]
    pub fn is_bare(&self) -> bool {
        self.setup.is_bare()
    }

    /// rgit's modes of this handle (`rgit.correctness`, `rgit.performance`
    /// and its knobs), resolved when it was opened: the open options win
    /// over `RGIT_CORRECTNESS`/`RGIT_PERFORMANCE` of the handle's
    /// environment, which win over the configuration.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// let dir = tempfile::tempdir().unwrap();
    /// rgit::Repository::init(
    ///     dir.path(),
    ///     rgit::InitOptions::new().open_options(rgit::OpenOptions::isolated()),
    /// )?;
    /// let repo = rgit::OpenOptions::isolated()
    ///     .config_override("rgit.performance", Some("fast"))
    ///     .correctness(rgit::Correctness::Strict)
    ///     .open(dir.path())?;
    /// assert!(repo.modes().correctness.is_strict());
    /// assert_eq!(repo.modes().performance.profile, rgit::Profile::Fast);
    /// let repo = rgit::OpenOptions::isolated()
    ///     .env_var("RGIT_PERFORMANCE", "max")
    ///     .open(dir.path())?;
    /// assert!(!repo.modes().performance.fsync);
    /// assert_eq!(repo.modes().correctness, rgit::Correctness::Git);
    /// // An invalid value is a warning; the default stays.
    /// let repo = rgit::OpenOptions::isolated()
    ///     .env_var("RGIT_CORRECTNESS", "sloppy")
    ///     .open(dir.path())?;
    /// assert!(repo.take_diagnostics().iter().any(|d| d.text.contains("'sloppy'")));
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn modes(&self) -> crate::Modes {
        self.repo.modes
    }

    /// The hash algorithm of the repository's object names.
    #[must_use]
    pub fn object_format(&self) -> HashKind {
        self.setup.format.object_format
    }

    /// Take the warnings and non-fatal errors collected so far: what the
    /// `git` command would have printed to standard error while opening
    /// the repository and reading objects.
    pub fn take_diagnostics(&self) -> Vec<Diagnostic> {
        let mut list = self
            .diagnostics
            .lock()
            .map(|mut list| std::mem::take(&mut *list))
            .unwrap_or_default();
        // What reading the history found (a damaged commit-graph, bad
        // lines of the graft file).
        if let Some(history) = self.repo.loaded_history() {
            list.extend(crate::revision::history_diagnostics(history));
        }
        list
    }

    pub(crate) fn push_diagnostics(&self, more: impl IntoIterator<Item = Diagnostic>) {
        if let Ok(mut list) = self.diagnostics.lock() {
            list.extend(more);
        }
    }

    /// The work tree, for operations that need one.
    pub(crate) fn require_work_dir(&self) -> Result<&Path> {
        self.work_dir().ok_or(Error::BareRepository)
    }

    /// The index as it is on disk now (an empty index if there is no
    /// file), with the directories of a sparse index expanded and, in a
    /// sparse checkout, the skip-worktree bit of files present in the
    /// work tree cleared (as git reads it).
    pub(crate) fn read_index(&self) -> Result<Index> {
        self.read_index_with(&mut rgit_porcelain::sparse::SparseIndex::default())
    }

    /// The sparse-index state of an operation that writes the index
    /// ([`rgit_porcelain::sparse::SparseIndex`]).
    pub(crate) fn sparse_index(&self) -> rgit_porcelain::sparse::SparseIndex {
        let settings = rgit_porcelain::sparse::SparseSettings::of(&self.repo, &*self.env);
        rgit_porcelain::sparse::SparseIndex::new(settings, Arc::clone(&self.odb))
    }

    /// The sparse checkout patterns (`core.sparseCheckout` and
    /// `$GIT_DIR/info/sparse-checkout`, cone or not); their warnings go to
    /// the diagnostics.
    pub(crate) fn sparse_patterns(&self) -> Option<rgit_worktree::sparse::Sparse> {
        let mut warnings = Vec::new();
        let patterns = rgit_porcelain::sparse::load(
            &self.config,
            &self.setup.git_dir,
            self.work_dir().is_some(),
            &mut |w| warnings.push(Diagnostic::warning(w)),
        );
        self.push_diagnostics(warnings);
        patterns
    }

    /// The paths an update of the work tree left despite the sparse
    /// patterns, as warnings in the diagnostics.
    pub(crate) fn push_sparse_warnings(&self, w: &rgit_unpack::SparseWarnings) {
        if !w.is_empty() {
            self.push_diagnostics(w.plumbing_messages().into_iter().map(Diagnostic::warning));
        }
    }

    /// [`Repository::read_index`], telling `sparse` about the index read.
    pub(crate) fn read_index_with(
        &self,
        sparse: &mut rgit_porcelain::sparse::SparseIndex,
    ) -> Result<Index> {
        let path = self.repo.index_path();
        let reader = rgit_porcelain::sparse::tree_reader(&self.odb);
        let mut index = rgit_porcelain::sparse::IndexIo::new()
            .tree_reader(&reader)
            .read(
                &path,
                self.object_format(),
                &ReadOptions::default(),
                Some(&self.setup.git_dir),
            )
            .map_err(Error::corrupt)?;
        sparse.after_read(&mut index);
        if let Some(top) = self.work_dir() {
            if index.entries().iter().any(|e| e.flags.skip_worktree) {
                rgit_porcelain::sparse::clear_present(&self.config, top, &mut index);
            }
        }
        Ok(index)
    }

    /// The content of object `id`, which must be of type `kind`.
    pub(crate) fn read_kind(&self, id: &ObjectId, kind: ObjectKind) -> Result<Vec<u8>> {
        match self.odb.read(id) {
            Ok(Some(raw)) if raw.kind == kind => Ok(raw.data),
            Ok(Some(_)) => Err(Error::corrupt_message(messages::not_a(id, kind.as_str()))),
            Ok(None) => Err(Error::ObjectNotFound { id: *id }),
            Err(e) => Err(Error::corrupt(e)),
        }
    }
}
