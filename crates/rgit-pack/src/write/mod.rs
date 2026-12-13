// SPDX-License-Identifier: MIT

//! Writing packs (`git pack-objects`).
//!
//! Format: `Documentation/gitformat-pack.adoc`. Behaviour:
//! `Documentation/git-pack-objects.adoc`.
//!
//! - [`enumerate`]: the objects reachable from some tips and not from
//!   others (`rev-list --objects`), until the revision walker (#78) can do
//!   it.
//! - [`describe`]: type information for a plain list of object ids.
//! - [`pack_order`]: the order git writes objects in.
//! - [`write_pack`]: a version 2 pack. Objects are copied from existing
//!   packs where possible (compressed whole objects, and deltas whose base
//!   is in the same output), the others go through a delta search over a
//!   sliding window (`search.rs`, deltas made by `encode.rs`) and are
//!   stored as `OFS_DELTA`/`REF_DELTA` or whole. [`write_thin_pack`] may
//!   also use objects the reader has as bases (`--thin`).
//! - [`path_groups`]: the objects grouped by path for the delta search
//!   (`--path-walk`).
//! - [`Islands`]: delta islands (`--delta-islands`).
//! - [`PackSummary::indexed`]: the `.idx`/`.rev` content for a written
//!   pack.
//! - [`PackStream`]: the raw writer (header, entries, trailer) for callers
//!   that produce entries themselves.
//!
//! Objects are read through the [`ObjectSource`] trait, because the
//! object database is not a dependency of this crate; [`PackSetSource`]
//! covers packed objects.

mod encode;
mod entry;
mod error;
mod filter;
mod filter_state;
mod island;
pub mod messages;
mod omit_set;
mod output;
mod pack;
mod path_walk;
mod search;
mod source;
mod walk;

pub use encode::delta;
pub use error::{SourceError, WriteError};
pub use filter::{FilterError, ObjectFilter};
pub use filter_state::{FilterState, SparsePatterns, Verdict};
pub use island::Islands;
pub use omit_set::OmitSet;
pub use output::PackStream;
pub use pack::{
    DEFAULT_BIG_FILE_THRESHOLD, DEFAULT_DEPTH, DEFAULT_WINDOW, MAX_DEPTH, PackSummary, Verbatim,
    WriteOptions, WriteProgress, WrittenEntry, write_pack, write_pack_files, write_thin_pack,
};
pub use path_walk::{PathGroups, path_groups};
pub use source::{ObjectSource, PackSetSource, PacksFirst, ShallowSource, SourceStream};
pub use walk::{
    EnumerateOptions, LeaveOut, ListedObject, Phase, Tip, describe, enumerate, enumerate_with,
    enumerate_with_edges, enumerate_with_edges_aggressive, name_hash, pack_order,
    pack_order_tagged, tag_targets,
};
