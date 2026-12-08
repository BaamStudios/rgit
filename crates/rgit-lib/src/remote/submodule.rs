// SPDX-License-Identifier: MIT
//! Submodules (`git submodule status`, `init`, `update`): the facade's
//! side of `rgit_porcelain::submodule`, which `rgit submodule` uses too.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_porcelain::submodule::{self as core, Gitmodules, Module, State};
use rgit_refs::RefUpdate as Update;

use super::{CloneOptions, Messages, Meters, Progress, SharedCredentials, Transfer};
use crate::{ConfigScope, Diagnostic, Error, OpenOptions, Repository, Result, SwitchOptions};

/// What `git submodule status` says about a submodule.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SubmoduleState {
    /// The gitlink has conflicts (`U`).
    Unmerged,
    /// Not initialised (not active) or not cloned yet (`-`).
    Uninitialized,
    /// The recorded commit is checked out (` `).
    Current,
    /// Another commit is checked out (`+`).
    Modified,
}

/// A submodule of the index.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Submodule {
    /// Its name in `.gitmodules` (`None` without an entry there).
    pub name: Option<String>,
    /// Its path relative to the top of the work tree.
    pub path: BString,
    /// `submodule.<name>.url` of the configuration (set by
    /// [`Repository::submodule_init`]), else that of `.gitmodules`.
    pub url: Option<String>,
    /// The commit the superproject records (`None` when unmerged).
    pub recorded: Option<ObjectId>,
    /// The commit checked out in the submodule, if it is populated and
    /// active.
    pub checked_out: Option<ObjectId>,
    /// What `git submodule status` shows.
    pub state: SubmoduleState,
    /// Whether the submodule is active (`submodule.<name>.active`,
    /// `submodule.active`, or a configured URL).
    pub active: bool,
}

/// What [`Repository::submodule_update`] does.
///
/// ```
/// let options = rgit::SubmoduleUpdateOptions::new().init(true).depth(1);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct SubmoduleUpdateOptions {
    init: bool,
    paths: Vec<String>,
    depth: Option<u32>,
    open: Option<OpenOptions>,
    recursive: bool,
    remote: bool,
    mode: Option<SubmoduleUpdateMode>,
    command: Option<Runner>,
    pub(super) transfer: Transfer,
}

/// How [`Repository::submodule_update`] brings a submodule to its
/// commit (`submodule.<name>.update`, `--checkout`, `--merge`,
/// `--rebase`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SubmoduleUpdateMode {
    /// Detach `HEAD` at the commit (the default).
    Checkout,
    /// Merge the commit into the submodule's current branch.
    Merge,
    /// Rebase the submodule's current branch onto the commit.
    Rebase,
    /// Leave the submodule alone.
    None,
}

/// Runs the update command of a submodule configured as
/// `submodule.<name>.update=!<command>` ([`SubmoduleUpdateOptions::command`]):
/// it gets the submodule's work tree, the command (without the `!`) and
/// the commit to update to. An error stops the update.
pub type UpdateCommand =
    Arc<dyn Fn(&Path, &str, ObjectId) -> std::result::Result<(), String> + Send + Sync>;

transfer_setters!(SubmoduleUpdateOptions);

/// An [`UpdateCommand`] in the options.
#[derive(Clone)]
struct Runner(UpdateCommand);

impl std::fmt::Debug for Runner {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("UpdateCommand")
    }
}

impl SubmoduleUpdateOptions {
    /// Update every initialised submodule.
    #[must_use]
    pub fn new() -> SubmoduleUpdateOptions {
        SubmoduleUpdateOptions::default()
    }

    /// Initialise them first ([`Repository::submodule_init`]; `--init`).
    #[must_use]
    pub fn init(mut self, init: bool) -> SubmoduleUpdateOptions {
        self.init = init;
        self
    }

    /// Only the submodule at `path` (relative to the top of the work
    /// tree); may be given several times.
    #[must_use]
    pub fn path(mut self, path: impl Into<String>) -> SubmoduleUpdateOptions {
        self.paths.push(path.into());
        self
    }

    /// Clone missing submodules shallow (`--depth`).
    #[must_use]
    pub fn depth(mut self, depth: u32) -> SubmoduleUpdateOptions {
        self.depth = Some(depth.max(1));
        self
    }

    /// How the submodules' repositories are opened (environment,
    /// configuration overrides); default [`OpenOptions::new`].
    #[must_use]
    pub fn open_options(mut self, options: OpenOptions) -> SubmoduleUpdateOptions {
        self.open = Some(options);
        self
    }

    /// Update the submodules of the submodules too (`--recursive`), with
    /// the same options (initialising them when [`init`](Self::init)).
    #[must_use]
    pub fn recursive(mut self, recursive: bool) -> SubmoduleUpdateOptions {
        self.recursive = recursive;
        self
    }

    /// Update to the submodule's remote-tracking branch instead of the
    /// recorded commit (`--remote`): fetch its default remote, then take
    /// `refs/remotes/<remote>/<branch>` (`submodule.<name>.branch`, `.`
    /// for the superproject's current branch; else the remote's `HEAD`).
    ///
    /// ```
    /// let options = rgit::SubmoduleUpdateOptions::new().remote(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn remote(mut self, remote: bool) -> SubmoduleUpdateOptions {
        self.remote = remote;
        self
    }

    /// Update this way instead of `submodule.<name>.update` (`--checkout`,
    /// `--merge`, `--rebase`). A submodule cloned by the update is always
    /// checked out.
    ///
    /// ```
    /// let options = rgit::SubmoduleUpdateOptions::new().mode(rgit::SubmoduleUpdateMode::Rebase);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn mode(mut self, mode: SubmoduleUpdateMode) -> SubmoduleUpdateOptions {
        self.mode = Some(mode);
        self
    }

    /// The runner of `submodule.<name>.update=!<command>`: without it a
    /// submodule configured so is [`Error::Unsupported`]; the library
    /// starts no shell of its own.
    ///
    /// ```
    /// let options = rgit::SubmoduleUpdateOptions::new().command(std::sync::Arc::new(
    ///     |dir: &std::path::Path, command: &str, commit: rgit::ObjectId| {
    ///         println!("{command} {commit} in {}", dir.display());
    ///         Ok(())
    ///     },
    /// ));
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn command(mut self, command: UpdateCommand) -> SubmoduleUpdateOptions {
        self.command = Some(Runner(command));
        self
    }
}

fn state_of(s: State) -> SubmoduleState {
    match s {
        State::Unmerged => SubmoduleState::Unmerged,
        State::Uninitialized => SubmoduleState::Uninitialized,
        State::Current => SubmoduleState::Current,
        State::Modified => SubmoduleState::Modified,
    }
}

impl Repository {
    /// `.gitmodules` from the work tree, else the index, else `HEAD`.
    pub(crate) fn gitmodules(&self, top: &Path) -> Gitmodules {
        let file = top.join(".gitmodules");
        let data = match std::fs::symlink_metadata(&file) {
            Ok(m) if m.is_file() => std::fs::read(&file).ok(),
            _ => [":.gitmodules", "HEAD:.gitmodules"]
                .iter()
                .find_map(|spec| {
                    let id = self.rev_parse(spec).ok()?;
                    let raw = self.odb.read(&id).ok()??;
                    (raw.kind == rgit_object::ObjectKind::Blob).then_some(raw.data)
                }),
        };
        Gitmodules::parse(data.as_deref(), file)
    }

    /// The gitlinks of the index (only those below `paths` when given),
    /// `.gitmodules` and the configuration as the files have it now.
    pub(super) fn modules(&self, paths: &[String]) -> Result<(PathBuf, Vec<Module>, Gitmodules)> {
        let top = self.require_work_dir()?.to_path_buf();
        let index = self.read_index()?;
        let wanted = |p: &[u8]| {
            paths.is_empty()
                || paths.iter().any(|w| {
                    let w = w.trim_end_matches('/').as_bytes();
                    p == w || (p.starts_with(w) && p.get(w.len()) == Some(&b'/'))
                })
        };
        let list = core::gitlinks(
            index.entries().iter().filter(|e| wanted(e.path())),
            self.object_format(),
        );
        let gm = self.gitmodules(&top);
        Ok((top, list, gm))
    }

    /// The submodules of the index in index order, with their state
    /// (`git submodule status`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/srv/checkout")?;
    /// for s in repo.submodules()? {
    ///     println!("{:?} {} {:?}", s.state, s.path, s.recorded);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::BareRepository`] without a work tree; the index or the
    /// configuration cannot be read.
    pub fn submodules(&self) -> Result<Vec<Submodule>> {
        let (top, list, gm) = self.modules(&[])?;
        let config = self.fresh_config()?;
        let hash = self.object_format();
        Ok(list
            .iter()
            .map(|m| {
                let name = gm.name_for_path(&m.path);
                let n = name.as_deref().unwrap_or(&m.path);
                let (state, head) = core::state(&config, n, m, &top.join(&m.path), hash);
                Submodule {
                    url: core::get_string(&config, &format!("submodule.{n}.url"))
                        .or_else(|| gm.get(n, "url")),
                    active: name.is_some()
                        && rgit_submodule::is_active(&config, n.as_bytes(), m.path.as_bytes()),
                    name,
                    path: m.path.as_str().into(),
                    recorded: (!m.unmerged).then_some(m.oid),
                    checked_out: head,
                    state: state_of(state),
                }
            })
            .collect())
    }

    /// Initialise the submodules below `paths` (all when empty; then only
    /// those `submodule.active` names, if it is set) (`git submodule
    /// init`): mark them active and copy their URL (relative ones
    /// resolved against the default remote's URL) and update mode from
    /// `.gitmodules` into the configuration, where not set yet.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/srv/checkout")?;
    /// repo.submodule_init(&[])?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a submodule without a `.gitmodules`
    /// entry or URL, or with a command as update mode there;
    /// [`Error::Config`] when the configuration cannot be written.
    pub fn submodule_init(&self, paths: &[&str]) -> Result<()> {
        let paths: Vec<String> = paths.iter().map(|p| (*p).to_owned()).collect();
        let (top, list, gm) = self.modules(&paths)?;
        let config = self.fresh_config()?;
        let specs: Vec<String> = config
            .get_all(b"submodule.active")
            .filter_map(|e| {
                e.value
                    .as_ref()
                    .map(|v| String::from_utf8_lossy(v).into_owned())
            })
            .collect();
        let restrict = paths.is_empty() && !specs.is_empty();
        let invalid = |path: &str, message: String| Error::InvalidArgument {
            argument: path.to_owned(),
            message,
        };
        let editor = self.config_mut(ConfigScope::Local)?;
        for m in &list {
            let name = gm.name_for_path(&m.path);
            if restrict && (name.is_none() || !matches_active(&specs, &m.path)) {
                continue;
            }
            let name = name.ok_or_else(|| {
                invalid(
                    &m.path,
                    rgit_porcelain::messages::submodule::no_url_found(&m.path),
                )
            })?;
            let config = self.fresh_config()?;
            let plan = core::init_plan(&config, &gm, &name, &m.path)
                .map_err(|e| invalid(&m.path, e.to_string()))?;
            if plan.activate {
                editor.set(format!("submodule.{name}.active"), "true")?;
            }
            if plan.missing_url {
                return Err(invalid(
                    &m.path,
                    rgit_porcelain::messages::submodule::no_url_found(&m.path),
                ));
            }
            if let Some(url) = &plan.url {
                let url = self.resolve_submodule_url(&config, &top, url)?;
                editor.set(format!("submodule.{name}.url"), &url)?;
            }
            if let Some(mode) = &plan.update {
                editor.set(format!("submodule.{name}.update"), mode)?;
            }
        }
        Ok(())
    }

    /// A `.gitmodules` URL as `submodule init` records it.
    fn resolve_submodule_url(
        &self,
        config: &rgit_config::ConfigSet,
        top: &Path,
        url: &str,
    ) -> Result<String> {
        if !rgit_submodule::is_relative_url(url.as_bytes()) {
            return Ok(url.to_owned());
        }
        let head = match rgit_refs::RefStore::read_raw(&self.refs, "HEAD") {
            Ok(Some(rgit_refs::Target::Symbolic(t))) => Some(t),
            _ => None,
        };
        let base = match core::url_base(config, head.as_deref(), top) {
            Ok(u) => u,
            Err((base, remote)) => {
                self.push_diagnostics([Diagnostic::warning(
                    rgit_porcelain::messages::submodule::no_remote_url(&remote),
                )]);
                base
            }
        };
        core::resolve_relative_url(url, &base, None).map_err(|e| Error::InvalidArgument {
            argument: url.to_owned(),
            message: e.to_string(),
        })
    }

    /// Bring the initialised submodules to the commits the superproject
    /// records (`git submodule update`, checkout mode): clone the missing
    /// ones (their repository below `modules/<name>` of the git
    /// directory, like git), fetch a commit that is missing, and detach
    /// `HEAD` at the recorded commit. Returns the submodules afterwards
    /// ([`Repository::submodules`]).
    ///
    /// The URLs come from `.gitmodules`, not from the user: like
    /// `git submodule`, the update runs with `GIT_PROTOCOL_FROM_USER=0`,
    /// so a protocol with the policy `user` (`protocol.<name>.allow`; the
    /// default of `file` and of remote helpers) is refused. Allow it with
    /// `protocol.file.allow=always` when local submodules are trusted.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/srv/checkout")?;
    /// repo.submodule_update(rgit::SubmoduleUpdateOptions::new().init(true))?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// The errors of [`Repository::submodule_init`],
    /// [`Repository::clone`], [`Repository::fetch`] and
    /// [`Repository::switch`] (local changes in the way);
    /// [`Error::Unsupported`] for the update modes `merge`, `rebase` and
    /// `!command`; [`Error::Transfer`] when the recorded commit cannot be
    /// fetched.
    pub fn submodule_update(&self, options: SubmoduleUpdateOptions) -> Result<Vec<Submodule>> {
        if options.init {
            let paths: Vec<&str> = options.paths.iter().map(String::as_str).collect();
            self.submodule_init(&paths)?;
        }
        let (top, list, gm) = self.modules(&options.paths)?;
        let config = self.fresh_config()?;
        // Like `git submodule`, which runs all its work with
        // `GIT_PROTOCOL_FROM_USER=0`: the URLs come from `.gitmodules`,
        // so a protocol with the policy `user` (`file`, remote helpers)
        // is refused unless `protocol.<name>.allow` is `always`.
        let open = options
            .open
            .clone()
            .unwrap_or_default()
            .env_var("GIT_PROTOCOL_FROM_USER", "0");
        for m in list.iter().filter(|m| !m.unmerged) {
            let Some(name) = gm
                .name_for_path(&m.path)
                .filter(|n| rgit_submodule::is_active(&config, n.as_bytes(), m.path.as_bytes()))
            else {
                continue;
            };
            let configured = core::get_string(&config, &format!("submodule.{name}.update"));
            let mode = match (options.mode, configured.as_deref()) {
                (Some(m), _) => Mode::Builtin(m),
                (None, None | Some("checkout")) => Mode::Builtin(SubmoduleUpdateMode::Checkout),
                (None, Some("none")) => Mode::Builtin(SubmoduleUpdateMode::None),
                (None, Some("merge")) => Mode::Builtin(SubmoduleUpdateMode::Merge),
                (None, Some("rebase")) => Mode::Builtin(SubmoduleUpdateMode::Rebase),
                (None, Some(c)) if c.starts_with('!') && options.command.is_some() => {
                    Mode::Command(c[1..].to_owned())
                }
                (None, Some(other)) => {
                    return Err(Error::Unsupported {
                        feature: "submodule update mode",
                        detail: rgit_porcelain::messages::submodule::invalid_update_mode(
                            other, &m.path,
                        ),
                    });
                }
            };
            if mode == Mode::Builtin(SubmoduleUpdateMode::None) {
                continue;
            }
            let dir = top.join(&m.path);
            let mut just_cloned = false;
            if !rgit_submodule::gitdir::is_populated(&dir) {
                let url = core::get_string(&config, &format!("submodule.{name}.url")).ok_or_else(
                    || Error::InvalidArgument {
                        argument: m.path.clone(),
                        message: rgit_porcelain::messages::submodule::cannot_clone_without_url(
                            &name,
                        ),
                    },
                )?;
                self.clone_submodule(&name, &url, &dir, &open, &options)?;
                just_cloned = true;
            }
            let sub = open.open(&dir)?;
            let mut target = m.oid;
            if options.remote {
                target = self.remote_target(&sub, &config, &gm, &name, &m.path, &options)?;
            }
            let head = sub.head()?.id();
            if head == Some(target) && !just_cloned {
                if options.recursive {
                    sub.submodule_update(options.nested())?;
                }
                continue;
            }
            if !sub.odb.contains(&target) {
                sub.fetch(
                    "origin",
                    super::FetchOptions {
                        transfer: options.transfer.clone(),
                        ..super::FetchOptions::default()
                    },
                )?;
                if !sub.fresh_odb_contains(&open, &dir, &target)? {
                    return Err(Error::Transfer {
                        message: rgit_porcelain::messages::submodule::fetched_but_missing(
                            &m.path,
                            &target.to_hex(),
                        ),
                    });
                }
            }
            let sub = open.open(&dir)?;
            let hex = target.to_hex();
            let failed = |message: String| Error::Refused {
                message,
                diagnostics: Vec::new(),
            };
            if just_cloned {
                sub.initial_checkout(target, &options.transfer)?;
                let store = sub.ref_store()?;
                let message = format!("checkout: moving to {target}");
                sub.run_updates(
                    &store,
                    vec![
                        Update::update("HEAD", target, None)
                            .no_deref(true)
                            .message(&message),
                    ],
                    &["HEAD"],
                )?;
            } else {
                match &mode {
                    Mode::Builtin(SubmoduleUpdateMode::Merge) => {
                        let outcome = sub.merge(hex.as_bytes(), &crate::MergeOptions::new())?;
                        if matches!(outcome, crate::MergeOutcome::Conflicts { .. }) {
                            return Err(failed(
                                rgit_porcelain::messages::submodule::unable_to_merge(&hex, &m.path),
                            ));
                        }
                    }
                    Mode::Builtin(SubmoduleUpdateMode::Rebase) => {
                        let outcome = sub.rebase(&crate::RebaseOptions::new(hex.as_str()))?;
                        if matches!(
                            outcome,
                            crate::RebaseOutcome::Conflicts { .. }
                                | crate::RebaseOutcome::Stopped { .. }
                        ) {
                            return Err(failed(
                                rgit_porcelain::messages::submodule::unable_to_rebase(
                                    &hex, &m.path,
                                ),
                            ));
                        }
                    }
                    Mode::Command(c) => {
                        let run = options.command.as_ref().ok_or_else(|| {
                            failed(rgit_porcelain::messages::submodule::custom_failed(
                                c, &hex, &m.path,
                            ))
                        })?;
                        (run.0)(&dir, c, target).map_err(|e| Error::Refused {
                            message: rgit_porcelain::messages::submodule::custom_failed(
                                c, &hex, &m.path,
                            ),
                            diagnostics: vec![Diagnostic {
                                level: crate::Level::Error,
                                text: e,
                            }],
                        })?;
                    }
                    _ => {
                        sub.switch(SwitchOptions::detach(hex.clone()))?;
                    }
                }
            }
            if options.recursive {
                open.open(&dir)?.submodule_update(options.nested())?;
            }
        }
        self.submodules()
    }

    /// `--remote`: fetch the submodule's default remote and take its
    /// remote-tracking branch.
    fn remote_target(
        &self,
        sub: &Repository,
        config: &rgit_config::ConfigSet,
        gm: &Gitmodules,
        name: &str,
        path: &str,
        options: &SubmoduleUpdateOptions,
    ) -> Result<ObjectId> {
        let sub_config = sub.fresh_config()?;
        let head = match rgit_refs::RefStore::read_raw(&sub.refs, "HEAD") {
            Ok(Some(rgit_refs::Target::Symbolic(t))) => Some(t),
            _ => None,
        };
        let remote = core::default_remote(&sub_config, head.as_deref());
        if !sub_config
            .subsections("remote")
            .iter()
            .any(|r| *r == remote.as_bytes())
        {
            return sub
                .rev_parse("HEAD")
                .or_else(|_| Ok(ObjectId::null(self.object_format())));
        }
        sub.fetch(
            &remote,
            super::FetchOptions {
                transfer: options.transfer.clone(),
                ..super::FetchOptions::default()
            },
        )?;
        let branch = core::get_string(config, &format!("submodule.{name}.branch"))
            .or_else(|| gm.get(name, "branch"));
        let branch = match branch.as_deref() {
            Some(".") => self.current_branch(&self.refs),
            other => other.map(str::to_owned),
        };
        let rev = match branch {
            Some(b) => format!("refs/remotes/{remote}/{b}^{{commit}}"),
            None => format!("refs/remotes/{remote}/HEAD^{{commit}}"),
        };
        sub.rev_parse(&rev).map_err(|_| Error::ReferenceNotFound {
            name: rev.clone().into(),
            message: rgit_porcelain::messages::submodule::no_current_revision(&remote, path),
        })
    }

    /// Whether `id` is in the objects of the repository at `dir`, opened
    /// again (a fetch adds packs).
    fn fresh_odb_contains(&self, open: &OpenOptions, dir: &Path, id: &ObjectId) -> Result<bool> {
        Ok(open.open(dir)?.odb.contains(id))
    }

    /// Clone submodule `name` from `url` into its (empty) work tree `dir`,
    /// its repository below `modules/<name>`; an existing repository
    /// there is connected again.
    fn clone_submodule(
        &self,
        name: &str,
        url: &str,
        dir: &Path,
        open: &OpenOptions,
        options: &SubmoduleUpdateOptions,
    ) -> Result<()> {
        let top = self.require_work_dir()?.to_path_buf();
        let git_dir = self.module_git_dir(name, &top)?;
        let fatal = |e: rgit_porcelain::Error| Error::Transfer {
            message: e.to_string(),
        };
        std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
        if git_dir.join("HEAD").exists() {
            return core::connect(dir, &git_dir).map_err(fatal);
        }
        let mut clone = CloneOptions::new()
            .no_checkout(true)
            .open_options(open.clone());
        clone.transfer = options.transfer.clone();
        if let Some(d) = options.depth {
            clone = clone.depth(d);
        }
        Repository::clone(url, dir, clone)?;
        core::relocate_git_dir(dir, &git_dir).map_err(fatal)
    }
}

/// The update mode of one submodule.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Mode {
    Builtin(SubmoduleUpdateMode),
    Command(String),
}

impl SubmoduleUpdateOptions {
    /// The options for the submodules of a submodule.
    fn nested(&self) -> SubmoduleUpdateOptions {
        SubmoduleUpdateOptions {
            paths: Vec::new(),
            ..self.clone()
        }
    }
}

/// Whether `path` matches the `submodule.active` pathspecs.
fn matches_active(specs: &[String], path: &str) -> bool {
    let opts = rgit_pathspec::ParseOptions::default();
    match rgit_pathspec::Pathspec::parse(specs, &opts) {
        Ok(ps) => ps.match_path(path.as_bytes()).is_some(),
        Err(_) => false,
    }
}
