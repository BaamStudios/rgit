// SPDX-License-Identifier: MIT
//! Shared glue for the reference commands (`update-ref`, `show-ref`,
//! `for-each-ref`, `pack-refs`): the reference store with its settings,
//! object lookups over loose objects and packs, unique abbreviations and a
//! object names through the revision parser.

use std::path::Path;

use rgit_config::{ConfigSet, SystemEnv};
use rgit_hash::{HashKind, ObjectId, Prefix};
use rgit_object::ObjectKind;
use rgit_odb::{LooseOptions, LooseStore};
use rgit_pack::{DeltaBaseCache, PackSet};
use rgit_refs::files::FilesStore;
use rgit_refs::reflog::{Committer, FilesReflog};
use rgit_repo::Setup;

use crate::Context;
use crate::revisions;
use rgit_revwalk::revision::{
    Flags, Options as RevOptions, Repo, Resolver, WorkTreeInfo, WorkTreeLookup,
};

/// The configuration of the repository (all standard scopes, with the
/// repository facts for `includeIf`).
pub fn load_config(ctx: &Context, setup: &Setup) -> Result<ConfigSet, crate::Die> {
    revisions::load_config(ctx, setup)
}

/// `core.sharedRepository` (default `umask`; a bad value counts as the
/// default here, the config reader reports it elsewhere).
pub fn shared_repository(config: &ConfigSet) -> rgit_fs::SharedRepository {
    rgit_porcelain::ref_update::shared_repository(config)
}

/// The files reference store of the repository, with
/// `core.logAllRefUpdates` from the configuration. Values of
/// `reftable.*` outside of the format's limits end the command, as in
/// git, which checks them when it opens the reference store.
pub fn ref_store(setup: &Setup, config: &ConfigSet) -> FilesStore {
    match rgit_porcelain::ref_update::ref_store(setup, config, reftable_defaults()) {
        Ok(store) => store,
        Err(text) => {
            eprintln!("fatal: {text}");
            rgit_fs::exit(128);
        }
    }
}

/// The default reftable settings of this process: compaction switched
/// off by `GIT_TEST_REFTABLE_AUTOCOMPACTION` (the switch of git's test
/// suite; anything but a false value leaves it on).
fn reftable_defaults() -> rgit_refs::reftable::stack::ReftableOptions {
    let mut o = rgit_refs::reftable::stack::ReftableOptions::default();
    if let Some(v) = std::env::var_os("GIT_TEST_REFTABLE_AUTOCOMPACTION") {
        let v = v.to_string_lossy().to_ascii_lowercase();
        if matches!(v.as_str(), "false" | "no" | "off" | "0") {
            o.auto_compact = false;
        }
    }
    o
}

/// Makes every reftable stack of this process start with
/// [`reftable_defaults`], so that the test switch applies also to stacks
/// written before a reference store with the configuration is opened.
pub fn init_reftable_defaults() {
    let o = reftable_defaults();
    if o != rgit_refs::reftable::stack::ReftableOptions::default() {
        rgit_refs::reftable::stack::set_initial_options(Some(o));
    }
}

/// The packs and loose objects of one object directory.
struct Layer {
    packs: PackSet,
    loose: LooseStore,
}

/// Loose objects plus packs of the repository, then those of its
/// alternates (`objects/info/alternates`, recursively, and
/// `$GIT_ALTERNATE_OBJECT_DIRECTORIES`).
pub struct Objects {
    layers: Vec<Layer>,
    hash: HashKind,
    /// Replace refs followed by [`Objects::read`], see
    /// [`Objects::use_replace_refs`].
    replace: std::collections::HashMap<ObjectId, ObjectId>,
    /// The commit-graph, see [`Objects::use_commit_graph`].
    graph: Option<GraphSource>,
}

/// Where the commit-graph is read from, loaded on first use.
struct GraphSource {
    dirs: Vec<std::path::PathBuf>,
    options: rgit_commitgraph::LoadOptions,
    graph: std::sync::OnceLock<Option<rgit_commitgraph::Graph>>,
}

impl Objects {
    /// Opens the object directory of `setup`.
    pub fn open(setup: &Setup) -> Objects {
        let hash = setup.format.object_format;
        let dir = crate::odb_env::objects_dir(&setup.common_dir);
        Objects::at(&dir, hash)
    }

    fn at(dir: &Path, hash: HashKind) -> Objects {
        let layer = |d: &Path| Layer {
            packs: PackSet::open(d.join("pack"), hash),
            loose: LooseStore::new(d, hash, LooseOptions::default()),
        };
        let mut layers = vec![layer(dir)];
        layers.extend(
            crate::odb_env::resolve_alternates(dir)
                .iter()
                .map(|d| layer(d)),
        );
        Objects {
            layers,
            hash,
            replace: Default::default(),
            graph: None,
        }
    }

    /// [`Objects::read`] for an object far from the ones read before it
    /// (the commit a tag points to, in a listing of tags): a small object
    /// stored whole in a pack is read with one positional read of the pack
    /// file, which costs less than faulting in the 64 KiB of the mapping
    /// around it and does not add them to the resident size.
    pub fn read_scattered(&self, id: &ObjectId) -> Option<(ObjectKind, Vec<u8>)> {
        if self.replace.is_empty() {
            for l in &self.layers {
                if let Some(found) = l.packs.read_sparse(id, true) {
                    return Some(found);
                }
            }
        }
        self.read(id)
    }

    /// [`Objects::kind`] for an object far from the ones read before it, as
    /// [`Objects::read_scattered`].
    pub fn kind_scattered(&self, id: &ObjectId) -> Option<ObjectKind> {
        if self.replace.is_empty() {
            for l in &self.layers {
                if let Some((kind, _)) = l.packs.read_sparse(id, false) {
                    return Some(kind);
                }
            }
        }
        self.kind(id)
    }

    /// Read commits through the commit-graph when it is enabled and
    /// nothing changes the history it describes (replace refs in use,
    /// grafts, a shallow repository). Call after
    /// [`Objects::use_replace_refs`].
    pub fn use_commit_graph(&mut self, setup: &Setup, config: &ConfigSet) {
        if !crate::commit_graph::enabled(config) || !self.replace.is_empty() {
            return;
        }
        let shallow = std::env::var_os("GIT_SHALLOW_FILE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| setup.common_dir.join("shallow"));
        if !crate::commit_graph::history_unchanged(&setup.common_dir, &shallow) {
            return;
        }
        let dir = crate::odb_env::objects_dir(&setup.common_dir);
        self.graph = Some(GraphSource {
            dirs: crate::commit_graph::object_dirs(&dir),
            options: crate::commit_graph::load_options(config, self.hash),
            graph: std::sync::OnceLock::new(),
        });
    }

    /// The position of `id` in the commit-graph, with the graph.
    fn in_graph(&self, id: &ObjectId) -> Option<(&rgit_commitgraph::Graph, u32)> {
        let src = self.graph.as_ref()?;
        let g = src
            .graph
            .get_or_init(|| rgit_porcelain::commit_graph::load(&src.dirs, src.options).0)
            .as_ref()?;
        Some((g, g.lookup(id)?))
    }

    fn graph_ref(&self) -> Option<&rgit_commitgraph::Graph> {
        let src = self.graph.as_ref()?;
        src.graph
            .get_or_init(|| rgit_porcelain::commit_graph::load(&src.dirs, src.options).0)
            .as_ref()
    }

    /// The number of commits in the commit-graph.
    pub fn graph_len(&self) -> u32 {
        self.graph_ref().map_or(0, |g| g.num_commits())
    }

    /// The position of commit `id` in the commit-graph.
    pub fn graph_position(&self, id: &ObjectId) -> Option<u32> {
        self.graph_ref()?.lookup(id)
    }

    /// The generation number of the commit at `pos`.
    pub fn graph_generation_at(&self, pos: u32) -> Option<u64> {
        self.graph_ref()?.generation(pos).ok()
    }

    /// Appends the parent positions of the commit at `pos` to `out`.
    pub fn graph_parents_at(&self, pos: u32, out: &mut Vec<u32>) -> bool {
        let Some(g) = self.graph_ref() else {
            return false;
        };
        match g.commit_at(pos) {
            Ok(c) => {
                out.extend(c.parents);
                true
            }
            Err(_) => false,
        }
    }

    /// The parents of commit `id` as the commit-graph has them; `None`
    /// when it does not know the commit.
    pub fn graph_parents(&self, id: &ObjectId) -> Option<Vec<ObjectId>> {
        let (g, pos) = self.in_graph(id)?;
        g.parent_ids(pos).ok()
    }

    /// The generation number of commit `id` in the commit-graph.
    pub fn graph_generation(&self, id: &ObjectId) -> Option<u64> {
        let (g, pos) = self.in_graph(id)?;
        g.generation(pos).ok()
    }

    /// Read replaced objects through their replacements (unless replacing
    /// is disabled, see [`crate::replace_objects::enabled`]).
    pub fn use_replace_refs(&mut self, setup: &Setup, config: &ConfigSet) {
        if crate::replace_objects::enabled(config) {
            self.replace = crate::replace_objects::load(setup);
        }
    }

    /// The hash algorithm.
    pub fn hash(&self) -> HashKind {
        self.hash
    }

    /// Whether the object exists.
    pub fn contains(&self, id: &ObjectId) -> bool {
        self.layers
            .iter()
            .any(|l| l.packs.contains(id) || l.loose.contains(id))
    }

    /// Type and content of an object (of its replacement, see
    /// [`Objects::use_replace_refs`]).
    pub fn read(&self, id: &ObjectId) -> Option<(ObjectKind, Vec<u8>)> {
        let id = &if self.replace.is_empty() {
            *id
        } else {
            match rgit_odb::follow_replacements(&self.replace, id) {
                Ok(r) => r,
                Err(e) => crate::convert::die_now(&e.to_string()),
            }
        };
        let mut cache = DeltaBaseCache::new(0);
        for l in &self.layers {
            if let Ok(Some(o)) = l.packs.read(id, &mut cache, &mut |_| {}) {
                let kind = match o.kind {
                    rgit_pack::ObjectKind::Commit => ObjectKind::Commit,
                    rgit_pack::ObjectKind::Tree => ObjectKind::Tree,
                    rgit_pack::ObjectKind::Blob => ObjectKind::Blob,
                    rgit_pack::ObjectKind::Tag => ObjectKind::Tag,
                };
                return Some((kind, o.data));
            }
            if let Ok(Some(raw)) = l.loose.read(id) {
                return Some((raw.kind, raw.data));
            }
        }
        None
    }

    /// The type of an object.
    pub fn kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        if self.replace.is_empty() {
            // From the pack entry headers, without inflating the object.
            for l in &self.layers {
                for pack in l.packs.packs() {
                    let Some(pos) = pack.index().lookup(id) else {
                        continue;
                    };
                    if let Ok((kind, _)) = pack
                        .index()
                        .offset_at(pos)
                        .and_then(|o| pack.object_info(o))
                    {
                        return Some(match kind {
                            rgit_pack::ObjectKind::Commit => ObjectKind::Commit,
                            rgit_pack::ObjectKind::Tree => ObjectKind::Tree,
                            rgit_pack::ObjectKind::Blob => ObjectKind::Blob,
                            rgit_pack::ObjectKind::Tag => ObjectKind::Tag,
                        });
                    }
                }
            }
        }
        for l in &self.layers {
            if let Ok(Some(h)) = l.loose.header(id) {
                return Some(h.kind);
            }
        }
        self.read(id).map(|(k, _)| k)
    }

    /// Follows annotated tags until a non-tag object. `None` if an object
    /// on the way is missing.
    pub fn peel(&self, id: &ObjectId) -> Option<ObjectId> {
        let mut cur = *id;
        for _ in 0..64 {
            let (kind, data) = self.read(&cur)?;
            if kind != ObjectKind::Tag {
                return Some(cur);
            }
            cur = rgit_object::Tag::parse(self.hash, &data)
                .ok()?
                .object()
                .ok()?;
        }
        None
    }

    /// The object the annotated tag `id` finally points to. `None` when
    /// `id` is not a tag, and for a tag (or a tag in its chain) whose
    /// target is missing or not of the type the tag claims.
    pub fn peel_tag(&self, id: &ObjectId) -> Option<ObjectId> {
        if self.kind(id) != Some(ObjectKind::Tag) {
            return None;
        }
        let mut cur = *id;
        for _ in 0..64 {
            let (kind, data) = self.read(&cur)?;
            if kind != ObjectKind::Tag {
                return Some(cur);
            }
            let tag = rgit_object::Tag::parse(self.hash, &data).ok()?;
            let next = tag.object().ok()?;
            if self.kind(&next)? != tag.target_kind().ok()? {
                return None;
            }
            cur = next;
        }
        None
    }

    /// The pack holding `id` and the offset of its entry.
    fn locate_packed(
        layer: &Layer,
        id: &ObjectId,
    ) -> Option<(std::sync::Arc<rgit_pack::Pack>, u64)> {
        layer.packs.packs().into_iter().find_map(|p| {
            let pos = p.index().lookup(id)?;
            let off = p.index().offset_at(pos).ok()?;
            Some((p, off))
        })
    }

    /// Bytes the stored copy of `id` takes on disk (loose before packed).
    pub fn disk_size(&self, id: &ObjectId) -> u64 {
        for l in &self.layers {
            if l.loose.contains(id) {
                return std::fs::metadata(l.loose.path_of(id)).map_or(0, |m| m.len());
            }
            if let Some((p, off)) = Objects::locate_packed(l, id) {
                return p.entry_end(off).map_or(0, |e| e - off);
            }
        }
        0
    }

    /// The delta base of the stored copy of `id` (the null id when it is
    /// not stored as a delta).
    pub fn delta_base(&self, id: &ObjectId) -> ObjectId {
        for l in &self.layers {
            if l.loose.contains(id) {
                break;
            }
            if let Some((p, off)) = Objects::locate_packed(l, id) {
                if let Ok(Some(base)) = p.delta_base(off) {
                    return base;
                }
                break;
            }
        }
        self.hash.null()
    }

    /// Number of objects for the default abbreviation length: the packed
    /// ones, as `rgit_porcelain::Repo::approximate_object_count` counts.
    pub fn approximate_count(&self) -> usize {
        self.layers
            .iter()
            .map(|l| {
                l.packs
                    .packs()
                    .iter()
                    .map(|p| p.index().len() as usize)
                    .sum::<usize>()
            })
            .sum()
    }

    /// Ids starting with `prefix`, at most `limit`.
    fn prefix_matches(&self, prefix: &Prefix, limit: usize) -> Vec<ObjectId> {
        let mut found: Vec<ObjectId> = Vec::new();
        for l in &self.layers {
            for id in l.packs.lookup_prefix(prefix, limit) {
                if !found.contains(&id) {
                    found.push(id);
                }
            }
            let _ = l.loose.for_each_prefix_match(prefix, &mut |id| {
                if !found.contains(&id) {
                    found.push(id);
                }
            });
        }
        found
    }

    /// The shortest unique abbreviation of `id` with at least `min` digits
    /// (git's minimum of 4 applies).
    pub fn abbrev(&self, id: &ObjectId, min: usize) -> String {
        let hex = id.to_hex();
        let full = hex.len();
        let mut len = min.clamp(4, full);
        while len < full {
            let Ok(prefix) = Prefix::from_hex(self.hash, &hex.as_bytes()[..len]) else {
                break;
            };
            let others = self
                .prefix_matches(&prefix, 2)
                .into_iter()
                .filter(|o| o != id)
                .count();
            if others == 0 {
                break;
            }
            len += 1;
        }
        hex[..len].to_owned()
    }
}

/// Object names through the revision parser (`gitrevisions(7)`).
pub struct Revs {
    objects: revisions::Objects,
    refs: revisions::Refs,
    config: ConfigSet,
    index: revisions::IndexFile,
    work_tree: Option<revisions::WorkTree>,
    info: Option<WorkTreeInfo>,
    opts: RevOptions,
    /// What `%(describe)` of many references shares.
    pub(crate) describe_cache: std::cell::RefCell<crate::commands::describe::Shared>,
}

impl Revs {
    /// The revision parser for the repository of `setup`.
    pub fn new(ctx: &Context, setup: &Setup) -> Result<Revs, crate::Die> {
        Revs::from_config(ctx, setup, revisions::load_config(ctx, setup)?)
    }

    /// [`Revs::new`] with the configuration `config` the command loaded
    /// already (with the repository facts, as [`Revs::new`] reads it);
    /// invalid revision settings end the command as there.
    pub fn from_config(
        ctx: &Context,
        setup: &Setup,
        config: ConfigSet,
    ) -> Result<Revs, crate::Die> {
        let kind = setup.format.object_format;
        let opts = revisions::options(ctx, &config, kind)?;
        let shallow = std::env::var_os("GIT_SHALLOW_FILE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| setup.common_dir.join("shallow"));
        let mut objects = revisions::Objects::new(revisions::objects_dir(setup), kind, &shallow);
        let refs = revisions::Refs::new(setup, kind);
        objects.use_replace_refs(&refs, &config, ctx.no_replace_objects);
        objects.use_grafts(&setup.common_dir, &config);
        Ok(Revs {
            objects,
            refs,
            config,
            index: revisions::IndexFile::new(setup, kind),
            work_tree: setup.work_tree.clone().map(revisions::WorkTree),
            info: revisions::work_tree_info(setup),
            opts,
            describe_cache: Default::default(),
        })
    }

    /// The revision parser for `setup` with an already loaded `config`;
    /// invalid revision settings fall back to the defaults instead of
    /// ending the command.
    pub fn with_config(setup: &Setup, config: ConfigSet) -> Revs {
        let kind = setup.format.object_format;
        let opts = revisions::options_lenient(&config, kind);
        let shallow = std::env::var_os("GIT_SHALLOW_FILE")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|| setup.common_dir.join("shallow"));
        let mut objects = revisions::Objects::new(revisions::objects_dir(setup), kind, &shallow);
        let refs = revisions::Refs::new(setup, kind);
        objects.use_replace_refs(&refs, &config, false);
        objects.use_grafts(&setup.common_dir, &config);
        Revs {
            objects,
            refs,
            config,
            index: revisions::IndexFile::new(setup, kind),
            work_tree: setup.work_tree.clone().map(revisions::WorkTree),
            info: revisions::work_tree_info(setup),
            opts,
            describe_cache: Default::default(),
        }
    }

    /// Read commits through the commit-graph when it is enabled (parents,
    /// dates and generation numbers for walks).
    pub fn use_commit_graph(&mut self, setup: &Setup) {
        self.objects.use_commit_graph(&self.config, setup);
    }

    /// The object `name` stands for, if any (no messages).
    pub fn resolve(&self, name: &str) -> Option<ObjectId> {
        let flags = Flags {
            quiet: true,
            ..Flags::default()
        };
        self.with_resolver(|r| r.resolve_with(name, flags).ok())
    }

    /// [`Revs::resolve`] preferring objects of the kind `hint` names when
    /// a short object id is ambiguous.
    pub fn resolve_hinted(
        &self,
        name: &str,
        hint: rgit_revwalk::revision::Hint,
    ) -> Option<ObjectId> {
        let flags = Flags {
            quiet: true,
            hint,
            ..Flags::default()
        };
        self.with_resolver(|r| r.resolve_with(name, flags).ok())
    }

    /// Run `f` with a revision parser over this repository.
    pub fn with_resolver<T>(&self, f: impl FnOnce(&Resolver<'_>) -> T) -> T {
        let cfg = revisions::Config(&self.config);
        let repo = Repo {
            objects: &self.objects,
            refs: &self.refs,
            config: &cfg,
            index: Some(&self.index),
            work_tree: self.work_tree.as_ref().map(|w| w as &dyn WorkTreeLookup),
            work_tree_info: self.info.clone(),
        };
        let resolver = Resolver::new(repo, self.opts.clone());
        f(&resolver)
    }

    /// Whether commit `anc` is reachable from (or equal to) commit `desc`.
    pub fn is_ancestor(&self, anc: &ObjectId, desc: &ObjectId) -> bool {
        let cfg = revisions::Config(&self.config);
        let repo = Repo {
            objects: &self.objects,
            refs: &self.refs,
            config: &cfg,
            index: Some(&self.index),
            work_tree: self.work_tree.as_ref().map(|w| w as &dyn WorkTreeLookup),
            work_tree_info: self.info.clone(),
        };
        let resolver = Resolver::new(repo, self.opts.clone());
        resolver
            .is_ancestor_of_any(anc, std::slice::from_ref(desc))
            .unwrap_or(false)
    }
}

/// Hooks for reference updates from the command line: object checks, and
/// reflog entries (#30); the logic is [`rgit_porcelain::ref_update::UpdateHooks`],
/// this adds the process environment and the hooks of the command.
pub struct UpdateHooks<'a>(pub rgit_porcelain::ref_update::UpdateHooks<'a, Objects>);

impl rgit_porcelain::ref_update::ObjectInfo for Objects {
    fn kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        Objects::kind(self, id)
    }

    fn peel_tag(&self, id: &ObjectId) -> Option<ObjectId> {
        Objects::peel_tag(self, id)
    }
}

/// The `reference-transaction` hook of `hooks` as a transaction hook.
fn transaction_hook<'a>(
    hooks: rgit_hook::Hooks,
) -> rgit_porcelain::ref_update::TransactionHook<'a> {
    Box::new(move |state: rgit_refs::HookState, input: &[u8]| {
        let opts =
            rgit_hook::RunOptions::with_args([state.as_str()]).stdin(rgit_hook::Input::Data(input));
        Ok(hooks.run("reference-transaction", &opts)?.ok())
    })
}

impl<'a> UpdateHooks<'a> {
    /// Hooks for the repository of `setup`.
    pub fn new(setup: &Setup, config: &ConfigSet, objects: &'a Objects) -> Self {
        let env = SystemEnv::default();
        let writer = rgit_porcelain::ref_update::reflog_writer(setup, config, &env);
        let inner =
            rgit_porcelain::ref_update::UpdateHooks::new(objects, ref_store(setup, config), writer)
                // Every reference transaction runs `reference-transaction`.
                .with_transaction_hook(
                    crate::hooks::with_context(&crate::hooks::current_context(), setup, config)
                        .ok()
                        .map(transaction_hook),
                );
        UpdateHooks(inner)
    }

    /// Also run the `reference-transaction` hook of `hooks` (githooks(5)):
    /// once per phase with `<old> <new> <refname>` lines on its standard
    /// input; a failure in the `prepared` phase aborts the transaction.
    pub fn with_transaction_hook(self, hooks: rgit_hook::Hooks) -> Self {
        UpdateHooks(self.0.with_transaction_hook(Some(transaction_hook(hooks))))
    }

    /// Hooks that write no reflog entries (the caller writes them with
    /// [`UpdateHooks::log`]).
    pub fn without_reflogs(self) -> Self {
        UpdateHooks(self.0.without_reflogs())
    }

    /// Who makes the updates (for reflog entries written elsewhere).
    pub fn committer(&self) -> Option<&Committer> {
        self.0.committer()
    }

    /// The reflog files.
    pub fn reflogs(&self) -> Option<&FilesReflog> {
        self.0.reflogs()
    }

    /// Appends `<old> <new> <committer>\t<message>` to the log of `name`;
    /// with `create`, a missing log is created.
    pub fn log(&self, name: &str, old: ObjectId, new: ObjectId, message: &str, create: bool) {
        self.0.log(name, old, new, message, create);
    }

    /// Notes that `name` is made a symbolic reference.
    pub fn mark_symbolic(&mut self, name: &str) {
        self.0.mark_symbolic(name);
    }
}

impl rgit_refs::RefHooks for UpdateHooks<'_> {
    fn check_object(&mut self, name: &str, oid: &ObjectId) -> Result<(), String> {
        self.0.check_object(name, oid)
    }

    fn reflog_append(&mut self, update: &rgit_refs::ReflogUpdate) -> Result<(), String> {
        self.0.reflog_append(update)
    }

    fn reflog_delete(&mut self, name: &str) {
        self.0.reflog_delete(name);
    }

    fn peel(&mut self, oid: &ObjectId) -> Option<ObjectId> {
        self.0.peel(oid)
    }

    fn reference_transaction(
        &mut self,
        state: rgit_refs::HookState,
        updates: &[(String, String, String)],
    ) -> Result<(), String> {
        self.0.reference_transaction(state, updates)
    }
}
