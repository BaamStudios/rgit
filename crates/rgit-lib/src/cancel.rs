// SPDX-License-Identifier: MIT
//! Cancelling a running operation (ADR 0005, "Cancellation").
//!
//! The token is the one the plumbing crates take
//! ([`rgit_progress::callback::Cancel`]), so a caller hands the same copy
//! to every layer.

use crate::Error;

/// A token that stops an operation from another thread.
///
/// Clone it, hand one copy to the operation through its options and keep
/// the other; [`Cancel::cancel`] makes the operation return
/// [`Error::Cancelled`] at its next check (between files of a status,
/// between commits of a log). Nothing is left half done: operations that
/// write take their locks with guards that are released on the way out.
///
/// ```
/// let cancel = rgit::Cancel::new();
/// let for_worker = cancel.clone();
/// assert!(!for_worker.is_cancelled());
/// cancel.cancel();
/// assert!(for_worker.is_cancelled());
/// ```
pub use rgit_progress::callback::Cancel;

use rgit_progress::callback::Cancelled;

/// The plumbing crates' "cancelled" error, as the library reports it.
impl From<Cancelled> for Error {
    fn from(_: Cancelled) -> Error {
        Error::Cancelled
    }
}

/// `Err(Error::Cancelled)` once the token of an operation's options is
/// cancelled (a coarse check: one relaxed load).
pub(crate) fn check(cancel: Option<&Cancel>) -> crate::Result<()> {
    match cancel {
        Some(c) => Ok(c.check()?),
        None => Ok(()),
    }
}
