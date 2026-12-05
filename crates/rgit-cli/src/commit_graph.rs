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
pub use rgit_porcelain::maintenance::commit_graph::{DbObjects, file_mode, peel_to_commit};

/// The object directory and its alternates.
pub fn object_dirs(objects_dir: &Path) -> Vec<PathBuf> {
    let mut v = vec![objects_dir.to_path_buf()];
    v.extend(crate::odb_env::resolve_alternates(objects_dir));
    v
}

/// End the command after a fatal commit-graph error (git dies there too).
pub fn die(msg: &str) -> ! {
    let _ = std::io::stdout().flush();
    crate::argv::errln(&format!("fatal: {msg}"));
    std::process::exit(128)
}

/// Print the loader's messages.
pub fn print_diags(diags: Vec<Diag>) {
    let mut err = std::io::stderr();
    for d in diags {
        let _ = writeln!(err, "{}", d.line());
    }
}

/// Load the graph of `objects_dir`, printing what was wrong with it.
pub fn load(objects_dir: &Path, opts: LoadOptions) -> Option<Graph> {
    let (g, diags) = rgit_porcelain::commit_graph::load(&object_dirs(objects_dir), opts);
    let mut err = std::io::stderr();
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
pub fn write_options(config: &ConfigSet, hash: HashKind, shared_mode: u32) -> WriteOptions {
    let mut o = rgit_porcelain::maintenance::commit_graph::write_options(config, hash, shared_mode);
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
    let mut opts = write_options(config, hash, file_mode(config));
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

/// What a changed-path filter says about a commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BloomAnswer {
    /// No path of interest changed: the commit is TREESAME.
    DefinitelyNot,
    /// Some path of interest may have changed: diff the trees.
    Maybe,
    /// No usable filter: diff the trees.
    Unknown,
}

/// The changed-path filters of the commit-graph for a pathspec (path
/// limited `log`/`rev-list`). A commit's filter covers the diff against
/// its first parent (a root commit: against the empty tree). Usage
/// statistics go to trace2 (`bloom/statistics`) when it is dropped.
pub struct BloomFilter {
    settings: rgit_commitgraph::bloom::Settings,
    /// Per pathspec item: the keys of the path and its leading
    /// directories; an item may match when all its keys are in a filter.
    keys: Vec<Vec<rgit_commitgraph::bloom::Key>>,
    /// The single path the keys are for (`--follow`).
    path: Option<Vec<u8>>,
    verdicts: std::collections::HashMap<ObjectId, BloomAnswer>,
    false_positives: std::collections::HashSet<ObjectId>,
    not_present: u64,
    maybe: u64,
    definitely_not: u64,
}

impl BloomFilter {
    /// `None` when the graph has no usable filters or the pathspec cannot
    /// use them (no path, `icase`/`exclude` magic, a pathspec that starts
    /// with a wildcard).
    pub fn new(graph: &Graph, pathspec: &rgit_pathspec::Pathspec) -> Option<BloomFilter> {
        let settings = graph.bloom_settings()?;
        if pathspec.is_empty() {
            return None;
        }
        let mut keys = Vec::new();
        for item in pathspec.items() {
            let magic = item.magic();
            if magic.intersects(rgit_pathspec::Magic::ICASE)
                || magic.intersects(rgit_pathspec::Magic::EXCLUDE)
            {
                return None;
            }
            let pat = item.pattern();
            let mut len = item.nowildcard_len().min(pat.len());
            if len < pat.len() {
                len = pat[..len].iter().rposition(|&b| b == b'/').unwrap_or(0);
            }
            let mut p = &pat[..len];
            while let Some(rest) = p.strip_suffix(b"/") {
                p = rest;
            }
            if p.is_empty() {
                return None;
            }
            keys.push(rgit_commitgraph::bloom::keys_for_path(p, &settings));
        }
        Some(BloomFilter {
            settings,
            keys,
            path: None,
            verdicts: std::collections::HashMap::new(),
            false_positives: std::collections::HashSet::new(),
            not_present: 0,
            maybe: 0,
            definitely_not: 0,
        })
    }

    /// Filters for the single path `path` (`log --follow`).
    pub fn for_path(graph: &Graph, path: &[u8]) -> Option<BloomFilter> {
        let settings = graph.bloom_settings()?;
        if path.is_empty() {
            return None;
        }
        Some(BloomFilter {
            settings,
            keys: vec![rgit_commitgraph::bloom::keys_for_path(path, &settings)],
            path: Some(path.to_vec()),
            verdicts: std::collections::HashMap::new(),
            false_positives: std::collections::HashSet::new(),
            not_present: 0,
            maybe: 0,
            definitely_not: 0,
        })
    }

    /// Look for `path` from now on (`--follow` after a rename).
    pub fn set_path(&mut self, path: &[u8]) {
        if self.path.as_deref() != Some(path) && !path.is_empty() {
            self.keys = vec![rgit_commitgraph::bloom::keys_for_path(path, &self.settings)];
            self.path = Some(path.to_vec());
        }
    }

    /// Whether `id` may differ from `parent` (`None`: it is a root commit)
    /// in the paths of interest.
    pub fn check(
        &mut self,
        graph: Option<&Graph>,
        id: &ObjectId,
        parent: Option<&ObjectId>,
    ) -> BloomAnswer {
        let Some(g) = graph else {
            return BloomAnswer::Unknown;
        };
        let Some(pos) = g.lookup(id) else {
            return BloomAnswer::Unknown;
        };
        let Ok(data) = g.commit_at(pos) else {
            return BloomAnswer::Unknown;
        };
        let first = data.parents.first().and_then(|&p| g.id_at(p));
        if first.as_ref() != parent {
            return BloomAnswer::Unknown;
        }
        if let Some(v) = self.verdicts.get(id) {
            return *v;
        }
        let mut diags = Vec::new();
        let filter = g.bloom_filter(pos, &mut diags);
        print_diags(diags);
        let v = match filter {
            None => {
                self.not_present += 1;
                BloomAnswer::Unknown
            }
            Some(f) => {
                let hit = self
                    .keys
                    .iter()
                    .any(|ks| ks.iter().all(|k| rgit_commitgraph::bloom::contains(f, k)));
                if hit {
                    self.maybe += 1;
                    BloomAnswer::Maybe
                } else {
                    self.definitely_not += 1;
                    BloomAnswer::DefinitelyNot
                }
            }
        };
        self.verdicts.insert(*id, v);
        v
    }

    /// The filter said "maybe" but `id` is TREESAME.
    pub fn false_positive(&mut self, id: &ObjectId) {
        self.false_positives.insert(*id);
    }
}

impl Drop for BloomFilter {
    fn drop(&mut self) {
        let json = format!(
            "{{\"filter_not_present\":{},\"maybe\":{},\"definitely_not\":{},\"false_positive\":{}}}",
            self.not_present,
            self.maybe,
            self.definitely_not,
            self.false_positives.len()
        );
        rgit_trace::trace2::data_json("bloom", "statistics", &json, Some(1));
    }
}
