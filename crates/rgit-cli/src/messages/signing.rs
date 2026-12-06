// SPDX-License-Identifier: MIT
//! Messages of signing and verification (CLEANROOM.md: user-visible
//! strings are reproduced verbatim and collected here).

/// The commit object could not be written (signing failed).
pub use rgit_porcelain::messages::FAILED_TO_WRITE_COMMIT;

/// A tag merged into a commit whose signature could not be checked.
pub const NO_SIGNATURE_SHOWN: &str = "No signature";

// verify-commit / verify-tag

pub const VERIFY_COMMIT_USAGE: &[&str] =
    &["git verify-commit [-v | --verbose] [--raw] <commit>..."];
pub const VERIFY_TAG_USAGE: &[&str] =
    &["git verify-tag [-v | --verbose] [--format=<format>] [--raw] <tag>..."];
pub const HELP_VERBOSE_COMMIT: &str = "print commit contents";
pub const HELP_VERBOSE_TAG: &str = "print tag contents";
pub const HELP_RAW: &str = "print raw gpg status output";
pub const HELP_FORMAT: &str = "format to use for the output";

pub fn commit_not_found(name: &str) -> String {
    format!("commit '{name}' not found.")
}

pub fn tag_not_found(name: &str) -> String {
    format!("tag '{name}' not found.")
}

pub fn non_commit(name: &str, kind: &str) -> String {
    format!("{name}: cannot verify a non-commit object of type {kind}.")
}

pub fn non_tag(name: &str, kind: &str) -> String {
    format!("{name}: cannot verify a non-tag object of type {kind}.")
}

pub const NO_SIGNATURE: &str = "no signature found";

// tag

pub const UNABLE_TO_SIGN_TAG: &str = "unable to sign the tag";

// --show-signature on merges

pub fn merged_tag(name: &str) -> String {
    format!("merged tag '{name}'")
}

/// A `mergetag` whose object is the `n`th parent, where that is not the
/// second of two.
pub fn parent_tagged(n: usize, name: &str) -> String {
    format!("parent #{n}, tagged '{name}'")
}

/// A `mergetag` whose object is not among the commit's parents (as seen
/// through grafts and shallow boundaries).
pub fn tag_names_non_parent(name: &str, object: &str) -> String {
    format!("tag {name} names a non-parent {object}")
}

// merge --verify-signatures

pub fn no_gpg_signature(commit: &str) -> String {
    format!("Commit {commit} does not have a GPG signature.")
}

pub fn bad_gpg_signature(commit: &str, signer: &str) -> String {
    format!("Commit {commit} has a bad GPG signature allegedly by {signer}.")
}

pub fn untrusted_gpg_signature(commit: &str, signer: &str) -> String {
    format!("Commit {commit} has an untrusted GPG signature, allegedly by {signer}.")
}

pub fn good_gpg_signature(commit: &str, signer: &str) -> String {
    format!("Commit {commit} has a good GPG signature by {signer}")
}
