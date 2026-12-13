// SPDX-License-Identifier: MIT
//! Receiving a pack into a repository, as library calls: what `index-pack`,
//! `unpack-objects` and the object checks of `receive-pack` do, without
//! process-wide state (no environment, no current directory, no printing,
//! no child processes).
//!
//! * [`store_pack`]: `index-pack --stdin`, a pack kept as a pack.
//! * [`unpack_objects`]: `unpack-objects`, a pack stored as loose objects.
//! * [`Checks`]: fsck of the objects and their links
//!   (`--strict`, `--fsck-objects`), driven by [`FsckSettings`].
//! * [`check_connected`]: the connectivity check of new tips.
//! * [`Quarantine`]: the temporary object directory of a push.
//!
//! Diagnostics go to a [`Report`] the caller supplies; operations take a
//! [`Cancel`](rgit_progress::callback::Cancel) token and a progress
//! callback ([`Progress`](rgit_pack::index_pack::Progress)).

mod checks;
mod config;
mod connectivity;
pub mod messages;
mod quarantine;
mod report;
mod settings;
mod store;
mod unpack;

pub use checks::{CheckError, Checks};
pub use config::PackSettings;
pub use connectivity::{Disconnected, check_connected, unreached};
pub use quarantine::{Quarantine, migrate};
pub use report::{Discard, Level, Report};
pub use settings::{FsckSettings, read_skiplist};
pub use store::{Error, StoreParams, StoredPack, rev_name, store_pack, write_file, write_keep};
pub use unpack::{UnpackError, UnpackParams, Unpacked, unpack_objects};
