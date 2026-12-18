// SPDX-License-Identifier: MIT
//! The repository behind the revision parser (`rgit_revwalk::revision`):
//! adapters from refs, objects, index, configuration and work tree to its
//! lookup traits, plus the settings it reads from the configuration.
//!
//! Objects come from `rgit-odb` (loose objects, packs and alternates).
//! Reflogs are read from `logs/` directly until #30 provides them.

use std::cell::OnceCell;
use std::ops::{Deref, DerefMut};
use std::path::PathBuf;

use rgit_config::{ConfigSet, Origin};
use rgit_hash::{HashKind, ObjectId, Prefix};
use rgit_index::{Index, ReadOptions, Stage};
use rgit_object::ObjectKind;
use rgit_odb::LooseOptions;
use rgit_porcelain::revision::{Fatal, History, Hooks};
use rgit_refs::RefStore;
use rgit_refs::files::FilesStore;
use rgit_repo::Setup;
use rgit_revwalk::revision::{
    Hint, IndexLookup, LookupError, ObjectLookup, Options, PushDefault, RefLookup, WorkTreeLookup,
};

use crate::{Context, Die};

/// The object database (loose objects and packs) for the revision parser:
/// [`rgit_porcelain::revision::Objects`] opened and configured the
/// command line's way (the process environment, git's messages printed
/// and fatal errors ending the command where git dies).
pub struct Objects(rgit_porcelain::revision::Objects);

pub use rgit_porcelain::revision::{Config, Refs, WorkTree, work_tree_info};

/// The command line's [`Hooks`]: messages are printed when they happen,
/// fatal errors end the command as git's do.
const HOOKS: Hooks = Hooks {
    report: print_diagnostic,
    fatal,
};

fn print_diagnostic(d: &rgit_porcelain::Diagnostic) {
    crate::argv::errln(&d.to_string());
}

fn fatal(f: Fatal<'_>) {
    match f {
        Fatal::Graph(text) => crate::commit_graph::die(text),
        Fatal::Replace(text) => crate::convert::die_now(text),
    }
}

impl Deref for Objects {
    type Target = rgit_porcelain::revision::Objects;

    fn deref(&self) -> &rgit_porcelain::revision::Objects {
        &self.0
    }
}

impl DerefMut for Objects {
    fn deref_mut(&mut self) -> &mut rgit_porcelain::revision::Objects {
        &mut self.0
    }
}

impl Objects {
    /// Use the large object settings of the repository
    /// (`core.bigFileThreshold`).
    pub fn set_large_object_options(&mut self, options: rgit_odb::LargeObjectOptions) {
        self.0.odb_mut().set_large_object_options(options);
    }

    /// Honour `core.deltaBaseCacheLimit` for the delta base cache of the
    /// packs.
    pub fn use_delta_base_cache_limit(&self, config: &ConfigSet) {
        if let Some(limit) = config.int("core.deltaBaseCacheLimit").ok().flatten() {
            self.0
                .odb()
                .set_delta_base_cache_limit(usize::try_from(limit).unwrap_or(0));
        }
    }

    /// Read replaced objects through their replacements (git-replace(1)):
    /// the refs under `refs/replace/` (`$GIT_REPLACE_REF_BASE`), unless
    /// `disabled` (`--no-replace-objects`), `$GIT_NO_REPLACE_OBJECTS` or
    /// `core.useReplaceRefs=false` turn that off.
    pub fn use_replace_refs(&mut self, refs: &Refs, config: &ConfigSet, disabled: bool) {
        if disabled || !crate::replace_objects::enabled(config) {
            return;
        }
        let base = crate::replace_objects::ref_base();
        let kind = self.odb().hash_kind();
        // Listed when the first object is read (as git does), not now.
        let refs = refs.clone();
        self.0.set_replacements_with(move || {
            let mut map = std::collections::HashMap::new();
            let _ = refs.for_each_ref(&base, &mut |name, target| {
                if let Some(hex) = name.strip_prefix(base.as_str()) {
                    if let Ok(id) = ObjectId::from_hex(kind, hex.as_bytes()) {
                        map.insert(id, *target);
                    }
                }
            });
            map
        });
    }

    /// Use the parents of the graft file (`$GIT_DIR/info/grafts`) of the
    /// repository at `common_dir`, read when the first commit's parents
    /// are asked for.
    pub fn use_grafts(&mut self, common_dir: &std::path::Path, config: &ConfigSet) {
        let kind = self.odb().hash_kind();
        self.0
            .history_mut()
            .set_grafts(crate::grafts::Lazy::new(common_dir, kind, config));
    }

    /// The objects in `dir`; `shallow` is the repository's `shallow` file.
    pub fn new(dir: PathBuf, kind: HashKind, shallow: &std::path::Path) -> Objects {
        let odb = crate::repo::odb_with_midx_or_die(&dir, kind, LooseOptions::default());
        let shallow = std::fs::read_to_string(shallow)
            .unwrap_or_default()
            .lines()
            .filter_map(|l| ObjectId::from_hex(kind, l.trim().as_bytes()).ok())
            .collect();
        let mut history = History::new(shallow);
        history.set_hooks(HOOKS);
        Objects(rgit_porcelain::revision::Objects::new(odb, history, dir))
    }

    /// Read commits through the commit-graph when `core.commitGraph`
    /// allows it and nothing changes the history it describes (replace
    /// refs in use, grafts, a shallow repository). Call after
    /// [`Objects::use_replace_refs`].
    pub fn use_commit_graph(&mut self, config: &ConfigSet, setup: &Setup) {
        if !crate::commit_graph::enabled(config) {
            return;
        }
        if !self.history().shallow().is_empty()
            || !crate::commit_graph::history_unchanged(
                &setup.common_dir,
                &setup.common_dir.join("shallow"),
            )
        {
            return;
        }
        let kind = self.odb().hash_kind();
        let dirs = crate::commit_graph::object_dirs(self.dir());
        let options = crate::commit_graph::load_options(config, kind);
        // Not with replace refs, which are listed when first needed.
        let gate = self.0.replacement_gate();
        self.0.history_mut().use_commit_graph_when(
            dirs,
            options,
            crate::commit_graph::paranoid(),
            gate,
        );
    }
}

impl ObjectLookup for Objects {
    fn hash_kind(&self) -> HashKind {
        self.0.hash_kind()
    }

    fn read(&self, oid: &ObjectId) -> Result<Option<(ObjectKind, Vec<u8>)>, LookupError> {
        self.0.read(oid)
    }

    fn kind(&self, oid: &ObjectId) -> Result<Option<ObjectKind>, LookupError> {
        self.0.kind(oid)
    }

    fn commit_summary(
        &self,
        oid: &ObjectId,
    ) -> Result<Option<rgit_revwalk::revision::CommitSummary>, LookupError> {
        self.0.commit_summary(oid)
    }

    fn prefix_matches(&self, prefix: &Prefix) -> Result<Vec<ObjectId>, LookupError> {
        self.0.prefix_matches(prefix)
    }

    fn abbrev_matches(&self, prefix: &Prefix) -> Result<Vec<ObjectId>, LookupError> {
        self.0.abbrev_matches(prefix)
    }

    fn is_shallow(&self, oid: &ObjectId) -> bool {
        self.0.is_shallow(oid)
    }

    fn grafted_parents(&self, oid: &ObjectId) -> Option<Vec<ObjectId>> {
        self.0.grafted_parents(oid)
    }

    fn approximate_count(&self) -> u64 {
        self.0.approximate_count()
    }
}

/// The index, read on first use.
pub struct IndexFile {
    path: PathBuf,
    kind: HashKind,
    /// As the file holds it (sparse directory entries kept).
    index: OnceCell<Option<Index>>,
    /// Expanded, for a lookup inside a sparse directory.
    expanded: OnceCell<Option<Index>>,
}

impl IndexFile {
    pub fn new(setup: &Setup, kind: HashKind) -> IndexFile {
        let path = std::env::var_os("GIT_INDEX_FILE")
            .map(PathBuf::from)
            .unwrap_or_else(|| setup.git_dir.join("index"));
        IndexFile {
            path,
            kind,
            index: OnceCell::new(),
            expanded: OnceCell::new(),
        }
    }
}

impl IndexLookup for IndexFile {
    fn entry(&self, path: &[u8], stage: u8) -> Option<ObjectId> {
        let stage = match stage {
            1 => Stage::BASE,
            2 => Stage::OURS,
            3 => Stage::THEIRS,
            _ => Stage::MERGED,
        };
        let sparse = self.index.get_or_init(|| {
            let opts = ReadOptions {
                keep_sparse: true,
                ..ReadOptions::default()
            };
            let mut index = crate::sparse_index::read_file(&self.path, self.kind, &opts).ok()?;
            crate::sparse_index::before_sparse_read(&mut index);
            Some(index)
        });
        let sparse = sparse.as_ref()?;
        let index = if crate::sparse_index::inside_sparse_dir(sparse, path) {
            self.expanded
                .get_or_init(|| {
                    crate::sparse_index::read_file(&self.path, self.kind, &ReadOptions::default())
                        .ok()
                })
                .as_ref()?
        } else {
            sparse
        };
        crate::sparse_index::note_lookup(index, path);
        index.get(path, stage).map(|e| e.id)
    }
}

/// The object directory (`GIT_OBJECT_DIRECTORY` or `<common dir>/objects`).
pub fn objects_dir(setup: &Setup) -> PathBuf {
    std::env::var_os("GIT_OBJECT_DIRECTORY")
        .map(PathBuf::from)
        .unwrap_or_else(|| rgit_fs::path::join(&setup.common_dir, "objects"))
}

/// Load the configuration of the repository set up in `setup`
/// (system, global, local, worktree, command line).
pub fn load_config(ctx: &crate::Context, setup: &Setup) -> Result<ConfigSet, Die> {
    use crate::shared_config::load_standard;
    use rgit_config::sources::{RepoConfig, ScopeFilter};
    let env = rgit_config::SystemEnv::default();
    let abs = |p: &std::path::Path| std::path::absolute(p).ok();
    let branch = || {
        FilesStore::new(&setup.git_dir, setup.format.object_format)
            .read_raw("HEAD")
            .ok()
            .flatten()
            .and_then(|t| t.as_symbolic().map(|s| s.to_string()))
            .and_then(|s| s.strip_prefix("refs/heads/").map(|b| b.into()))
    };
    let facts = crate::shared_config::LazyFacts::with_branch(
        abs(&setup.git_dir),
        setup.work_tree.clone(),
        branch,
    );
    let opts = rgit_config::LoadOptions {
        env: &env,
        repo: Some(&facts),
        includes: true,
    };
    let repo_cfg = RepoConfig {
        common_dir: setup.common_dir.clone(),
        git_dir: setup.git_dir.clone(),
        worktree_config: Some(setup.format.worktree_config),
    };
    let mut set = ConfigSet::new();
    load_standard(
        opts,
        Some(&repo_cfg),
        &crate::repo::command_line(ctx),
        ScopeFilter::default(),
        &mut set,
    )
    .map_err(|e| {
        use std::io::Write;
        let mut err = crate::argv::stderr();
        for (level, msg) in e.report() {
            let _ = writeln!(err, "{} {msg}", level.prefix());
        }
        Die::Exit(rgit_options::EXIT_FATAL)
    })?;
    crate::modes::get(&set);
    Ok(set)
}

/// The fatal text for an unusable configuration value.
pub(crate) fn unable_to_parse(key: &str, e: &rgit_config::Entry) -> String {
    match &e.source.origin {
        Origin::File(p) => {
            crate::messages::bad_config_variable(key, &p.display().to_string(), e.line)
        }
        Origin::CommandLine => crate::messages::unable_to_parse_config(key, "command-line config"),
        o => crate::messages::unable_to_parse_config(key, &o.describe()),
    }
}

/// The revision settings from the configuration, ignoring invalid values
/// (for lookups inside commands that do not report them).
pub fn options_lenient(config: &ConfigSet, kind: HashKind) -> Options {
    rgit_porcelain::revision::options_lenient(config, kind, rgit_date::DateContext::from_env())
}

/// Read the revision settings from the configuration. Invalid values end
/// the command like git does.
pub fn options(ctx: &Context, config: &ConfigSet, kind: HashKind) -> Result<Options, Die> {
    let mut o = Options {
        date: rgit_date::DateContext::from_env(),
        ..Options::default()
    };
    let bool_of = |key: &str| -> Result<Option<bool>, Die> {
        config.bool(key).map_err(|e| Die::from_error(&e))
    };
    if let Some(b) = bool_of("core.warnAmbiguousRefs")? {
        o.warn_ambiguous_refs = b;
    }
    // An invalid `GIT_ADVICE` is not reported here (git reports it only
    // when the warning is about to be shown); the advice then stays on.
    o.advice_object_name_warning = ctx
        .advisor(config)?
        .enabled(rgit_messages::Advice::ObjectNameWarning)
        .unwrap_or(true);
    if let Some(e) = config.get("core.disambiguate") {
        let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
        match Hint::from_config(&v) {
            Some(h) => o.disambiguate = h,
            None => {
                crate::messages::print_error(&crate::messages::unknown_hint_type(&v));
                return Err(Die::Fatal(unable_to_parse("core.disambiguate", e)));
            }
        }
    }
    if let Some(e) = config.get("core.abbrev") {
        let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
        let hexsz = kind.hex_len();
        if v.eq_ignore_ascii_case("auto") {
            o.abbrev = None;
        } else if matches!(v.to_ascii_lowercase().as_str(), "no" | "false" | "off") {
            o.abbrev = Some(hexsz);
        } else {
            let n = e
                .int(rgit_config::IntWidth::I32)
                .map_err(|e| Die::from_error(&e))?;
            if n < 4 {
                crate::messages::print_error(&crate::messages::abbrev_out_of_range(n));
                return Err(Die::Fatal(unable_to_parse("core.abbrev", e)));
            }
            o.abbrev = Some((n as usize).min(hexsz));
        }
    }
    if let Some(e) = config.get("push.default") {
        let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
        match PushDefault::from_config(&v) {
            Some(p) => o.push_default = p,
            None => {
                crate::messages::print_error(&crate::messages::malformed_push_default(&v));
                crate::messages::print_error(crate::messages::PUSH_DEFAULT_VALUES);
                return Err(Die::Fatal(unable_to_parse("push.default", e)));
            }
        }
    }
    Ok(o)
}

/// What `config --blob=<name>` finds.
pub use rgit_porcelain::pretty::mailmap::BlobLookup;

/// Resolve `name` in the repository of the current directory and read it
/// as a blob. `prefix` is the original directory relative to the top of
/// the work tree (`HEAD:./file`); the caller may already have moved to the
/// top. Nothing is printed: the caller reports problems like git.
pub fn read_blob(ctx: &crate::Context, name: &str, prefix: &str) -> BlobLookup {
    with_resolver(ctx, prefix, |resolver, objects| {
        let Ok(oid) = resolver.resolve(name) else {
            return BlobLookup::Unresolved;
        };
        match objects.read(&oid) {
            Ok(Some((ObjectKind::Blob, data))) => BlobLookup::Blob(data),
            Ok(Some(_)) => BlobLookup::NotBlob,
            _ => BlobLookup::Unresolved,
        }
    })
    .unwrap_or(BlobLookup::Unresolved)
}

/// Run `f` with a revision parser (no configuration) over the repository
/// of the current directory; `None` when there is none. `prefix` is as
/// for [`read_blob`].
pub fn with_resolver<T>(
    ctx: &crate::Context,
    prefix: &str,
    f: impl FnOnce(&rgit_revwalk::revision::Resolver<'_>, &Objects) -> T,
) -> Option<T> {
    let env = rgit_config::SystemEnv::default();
    let Ok(mut opts) = rgit_repo::SetupOptions::from_process() else {
        return None;
    };
    if let Some(d) = &ctx.git_dir {
        opts.git_dir = Some(crate::argv::path(d).into_owned());
    }
    if let Some(w) = &ctx.work_tree {
        opts.work_tree = Some(crate::argv::path(w).into_owned());
    }
    if ctx.bare {
        opts.implicit_work_tree = false;
    }
    let mut protected =
        rgit_repo::StandardProtectedConfig::new(&env, crate::repo::command_line(ctx));
    let Ok(setup) = rgit_repo::setup(&opts, &mut protected) else {
        return None;
    };
    let kind = setup.format.object_format;
    let shallow = setup.common_dir.join("shallow");
    let objects = Objects::new(objects_dir(&setup), kind, &shallow);
    let refs = Refs::new(&setup, kind);
    let config = ConfigSet::new();
    let cfg = Config(&config);
    let index = IndexFile::new(&setup, kind);
    let work_tree = setup.work_tree.clone().map(WorkTree);
    let repo = rgit_revwalk::revision::Repo {
        objects: &objects,
        refs: &refs,
        config: &cfg,
        index: Some(&index),
        work_tree: work_tree.as_ref().map(|w| w as &dyn WorkTreeLookup),
        work_tree_info: work_tree_info(&setup).map(|mut info| {
            if !prefix.is_empty() {
                info.prefix = prefix.to_string();
                if !info.prefix.ends_with('/') {
                    info.prefix.push('/');
                }
                info.cwd_inside = true;
            }
            info
        }),
    };
    let resolver = rgit_revwalk::revision::Resolver::new(
        repo,
        Options {
            date: rgit_date::DateContext::from_env(),
            ..Options::default()
        },
    );
    Some(f(&resolver, &objects))
}
