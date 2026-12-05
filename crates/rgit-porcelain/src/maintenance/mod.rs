// SPDX-License-Identifier: MIT
//! Maintenance of the object store and the references (ADR 0005, step 11,
//! #733): counting objects ([`count`]), packing references
//! ([`pack_refs`]), what is reachable ([`reach`]), the loose objects and
//! packs of a repository and writing packs ([`store`]), the contents of a
//! cruft pack ([`cruft`]), pruning unreachable objects ([`prune`]) and
//! writing the commit-graph of the reachable commits ([`commit_graph`]).
//!
//! The functions take the parts of a repository they need (the objects
//! directory, the configuration, the reference store) so that the command
//! line and the facade `rgit` call them with what they have. They print
//! nothing: warnings go to a [`rgit_progress::callback::Sink`], results
//! are returned.

pub mod commit_graph;
pub mod count;
pub mod cruft;
pub mod messages;
pub mod pack_refs;
pub mod prune;
pub mod reach;
pub mod store;

pub use count::{ObjectCounts, count_objects};

/// Seconds since the epoch of a file time (0 when unknown).
pub fn secs(t: std::io::Result<std::time::SystemTime>) -> u64 {
    t.ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map_or(0, |d| d.as_secs())
}

pub use crate::ref_update::shared_repository;
