// SPDX-License-Identifier: MIT

//! Reading git packs (`objects/pack/pack-*.{idx,pack}`).
//!
//! Format: `Documentation/gitformat-pack.adoc`.
//!
//! - [`PackIndex`]: `.idx` version 1 and 2 (including 64-bit offsets),
//!   lookup by full id and by abbreviated [`Prefix`](rgit_hash::Prefix).
//! - [`PackData`]: the `.pack` file, entry headers and zlib streams.
//! - [`Pack`]: index plus data; reads objects and resolves `OFS_DELTA` and
//!   `REF_DELTA` chains of any depth iteratively, using a bounded
//!   [`DeltaBaseCache`].
//! - [`PackSet`]: all packs of a directory, newest first, with rescan on a
//!   miss and fallback to another copy when one copy is corrupt.
//! - [`apply_delta`]: the delta format on its own.
//! - [`index_pack`]: index a pack stream (`git index-pack`): object ids,
//!   parallel delta resolution, thin pack completion, `.idx` and `.rev`
//!   output.
//! - [`midx`]: multi-pack indexes (read, write, verify).
//! - [`bitmap`]: reachability bitmaps (`.bitmap`, EWAH): reading, and
//!   writing with git's commit selection.
//! - [`revindex`]: checking `.rev` reverse indexes.
//! - [`mtimes`]: the `.mtimes` files of cruft packs.
//! - [`write`]: writing packs (`pack-objects` without delta search).
//!
//! Objects come back as [`Object`] (= [`rgit_object::RawObject`]): the
//! type ([`rgit_object::ObjectKind`]) and the raw content bytes, without
//! parsing. SHA-1 and SHA-256 repositories are supported; the hash
//! algorithm is passed in, because pack files do not record it.
//!
//! Files are memory mapped (the only `unsafe` code, in `mmap.rs`). Every
//! offset and size read from a file is bounds-checked: corrupt files give
//! [`Error`]s, never panics. `Error`'s `Display` is git's message text.

pub mod bitmap;
mod cache;
mod data;
pub mod deflate;
mod delta;
mod error;
mod index;
pub mod index_pack;
mod inflate_head;
pub mod messages;
pub mod midx;
mod mmap;
pub mod mtimes;
mod notice;
mod pack;
pub mod revindex;
mod store;
mod stream;
pub mod write;

pub use cache::{DEFAULT_DELTA_BASE_CACHE_LIMIT, DeltaBaseCache};
pub use data::{EntryHeader, EntryKind, PACK_HEADER_LEN, PackData, SPARSE_MAX};
pub use delta::{DeltaError, apply_delta, delta_sizes};
pub use error::Error;
pub use index::PackIndex;
pub use notice::{Notice, NoticeSink};
pub use pack::{ExternalBase, Pack};
/// Apply `core.packedGitWindowSize` and `core.packedGitLimit` (0: default).
pub fn set_window_policy(window: u64, limit: u64) {
    mmap::set_policy(window, limit);
}

pub use store::{PackSet, Report};
pub use stream::{EntryPieces, EntryReader};

/// The type of a stored object (the same type as everywhere in rgit).
pub use rgit_object::ObjectKind;

/// An object read from a pack: its type and content. This is
/// [`rgit_object::RawObject`], the form every object store hands out.
pub type Object = rgit_object::RawObject;

#[cfg(test)]
mod tests {
    #[test]
    fn readers_are_send_and_sync() {
        fn check<T: Send + Sync>() {}
        check::<crate::Pack>();
        check::<crate::PackSet>();
        check::<crate::PackIndex>();
        check::<crate::DeltaBaseCache>();
    }
}
