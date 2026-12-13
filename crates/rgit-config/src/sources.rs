// SPDX-License-Identifier: MIT
//! The standard configuration stack: system, global, local, worktree and
//! command line.

use std::path::{Path, PathBuf};

use crate::cmdline::CommandLine;
use crate::env::Environment;
use crate::error::Error;
use crate::origin::Scope;
use crate::set::{ConfigSet, LoadOptions, Loader, SourceSpec};
use crate::value::{bytes_to_path, parse_bool};

/// Compiled-in system configuration file (`$(prefix)/etc/gitconfig` with the
/// `/usr` prefix mapped to `/etc`, as distributions build git).
pub const DEFAULT_SYSTEM_CONFIG: &str = "/etc/gitconfig";

/// The system configuration file when `GIT_CONFIG_SYSTEM` is not set:
/// [`DEFAULT_SYSTEM_CONFIG`], and on Windows `<install>/etc/gitconfig` of
/// Git for Windows (with `/` separators, as it reports the file), when an
/// installation is found.
pub fn default_system_config() -> PathBuf {
    match rgit_fs::spawn::git_install_root() {
        Some(root) => rgit_fs::path::to_slash(root.join("etc").join("gitconfig")),
        None => PathBuf::from(DEFAULT_SYSTEM_CONFIG),
    }
}

/// The system attributes file (`GIT_ATTR_SYSTEM`): `/etc/gitattributes`, and
/// on Windows `<install>/etc/gitattributes` of Git for Windows (with `/`
/// separators) when an installation is found.
pub fn default_system_attributes() -> PathBuf {
    match rgit_fs::spawn::git_install_root() {
        Some(root) => rgit_fs::path::to_slash(root.join("etc").join("gitattributes")),
        None => PathBuf::from("/etc/gitattributes"),
    }
}

/// The system file to read, honouring `GIT_CONFIG_NOSYSTEM` and
/// `GIT_CONFIG_SYSTEM`. `None` means "do not read".
pub fn system_config_path(env: &dyn Environment) -> Option<PathBuf> {
    if env_bool(env, "GIT_CONFIG_NOSYSTEM") {
        return None;
    }
    // Git for Windows reports this file with `/` however the variable
    // spells it.
    match env.var("GIT_CONFIG_SYSTEM") {
        Some(p) => Some(rgit_fs::path::to_slash(PathBuf::from(p))),
        None => Some(default_system_config()),
    }
}

/// `rel` below the home directory `home`; an empty `HOME` is the root
/// (`/.gitconfig`), as in git.
#[must_use]
pub fn under_home(home: &Path, rel: &str) -> PathBuf {
    if home.as_os_str().is_empty() {
        PathBuf::from(format!("/{rel}"))
    } else {
        rgit_fs::path::join(home, rel)
    }
}

/// The global files in reading order: `$XDG_CONFIG_HOME/git/config` (or
/// `~/.config/git/config`) then `~/.gitconfig`; or only `GIT_CONFIG_GLOBAL`.
pub fn global_config_paths(env: &dyn Environment) -> Vec<PathBuf> {
    if let Some(p) = env.var("GIT_CONFIG_GLOBAL") {
        return vec![PathBuf::from(p)];
    }
    let mut out = Vec::new();
    use rgit_fs::path::join;
    let home = env.home().map(|h| bytes_to_path(&h));
    match env.var_bytes("XDG_CONFIG_HOME").filter(|x| !x.is_empty()) {
        Some(x) => out.push(join(bytes_to_path(&x), "git/config")),
        None => {
            // Git for Windows turns the backslashes of HOME into slashes for
            // `~/.gitconfig`, not for the XDG file below it.
            if let Some(h) = env.var_bytes("HOME") {
                out.push(under_home(&bytes_to_path(&h), ".config/git/config"));
            }
        }
    }
    if let Some(h) = home {
        out.push(under_home(&h, ".gitconfig"));
    }
    out
}

/// The system file `git config --system` reads and writes:
/// `GIT_CONFIG_SYSTEM`, else [`DEFAULT_SYSTEM_CONFIG`].
/// `GIT_CONFIG_NOSYSTEM` does not matter here.
pub fn system_config_file(env: &dyn Environment) -> PathBuf {
    env.var("GIT_CONFIG_SYSTEM")
        .map(PathBuf::from)
        .unwrap_or_else(default_system_config)
}

/// The one global file `git config --global` writes (and reads):
/// `GIT_CONFIG_GLOBAL`, else `~/.gitconfig`, or the XDG file when only
/// that one exists. `None` when `HOME` is unset (git's
/// `$HOME not set`).
pub fn global_config_file(env: &dyn Environment) -> Option<PathBuf> {
    if let Some(g) = env.var("GIT_CONFIG_GLOBAL") {
        return Some(PathBuf::from(g));
    }
    // Git for Windows turns the backslashes of HOME into slashes.
    let home = env
        .var("HOME")
        .map(|h| rgit_fs::path::to_slash(PathBuf::from(h)))?;
    let user = under_home(&home, ".gitconfig");
    Some(match global_config_paths(env).first() {
        Some(xdg) if *xdg != user && xdg.exists() && !user.exists() => xdg.clone(),
        _ => user,
    })
}

/// Whether the repository whose common directory is `common_dir` keeps
/// per-worktree configuration (`extensions.worktreeConfig` in its
/// `config`), so `config.worktree` is read and written.
pub fn worktree_config_enabled_in(common_dir: &Path) -> bool {
    worktree_config_enabled(&rgit_fs::path::join(common_dir, "config"))
}

/// `git_env_bool`: an unset or unparsable variable is false.
fn env_bool(env: &dyn Environment, name: &str) -> bool {
    env.var_bytes(name)
        .and_then(|v| parse_bool(Some(&v)))
        .unwrap_or(false)
}

/// Repository locations for the local and worktree scopes.
#[derive(Debug, Clone)]
pub struct RepoConfig {
    /// The common directory (holds `config`).
    pub common_dir: PathBuf,
    /// The worktree's git directory (holds `config.worktree`); equal to the
    /// common directory for the main worktree.
    pub git_dir: PathBuf,
    /// Read `config.worktree`: `None` decides from `extensions.worktreeConfig`
    /// in the local file.
    pub worktree_config: Option<bool>,
}

impl RepoConfig {
    /// For a repository whose git directory is `git_dir` (main worktree).
    pub fn new(git_dir: impl Into<PathBuf>) -> Self {
        let git_dir = git_dir.into();
        RepoConfig {
            common_dir: git_dir.clone(),
            git_dir,
            worktree_config: None,
        }
    }
}

/// Which scopes to read; all by default.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScopeFilter {
    /// System scope.
    pub system: bool,
    /// Global scope.
    pub global: bool,
    /// Local scope.
    pub local: bool,
    /// Worktree scope.
    pub worktree: bool,
    /// Command scope.
    pub command: bool,
}

impl Default for ScopeFilter {
    fn default() -> Self {
        ScopeFilter {
            system: true,
            global: true,
            local: true,
            worktree: true,
            command: true,
        }
    }
}

impl ScopeFilter {
    /// Only one scope.
    pub fn only(scope: Scope) -> Self {
        ScopeFilter {
            system: scope == Scope::System,
            global: scope == Scope::Global,
            local: scope == Scope::Local,
            worktree: scope == Scope::Worktree,
            command: scope == Scope::Command,
        }
    }
}

/// Load the full stack (system, global, local, worktree, command line) in
/// git's order into `set`. On error `set` keeps the entries read so far.
pub fn load_standard(
    opts: LoadOptions<'_>,
    repo: Option<&RepoConfig>,
    command_line: &CommandLine,
    filter: ScopeFilter,
    set: &mut ConfigSet,
) -> Result<(), Error> {
    let env = opts.env;
    let mut loader = Loader::new(opts);
    if filter.system {
        if let Some(p) = system_config_path(env) {
            loader.add(file(p, Scope::System, false));
        }
    }
    if filter.global {
        for p in global_config_paths(env) {
            loader.add(file(p, Scope::Global, false));
        }
    }
    if let Some(repo) = repo {
        let local = rgit_fs::path::join(&repo.common_dir, "config");
        let worktree = match repo.worktree_config {
            Some(b) => b,
            None => worktree_config_enabled(&local),
        };
        if filter.local {
            loader.add(file(local, Scope::Local, true));
        }
        if filter.worktree && worktree {
            loader.add(file(
                rgit_fs::path::join(&repo.git_dir, "config.worktree"),
                Scope::Worktree,
                true,
            ));
        }
    }
    if filter.command {
        loader.add(SourceSpec::CommandLine(command_line.clone()));
    }
    loader.load_into(set)
}

fn file(path: PathBuf, scope: Scope, required: bool) -> SourceSpec {
    SourceSpec::File {
        path,
        scope,
        required,
    }
}

/// Whether the local file enables `extensions.worktreeConfig`.
fn worktree_config_enabled(local: &Path) -> bool {
    let Ok(data) = std::fs::read(local) else {
        return false;
    };
    // The variable name cannot be spelled other than literally: most
    // files lack it and are not parsed here (#952).
    const NAME: &[u8] = b"worktreeconfig";
    if !data
        .windows(NAME.len())
        .any(|w| w.eq_ignore_ascii_case(NAME))
    {
        return false;
    }
    crate::set::parse_bytes(&data, crate::Origin::File(local.into()), Scope::Local)
        .ok()
        .and_then(|set| set.bool("extensions.worktreeConfig").ok().flatten())
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::env::MapEnv;

    #[test]
    fn paths() {
        let env = MapEnv::new([("HOME", "/h")]);
        assert_eq!(
            global_config_paths(&env),
            vec![
                PathBuf::from("/h/.config/git/config"),
                PathBuf::from("/h/.gitconfig")
            ]
        );
        let env = MapEnv::new([("HOME", "/h"), ("XDG_CONFIG_HOME", "/x")]);
        assert_eq!(global_config_paths(&env)[0], PathBuf::from("/x/git/config"));
        let env = MapEnv::new([("HOME", "/h"), ("GIT_CONFIG_GLOBAL", "/g")]);
        assert_eq!(global_config_paths(&env), vec![PathBuf::from("/g")]);
        let env = MapEnv::new([("GIT_CONFIG_NOSYSTEM", "1"), ("GIT_CONFIG_SYSTEM", "/s")]);
        assert_eq!(system_config_path(&env), None);
        let env = MapEnv::new([("GIT_CONFIG_SYSTEM", "/s")]);
        assert_eq!(system_config_path(&env), Some(PathBuf::from("/s")));
    }
}
