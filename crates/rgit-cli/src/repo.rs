// SPDX-License-Identifier: MIT
//! Repository setup for commands: runs [`rgit_repo::setup`] with the
//! environment and global options, prints warnings and errors the way git
//! does, and moves into the directory the command should run in.

use std::io::Write;
use std::path::{Path, PathBuf};

use rgit_config::{CommandLine, LoadOptions, Loader, SourceSpec, SystemEnv};
use rgit_repo::{Error, Setup, SetupOptions, StandardProtectedConfig};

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
                key: k.as_str().into(),
                value: v.as_deref().map(Into::into),
            })
            .collect(),
    }
}

/// Read the `-c` / `--config-env` / `GIT_CONFIG_*` settings the way git's
/// first configuration read does: an invalid entry (no section, empty key,
/// relative include) is fatal with git's two-line report.
pub fn check_command_line(ctx: &Context) -> Result<(), Die> {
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
                        return Err(Die::Fatal(e.to_string()));
                    }
                }
            }
            Ok(())
        }
        Err(e) => {
            let mut err = std::io::stderr();
            for (level, msg) in e.report() {
                let _ = writeln!(err, "{} {msg}", level.prefix());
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

fn setup_inner(
    ctx: &Context,
    support: rgit_repo::format::Support,
    trace: bool,
    required: bool,
) -> Result<Option<Setup>, Die> {
    check_command_line(ctx)?;
    let env = SystemEnv::default();
    let mut opts = SetupOptions::from_process().map_err(die)?;
    opts.support = support;
    if IGNORE_REF_BACKEND_ENV.load(std::sync::atomic::Ordering::Relaxed) {
        opts.ref_backend = None;
    }
    if let Some(d) = &ctx.git_dir {
        opts.git_dir = Some(d.into());
    }
    if let Some(w) = &ctx.work_tree {
        opts.work_tree = Some(w.into());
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
    let mut protected = StandardProtectedConfig::new(&env, command_line(ctx));
    let setup = if required {
        rgit_repo::setup(&opts, &mut protected).map_err(die)?
    } else {
        match rgit_repo::discover(&opts, &mut protected) {
            // Like git's gentle setup: a repository of an unknown format
            // is ignored with a warning.
            Err(
                e @ (Error::VersionTooNew(_)
                | Error::UnknownExtensions(_)
                | Error::V1OnlyExtensions(_)),
            ) => {
                let dir = ignored_git_dir(&opts);
                let mut err = std::io::stderr();
                let _ = writeln!(err, "warning: {e}");
                let _ = writeln!(
                    err,
                    "warning: {}",
                    crate::messages::ignoring_git_dir(&dir, &e.to_string())
                );
                return Ok(None);
            }
            Err(_) if SILENT_DISCOVERY.load(std::sync::atomic::Ordering::Relaxed) => {
                return Err(Die::Exit(rgit_options::EXIT_FATAL));
            }
            Err(e) => return Err(die(e)),
            Ok(Ok(s)) => s,
            Ok(Err(_)) => return Ok(None),
        }
    };
    let mut err = std::io::stderr();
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
        if let Ok(real) = std::fs::canonicalize(setup.absolute_git_dir()) {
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
    crate::sparse_index::install_reader(&setup);
    Ok(Some(setup))
}

/// The configuration of the repository set up by [`setup`] (system,
/// global, local, worktree and command line). Errors are fatal like in git.
pub fn load_config(ctx: &Context, setup: &Setup) -> Result<rgit_config::ConfigSet, Die> {
    use rgit_config::sources::{self, RepoConfig, ScopeFilter};
    use rgit_config::{ConfigSet, LoadOptions, StaticRepoFacts};

    let env = SystemEnv::default();
    let git_dir = setup.absolute_git_dir();
    let branch = rgit_refs::read_head_file(&git_dir).ok().and_then(|h| {
        h.strip_prefix(b"ref: refs/heads/")
            .map(|r| r.trim_ascii_end().into())
    });
    let facts = StaticRepoFacts {
        git_dir: Some(git_dir.clone()),
        worktree: setup.work_tree.as_ref().map(|w| setup.cwd.join(w)),
        branch,
    };
    let opts = LoadOptions {
        env: &env,
        repo: Some(&facts),
        includes: true,
    };
    let repo = RepoConfig {
        common_dir: setup.absolute_common_dir(),
        git_dir,
        worktree_config: None,
    };
    let mut set = ConfigSet::new();
    sources::load_standard(
        opts,
        Some(&repo),
        &command_line(ctx),
        ScopeFilter::default(),
        &mut set,
    )
    .map_err(|e| Die::Fatal(e.to_string()))?;
    Ok(set)
}

/// Print a setup error like git (all lines, last one `fatal:`) and exit 128.
pub fn die(e: Error) -> Die {
    // One write per message, as git does: `upload-archive` relays the
    // stderr of its writer packet by packet.
    let mut err = std::io::stderr();
    for (level, msg) in e.report() {
        let line = format!("{} {msg}\n", level.prefix());
        let _ = err.write_all(line.as_bytes());
    }
    Die::Exit(rgit_options::EXIT_FATAL)
}

/// The git directory a gentle setup ignores, as git shows it: `.git` in
/// the current directory, else the path found above it.
fn ignored_git_dir(opts: &SetupOptions) -> String {
    if let Some(d) = &opts.git_dir {
        return d.display().to_string();
    }
    let mut dir = opts.cwd.as_path();
    loop {
        let candidate = dir.join(".git");
        if candidate.exists() {
            return if dir == opts.cwd {
                ".git".to_string()
            } else {
                candidate.display().to_string()
            };
        }
        match dir.parent() {
            Some(p) => dir = p,
            None => return ".git".to_string(),
        }
    }
}

/// The configuration of the repository (all scopes plus `-c`), or as much
/// of it as can be read.
pub fn config(ctx: &Context, setup: &Setup) -> rgit_config::ConfigSet {
    let env = SystemEnv::default();
    let opts = rgit_config::LoadOptions {
        env: &env,
        repo: None,
        includes: true,
    };
    let repo_cfg = rgit_config::sources::RepoConfig {
        common_dir: setup.common_dir.clone(),
        git_dir: setup.git_dir.clone(),
        worktree_config: None,
    };
    let mut set = rgit_config::ConfigSet::new();
    let _ = rgit_config::sources::load_standard(
        opts,
        Some(&repo_cfg),
        &command_line(ctx),
        rgit_config::sources::ScopeFilter::default(),
        &mut set,
    );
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
    let _ = rgit_config::sources::load_standard(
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
    match rgit_odb::ObjectDatabase::open_with_midx(dir, kind, options.clone()) {
        Ok(db) => db,
        Err(e) => {
            crate::argv::errln(&format!("fatal: {e}"));
            std::process::exit(128);
        }
    }
}

/// The pack set of `pack_dir`, with its multi-pack index when `use_midx`
/// (`core.multiPackIndex`). Problems that make the MIDX unusable are
/// printed as `error: ...`; one git dies on is returned as fatal.
pub fn pack_set(
    pack_dir: std::path::PathBuf,
    kind: rgit_hash::HashKind,
    use_midx: bool,
) -> Result<rgit_pack::PackSet, Die> {
    if !use_midx {
        return Ok(rgit_pack::PackSet::open(pack_dir, kind));
    }
    let mut errors = Vec::new();
    let set = rgit_pack::PackSet::open_with_midx(pack_dir, kind, &mut errors);
    for e in &errors {
        crate::argv::errln(&format!("error: {e}"));
    }
    set.map_err(|e| Die::Fatal(e.0))
}

pub fn odb_with_config(
    setup: &Setup,
    config: &rgit_config::ConfigSet,
) -> Result<rgit_odb::ObjectDatabase, Die> {
    let mut warnings = Vec::new();
    let odb = rgit_odb::ObjectDatabase::open_for_repo(setup, config, &mut warnings)
        .map_err(|e| Die::Fatal(e.to_string()))?;
    let mut err = std::io::stderr();
    for w in warnings {
        let _ = writeln!(err, "warning: {w}");
    }
    Ok(odb)
}
