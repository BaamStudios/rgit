// SPDX-License-Identifier: MIT
//! Object access for commands: the repository handle of
//! [`rgit_porcelain`] ([`Repo`]: object database with packs and
//! alternates, configuration, replace refs) and the command line's side of
//! opening it: the inputs taken from [`Context`] and the process
//! environment, its diagnostics printed and the process-wide hooks
//! installed.

use std::collections::HashMap;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;

use rgit_config::{ConfigSet, SystemEnv};
use rgit_hash::ObjectId;
use rgit_repo::Setup;

pub use rgit_porcelain::Location;

use crate::{Context, Die};

/// Print diagnostics of the library the way git prints them.
pub fn print_diagnostics(diagnostics: &[rgit_porcelain::Diagnostic]) {
    let mut noted: Vec<std::path::PathBuf> = Vec::new();
    for d in diagnostics {
        if let Some(p) = &d.permission_path {
            crate::argv::permission_notes(std::slice::from_ref(p), String::new());
            noted.push(p.clone());
            continue;
        }
        let text = crate::argv::absolute_lock_paths(&noted, d.to_string());
        if crate::odb_env::already_told(&text) {
            continue;
        }
        crate::argv::errln(&text);
    }
}

/// The command line's error for a configuration that cannot be read: all
/// lines of git's report, the last one fatal.
pub fn config_error(e: &rgit_config::Error) -> Die {
    let mut lines = e.report();
    let last = lines.pop();
    for (level, m) in lines {
        eprintln!("{} {m}", level.prefix());
    }
    match last {
        Some((_, m)) => Die::Fatal(m),
        None => Die::Exit(128),
    }
}

/// The command line's error for an error of the library: its
/// diagnostics printed, then the error as git reports it.
pub fn die(e: rgit_porcelain::Error) -> Die {
    let notes = e.permission_failures().to_vec();
    let (kind, diagnostics) = e.into_parts();
    print_diagnostics(&diagnostics);
    let noted = |d: Die| {
        if notes.is_empty() {
            d
        } else {
            Die::Noted {
                notes: notes.clone(),
                inner: Box::new(d),
            }
        }
    };
    match kind {
        rgit_porcelain::ErrorKind::Setup(e) => crate::repo::die(e),
        rgit_porcelain::ErrorKind::Config(e) => config_error(&e),
        rgit_porcelain::ErrorKind::Fatal(m) => noted(Die::Fatal(m)),
        other => Die::Fatal(rgit_porcelain::Error::new(other).to_string()),
    }
}

impl From<rgit_porcelain::Error> for Die {
    fn from(e: rgit_porcelain::Error) -> Die {
        die(e)
    }
}

/// What [`Repo::open`] passes to [`rgit_porcelain::Repo::open`]: the
/// process environment, the `-c` settings, `--no-replace-objects` and what
/// hooks inherit.
pub fn open_options<'a>(ctx: &Context, env: &'a SystemEnv) -> rgit_porcelain::OpenOptions<'a> {
    let opts = rgit_porcelain::OpenOptions::new(env)
        .config_overrides(crate::repo::command_line(ctx))
        .replace_refs(!ctx.no_replace_objects && !crate::replace_objects::disabled())
        .hook_context(crate::hooks::hook_context(ctx))
        .reuse_packs(&crate::odb_env::known_packs);
    match &ctx.shared_objects {
        Some(shared) => opts.shared_objects(shared.clone()),
        None => opts,
    }
}

/// A repository opened for object access: the library's handle
/// ([`rgit_porcelain::Repo`], reached through `Deref`) opened the command
/// line's way, with the methods that end the command like git does.
pub struct Repo {
    inner: rgit_porcelain::Repo,
}

impl Deref for Repo {
    type Target = rgit_porcelain::Repo;

    fn deref(&self) -> &rgit_porcelain::Repo {
        &self.inner
    }
}

impl DerefMut for Repo {
    fn deref_mut(&mut self) -> &mut rgit_porcelain::Repo {
        &mut self.inner
    }
}

impl Repo {
    /// Open the object database of a set-up repository:
    /// [`rgit_porcelain::Repo::open`] with [`open_options`], its
    /// diagnostics printed, its object database given the command line's
    /// error sink and lazy fetcher ([`crate::odb_env::prepare`]), and the
    /// repository watched for index writes
    /// (`post-index-change`, [`crate::hooks::watch_index`]).
    pub fn open(ctx: &Context, setup: Setup) -> Result<Repo, Die> {
        let env = SystemEnv::default();
        // With the facts `includeIf "gitdir:"` and `"onbranch:"` test.
        let config = crate::repo::load_config_with_facts(ctx, &setup, false)
            .map_err(|e| config_error(&e))?;
        // The child environment of the hooks (computed below) asks about
        // `pager.<cmd>`: for the repository of the current directory it is
        // answered from this configuration instead of reading it again.
        if std::env::current_dir().is_ok_and(|d| d == setup.cwd) {
            crate::pager::seed_for_children(ctx, &config);
        }
        let mut inner =
            rgit_porcelain::Repo::open_with_config(setup, config, &open_options(ctx, &env))
                .map_err(die)?;
        print_diagnostics(&inner.take_diagnostics());
        if let Some(odb) = inner.odb_mut() {
            crate::odb_env::prepare(odb);
        }
        let repo = Repo { inner };
        crate::hooks::watch_index(&repo);
        Ok(repo)
    }

    /// `core.maxTreeDepth` of this repository, see [`max_tree_depth`].
    pub fn max_tree_depth(&self) -> Result<i64, Die> {
        max_tree_depth(&self.config)
    }

    /// The replacement of `oid` (following chains), or `oid` itself.
    /// A chain that is too long or loops ends the command, as in git.
    pub fn replaced(&mut self, oid: &ObjectId) -> ObjectId {
        match self.inner.try_replaced(oid) {
            Ok(id) => id,
            Err(e) => crate::convert::die_now(&e.to_string()),
        }
    }

    /// [`rgit_porcelain::Repo::replacements`] as an owned value, for
    /// lookups without a mutable repository.
    pub fn replacement_lookup(&mut self) -> Replacements {
        Replacements(self.replacements().clone())
    }

    /// Read the legacy graft file now, if there is one (printing its
    /// deprecation hint), as git does when a command parses commits.
    pub fn read_grafts(&self) {
        crate::grafts::Lazy::new(&self.setup.common_dir, self.hash, &self.config).touch();
    }
}

/// Load the configuration (system, global, local, worktree, command line).
pub fn load_config(ctx: &Context, setup: Option<&Setup>) -> Result<ConfigSet, Die> {
    match setup {
        // With the facts `includeIf "gitdir:"` and `"onbranch:"` test.
        Some(setup) => crate::repo::load_config_with_facts(ctx, setup, false),
        None => {
            let env = SystemEnv::default();
            rgit_porcelain::load_config(&env, &crate::repo::command_line(ctx), None)
        }
    }
    .map_err(|e| config_error(&e))
}

/// `true`/`yes`/`on`/`1` (git's environment boolean), with a default.
pub fn env_bool(name: &str, default: bool) -> bool {
    match std::env::var(name) {
        Ok(v) => match v.to_ascii_lowercase().as_str() {
            "true" | "yes" | "on" | "1" => true,
            "false" | "no" | "off" | "0" | "" => false,
            _ => default,
        },
        Err(_) => default,
    }
}

/// `core.maxTreeDepth`: how deep below the tree it starts from a
/// recursive tree walk may go (2048 by default).
pub fn max_tree_depth(config: &ConfigSet) -> Result<i64, Die> {
    Ok(config
        .int("core.maxtreedepth")
        .map_err(|e| Die::from_error(&e))?
        .unwrap_or(2048))
}

/// The objects directory of a repository (`GIT_OBJECT_DIRECTORY` or
/// `<common dir>/objects`).
pub fn objects_dir(setup: &Setup) -> PathBuf {
    crate::odb_env::objects_dir(&setup.common_dir)
}

/// Replace refs: object to replacement.
#[derive(Debug, Clone, Default)]
pub struct Replacements(HashMap<ObjectId, ObjectId>);

impl Replacements {
    /// The replacement of `oid` (following chains), or `oid` itself.
    pub fn get(&self, oid: &ObjectId) -> ObjectId {
        chain(&self.0, oid)
    }
}

fn chain(map: &HashMap<ObjectId, ObjectId>, oid: &ObjectId) -> ObjectId {
    match rgit_odb::follow_replacements(map, oid) {
        Ok(id) => id,
        Err(e) => crate::convert::die_now(&e.to_string()),
    }
}
