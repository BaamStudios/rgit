// SPDX-License-Identifier: MIT
//! Writing the commit-graph of the reachable commits, as `gc` and `fetch`
//! do (`gc.writeCommitGraph`, `fetch.writeCommitGraph`), and the settings
//! of the graph (`core.commitGraph`, `commitGraph.*`,
//! Documentation/config/commitgraph.adoc).

use std::path::{Path, PathBuf};

use rgit_commitgraph::write::{WriteOptions, WriteReport};
use rgit_commitgraph::{Diag, Graph, LoadOptions, ParsedCommit};
use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_object::{Commit, ObjectKind};
use rgit_odb::ObjectDatabase;
use rgit_progress::{Meters, Progress};

pub use crate::commit_graph::{
    changed_paths_version, enabled, history_unchanged, load_options, load_options_for_write,
};

/// Title of the meter of the commits the references point to.
pub const COLLECTING_REFS: &str = "Collecting referenced commits";

/// Write options from the configuration (`commitGraph.*`), with the file
/// permissions `shared_mode` ([`file_mode`]).
pub fn write_options(config: &ConfigSet, hash: HashKind, shared_mode: u32) -> WriteOptions {
    let mut o = WriteOptions::new(hash);
    if let Ok(Some(v)) = config.int("commitgraph.generationversion") {
        o.generation_version = v as u32;
    }
    o.changed_paths_version = changed_paths_version(config);
    o.changed_paths_config = config
        .bool("commitgraph.changedpaths")
        .ok()
        .flatten()
        .unwrap_or(false);
    if let Ok(Some(v)) = config.int("commitgraph.maxnewfilters") {
        o.max_new_filters = u32::try_from(v).ok();
    }
    o.file_mode = shared_mode;
    o
}

/// Permission bits for commit-graph files (`core.sharedRepository`).
pub fn file_mode(config: &ConfigSet) -> u32 {
    let shared = config
        .string("core.sharedrepository")
        .ok()
        .flatten()
        .and_then(|v| rgit_fs::SharedRepository::parse(&v.to_string()).ok());
    match shared {
        Some(s) => s.adjust_file_mode(0o444) & 0o444,
        None => 0o444,
    }
}

/// Objects for writing and verifying: straight from the object database
/// (no replacements).
pub struct DbObjects<'a> {
    /// The object database.
    pub odb: &'a ObjectDatabase,
}

impl rgit_commitgraph::Objects for DbObjects<'_> {
    fn commit(&self, id: &ObjectId) -> Result<Option<ParsedCommit>, rgit_commitgraph::Unparsable> {
        let obj = match self.odb.read(id) {
            Ok(Some(o)) => o,
            _ => return Ok(None),
        };
        if obj.kind != ObjectKind::Commit {
            return Ok(None);
        }
        let c = Commit::parse(self.odb.hash_kind(), &obj.data)
            .map_err(|_| rgit_commitgraph::Unparsable)?;
        let tree = c.tree().map_err(|_| rgit_commitgraph::Unparsable)?;
        let parents = c.parents().map_err(|_| rgit_commitgraph::Unparsable)?;
        let date = c
            .committer()
            .and_then(|s| s.time())
            .map_or(0, |t| u64::try_from(t.seconds).unwrap_or(0));
        Ok(Some(ParsedCommit {
            tree,
            parents,
            date,
        }))
    }

    fn tree(&self, id: &ObjectId) -> Option<Vec<u8>> {
        match self.odb.read(id) {
            Ok(Some(o)) if o.kind == ObjectKind::Tree => Some(o.data),
            _ => None,
        }
    }
}

/// Peel tags until a commit; `None` for other objects or missing ones.
pub fn peel_to_commit(odb: &ObjectDatabase, id: &ObjectId) -> Option<ObjectId> {
    let mut id = *id;
    for _ in 0..64 {
        let obj = odb.read(&id).ok()??;
        match obj.kind {
            ObjectKind::Commit => return Some(id),
            ObjectKind::Tag => {
                let tag = rgit_object::Tag::parse(odb.hash_kind(), &obj.data).ok()?;
                id = tag.object().ok()?;
            }
            _ => return None,
        }
    }
    None
}

/// What [`write_reachable`] writes.
pub struct ReachableWrite<'a> {
    /// The object database.
    pub odb: &'a ObjectDatabase,
    /// The repository's own object directory, where the graph goes.
    pub objects_dir: &'a Path,
    /// The object directory and its alternates, whose graphs are read.
    pub object_dirs: &'a [PathBuf],
    /// The objects the references point to (tags are peeled here,
    /// objects that are no commits left out).
    pub tips: &'a [ObjectId],
    /// The settings of the new graph ([`write_options`]); its meters show
    /// the progress of the write.
    pub options: WriteOptions,
    /// How the existing graph is read ([`load_options_for_write`]).
    pub load: LoadOptions,
    /// Where the meter of the collected commits is drawn.
    pub meters: &'a Meters,
}

/// Write the graph of every commit reachable from `tips`: one file, or a
/// new layer of a split graph with [`WriteOptions::split`]. What was
/// wrong with the existing graph is handed to `diagnostics` as soon as it
/// has been read, before the write starts.
///
/// # Errors
/// The write failed; the text is git's message.
pub fn write_reachable(
    write: ReachableWrite<'_>,
    diagnostics: &mut dyn FnMut(Vec<Diag>),
) -> Result<WriteReport, String> {
    let start: Vec<ObjectId> = write
        .tips
        .iter()
        .filter_map(|id| peel_to_commit(write.odb, id))
        .collect();
    if write.meters.is_shown() {
        let mut p = Progress::start_delayed(COLLECTING_REFS, 0, write.meters);
        let distinct: std::collections::HashSet<_> = start.iter().collect();
        p.set(distinct.len() as u64);
        p.stop();
    }
    let mut found = Vec::new();
    let existing = Graph::load(write.object_dirs, write.load, &mut found);
    diagnostics(found);
    let objects = DbObjects { odb: write.odb };
    rgit_commitgraph::write::write(
        &objects,
        write.objects_dir,
        existing.as_ref(),
        &start,
        &write.options,
    )
    .map_err(|e| e.to_string())
}
