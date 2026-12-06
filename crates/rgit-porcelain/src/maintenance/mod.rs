// SPDX-License-Identifier: MIT
//! Maintenance of the object store and the references (ADR 0005, step 11,
//! #733): counting objects ([`count`]), packing references
//! ([`pack_refs`]), what is reachable ([`reach`]), the loose objects and
//! packs of a repository and writing packs ([`store`]), the contents of a
//! cruft pack ([`cruft`]), pruning unreachable objects ([`prune`]),
//! writing the commit-graph of the reachable commits ([`commit_graph`]),
//! the steps of a repack ([`repack`]), the decisions of `gc` ([`gc`]) and
//! the catalog files of dumb transports ([`server_info`]).
//!
//! The functions take the parts of a repository they need (the objects
//! directory, the configuration, the reference store) so that the command
//! line and the facade `rgit-lib` call them with what they have. They print
//! nothing: warnings go to a [`rgit_progress::callback::Sink`], results
//! are returned.

pub mod auto;
pub mod commit_graph;
pub mod count;
pub mod cruft;
pub mod gc;
pub mod geometric;
pub mod messages;
pub mod midx;
pub mod pack_refs;
pub mod prune;
pub mod reach;
pub mod repack;
pub mod server_info;
pub mod store;

pub use count::{ObjectCounts, count_objects};

/// Whether the automatic maintenance after a command (`git commit`,
/// `git merge`, `git fetch`, ...) runs: `maintenance.auto`, else unless
/// `gc.auto` is 0 or less.
///
/// ```
/// let config = rgit_config::ConfigSet::default();
/// assert!(rgit_porcelain::maintenance::auto_enabled(&config));
/// ```
#[must_use]
pub fn auto_enabled(config: &rgit_config::ConfigSet) -> bool {
    match config.bool("maintenance.auto").ok().flatten() {
        Some(on) => on,
        None => config.int("gc.auto").ok().flatten().is_none_or(|n| n > 0),
    }
}

/// Seconds since the epoch of a file time (0 when unknown).
pub fn secs(t: std::io::Result<std::time::SystemTime>) -> u64 {
    t.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

pub use crate::ref_update::shared_repository;

/// Whether the repository has a promisor remote (a partial clone, which
/// may miss objects): a remote marked with `remote.<name>.promisor` or
/// `remote.<name>.partialCloneFilter`, or `extensions.partialClone`.
pub fn has_promisor_remote(config: &rgit_config::ConfigSet) -> bool {
    use bstr::ByteSlice;
    let marked = config.entries().iter().any(|e| {
        let name = e.name.to_str_lossy();
        let Some((_, key)) = name
            .strip_prefix("remote.")
            .and_then(|rest| rest.rsplit_once('.'))
        else {
            return false;
        };
        match key {
            "promisor" => config.bool(e.name.as_slice()).ok().flatten() == Some(true),
            "partialclonefilter" => e.value.is_some(),
            _ => false,
        }
    });
    marked
        || config
            .get("extensions.partialclone")
            .is_some_and(|e| e.value.is_some())
}
