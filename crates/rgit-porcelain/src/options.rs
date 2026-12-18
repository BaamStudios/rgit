// SPDX-License-Identifier: MIT
//! The explicit inputs of [`crate::Repo::open`].

use std::ffi::{OsStr, OsString};
use std::sync::Arc;

use rgit_config::{CommandLine, Environment};

/// What hooks and other programs a repository starts inherit from the
/// caller: environment variables to set for them (the command line
/// exports its global options this way, githooks(5)) and whether advice
/// is switched off (`--no-advice`).
///
/// The default is empty: children get no extra variables.
#[derive(Debug, Clone, Default)]
pub struct HookContext {
    env: Vec<(OsString, OsString)>,
    no_advice: bool,
}

impl HookContext {
    /// Children get the variables `env` (in this order) and, with
    /// `no_advice`, no advice.
    pub fn new(env: Vec<(OsString, OsString)>, no_advice: bool) -> HookContext {
        HookContext { env, no_advice }
    }

    /// The variables children get, in order.
    pub fn env(&self) -> &[(OsString, OsString)] {
        &self.env
    }

    /// Whether `name` is among [`HookContext::env`].
    pub fn sets(&self, name: impl AsRef<OsStr>) -> bool {
        let name = name.as_ref();
        self.env.iter().any(|(k, _)| k == name)
    }

    /// Advice is switched off (`--no-advice`).
    pub fn no_advice(&self) -> bool {
        self.no_advice
    }
}

/// How [`crate::Repo::open`] opens a repository: every input that git
/// takes from the process (environment, `-c`, `--no-replace-objects`) is
/// given here.
///
/// ```
/// use rgit_config::{CommandLine, MapEnv};
/// use rgit_porcelain::OpenOptions;
///
/// let env = MapEnv::default();
/// let opts = OpenOptions::new(&env)
///     .config_overrides(CommandLine::default())
///     .replace_refs(false);
/// # let _ = opts;
/// ```
#[derive(Clone)]
pub struct OpenOptions<'a> {
    pub(crate) env: &'a dyn Environment,
    pub(crate) overrides: CommandLine,
    pub(crate) replace_refs: bool,
    pub(crate) repository_variables: bool,
    pub(crate) hook_context: HookContext,
    pub(crate) index_file: Option<std::path::PathBuf>,
    pub(crate) object_dirs: Option<rgit_odb::ObjectDirs>,
    pub(crate) modes: rgit_config::ModeOverrides,
    pub(crate) shared: Option<Arc<SharedObjects>>,
    pub(crate) reuse_packs: Option<&'a ReusePacks>,
}

impl std::fmt::Debug for OpenOptions<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OpenOptions")
            .field("overrides", &self.overrides)
            .field("replace_refs", &self.replace_refs)
            .field("repository_variables", &self.repository_variables)
            .field("hook_context", &self.hook_context)
            .finish_non_exhaustive()
    }
}

impl<'a> OpenOptions<'a> {
    /// Options that read environment variables from `env` only: the
    /// configuration files (`HOME`, `XDG_CONFIG_HOME`, `GIT_CONFIG_*`),
    /// `GIT_OBJECT_DIRECTORY`, `GIT_INDEX_FILE`, `GIT_NO_REPLACE_OBJECTS`
    /// and `GIT_REPLACE_REF_BASE`. Pass [`rgit_config::SystemEnv`] for the
    /// process environment, [`rgit_config::MapEnv`] for a fixed one.
    pub fn new(env: &'a dyn Environment) -> OpenOptions<'a> {
        OpenOptions {
            env,
            overrides: CommandLine::default(),
            replace_refs: true,
            repository_variables: true,
            hook_context: HookContext::default(),
            index_file: None,
            object_dirs: None,
            modes: rgit_config::ModeOverrides::default(),
            shared: None,
            reuse_packs: None,
        }
    }

    /// Take the pack set of a `pack` directory from `reuse` where it has
    /// one (a program that opens a repository more than once then maps
    /// each pack once).
    #[must_use]
    pub fn reuse_packs(mut self, reuse: &'a ReusePacks) -> Self {
        self.reuse_packs = Some(reuse);
        self
    }

    /// Open the object database through `shared`: when an earlier open
    /// with it left the database of the same object directory, that one
    /// is used again (its packs and listings stay), else the new one is
    /// left in `shared` for the next open. For a command that opens the
    /// repository over and over (a sequence of picks).
    #[must_use]
    pub fn shared_objects(mut self, shared: Arc<SharedObjects>) -> Self {
        self.shared = Some(shared);
        self
    }

    /// Configuration that overrides the files, with the precedence of
    /// `git -c`.
    #[must_use]
    pub fn config_overrides(mut self, overrides: CommandLine) -> Self {
        self.overrides = overrides;
        self
    }

    /// Whether objects are read through replace refs (default true;
    /// `false` is `git --no-replace-objects`). `GIT_NO_REPLACE_OBJECTS`
    /// in the environment and `core.useReplaceRefs=false` switch them off
    /// as well.
    #[must_use]
    pub fn replace_refs(mut self, on: bool) -> Self {
        self.replace_refs = on;
        self
    }

    /// Whether the variables that point the `git` command at other files
    /// of a repository are read from the environment (default true):
    /// `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`,
    /// `GIT_INDEX_FILE` and `GIT_GRAFT_FILE`. A library opening the
    /// repository a caller names switches them off.
    #[must_use]
    pub fn repository_variables(mut self, on: bool) -> Self {
        self.repository_variables = on;
        self
    }

    /// Use `path` as the index file, as `GIT_INDEX_FILE` does; wins over
    /// the environment.
    ///
    /// ```
    /// use rgit_config::MapEnv;
    /// use rgit_porcelain::OpenOptions;
    ///
    /// let env = MapEnv::default();
    /// let opts = OpenOptions::new(&env).index_file("/tmp/other-index".into());
    /// # let _ = opts;
    /// ```
    #[must_use]
    pub fn index_file(mut self, path: std::path::PathBuf) -> Self {
        self.index_file = Some(path);
        self
    }

    /// Use these object directories (`GIT_OBJECT_DIRECTORY` and
    /// `GIT_ALTERNATE_OBJECT_DIRECTORIES`); wins over the environment.
    ///
    /// ```
    /// use rgit_config::MapEnv;
    /// use rgit_odb::ObjectDirs;
    /// use rgit_porcelain::OpenOptions;
    ///
    /// let env = MapEnv::default();
    /// let dirs = ObjectDirs {
    ///     object_directory: Some("/srv/objects".into()),
    ///     alternates: None,
    ///     ..ObjectDirs::default()
    /// };
    /// let opts = OpenOptions::new(&env).object_dirs(dirs);
    /// # let _ = opts;
    /// ```
    #[must_use]
    pub fn object_dirs(mut self, dirs: rgit_odb::ObjectDirs) -> Self {
        self.object_dirs = Some(dirs);
        self
    }

    /// rgit's own modes (`rgit.correctness`, `rgit.performance`) chosen
    /// by the caller; they win over `RGIT_CORRECTNESS`/`RGIT_PERFORMANCE`
    /// and the configuration (docs/modes/).
    #[must_use]
    pub fn modes(mut self, modes: rgit_config::ModeOverrides) -> Self {
        self.modes = modes;
        self
    }

    /// What hooks run for this repository inherit.
    #[must_use]
    pub fn hook_context(mut self, hc: HookContext) -> Self {
        self.hook_context = hc;
        self
    }

    /// The environment the repository is opened with.
    pub fn env(&self) -> &'a dyn Environment {
        self.env
    }
}

/// Finds the pack set already open for a `pack` directory
/// ([`OpenOptions::reuse_packs`]).
pub type ReusePacks = dyn Fn(&std::path::Path) -> Option<Arc<rgit_pack::PackSet>>;

/// The object database of the last open that was given this slot, for
/// [`OpenOptions::shared_objects`].
#[derive(Default)]
pub struct SharedObjects {
    slot: std::sync::Mutex<Option<SharedEntry>>,
}

struct SharedEntry {
    objects: std::path::PathBuf,
    hash: rgit_hash::HashKind,
    odb: Arc<rgit_odb::ObjectDatabase>,
    dirs: Vec<crate::store::ObjectDir>,
}

impl SharedObjects {
    /// An empty slot.
    pub fn new() -> SharedObjects {
        SharedObjects::default()
    }

    pub(crate) fn get(
        &self,
        objects: &std::path::Path,
        hash: rgit_hash::HashKind,
    ) -> Option<(Arc<rgit_odb::ObjectDatabase>, Vec<crate::store::ObjectDir>)> {
        let slot = self.slot.lock().unwrap_or_else(|p| p.into_inner());
        let e = slot.as_ref()?;
        (e.objects == objects && e.hash == hash).then(|| (e.odb.clone(), e.dirs.clone()))
    }

    pub(crate) fn put(
        &self,
        objects: &std::path::Path,
        hash: rgit_hash::HashKind,
        odb: Arc<rgit_odb::ObjectDatabase>,
        dirs: Vec<crate::store::ObjectDir>,
    ) {
        *self.slot.lock().unwrap_or_else(|p| p.into_inner()) = Some(SharedEntry {
            objects: objects.to_path_buf(),
            hash,
            odb,
            dirs,
        });
    }
}

impl std::fmt::Debug for SharedObjects {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedObjects").finish_non_exhaustive()
    }
}
