// SPDX-License-Identifier: MIT
//! Reading the repository's commit-graph (`rgit-commitgraph`): its
//! configuration (`core.commitGraph`, `commitGraph.*`), when it may be
//! read at all (not with replace refs, grafts or a shallow repository,
//! `Documentation/technical/commit-graph.adoc`) and commits as it
//! describes them.
//!
//! Nothing here prints or ends the process: what git prints while it
//! loads the graph comes back as [`Diagnostic`]s, a damaged graph as a
//! [`GraphError`].

use std::path::{Path, PathBuf};

use rgit_commitgraph::{Diag, Graph, LoadOptions};
use rgit_config::{ConfigSet, Environment};
use rgit_hash::{HashKind, ObjectId};

use crate::error::Diagnostic;

/// `core.commitGraph` (default true).
pub fn enabled(config: &ConfigSet) -> bool {
    config
        .bool("core.commitgraph")
        .ok()
        .flatten()
        .unwrap_or(true)
}

/// `commitGraph.changedPathsVersion`, falling back to the deprecated
/// `commitGraph.readChangedPaths`.
pub fn changed_paths_version(config: &ConfigSet) -> i32 {
    if let Ok(Some(v)) = config.int("commitgraph.changedpathsversion") {
        return v as i32;
    }
    match config.bool("commitgraph.readchangedpaths").ok().flatten() {
        Some(false) => 0,
        _ => -1,
    }
}

/// How to load the graph of a repository with `config`.
pub fn load_options(config: &ConfigSet, hash: HashKind) -> LoadOptions {
    let mut o = LoadOptions::new(hash);
    if let Ok(Some(v)) = config.int("commitgraph.generationversion") {
        o.generation_version = v as u32;
    }
    o.changed_paths_version = changed_paths_version(config);
    o
}

/// How to load the existing graph for a write: filters of any version
/// (they may be reused when the paths allow it).
pub fn load_options_for_write(config: &ConfigSet, hash: HashKind) -> LoadOptions {
    let mut o = load_options(config, hash);
    if o.changed_paths_version != 0 {
        o.changed_paths_version = -1;
    }
    o
}

/// A message of the graph loader as a [`Diagnostic`].
pub fn diagnostic(d: Diag) -> Diagnostic {
    match d {
        Diag::Error(m) => Diagnostic::error(m),
        Diag::Warning(m) => Diagnostic::warning(m),
    }
}

/// Load the graph of the object directories `dirs` (the repository's
/// own first, then its alternates), with what git prints about it.
pub fn load(dirs: &[PathBuf], opts: LoadOptions) -> (Option<Graph>, Vec<Diagnostic>) {
    let mut diags = Vec::new();
    let g = Graph::load(dirs, opts, &mut diags);
    (g, diags.into_iter().map(diagnostic).collect())
}

/// Whether the graph may be read: a graft file (`graft_file`) and a
/// shallow repository (`shallow_file` not empty) change the history it
/// describes.
pub fn history_unchanged(graft_file: &Path, shallow_file: &Path) -> bool {
    if graft_file.exists() {
        return false;
    }
    !std::fs::metadata(shallow_file).is_ok_and(|m| m.len() > 0)
}

/// `GIT_COMMIT_GRAPH_PARANOIA` of `env`: check that commits read from the
/// graph exist in the object database.
pub fn paranoid(env: &dyn Environment) -> bool {
    env.var("GIT_COMMIT_GRAPH_PARANOIA")
        .and_then(|v| rgit_config::value::parse_bool(Some(v.as_encoded_bytes())))
        .unwrap_or(false)
}

/// A commit as the commit-graph describes it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraphCommit {
    /// Parents in header order.
    pub parents: Vec<ObjectId>,
    /// Committer time, seconds since the epoch.
    pub time: i64,
    /// The root tree.
    pub tree: ObjectId,
    /// The generation number (corrected commit date or topological
    /// level, as the graph has it).
    pub generation: u64,
}

/// Why a commit could not be read from the graph.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GraphError {
    /// The extra-edges list points past its end: git reports it once
    /// (`error: <text>`) and reads the commit from the object database.
    ExtraEdges(String),
    /// The graph is damaged in a way git dies on (`fatal: <text>`).
    Fatal(String),
}

/// Commit `id` as `graph` has it; `Ok(None)` when it is not in the graph.
///
/// # Errors
/// A damaged graph, see [`GraphError`].
pub fn read_commit(graph: &Graph, id: &ObjectId) -> Result<Option<GraphCommit>, GraphError> {
    match graph.lookup(id) {
        Some(pos) => read_at(graph, pos).map(Some),
        None => Ok(None),
    }
}

/// The commit at position `pos` of `graph` (from [`Graph::lookup`]).
///
/// # Errors
/// A damaged graph, see [`GraphError`].
pub fn read_at(graph: &Graph, pos: u32) -> Result<GraphCommit, GraphError> {
    let data = match graph.commit_at(pos) {
        Ok(d) => d,
        Err(e @ rgit_commitgraph::ReadError::ExtraEdgesOutOfBounds) => {
            return Err(GraphError::ExtraEdges(e.to_string()));
        }
        Err(e) => return Err(GraphError::Fatal(e.to_string())),
    };
    // Reading a commit reads its generation number too (git dies on a
    // broken overflow table there).
    let generation = graph
        .generation(pos)
        .map_err(|e| GraphError::Fatal(e.to_string()))?;
    let mut parents = Vec::with_capacity(data.parents.len());
    for p in &data.parents {
        match graph.id_at(*p) {
            Some(id) => parents.push(id),
            None => {
                return Err(GraphError::Fatal(
                    rgit_commitgraph::ReadError::InvalidParent(*p).to_string(),
                ));
            }
        }
    }
    Ok(GraphCommit {
        parents,
        time: i64::try_from(data.date).unwrap_or(i64::MAX),
        tree: data.tree,
        generation,
    })
}
