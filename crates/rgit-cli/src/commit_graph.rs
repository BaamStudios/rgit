// SPDX-License-Identifier: MIT
//! The repository's commit-graph (rgit-commitgraph) as the commands use
//! it: configuration (`core.commitGraph`, `commitGraph.*`,
//! Documentation/config/commitgraph.adoc), object access, when the graph
//! may be read at all (not with replace refs, grafts or a shallow
//! repository, Documentation/technical/commit-graph.adoc) and writing it
//! after `gc` and `fetch` (`gc.writeCommitGraph`, `fetch.writeCommitGraph`).

use std::io::Write;
use std::path::{Path, PathBuf};

use rgit_commitgraph::{Diag, Graph, LoadOptions, write::WriteOptions};
use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_odb::ObjectDatabase;

pub use rgit_porcelain::commit_graph::{
    changed_paths_version, enabled, load_options, load_options_for_write,
};
use rgit_porcelain::maintenance::commit_graph;
pub use rgit_porcelain::maintenance::commit_graph::{DbObjects, peel_to_commit, shared_repository};

/// The object directory and its alternates.
pub fn object_dirs(objects_dir: &Path) -> Vec<PathBuf> {
    let mut v = vec![objects_dir.to_path_buf()];
    v.extend(crate::odb_env::resolve_alternates(objects_dir));
    v
}

/// End the command after a fatal commit-graph error (git dies there too).
pub fn die(msg: &str) -> ! {
    let _ = rgit_fs::stdio::stdout().flush();
    crate::argv::errln(&format!("fatal: {msg}"));
    rgit_fs::exit(128)
}

/// Print the loader's messages.
pub fn print_diags(diags: Vec<Diag>) {
    let mut err = crate::argv::stderr();
    for d in diags {
        let _ = writeln!(err, "{}", d.line());
    }
}

/// Load the graph of `objects_dir`, printing what was wrong with it.
pub fn load(objects_dir: &Path, opts: LoadOptions) -> Option<Graph> {
    let (g, diags) = rgit_porcelain::commit_graph::load(&object_dirs(objects_dir), opts);
    let mut err = crate::argv::stderr();
    for d in diags {
        let _ = writeln!(err, "{d}");
    }
    g
}

/// Whether the graph may be read: grafts and a shallow repository change
/// the history it describes.
pub fn history_unchanged(common_dir: &Path, shallow_file: &Path) -> bool {
    let grafts = std::env::var_os("GIT_GRAFT_FILE")
        .map(PathBuf::from)
        .unwrap_or_else(|| common_dir.join("info").join("grafts"));
    rgit_porcelain::commit_graph::history_unchanged(&grafts, shallow_file)
}

/// `GIT_COMMIT_GRAPH_PARANOIA`: check that commits read from the graph
/// exist in the object database.
pub fn paranoid() -> bool {
    rgit_porcelain::commit_graph::paranoid(&rgit_config::SystemEnv::default())
}

/// `GIT_TEST_BLOOM_SETTINGS_*` as a number.
fn env_u32(name: &str) -> Option<u32> {
    std::env::var(name).ok()?.trim().parse().ok()
}

/// Write options from the configuration and environment (the
/// `GIT_TEST_BLOOM_SETTINGS_*` switches of git's test suite).
pub fn write_options(
    config: &ConfigSet,
    hash: HashKind,
    shared: rgit_fs::SharedRepository,
) -> WriteOptions {
    let mut o = rgit_porcelain::maintenance::commit_graph::write_options(config, hash, shared);
    o.bloom_num_hashes = env_u32("GIT_TEST_BLOOM_SETTINGS_NUM_HASHES");
    o.bloom_bits_per_entry = env_u32("GIT_TEST_BLOOM_SETTINGS_BITS_PER_ENTRY");
    o.bloom_max_changed_paths = env_u32("GIT_TEST_BLOOM_SETTINGS_MAX_CHANGED_PATHS");
    o
}

/// The commits the refs point to (tags peeled; other objects left out),
/// for `--reachable` and the writes after `gc` and `fetch`.
pub fn ref_commits(
    odb: &ObjectDatabase,
    refs: &dyn rgit_revwalk::revision::RefLookup,
) -> Vec<ObjectId> {
    let mut targets = Vec::new();
    let _ = refs.for_each_ref("refs/", &mut |_, id| targets.push(*id));
    let mut out = Vec::new();
    for id in targets {
        if let Some(c) = peel_to_commit(odb, &id) {
            out.push(c);
        }
    }
    out
}

/// `gc.writeCommitGraph` / `fetch.writeCommitGraph`: write the graph of
/// all reachable commits as a new split layer (gc: a single file),
/// quietly. Errors are ignored like a failed optional step.
pub fn write_reachable(
    setup: &rgit_repo::Setup,
    config: &ConfigSet,
    split: Option<rgit_commitgraph::write::Split>,
    progress: bool,
) {
    if !enabled(config) {
        return;
    }
    let hash = setup.format.object_format;
    let objects_dir = crate::revisions::objects_dir(setup);
    let shallow = setup.common_dir.join("shallow");
    if !history_unchanged(&setup.common_dir, &shallow) {
        return;
    }
    let Ok(odb) = crate::repo::odb_with_config(setup, config) else {
        return;
    };
    let refs = crate::revisions::Refs::new(setup, hash);
    let mut tips = Vec::new();
    let _ = rgit_revwalk::revision::RefLookup::for_each_ref(&refs, "refs/", &mut |_, id| {
        tips.push(*id);
    });
    let mut opts = write_options(config, hash, shared_repository(config));
    opts.split = split;
    opts.progress = crate::callbacks::meters(progress);
    let written = commit_graph::write_reachable(
        commit_graph::ReachableWrite {
            odb: &odb,
            objects_dir: &objects_dir,
            object_dirs: &object_dirs(&objects_dir),
            tips: &tips,
            options: opts,
            load: load_options_for_write(config, hash),
            meters: &crate::callbacks::meters(progress),
        },
        &mut print_diags,
    );
    if let Err(e) = written {
        crate::argv::errln(&format!("error: {e}"));
    }
}

/// The changed-path filters of the commit-graph for a pathspec, as
/// [`rgit_porcelain::bloom::BloomFilter`], with problems of the filter data
/// printed and the usage statistics sent to trace2 (`bloom/statistics`)
/// when it is dropped.
pub struct BloomFilter(rgit_porcelain::bloom::BloomFilter);

pub use rgit_porcelain::bloom::BloomAnswer;

impl BloomFilter {
    /// See [`rgit_porcelain::bloom::BloomFilter::new`].
    pub fn new(graph: &Graph, pathspec: &rgit_pathspec::Pathspec) -> Option<BloomFilter> {
        rgit_porcelain::bloom::BloomFilter::new(graph, pathspec).map(BloomFilter)
    }

    /// See [`rgit_porcelain::bloom::BloomFilter::for_path`].
    pub fn for_path(graph: &Graph, path: &[u8]) -> Option<BloomFilter> {
        rgit_porcelain::bloom::BloomFilter::for_path(graph, path).map(BloomFilter)
    }

    /// Look for `path` from now on (`--follow` after a rename).
    pub fn set_path(&mut self, path: &[u8]) {
        self.0.set_path(path);
    }

    /// Whether `id` may differ from `parent` in the paths of interest.
    pub fn check(
        &mut self,
        graph: Option<&Graph>,
        id: &ObjectId,
        parent: Option<&ObjectId>,
    ) -> BloomAnswer {
        let mut diags = Vec::new();
        let answer = self.0.check(graph, id, parent, &mut diags);
        print_diags(diags);
        answer
    }

    /// The filter said "maybe" but `id` is TREESAME.
    pub fn false_positive(&mut self, id: &ObjectId) {
        self.0.false_positive(id);
    }
}

impl Drop for BloomFilter {
    fn drop(&mut self) {
        rgit_trace::trace2::data_json("bloom", "statistics", &self.0.statistics(), Some(1));
    }
}
