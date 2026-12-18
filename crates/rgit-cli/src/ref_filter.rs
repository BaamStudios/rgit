// SPDX-License-Identifier: MIT
//! The reference format language shared by `for-each-ref`, `tag --list`
//! and `branch --list`: the engine is [`rgit_porcelain::ref_filter`];
//! this adds what the command line brings to it: the object database and
//! revision parser of a command, `%(describe)` by running `describe`,
//! `%(signature)` with the messages of the check printed, diagnostics on
//! standard error and the dates of the process environment.

use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_object::ObjectKind;
use rgit_porcelain::ref_filter::{self as engine, RefHooks, RefObjects};
use rgit_porcelain::signature::Check;
use rgit_refs::files::FilesStore;

use crate::Die;
use crate::refs_support::{Objects, Revs};

#[cfg(test)]
pub(crate) use engine::versioncmp;
pub(crate) use engine::{
    Atom, Env, FormatError, ItemCache, Kind, Quote, RefFormat, RefItem, SortKey, Value,
    in_store_order, sort_items,
};

impl RefObjects for Objects {
    fn hash(&self) -> HashKind {
        Objects::hash(self)
    }

    fn read(&self, id: &ObjectId) -> Option<(ObjectKind, Vec<u8>)> {
        Objects::read(self, id)
    }

    fn kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        Objects::kind(self, id)
    }

    fn read_scattered(&self, id: &ObjectId) -> Option<(ObjectKind, Vec<u8>)> {
        Objects::read_scattered(self, id)
    }

    fn kind_scattered(&self, id: &ObjectId) -> Option<ObjectKind> {
        Objects::kind_scattered(self, id)
    }

    fn peel(&self, id: &ObjectId) -> Option<ObjectId> {
        Objects::peel(self, id)
    }

    fn disk_size(&self, id: &ObjectId) -> u64 {
        Objects::disk_size(self, id)
    }

    fn delta_base(&self, id: &ObjectId) -> ObjectId {
        Objects::delta_base(self, id)
    }

    fn approximate_count(&self) -> usize {
        Objects::approximate_count(self)
    }

    fn abbrev(&self, id: &ObjectId, min: usize) -> String {
        Objects::abbrev(self, id, min)
    }

    fn graph_len(&self) -> u32 {
        Objects::graph_len(self)
    }

    fn graph_position(&self, id: &ObjectId) -> Option<u32> {
        Objects::graph_position(self, id)
    }

    fn graph_generation_at(&self, pos: u32) -> Option<u64> {
        Objects::graph_generation_at(self, pos)
    }

    fn graph_parents_at(&self, pos: u32, out: &mut Vec<u32>) -> bool {
        Objects::graph_parents_at(self, pos, out)
    }

    fn commit_parents(&self, id: &ObjectId) -> Option<Vec<ObjectId>> {
        Objects::graph_parents(self, id)
    }

    fn commit_generation(&self, id: &ObjectId) -> Option<u64> {
        Objects::graph_generation(self, id)
    }
}

impl RefHooks for Revs {
    fn resolve(&self, name: &str) -> Option<ObjectId> {
        Revs::resolve(self, name)
    }

    /// `git describe <args> <id>` in this process.
    fn describe(&self, store: &FilesStore, id: &ObjectId, args: &[String]) -> Vec<u8> {
        crate::commands::describe::for_format(self, store, id, args)
    }

    fn ahead_behind_many(&self, base: &ObjectId, tips: &[ObjectId]) -> Option<Vec<(usize, usize)>> {
        self.with_resolver(|r| r.ahead_behind_many(base, tips).ok())
    }

    fn home_dir(&self) -> Option<std::path::PathBuf> {
        std::env::var_os("HOME").map(std::path::PathBuf::from)
    }

    fn verify_signature(
        &self,
        config: &ConfigSet,
        hash: HashKind,
        commit: &[u8],
    ) -> Option<rgit_porcelain::Result<Check>> {
        let settings = match crate::signing::Settings::from_config(config) {
            Ok(s) => s,
            Err(Die::Fatal(m)) => return Some(Err(rgit_porcelain::Error::fatal(m))),
            Err(_) => return Some(Err(rgit_porcelain::Error::fatal(String::new()))),
        };
        Some(Ok(
            match crate::signing::verify::commit_signature(hash, commit) {
                Some((payload, sig)) => crate::signing::verify::check(&settings, &payload, &sig),
                None => Check::default(),
            },
        ))
    }
}

/// A [`Revs`] built when first used: a listing whose format and filters
/// never resolve a revision, describe or check a signature does not open
/// the object store and the reference store a second time for it.
pub(crate) struct LazyRevs<'a> {
    ctx: &'a crate::Context,
    setup: &'a rgit_repo::Setup,
    config: &'a ConfigSet,
    revs: std::cell::OnceCell<Revs>,
}

impl<'a> LazyRevs<'a> {
    /// Checks the revision settings of `config` now (an invalid value ends
    /// the command as it does for [`Revs::new`]); the parser itself is
    /// built when first used.
    pub(crate) fn new(
        ctx: &'a crate::Context,
        setup: &'a rgit_repo::Setup,
        config: &'a ConfigSet,
    ) -> Result<Self, Die> {
        crate::revisions::options(ctx, config, setup.format.object_format)?;
        Ok(LazyRevs {
            ctx,
            setup,
            config,
            revs: std::cell::OnceCell::new(),
        })
    }

    /// The revision parser.
    pub(crate) fn get(&self) -> &Revs {
        self.revs.get_or_init(|| {
            let built =
                Revs::from_config(self.ctx, self.setup, self.config.clone()).map(|mut r| {
                    r.use_commit_graph(self.setup);
                    r
                });
            match built {
                Ok(r) => r,
                Err(die) => {
                    let code = die.emit();
                    rgit_fs::exit(code)
                }
            }
        })
    }
}

impl RefHooks for LazyRevs<'_> {
    fn resolve(&self, name: &str) -> Option<ObjectId> {
        self.get().resolve(name)
    }

    fn describe(&self, store: &FilesStore, id: &ObjectId, args: &[String]) -> Vec<u8> {
        self.get().describe(store, id, args)
    }

    fn ahead_behind_many(&self, base: &ObjectId, tips: &[ObjectId]) -> Option<Vec<(usize, usize)>> {
        self.get().ahead_behind_many(base, tips)
    }

    fn home_dir(&self) -> Option<std::path::PathBuf> {
        self.get().home_dir()
    }

    fn verify_signature(
        &self,
        config: &ConfigSet,
        hash: HashKind,
        commit: &[u8],
    ) -> Option<rgit_porcelain::Result<Check>> {
        self.get().verify_signature(config, hash, commit)
    }
}

/// Whether standard output is a terminal (date formats `auto:<mode>`).
fn stdout_is_tty() -> bool {
    rgit_fs::stdio::is_terminal()
}

/// Parses a `--format` for standard output.
pub(crate) fn parse_format(fmt: &str) -> Result<RefFormat, FormatError> {
    RefFormat::parse_with(fmt, stdout_is_tty())
}

/// `--sort` options in command-line order, the primary key first.
pub(crate) fn parse_sort_keys(specs: &[String]) -> Result<Vec<SortKey>, FormatError> {
    engine::parse_sort_keys_with(specs, stdout_is_tty())
}

/// A format error as the command line reports it.
impl From<FormatError> for Die {
    fn from(e: FormatError) -> Die {
        for d in e.diagnostics() {
            eprintln!("{d}");
        }
        Die::Fatal(e.message())
    }
}

/// Repository parts that `upstream`, `push`, `ahead-behind`,
/// `worktreepath`, `:mailmap`, `%(describe)` and `%(signature)` need.
#[derive(Clone, Copy)]
pub(crate) struct RepoParts<'a> {
    pub(crate) setup: &'a rgit_repo::Setup,
    pub(crate) config: &'a ConfigSet,
    pub(crate) revs: &'a dyn RefHooks,
}

impl<'a> RepoParts<'a> {
    fn engine(self) -> engine::RepoParts<'a> {
        engine::RepoParts {
            setup: self.setup,
            config: self.config,
            hooks: self.revs,
        }
    }
}

/// An evaluator over `objects` and `store` that prints its diagnostics
/// and shows dates for the process environment.
pub(crate) fn env<'a>(
    objects: &'a Objects,
    store: &'a FilesStore,
    repo: Option<RepoParts<'a>>,
) -> Env<'a, Objects> {
    let mut env = Env::new(objects, store);
    env.repo = repo.map(RepoParts::engine);
    env.sink = crate::callbacks::stderr_sink();
    env.date_ctx = rgit_date::DateContext::from_env();
    env
}

/// `versionsort.suffix`, else `versionsort.prereleaseSuffix`; entries
/// without a value are reported.
pub(crate) fn version_suffixes(config: &ConfigSet) -> Vec<Vec<u8>> {
    engine::version_suffixes(config, &crate::callbacks::stderr_sink())
}

/// Expands atoms for the references of one repository.
pub(crate) struct RefValues<'a>(Env<'a, Objects>);

impl<'a> RefValues<'a> {
    pub(crate) fn new(objects: &'a Objects, store: &'a FilesStore) -> Self {
        RefValues(env(objects, store, None))
    }

    /// Adds what `upstream`, `push`, `ahead-behind`, `worktreepath` and
    /// mailmap options need.
    pub(crate) fn with_repo(mut self, repo: RepoParts<'a>) -> Self {
        self.0.repo = Some(repo.engine());
        self
    }

    /// Whether `%(color:...)` prints colours.
    pub(crate) fn with_color(mut self, color: bool) -> Self {
        self.0.color = color;
        self
    }

    /// Resolves what the atoms of `format` and the sort keys refer to.
    pub(crate) fn prepare<'f>(
        &mut self,
        atoms: impl IntoIterator<Item = &'f Atom>,
    ) -> Result<(), Die> {
        Ok(self.0.prepare(atoms)?)
    }

    /// Chooses the reference each `%(is-base:...)` marks among `refs` (the
    /// listed references, in listing order).
    pub(crate) fn choose_bases<'r>(&mut self, refs: impl IntoIterator<Item = (&'r str, ObjectId)>) {
        self.0.choose_bases(refs);
    }

    fn item(name: &str, oid: ObjectId) -> RefItem {
        RefItem {
            name: name.to_owned(),
            oid,
            symref: None,
            peeled: None,
        }
    }

    /// The value of `atom` for reference `name` at `oid`.
    pub(crate) fn atom_value(&self, atom: &Atom, name: &str, oid: ObjectId) -> Result<Value, Die> {
        Ok(self
            .0
            .value(atom, &Self::item(name, oid), &ItemCache::default())?)
    }

    /// `format` expanded for reference `name` at `oid`.
    pub(crate) fn render(
        &self,
        format: &RefFormat,
        name: &str,
        oid: ObjectId,
    ) -> Result<Vec<u8>, Die> {
        Ok(self.0.render(
            &format.pieces,
            &Self::item(name, oid),
            &ItemCache::default(),
            format.reset_at_eol,
        )?)
    }
}
