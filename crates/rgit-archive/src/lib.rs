// SPDX-License-Identifier: MIT
//! Archives of trees for rgit (`git archive`, `git upload-archive`,
//! `git get-tar-commit-id`).
//!
//! This crate holds the tar writer ([`tar`]), the zip writer ([`zip`]),
//! the internal gzip ([`gzip`]), the `upload-archive` protocol
//! ([`remote`]) and the engine that walks a tree and writes the entries
//! ([`engine`]), which the `archive` command of `rgit-cli` and
//! `Repository::archive` of the library share. What the engine needs of
//! its caller (content conversion, `export-subst` formats, messages) is
//! the [`engine::Host`] trait.
//!
//! Behaviour follows Documentation/git-archive.adoc,
//! Documentation/git-upload-archive.adoc,
//! Documentation/git-get-tar-commit-id.adoc, Documentation/config/tar.adoc
//! and, where those leave the bytes open, the reference `git` binary.

pub mod engine;
pub mod gzip;
pub mod messages;
pub mod remote;
pub mod tar;
pub mod zip;
