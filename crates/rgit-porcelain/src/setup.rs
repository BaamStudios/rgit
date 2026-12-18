// SPDX-License-Identifier: MIT
//! Finding the repository: [`discover`] runs [`rgit_repo::setup()`] or
//! [`rgit_repo::discover()`] on explicit inputs and returns the
//! [`Setup`] with its warnings, without printing them and without
//! changing the current directory.
//!
//! Paths in the returned [`Setup`] are as git reports them: the git
//! directory may be relative to [`Setup::cwd`]. A command line client
//! moves into [`Setup::cwd`] (git does); a library user calls
//! [`make_absolute`] instead.

use std::path::{Path, PathBuf};

use rgit_config::{CommandLine, Environment};
use rgit_repo::{Error as SetupError, Setup, SetupOptions, StandardProtectedConfig};

use crate::error::Diagnostic;
use crate::messages;

/// What [`discover`] found.
#[derive(Debug)]
#[non_exhaustive]
// Built once per open; boxing the setup would only add an allocation.
#[allow(clippy::large_enum_variant)]
pub enum Discovery {
    /// A repository. Its warnings (`core.bare` and `core.worktree` both
    /// set, ...) are in [`Setup::warnings`], for the caller to report.
    Found(Setup),
    /// No repository (only when not `required`).
    NotFound,
    /// A repository of a format this build cannot handle, passed over by
    /// a gentle setup like git does; the diagnostics say why.
    Ignored(Vec<Diagnostic>),
}

/// Find and check the repository `options` describe.
///
/// `env` is read for the protected configuration (`safe.directory`,
/// `safe.bareRepository`: system and global files) together with the
/// configuration given on the command line, `overrides`. With `required`
/// a missing repository is an error (git's `RUN_SETUP`), else
/// [`Discovery::NotFound`] (`RUN_SETUP_GENTLY`), and a repository of an
/// unknown format is [`Discovery::Ignored`].
///
/// # Errors
/// The setup error ([`rgit_repo::Error::report`] has git's lines).
///
/// # Example
/// ```no_run
/// use rgit_config::{CommandLine, MapEnv};
/// use rgit_porcelain::setup::{Discovery, discover};
/// use rgit_repo::SetupOptions;
///
/// let env = MapEnv::default();
/// let opts = SetupOptions::from_env(&env, "/path/to/checkout".into());
/// match discover(&opts, &env, CommandLine::default(), false)? {
///     Discovery::Found(setup) => println!("git dir {}", setup.absolute_git_dir().display()),
///     _ => println!("not a repository"),
/// }
/// # Ok::<(), rgit_repo::Error>(())
/// ```
pub fn discover(
    options: &SetupOptions,
    env: &dyn Environment,
    overrides: CommandLine,
    required: bool,
) -> Result<Discovery, SetupError> {
    let mut protected = StandardProtectedConfig::new(env, overrides);
    discover_with(options, &mut protected, required)
}

/// [`discover`] with the protected configuration read by `protected`.
///
/// # Errors
/// As [`discover`].
pub fn discover_with(
    options: &SetupOptions,
    protected: &mut dyn rgit_repo::ProtectedConfig,
    required: bool,
) -> Result<Discovery, SetupError> {
    if required {
        return rgit_repo::setup(options, protected).map(Discovery::Found);
    }
    match rgit_repo::discover(options, protected) {
        // Like git's gentle setup: a repository of an unknown format is
        // ignored with a warning.
        Err(
            e @ (SetupError::VersionTooNew(_)
            | SetupError::UnknownExtensions(_)
            | SetupError::V1OnlyExtensions(_)),
        ) => {
            let dir = ignored_git_dir(options);
            let reason = e.to_string();
            Ok(Discovery::Ignored(vec![
                Diagnostic::warning(reason.clone()),
                Diagnostic::warning(messages::ignoring_git_dir(&dir, &reason)),
            ]))
        }
        Err(e) => Err(e),
        Ok(Ok(s)) => Ok(Discovery::Found(s)),
        Ok(Err(_)) => Ok(Discovery::NotFound),
    }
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

/// Turns the directories of `setup` that are relative to [`Setup::cwd`]
/// (the git directory, the common directory) into absolute paths, so that
/// the repository can be used from any current directory.
///
/// The command line does not call this: git prints these paths as they
/// are (`.git`), and it runs in [`Setup::cwd`].
pub fn make_absolute(setup: &mut Setup) {
    fn absolute(cwd: &Path, p: &mut PathBuf) {
        if p.is_relative() {
            *p = rgit_repo::path::normalize(&cwd.join(&*p));
        }
    }
    let cwd = setup.cwd.clone();
    absolute(&cwd, &mut setup.git_dir);
    absolute(&cwd, &mut setup.common_dir);
    if let Some(w) = setup.work_tree.as_mut() {
        absolute(&cwd, w);
    }
}
