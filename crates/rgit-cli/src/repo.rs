// SPDX-License-Identifier: MIT
//! Repository setup for commands: runs [`rgit_repo::setup`] with the
//! environment and global options, prints warnings and errors the way git
//! does, and moves into the directory the command should run in.

use std::io::Write;
use std::path::{Path, PathBuf};

use rgit_config::{CommandLine, LoadOptions, Loader, SourceSpec, SystemEnv};
use rgit_repo::{Error, Setup, SetupOptions};

use crate::{Context, Die};

/// How a command uses the repository.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// A repository is required (`RUN_SETUP`); `GIT_TRACE_SETUP` is written.
    Required,
    /// A repository is required, without setup tracing.
    RequiredQuiet,
}

/// The `-c` / `--config-env` settings as a configuration command line.
///
/// The entries are already split into key and value (`-c` at the first `=`,
/// `--config-env` at the last), so they are taken over as they are: splitting
/// `key=value` again would break keys that contain `=`.
pub fn command_line(ctx: &Context) -> CommandLine {
    CommandLine {
        parameters: ctx
            .config_parameters
            .iter()
            .map(|(k, v)| rgit_config::cmdline::Parameter {
                key: rgit_bstr::to_bytes(k).into_owned().into(),
                value: v
                    .as_deref()
                    .map(|v| rgit_bstr::to_bytes(v).into_owned().into()),
            })
            .collect(),
    }
}

/// Read the `-c` / `--config-env` / `GIT_CONFIG_*` settings the way git's
/// first configuration read does: an invalid entry (no section, empty key,
/// relative include) is fatal with git's two-line report.
/// The work tree that was asked for but is no directory: only
/// `rev-parse --show-toplevel` still names it.
pub static MISSING_WORK_TREE: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

pub fn check_command_line(ctx: &Context) -> Result<(), Die> {
    check_command_line_with(ctx, true)
}

/// [`check_command_line`]; with `report` false nothing is printed, for
/// early looks at the configuration whose failure the command itself
/// reports again later (a message must appear once).
pub fn check_command_line_with(ctx: &Context, report: bool) -> Result<(), Die> {
    let env = SystemEnv::default();
    let mut loader = Loader::new(LoadOptions {
        env: &env,
        repo: None,
        includes: true,
    });
    loader.add(SourceSpec::CommandLine(command_line(ctx)));
    match loader.load() {
        Ok(set) => {
            // git reads `core.bare` as a boolean with its core settings:
            // an invalid value given on the command line is fatal.
            for e in set.entries() {
                if e.name.eq_ignore_ascii_case(b"core.bare") {
                    if let Err(e) = e.bool() {
                        return Err(Die::from_error(&e));
                    }
                }
            }
            Ok(())
        }
        Err(e) => {
            if report {
                let mut err = crate::argv::stderr();
                for (level, msg) in e.report() {
                    let _ = writeln!(err, "{} {msg}", level.prefix());
                }
            }
            Err(Die::Exit(rgit_options::EXIT_FATAL))
        }
    }
}

/// Set up the repository, change into [`Setup::cwd`] and return the setup.
pub fn setup(ctx: &Context, mode: Mode) -> Result<Setup, Die> {
    // A required setup returns a repository or an error.
    let support = rgit_repo::format::Support::default();
    setup_inner(ctx, support, mode == Mode::Required, true)?
        .ok_or(Die::Exit(rgit_options::EXIT_FATAL))
}

/// Like [`setup`], for commands that also work outside a repository
/// (`RUN_SETUP_GENTLY`): `None` when there is none.
pub fn setup_gently(ctx: &Context) -> Result<Option<Setup>, Die> {
    setup_inner(ctx, rgit_repo::format::Support::default(), true, false)
}

/// [`setup_gently`] for commands that also work without a repository:
/// a `GIT_DIR` that does not exist means no repository (no error).
pub fn setup_gently_quiet(ctx: &Context) -> Result<Option<Setup>, Die> {
    let explicit = ctx
        .git_dir
        .as_ref()
        .map(std::path::PathBuf::from)
        .or_else(|| std::env::var_os("GIT_DIR").map(std::path::PathBuf::from));
    if explicit.is_some_and(|d| !d.exists()) {
        return Ok(None);
    }
    setup_gently(ctx)
}

/// See [`silently`].
static SILENT_DISCOVERY: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Runs `f` (a gentle setup) without printing the errors of the discovery:
/// `diff --no-index` does not care that `GIT_DIR` names no repository.
pub fn silently<T>(f: impl FnOnce() -> T) -> T {
    SILENT_DISCOVERY.store(true, std::sync::atomic::Ordering::Relaxed);
    let r = f();
    SILENT_DISCOVERY.store(false, std::sync::atomic::Ordering::Relaxed);
    r
}

/// Set by the commands that enter a repository like git's `enter_repo()`
/// (`upload-pack`, `receive-pack`): they do not take
/// `GIT_REFERENCE_BACKEND`, which a `clone` passes on to them while it
/// sets up its own repository with it.
static IGNORE_REF_BACKEND_ENV: std::sync::atomic::AtomicBool =
    std::sync::atomic::AtomicBool::new(false);

/// See [`IGNORE_REF_BACKEND_ENV`].
pub fn ignore_ref_backend_env() {
    IGNORE_REF_BACKEND_ENV.store(true, std::sync::atomic::Ordering::Relaxed);
}

/// The directory a setup moved away from and the one it moved into
/// (`(from, to)`), once a setup changed the current directory.
static SETUP_MOVE: std::sync::Mutex<Option<(PathBuf, PathBuf)>> = std::sync::Mutex::new(None);

/// The directory the command was started in, when a setup has moved to
/// `cwd` since: relative `--git-dir`, `--work-tree`, `GIT_DIR` and
/// friends were given relative to it. git rewrites the variables when
/// it moves; a later setup (`maintenance run --auto` after `commit`)
/// or a child process has to see the same repository.
pub fn moved_from(cwd: &Path) -> Option<PathBuf> {
    let guard = SETUP_MOVE.lock().ok()?;
    let (from, to) = guard.as_ref()?;
    (to == cwd).then(|| from.clone())
}

/// `path` made absolute against the directory the command started in when
/// it is relative and a setup has moved the current directory since.
pub fn as_started(path: &Path) -> Option<PathBuf> {
    if path.is_absolute() {
        return None;
    }
    let cwd = rgit_fs::path::current_dir().ok()?;
    moved_from(&cwd).map(|from| from.join(path))
}

/// The real path of the git directory of the first repository set up
/// (the one the command runs in).
static MAIN_GIT_DIR: std::sync::OnceLock<PathBuf> = std::sync::OnceLock::new();

/// Whether `dot_git` (a `.git` in the work tree) is the git directory of
/// the repository the command runs in: with `core.worktree` pointing above
/// the repository, its directory is part of the work tree but no nested
/// repository.
pub fn is_main_git_dir(dot_git: &Path) -> bool {
    MAIN_GIT_DIR
        .get()
        .is_some_and(|main| std::fs::canonicalize(dot_git).is_ok_and(|real| &real == main))
}

/// The repository the early look at the configuration found, with the
/// options it was found by.
static DISCOVERED: std::sync::Mutex<Option<(String, Setup)>> = std::sync::Mutex::new(None);

/// Keeps the result of a successful discovery for the setup of the
/// command that follows ([`recall_discovery`]): the repository is looked
/// for once per command, not once for its configuration and once for the
/// command (#952).
pub fn remember_discovery(opts: &SetupOptions, setup: &Setup) {
    if let Ok(mut slot) = DISCOVERED.lock() {
        *slot = Some((format!("{opts:?}"), setup.clone()));
    }
}

/// The remembered discovery if it was made with the same options; it is
/// handed out once, a later setup looks again.
fn recall_discovery(opts: &SetupOptions) -> Option<Setup> {
    let (key, setup) = DISCOVERED.lock().ok()?.take()?;
    (key == format!("{opts:?}")).then_some(setup)
}

/// What [`resolved`] found: a directory as given, from where, and its real path.
static RESOLVED: std::sync::Mutex<Vec<(PathBuf, PathBuf, PathBuf)>> =
    std::sync::Mutex::new(Vec::new());

/// [`rgit_repo::path::real_path_lossy`] of `dir` seen from `cwd`, looked up
/// once per process: resolving a path takes a `stat` for each of its
/// components and the setup of a command needs the git directory several
/// times (#952).
fn resolved(dir: &Path, cwd: &Path) -> PathBuf {
    if let Ok(list) = RESOLVED.lock() {
        if let Some((_, _, real)) = list.iter().find(|(c, d, _)| c == cwd && d == dir) {
            return real.clone();
        }
    }
    match rgit_repo::path::real_path(dir, cwd) {
        Ok(real) => {
            if let Ok(mut list) = RESOLVED.lock() {
                list.push((cwd.to_path_buf(), dir.to_path_buf(), real.clone()));
            }
            real
        }
        Err(_) => rgit_repo::path::real_path_lossy(dir, cwd),
    }
}

/// [`Setup::absolute_git_dir`], looked up once per process.
pub fn absolute_git_dir(setup: &Setup) -> PathBuf {
    resolved(&setup.git_dir, &setup.cwd)
}

/// [`Setup::absolute_common_dir`], looked up once per process.
pub fn absolute_common_dir(setup: &Setup) -> PathBuf {
    resolved(&setup.common_dir, &setup.cwd)
}

fn setup_inner(
    ctx: &Context,
    support: rgit_repo::format::Support,
    trace: bool,
    required: bool,
) -> Result<Option<Setup>, Die> {
    check_command_line(ctx)?;
    let mut opts = SetupOptions::from_process().map_err(die)?;
    opts.support = support;
    if IGNORE_REF_BACKEND_ENV.load(std::sync::atomic::Ordering::Relaxed) {
        opts.ref_backend = None;
    }
    if let Some(d) = &ctx.git_dir {
        opts.git_dir = Some(crate::argv::path(d).into_owned());
    }
    if let Some(w) = &ctx.work_tree {
        opts.work_tree = Some(crate::argv::path(w).into_owned());
    }
    if ctx.bare {
        opts.implicit_work_tree = false;
    }
    let started = moved_from(&opts.cwd);
    if let Some(from) = &started {
        for p in [
            &mut opts.git_dir,
            &mut opts.work_tree,
            &mut opts.common_dir,
            &mut opts.object_dir,
        ]
        .into_iter()
        .flatten()
        {
            if p.is_relative() {
                *p = from.join(&*p);
            }
        }
    }
    let found = match recall_discovery(&opts) {
        Some(setup) => Ok(rgit_porcelain::setup::Discovery::Found(setup)),
        None => {
            let mut protected = crate::shared_config::Protected::new(command_line(ctx));
            rgit_porcelain::setup::discover_with(&opts, &mut protected, required)
        }
    };
    let mut setup = match found {
        Ok(rgit_porcelain::setup::Discovery::Found(s)) => s,
        Ok(rgit_porcelain::setup::Discovery::Ignored(diagnostics)) => {
            let mut err = crate::argv::stderr();
            for d in diagnostics {
                let _ = writeln!(err, "{d}");
            }
            return Ok(None);
        }
        Ok(_) => return Ok(None),
        Err(_) if !required && SILENT_DISCOVERY.load(std::sync::atomic::Ordering::Relaxed) => {
            return Err(Die::Exit(rgit_options::EXIT_FATAL));
        }
        Err(e) => return Err(die(e)),
    };
    let mut err = crate::argv::stderr();
    for w in &setup.warnings {
        let _ = writeln!(err, "warning: {w}");
    }
    if setup.cwd != opts.cwd {
        std::env::set_current_dir(&setup.cwd).map_err(|e| {
            Die::Fatal(crate::messages::cannot_chdir(
                &setup.cwd.display().to_string(),
                &crate::global::strerror(&e),
            ))
        })?;
        if let (Ok(mut guard), Ok(to)) = (SETUP_MOVE.lock(), rgit_fs::path::current_dir()) {
            *guard = Some((started.unwrap_or_else(|| opts.cwd.clone()), to));
        }
    }
    if MAIN_GIT_DIR.get().is_none() {
        // Resolved already, nothing a second `canonicalize` would change
        // (Windows spells canonical paths its own way).
        #[cfg(not(windows))]
        let real = Some(absolute_git_dir(&setup)).filter(|d| d.is_dir());
        #[cfg(windows)]
        let real = std::fs::canonicalize(setup.absolute_git_dir()).ok();
        if let Some(real) = real {
            let _ = MAIN_GIT_DIR.set(real);
        }
    }
    if trace {
        setup.trace();
    }
    if let Some(wt) = &setup.work_tree {
        if rgit_trace::trace2::enabled() {
            rgit_trace::trace2::def_repo(&setup.cwd.join(wt).to_string_lossy());
        }
    }
    // A work tree given on the command line or in the environment that is
    // not a directory leaves the repository without one (the trace above
    // still names it, as git's does).
    if opts.work_tree.is_some() {
        if let Some(wt) = &setup.work_tree {
            let full = setup.cwd.join(wt);
            if !full.is_dir() {
                let _ = MISSING_WORK_TREE.set(full);
                setup.work_tree = None;
            }
        }
    }
    crate::sparse_index::install_reader(&setup);
    Ok(Some(setup))
}

/// The configuration of the repository set up by [`setup`] (system,
/// global, local, worktree and command line). Errors are fatal like in git.
pub fn load_config(ctx: &Context, setup: &Setup) -> Result<rgit_config::ConfigSet, Die> {
    load_config_with_facts(ctx, setup, true).map_err(|e| Die::from_error(&e))
}

/// [`load_config`] with the error of the configuration reader: the
/// standard scopes with the facts about the repository that `includeIf`
/// conditions (`gitdir:`, `onbranch:`) test. The repository's files are
/// named by absolute paths (in messages) when `absolute`, else as the
/// setup has them.
pub fn load_config_with_facts(
    ctx: &Context,
    setup: &Setup,
    absolute: bool,
) -> Result<rgit_config::ConfigSet, rgit_config::Error> {
    let mut set = rgit_config::ConfigSet::new();
    load_config_into(ctx, setup, absolute, &mut set)?;
    if rgit_odb::apply_pack_window_config(&set) == Ok(true) {
        crate::pack_memory_limited();
    }
    Ok(set)
}

/// [`load_config_with_facts`] into `set`, which keeps what was read
/// before an error.
fn load_config_into(
    ctx: &Context,
    setup: &Setup,
    absolute: bool,
    set: &mut rgit_config::ConfigSet,
) -> Result<(), rgit_config::Error> {
    use rgit_config::LoadOptions;
    use rgit_config::sources::{RepoConfig, ScopeFilter};

    let env = SystemEnv::default();
    let git_dir = absolute_git_dir(setup);
    // The branch (`onbranch:` conditions) is read from `HEAD` when asked.
    let facts = crate::shared_config::LazyFacts::new(
        git_dir.clone(),
        setup.work_tree.as_ref().map(|w| setup.cwd.join(w)),
    );
    let opts = LoadOptions {
        env: &env,
        repo: Some(&facts),
        includes: true,
    };
    let repo = if absolute {
        RepoConfig {
            common_dir: absolute_common_dir(setup),
            git_dir,
            worktree_config: Some(setup.format.worktree_config),
        }
    } else {
        RepoConfig {
            common_dir: setup.common_dir.clone(),
            git_dir: setup.git_dir.clone(),
            worktree_config: Some(setup.format.worktree_config),
        }
    };
    crate::shared_config::load_standard(
        opts,
        Some(&repo),
        &command_line(ctx),
        ScopeFilter::default(),
        set,
    )?;
    crate::modes::get(set);
    Ok(())
}

/// Print a setup error like git (all lines, last one `fatal:`) and exit 128.
pub fn die(e: Error) -> Die {
    // One write per message, as git does: `upload-archive` relays the
    // stderr of its writer packet by packet.
    let mut err = crate::argv::stderr();
    for (level, msg) in e.report() {
        let line = format!("{} {msg}\n", level.prefix());
        let _ = err.write_all(line.as_bytes());
    }
    Die::Exit(rgit_options::EXIT_FATAL)
}

/// The configuration of the repository (all scopes plus `-c`), or as much
/// of it as can be read.
pub fn config(ctx: &Context, setup: &Setup) -> rgit_config::ConfigSet {
    let mut set = rgit_config::ConfigSet::new();
    let _ = load_config_into(ctx, setup, false, &mut set);
    if rgit_odb::apply_pack_window_config(&set) == Ok(true) {
        crate::pack_memory_limited();
    }
    set
}

/// The configuration outside a repository: system, global and `-c`.
pub fn config_outside_repository(ctx: &Context) -> rgit_config::ConfigSet {
    let env = SystemEnv::default();
    let opts = rgit_config::LoadOptions {
        env: &env,
        repo: None,
        includes: true,
    };
    let mut set = rgit_config::ConfigSet::new();
    let _ = crate::shared_config::load_standard(
        opts,
        None,
        &command_line(ctx),
        rgit_config::sources::ScopeFilter::default(),
        &mut set,
    );
    set
}

/// The object database of the repository: packs, loose objects and
/// alternates ([`rgit_odb::ObjectDatabase::open_for_repo`]). This is how
/// commands read objects. Configuration warnings are printed; an invalid
/// setting is fatal, as in git. Corrupt copies skipped during lookups are
/// printed as `error: ...` by the database.
#[allow(dead_code)] // for the commands that read objects (cat-file, log, ls-tree, ...)
pub fn odb(ctx: &Context, setup: &Setup) -> Result<rgit_odb::ObjectDatabase, Die> {
    odb_with_config(setup, &config(ctx, setup))
}

/// [`odb`] with an already loaded configuration.
/// [`rgit_odb::ObjectDatabase::open_with_midx`]; a multi-pack index git
/// dies on ends the process like git (`fatal: ...`, exit 128).
pub fn odb_with_midx_or_die(
    dir: &std::path::Path,
    kind: rgit_hash::HashKind,
    options: rgit_odb::LooseOptions,
) -> rgit_odb::ObjectDatabase {
    match crate::odb_env::open_with_midx(dir, kind, options.clone()) {
        Ok(db) => db,
        Err(e) => {
            crate::argv::errln(&format!("fatal: {e}"));
            rgit_fs::exit(128);
        }
    }
}

pub fn odb_with_config(
    setup: &Setup,
    config: &rgit_config::ConfigSet,
) -> Result<rgit_odb::ObjectDatabase, Die> {
    let mut warnings = Vec::new();
    let odb = crate::odb_env::open_for_repo(setup, config, &mut warnings)
        .map_err(|e| Die::from_error(&e))?;
    let mut err = crate::argv::stderr();
    for w in warnings {
        let _ = writeln!(err, "warning: {w}");
    }
    Ok(odb)
}
