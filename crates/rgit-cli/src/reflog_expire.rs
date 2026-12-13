// SPDX-License-Identifier: MIT
//! Pruning reflogs for `git reflog expire`/`delete` and automatic
//! maintenance: the rules live in [`rgit_porcelain::reflog`]; this module
//! prints what they report and moves references for `--updateref`.

use std::io::Write;
use std::path::Path;

use rgit_config::ConfigSet;
use rgit_date::DateContext;
use rgit_hash::ObjectId;

use crate::prelude::*;
use crate::repository::Repo;
pub use rgit_porcelain::reflog::{Explicit, Log, Options, Rule, StaleFix, all_logs, tip};

/// The `gc.reflogExpire*` settings ([`rgit_porcelain::reflog::Config`]).
pub struct Config(rgit_porcelain::reflog::Config);

impl std::ops::Deref for Config {
    type Target = rgit_porcelain::reflog::Config;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Config {
    /// Reads the settings; an unparsable value ends the command like git
    /// (`error: ... is not a valid timestamp` and the source).
    pub fn load(config: &ConfigSet, explicit: Explicit, date: &DateContext) -> Result<Config, Die> {
        rgit_porcelain::reflog::Config::load(config, explicit, date)
            .map(Config)
            .map_err(|b| crate::comment::bad_entry(b.entry, &b.message))
    }
}

/// Prunes the entries of the reflog `log.name` (worktree `log.git_dir`)
/// that `rule` selects, and with `stale` those that point to broken
/// commits; `--verbose` lines go to standard output. `false`: the lock of
/// the reference could not be taken (reported, git then exits with 255).
pub fn prune(
    repo: &Repo,
    common_dir: &Path,
    log: &Log,
    rule: Rule,
    o: Options,
    stale: Option<&mut StaleFix>,
) -> Result<bool, Die> {
    let mut out = rgit_fs::stdio::stdout().lock();
    let pruned = rgit_porcelain::reflog::prune(repo, common_dir, log, rule, o, stale, &mut |l| {
        let _ = out.write_all(l);
    });
    let _ = out.flush();
    drop(out);
    if let Some(e) = &pruned.lock_error {
        let line = format!("error: cannot lock ref '{}': {e}", log.name);
        eprintln!(
            "{}",
            crate::argv::permission_notes(&pruned.lock_notes, line)
        );
        return Ok(false);
    }
    if let Some(new) = pruned.update_ref {
        update_ref(repo, log, new);
    }
    Ok(true)
}

/// `--updateref`: points the reference of `log` at `new` without a reflog
/// entry.
fn update_ref(repo: &Repo, log: &Log, new: ObjectId) {
    let store = rgit_porcelain::reflog::log_store(repo, log);
    let objects = crate::refs_support::Objects::open(&repo.setup);
    let mut hooks = crate::refs_support::UpdateHooks::new(&repo.setup, &repo.config, &objects)
        .without_reflogs();
    let mut tx = rgit_refs::Transaction::new(&store);
    let update = rgit_refs::RefUpdate::update(log.name.as_str(), new, None).no_deref(true);
    if tx.push(update).is_ok() {
        let _ = tx.commit(&mut hooks);
    }
}
