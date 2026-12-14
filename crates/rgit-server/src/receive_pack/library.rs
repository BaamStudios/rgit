// SPDX-License-Identifier: MIT
//! A receive-pack [`Backend`] that works in-process: no child process is
//! started (no `index-pack`, `unpack-objects`, `rev-list`, hook scripts).
//! The hooks are [`ReceiveHooks`] callbacks of the embedding program; the
//! command line's backend runs hook scripts instead and uses the same
//! protocol code ([`serve`](super::serve)).
//!
//! The backend serves one push. It takes what it needs as explicit inputs
//! (the object directory, a [`RefStore`], hooks); several backends can work
//! on the same repository at once: each push has its own quarantine
//! directory and its own object database over it, and references change
//! only through the transactions of the [`RefStore`].
//!
//! What a library push does not do: `proc-receive`, `receive.denyCurrentBranch
//! =updateInstead` (the push is refused), push certificates, `receive.autogc`
//! and `receive.updateServerInfo` (the embedding program runs maintenance when
//! it likes; see [`Backend::after_push`]).

use std::collections::HashSet;
use std::io::Read;
use std::path::PathBuf;

use rgit_hash::{HashKind, ObjectId};
use rgit_ingest::{PackSettings, Quarantine};
use rgit_odb::{LooseOptions, ObjectDatabase, ObjectDirs};
use rgit_refs::{NoHooks, RefHooks, RefStore};

use super::ingest::{IngestEnv, ingest};
use super::messages as m;
use super::refs::{self, RefsView};
use super::{Backend, HookCall, IngestOptions, RefChange, RefFailure, Sink};

/// One reference a push changes, as the hooks see it. The null id stands
/// for "does not exist": `old` of a creation, `new` of a deletion.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookUpdate {
    /// The reference name as the client sent it.
    pub name: String,
    /// The value before the push.
    pub old: ObjectId,
    /// The value after the push.
    pub new: ObjectId,
}

/// The answer of a hook that can refuse.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookVerdict {
    /// Go on.
    Accept,
    /// Refuse (the hook explains why with [`HookContext::message`]).
    Refuse,
}

/// What a hook can see and say.
pub struct HookContext<'a> {
    /// The push options the client sent (`git push -o`), empty without
    /// the capability.
    pub push_options: &'a [String],
    /// The objects of the push: while the push is still in quarantine
    /// (`pre-receive`, `update`) the new objects are in it, afterwards they
    /// are in the repository.
    pub objects: &'a ObjectDatabase,
    sink: &'a dyn Sink,
}

impl HookContext<'_> {
    /// Sends a line to the pushing user (shown as `remote: <text>`).
    pub fn message(&self, text: &str) {
        self.sink.write(format!("{text}\n").as_bytes());
    }
}

/// The hooks of a push, as callbacks. Every method accepts by default.
///
/// They run on the thread that serves the push, in the order of
/// `githooks(5)`: `pre_receive`, then for each reference `update`, then
/// after the references changed `post_receive` and `post_update`.
pub trait ReceiveHooks: Sync {
    /// `pre-receive`: all updates of the push, before anything is stored
    /// permanently. Refusing refuses the whole push (the quarantine is
    /// removed).
    fn pre_receive(&self, ctx: &HookContext<'_>, updates: &[HookUpdate]) -> HookVerdict {
        let _ = (ctx, updates);
        HookVerdict::Accept
    }

    /// `update`: one reference, before it changes. Refusing refuses this
    /// reference only (all of them with an atomic push).
    fn update(&self, ctx: &HookContext<'_>, update: &HookUpdate) -> HookVerdict {
        let _ = (ctx, update);
        HookVerdict::Accept
    }

    /// `post-receive`: the references that changed, after the transaction
    /// and the status report's decision (the report is sent after it).
    fn post_receive(&self, ctx: &HookContext<'_>, updates: &[HookUpdate]) {
        let _ = (ctx, updates);
    }

    /// `post-update`: the names of the references that changed.
    fn post_update(&self, ctx: &HookContext<'_>, names: &[String]) {
        let _ = (ctx, names);
    }
}

/// Hooks that accept everything.
#[derive(Clone, Copy, Debug, Default)]
pub struct AcceptAll;

impl ReceiveHooks for AcceptAll {}

/// What [`LibraryBackend`] needs to know about the repository.
#[derive(Clone, Debug)]
pub struct LibraryConfig {
    /// The common git directory (where `shallow` lives).
    pub git_dir: PathBuf,
    /// The repository's `objects` directory.
    pub objects_dir: PathBuf,
    /// The repository's hash algorithm.
    pub hash: HashKind,
    /// Whether the repository is bare (a non-bare one refuses pushes to
    /// the checked-out branch, as `receive.denyCurrentBranch` says).
    pub bare: bool,
    /// How loose objects are written.
    pub loose: LooseOptions,
    /// How a received pack is indexed.
    pub pack: PackSettings,
}

/// Makes the hooks of one reference transaction (reflog entries, object
/// checks, the `reference-transaction` hook).
pub type RefHooksFactory<'a> = Box<dyn Fn() -> Box<dyn RefHooks + 'a> + Send + Sync + 'a>;

/// The in-process backend of one push. See the module documentation.
pub struct LibraryBackend<'a> {
    cfg: LibraryConfig,
    store: &'a dyn RefStore,
    hooks: &'a dyn ReceiveHooks,
    ref_hooks: RefHooksFactory<'a>,
    quarantine: Option<Quarantine>,
    /// The database of the push: quarantine and repository, or the
    /// repository alone.
    odb: Option<ObjectDatabase>,
    /// The name of the `.keep` file in the quarantine.
    keep_name: Option<String>,
    /// The `.keep` file after the objects moved.
    keep_file: Option<PathBuf>,
    /// The client's shallow commits that are new to us.
    shallow_roots: Vec<ObjectId>,
}

impl<'a> LibraryBackend<'a> {
    /// A backend for one push into the repository `cfg` describes, with
    /// references in `store` and the callbacks `hooks`.
    pub fn new(
        cfg: LibraryConfig,
        store: &'a dyn RefStore,
        hooks: &'a dyn ReceiveHooks,
    ) -> LibraryBackend<'a> {
        LibraryBackend {
            cfg,
            store,
            hooks,
            ref_hooks: Box::new(|| Box::new(NoHooks)),
            quarantine: None,
            odb: None,
            keep_name: None,
            keep_file: None,
            shallow_roots: Vec::new(),
        }
    }

    /// Sets the factory of the hooks of reference transactions (reflog
    /// entries, object checks). Without it references change without
    /// reflog entries.
    #[must_use]
    pub fn with_ref_hooks(mut self, factory: RefHooksFactory<'a>) -> LibraryBackend<'a> {
        self.ref_hooks = factory;
        self
    }

    fn view(&self) -> RefsView<'a> {
        RefsView(self.store)
    }

    /// The objects as the push sees them.
    fn odb(&mut self) -> &ObjectDatabase {
        if self.odb.is_none() {
            let db = match &self.quarantine {
                Some(q) => q.open(),
                None => ObjectDatabase::open_with_packs(
                    &self.cfg.objects_dir,
                    self.cfg.hash,
                    self.cfg.loose.clone(),
                    &ObjectDirs::default(),
                ),
            };
            self.odb = Some(db);
        }
        self.odb.as_ref().expect("opened above")
    }

    /// The repository's shallow commits and the client's.
    fn all_shallow(&mut self) -> HashSet<ObjectId> {
        let mut all: HashSet<ObjectId> = self.shallow().into_iter().collect();
        all.extend(self.shallow_roots.iter().copied());
        all
    }

    /// The values of every reference (`--all`).
    fn known_tips(&self) -> Vec<ObjectId> {
        let view = self.view();
        let mut known: Vec<ObjectId> = view.list("refs/").into_iter().map(|(_, id)| id).collect();
        known.extend(view.resolve("HEAD"));
        known
    }

    fn remove_keep(&mut self) {
        if let Some(k) = self.keep_file.take() {
            let _ = std::fs::remove_file(k);
        }
    }
}

impl Drop for LibraryBackend<'_> {
    fn drop(&mut self) {
        self.remove_keep();
    }
}

/// `(old, new, name)` per line of the hook input.
fn parse_updates(hash: HashKind, input: &[u8]) -> Vec<HookUpdate> {
    String::from_utf8_lossy(input)
        .lines()
        .filter_map(|line| {
            let mut parts = line.splitn(3, ' ');
            let old = ObjectId::from_hex(hash, parts.next()?.as_bytes()).ok()?;
            let new = ObjectId::from_hex(hash, parts.next()?.as_bytes()).ok()?;
            Some(HookUpdate {
                name: parts.next()?.to_string(),
                old,
                new,
            })
        })
        .collect()
}

/// The push options of the environment a hook call carries.
fn push_options(env: &[(String, String)]) -> Vec<String> {
    let count = env
        .iter()
        .find(|(k, _)| k == "GIT_PUSH_OPTION_COUNT")
        .and_then(|(_, v)| v.parse::<usize>().ok())
        .unwrap_or(0);
    (0..count)
        .filter_map(|i| {
            let key = format!("GIT_PUSH_OPTION_{i}");
            env.iter().find(|(k, _)| *k == key).map(|(_, v)| v.clone())
        })
        .collect()
}

impl Backend for LibraryBackend<'_> {
    fn hash_kind(&self) -> HashKind {
        self.cfg.hash
    }

    fn refs(&mut self) -> Vec<(String, ObjectId)> {
        self.view().list("refs/")
    }

    fn ref_exists(&mut self, full: &str) -> bool {
        full.starts_with("refs/") && self.view().resolve(full).is_some()
    }

    fn shallow(&mut self) -> Vec<ObjectId> {
        let hash = self.cfg.hash;
        let Ok(data) = std::fs::read(self.cfg.git_dir.join("shallow")) else {
            return Vec::new();
        };
        data.split(|&b| b == b'\n')
            .filter_map(|l| ObjectId::from_hex(hash, l).ok())
            .collect()
    }

    fn set_shallow_roots(&mut self, roots: &[ObjectId]) {
        self.shallow_roots = roots.to_vec();
    }

    fn shallow_roots_of(&mut self, tip: &ObjectId, roots: &[ObjectId]) -> Vec<ObjectId> {
        let known = self.known_tips();
        let shallow = self.all_shallow();
        let odb = self.odb();
        let Ok(listed) = rgit_ingest::unreached(odb, &[*tip], &known, &shallow) else {
            return Vec::new();
        };
        let listed: HashSet<ObjectId> = listed.into_iter().collect();
        roots
            .iter()
            .filter(|r| listed.contains(r))
            .copied()
            .collect()
    }

    fn add_shallow(&mut self, roots: &[ObjectId]) {
        let path = self.cfg.git_dir.join("shallow");
        let mut all: std::collections::BTreeSet<ObjectId> = self.shallow().into_iter().collect();
        all.extend(roots.iter().copied());
        if all.is_empty() {
            return;
        }
        let text: String = all.iter().map(|id| format!("{}\n", id.to_hex())).collect();
        // Through `shallow.lock`, with the permissions `core.sharedRepository`
        // asks for.
        let options = rgit_fs::LockOptions::new(self.cfg.pack.shared);
        if let Ok(mut lock) = rgit_fs::LockFile::acquire(&path, &options) {
            use std::io::Write as _;
            if lock.write_all(text.as_bytes()).is_ok() {
                let _ = lock.commit();
            }
        }
    }

    fn is_bare(&self) -> bool {
        self.cfg.bare
    }

    fn symref_target(&mut self, name: &str) -> Option<String> {
        self.view().symref_target(name)
    }

    fn head_branch(&mut self) -> Option<String> {
        self.view().head_target()
    }

    fn checked_out(&mut self, name: &str) -> Option<String> {
        let head = self.head_branch();
        refs::checked_out(&self.cfg.git_dir, self.cfg.bare, head.as_deref(), name)
    }

    fn has_object(&mut self, oid: &ObjectId) -> bool {
        self.odb().contains(oid)
    }

    fn is_ancestor(&mut self, ancestor: &ObjectId, descendant: &ObjectId) -> bool {
        let shallow = self.all_shallow();
        let odb = self.odb();
        rgit_ingest::unreached(odb, &[*ancestor], &[*descendant], &shallow)
            .is_ok_and(|c| c.is_empty())
    }

    fn ingest(
        &mut self,
        input: &mut dyn Read,
        opts: &IngestOptions,
        sink: &dyn Sink,
    ) -> Result<(), String> {
        if self.quarantine.is_none() {
            self.quarantine = Some(Quarantine::create(
                &self.cfg.objects_dir,
                self.cfg.hash,
                self.cfg.loose.clone(),
            )?);
        }
        // The database over the quarantine, before and after the pack.
        self.odb = None;
        let shallow = self.all_shallow();
        let odb = self.quarantine.as_ref().expect("created above").open();
        let label = format!("receive-pack {} (library)", std::process::id());
        let env = IngestEnv {
            quarantine: self.quarantine.as_ref().expect("created above"),
            odb: &odb,
            pack: &self.cfg.pack,
            shallow,
            fix_thin: true,
            keep_label: &label,
            cancel: opts.cancel.as_ref(),
        };
        let result = ingest(input, opts, &env, sink);
        // Reopen: the pack is there now.
        self.odb = None;
        self.keep_name = result?;
        Ok(())
    }

    fn is_connected(&mut self, tips: &[ObjectId], _sink: &dyn Sink) -> bool {
        let known = self.known_tips();
        let shallow = self.all_shallow();
        let odb = self.odb();
        rgit_ingest::check_connected(odb, tips, &known, &shallow).is_ok()
    }

    fn run_hook(&mut self, name: &str, call: &HookCall<'_>, sink: &dyn Sink) -> Option<i32> {
        let hash = self.cfg.hash;
        let options = push_options(&call.env);
        let hooks = self.hooks;
        let odb = self.odb();
        let ctx = HookContext {
            push_options: &options,
            objects: odb,
            sink,
        };
        let verdict = |v: HookVerdict| Some(i32::from(v == HookVerdict::Refuse));
        match name {
            "pre-receive" => {
                let updates = parse_updates(hash, call.stdin.unwrap_or_default());
                verdict(hooks.pre_receive(&ctx, &updates))
            }
            "update" => {
                let [name, old, new] = call.args.as_slice() else {
                    return None;
                };
                let update = HookUpdate {
                    name: name.clone(),
                    old: ObjectId::from_hex(hash, old.as_bytes()).ok()?,
                    new: ObjectId::from_hex(hash, new.as_bytes()).ok()?,
                };
                verdict(hooks.update(&ctx, &update))
            }
            "post-receive" => {
                let updates = parse_updates(hash, call.stdin.unwrap_or_default());
                hooks.post_receive(&ctx, &updates);
                Some(0)
            }
            "post-update" => {
                hooks.post_update(&ctx, &call.args);
                Some(0)
            }
            _ => None,
        }
    }

    fn migrate_quarantine(&mut self) -> Result<(), String> {
        let Some(q) = self.quarantine.take() else {
            return Ok(());
        };
        self.odb = None;
        q.migrate()?;
        if let Some(name) = self.keep_name.take() {
            self.keep_file = Some(self.cfg.objects_dir.join("pack").join(name));
        }
        Ok(())
    }

    fn discard_quarantine(&mut self) {
        self.odb = None;
        self.quarantine = None;
        self.keep_name = None;
        self.keep_file = None;
    }

    fn update_refs(
        &mut self,
        changes: &[RefChange],
        atomic: bool,
    ) -> Result<Vec<Result<(), RefFailure>>, String> {
        let factory = &self.ref_hooks;
        let mut make = || factory();
        refs::update_refs(self.store, self.cfg.hash, &mut make, changes, atomic)
    }

    fn update_worktree(
        &mut self,
        _worktree: &str,
        _new: &ObjectId,
        _env: &[(String, String)],
        _sink: &dyn Sink,
    ) -> Result<(), String> {
        Err(m::REASON_UPDATE_INSTEAD_UNSUPPORTED.to_string())
    }

    fn after_push(&mut self, _auto_gc: bool, _update_server_info: bool, _sink: &dyn Sink) {
        self.remove_keep();
    }
}
