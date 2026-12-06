// SPDX-License-Identifier: MIT
//! Writing references: the configured reference store and the hooks of a
//! reference transaction (object checks, reflog entries, the
//! `reference-transaction` hook). Moved from the command line's
//! `refs_support` (ADR 0005, step 8, #730).

use std::collections::HashSet;

use rgit_config::{ConfigSet, Environment};
use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_refs::files::{FilesOptions, FilesStore};
use rgit_refs::reflog::{Committer, FilesReflog, ReflogWriter};
use rgit_refs::reftable::stack::ReftableOptions;
use rgit_refs::{HookState, LogAllRefUpdates, RefStore};
use rgit_repo::Setup;

/// `core.sharedRepository` (default `umask`; a bad value counts as the
/// default here, the config reader reports it elsewhere).
pub fn shared_repository(config: &ConfigSet) -> rgit_fs::SharedRepository {
    config
        .string("core.sharedrepository")
        .ok()
        .flatten()
        .and_then(|v| rgit_fs::SharedRepository::parse(&v.to_string()).ok())
        .unwrap_or_default()
}

/// How reference files are flushed: the `core.fsyncMethod` when
/// `core.fsync` includes `reference` (not by default). Bad values are
/// reported where the object store reads the same settings.
fn reference_fsync(config: &ConfigSet) -> Option<rgit_fs::FsyncMethod> {
    let mut ignored = Vec::new();
    let mut components = rgit_fs::FsyncComponents::PLATFORM_DEFAULT;
    for entry in config.get_all("core.fsync") {
        if let Ok(v) = entry.string() {
            components = rgit_odb::parse_fsync(&String::from_utf8_lossy(v), &mut ignored);
        }
    }
    if !components.contains(rgit_fs::FsyncComponents::REFERENCE) {
        return None;
    }
    let method = config
        .string("core.fsyncmethod")
        .ok()
        .flatten()
        .and_then(|v| rgit_fs::FsyncMethod::from_name(&String::from_utf8_lossy(v)))
        .unwrap_or_default();
    Some(method)
}

/// The `reftable.*` settings on top of `base`. A value outside of the
/// format's limits is an error (git checks them when it opens the
/// reference store); the text is git's message.
fn reftable_options(config: &ConfigSet, base: ReftableOptions) -> Result<ReftableOptions, String> {
    use crate::messages::refs as msg;
    let mut o = base;
    if let Ok(Some(n)) = config.int("reftable.blocksize") {
        if n > i64::from(rgit_refs::reftable::writer::MAX_BLOCK_SIZE) {
            return Err(msg::REFTABLE_BLOCK_SIZE_TOO_LARGE.to_owned());
        }
        if n > 0 {
            o.block_size = n as u32;
        }
    }
    if let Ok(Some(n)) = config.int("reftable.restartinterval") {
        if n > i64::from(u16::MAX) {
            return Err(msg::REFTABLE_RESTART_INTERVAL_TOO_LARGE.to_owned());
        }
        if n > 0 {
            o.restart_interval = n as u16;
        }
    }
    if let Ok(Some(b)) = config.bool("reftable.indexobjects") {
        o.index_objects = b;
    }
    if let Ok(Some(n)) = config.int("reftable.geometricfactor") {
        if n > 0 {
            o.geometric_factor = n.min(255) as u8;
        }
    }
    if let Ok(Some(ms)) = config.int("reftable.locktimeout") {
        o.lock_timeout = rgit_fs::Timeout::from_millis(ms);
    }
    Ok(o)
}

/// The reference store of the repository of `setup` with the settings of
/// `config`: `core.logAllRefUpdates`, `core.sharedRepository`,
/// `core.ignoreCase`, `core.fsync`, the lock timeouts and, for a reftable
/// repository, `reftable.*` on top of `reftable_base`.
///
/// # Errors
/// git's message for a `reftable.*` value outside of the format's limits.
pub fn ref_store(
    setup: &Setup,
    config: &ConfigSet,
    reftable_base: ReftableOptions,
) -> Result<FilesStore, String> {
    let mut options = FilesOptions::default();
    let log_all = config
        .string("core.logallrefupdates")
        .ok()
        .flatten()
        .and_then(|v| LogAllRefUpdates::parse(&v.to_string()));
    options.shared = shared_repository(config);
    options.log_all_ref_updates = match log_all {
        Some(v) => v,
        None if setup.is_bare() => LogAllRefUpdates::False,
        None => LogAllRefUpdates::True,
    };
    options.ignore_case = config
        .bool("core.ignorecase")
        .ok()
        .flatten()
        .unwrap_or(false);
    options.fsync = reference_fsync(config);
    if let Ok(Some(ms)) = config.int("core.packedrefstimeout") {
        options.packed_refs_timeout = rgit_fs::Timeout::from_millis(ms);
    }
    if let Ok(Some(ms)) = config.int("core.filesreflocktimeout") {
        options.ref_lock_timeout = rgit_fs::Timeout::from_millis(ms);
    }
    if setup.format.ref_storage == rgit_repo::RefStorage::Reftable {
        options.reftable = Some(reftable_options(config, reftable_base)?);
    }
    Ok(FilesStore::with_options(
        setup.common_dir.clone(),
        setup.format.object_format,
        options,
    )
    .with_worktree(setup.git_dir.clone()))
}

/// The reflog writer of the repository of `setup`: entries by the
/// committer `config` and `env` name (`user.name`, `GIT_COMMITTER_*`),
/// dated now (or `GIT_COMMITTER_DATE`). `None` when no committer identity
/// can be made; then no entries are written.
pub fn reflog_writer(
    setup: &Setup,
    config: &ConfigSet,
    env: &dyn Environment,
) -> Option<ReflogWriter> {
    let committer = rgit_ident::IdentConfig::from_config(config)
        .ok()
        .and_then(|ic| {
            rgit_ident::Resolver::new(&ic, env)
                .ident(rgit_ident::Role::Committer, rgit_ident::Strictness::Lenient)
                .ok()
        })
        .map(|id| Committer::new(&id.name, &id.email, id.time, id.tz))?;
    let logs = FilesReflog::new(
        setup.git_dir.clone(),
        setup.common_dir.clone(),
        setup.format.object_format,
    )
    .with_shared(shared_repository(config));
    Some(ReflogWriter::new(logs, committer))
}

/// What the hooks of a transaction need to know about objects.
pub trait ObjectInfo {
    /// The type of object `id`; `None` if it does not exist.
    fn kind(&self, id: &ObjectId) -> Option<ObjectKind>;
    /// The object a tag `id` finally points to (`id` itself for other
    /// objects); `None` if it cannot be read.
    fn peel_tag(&self, id: &ObjectId) -> Option<ObjectId>;
}

/// Runs the `reference-transaction` hook for one phase: the phase and the
/// `<old> <new> <refname>` lines for its standard input. `Ok(false)` when
/// the hook failed, `Err` with a message when it could not be run.
pub type TransactionHook<'a> = Box<dyn FnMut(HookState, &[u8]) -> Result<bool, String> + 'a>;

/// Hooks for reference updates: object checks, and reflog entries through
/// a [`ReflogWriter`] (#30).
pub struct UpdateHooks<'a, O: ObjectInfo + ?Sized> {
    objects: &'a O,
    writer: Option<ReflogWriter>,
    store: FilesStore,
    /// References that become symbolic: their entry is written even when
    /// the resolved value stays the same.
    symbolic: HashSet<String>,
    /// Runs the `reference-transaction` hook when set
    /// ([`UpdateHooks::with_transaction_hook`]).
    transaction_hook: Option<TransactionHook<'a>>,
}

impl<O: ObjectInfo + ?Sized> std::fmt::Debug for UpdateHooks<'_, O> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UpdateHooks")
            .field("writer", &self.writer)
            .field("symbolic", &self.symbolic)
            .finish_non_exhaustive()
    }
}

impl<'a, O: ObjectInfo + ?Sized> UpdateHooks<'a, O> {
    /// Hooks that check objects in `objects`, write reflog entries with
    /// `writer` (none when `None`) and compare with the values in `store`.
    pub fn new(objects: &'a O, store: FilesStore, writer: Option<ReflogWriter>) -> Self {
        UpdateHooks {
            objects,
            writer,
            store,
            symbolic: HashSet::new(),
            transaction_hook: None,
        }
    }

    /// Also run the `reference-transaction` hook (githooks(5)): once per
    /// phase with `<old> <new> <refname>` lines on its standard input; a
    /// failure in the `prepared` phase aborts the transaction.
    #[must_use]
    pub fn with_transaction_hook(mut self, hook: Option<TransactionHook<'a>>) -> Self {
        self.transaction_hook = hook;
        self
    }

    /// Hooks that write no reflog entries (the caller writes them with
    /// [`UpdateHooks::log`]).
    #[must_use]
    pub fn without_reflogs(mut self) -> Self {
        self.writer = None;
        self
    }

    /// Who makes the updates (for reflog entries written elsewhere).
    pub fn committer(&self) -> Option<&Committer> {
        self.writer.as_ref().map(|w| &w.committer)
    }

    /// The reflog files.
    pub fn reflogs(&self) -> Option<&FilesReflog> {
        self.writer.as_ref().map(|w| &w.store)
    }

    /// Appends `<old> <new> <committer>\t<message>` to the log of `name`;
    /// with `create`, a missing log is created.
    pub fn log(&self, name: &str, old: ObjectId, new: ObjectId, message: &str, create: bool) {
        if let Some(w) = &self.writer {
            let _ = w.store.log_update(
                name,
                old,
                new,
                &w.committer,
                &rgit_bstr::to_bytes(message),
                create,
            );
        }
    }

    /// Notes that `name` is made a symbolic reference.
    pub fn mark_symbolic(&mut self, name: &str) {
        self.symbolic.insert(name.to_owned());
    }
}

impl<O: ObjectInfo + ?Sized> rgit_refs::RefHooks for UpdateHooks<'_, O> {
    fn check_object(&mut self, name: &str, oid: &ObjectId) -> Result<(), String> {
        match self.objects.kind(oid) {
            None => Err(rgit_refs::messages::nonexistent_object(name, oid)),
            Some(k) if k != ObjectKind::Commit && name.starts_with("refs/heads/") => {
                Err(rgit_refs::messages::non_commit_on_branch(oid, name))
            }
            Some(_) => Ok(()),
        }
    }

    fn reflog_append(&mut self, update: &rgit_refs::ReflogUpdate) -> Result<(), String> {
        // A symbolic update to a dangling target, or a dangling reference
        // that stays dangling, gets no entry.
        if update.new.is_null() && (update.old.is_null() || self.symbolic.contains(&update.name)) {
            return Ok(());
        }
        // An unchanged value is not rewritten, so it gets no entry.
        if update.old == update.new
            && !self.symbolic.contains(&update.name)
            && matches!(self.store.read_raw(&update.name), Ok(Some(rgit_refs::Target::Object(o))) if o == update.old)
        {
            return Ok(());
        }
        match &mut self.writer {
            Some(w) => rgit_refs::RefHooks::reflog_append(w, update),
            None => Ok(()),
        }
    }

    fn reflog_delete(&mut self, name: &str) {
        if let Some(w) = &mut self.writer {
            rgit_refs::RefHooks::reflog_delete(w, name);
        }
    }

    fn peel(&mut self, oid: &ObjectId) -> Option<ObjectId> {
        self.objects.peel_tag(oid)
    }

    fn reference_transaction(
        &mut self,
        state: HookState,
        updates: &[(String, String, String)],
    ) -> Result<(), String> {
        let Some(hook) = &mut self.transaction_hook else {
            return Ok(());
        };
        if updates.is_empty() {
            return Ok(());
        }
        let mut input = Vec::new();
        for (old, new, name) in updates {
            input.extend_from_slice(format!("{old} {new} {name}\n").as_bytes());
        }
        let ok = hook(state, &input)?;
        let can_abort = matches!(state, HookState::Preparing | HookState::Prepared);
        if can_abort && !ok {
            return Err(crate::messages::transaction_aborted_by_hook(state.as_str()));
        }
        Ok(())
    }
}
