// SPDX-License-Identifier: MIT
//! `git am` (Documentation/git-am.adoc, config/am.adoc), shared by the
//! `rgit am` command, the `apply` back end of `rgit rebase` and the
//! library: a series of mails applied one commit each (#587).
//!
//! The session lives in `.git/rebase-apply` in git's layout (determined
//! by running `git am`): the mails `0001`..., `next` and `last`, the
//! options (`threeway`, `quiet`, `sign`, `utf8`, `keep`, `messageid`,
//! `scissors`, `quoted-cr`, `apply-opt`), `abort-safety`, and for the
//! current mail `info`, `msg`, `patch`, `final-commit` and
//! `author-script`. Options given with `--continue`, `--skip` or
//! `--retry` apply to the current mail only.
//!
//! `--rebasing` (the `rebase --apply` back end): the session is marked by
//! `rebasing`, each mail's `From <commit>` line names the original commit
//! whose message and author are used as they are (`original-commit`), the
//! rewritten commits are listed in `rewritten` for the `post-rewrite`
//! hook, and `ORIG_HEAD` stays rebase's.
//!
//! [`mailbox`] reads the inputs, [`state`] the files of the session and
//! [`session`] runs it; what differs between the command line and the
//! library (applying a patch, the three-way merge, the commit, hooks,
//! output) is the caller's [`session::Host`].

pub mod mailbox;
pub mod session;
pub mod state;

pub use session::{Answer, Host, Session};
pub use state::{Author, Empty, Given, Keep, MailInfo, Settings};
