// SPDX-License-Identifier: MIT
//! The command line's side of `git push`: the status table and the
//! submodules. Matching, checks and the exchange live in
//! `rgit_porcelain::push`.
//!
//! - [`output`]: the table, hints and `Everything up-to-date`.

pub mod output;
pub mod submodules;

pub use rgit_porcelain::push::{Objects, PushRef, Status, check_refs, matching, send};
