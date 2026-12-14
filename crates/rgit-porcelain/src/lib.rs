// SPDX-License-Identifier: MIT
//! The git operations of rgit as library code.
//!
//! # Where this crate sits
//!
//! ADR 0005 (`docs/adr/0005-library-api.md`) splits rgit into tiers. The
//! command line and the facade sit side by side on this crate:
//!
//! ```text
//! rgit-cli (the rgit command)          rgit (the facade, semver API)
//!   argv, help, pager, colour,           Repository, options, results,
//!   rendering, exit codes                one Error
//!              │                                   │
//!              ▼                                   ▼
//! rgit-porcelain    this crate: the operations, shared by both;
//!    │              no stability promise
//!    ▼
//! rgit-repo, rgit-odb, rgit-refs, rgit-index, rgit-config, ...  (plumbing)
//! ```
//!
//! Dependencies point downwards only. Programs that embed rgit use the
//! facade `rgit-lib`. A command parses its options, calls this crate and
//! renders the result in git's format; a facade method converts its
//! options, calls the same function and returns API types. The command
//! line uses the facade only to turn an `rgit::Error` into its message and
//! exit code.
//!
//! Everything starts with the repository handle [`Repo`] (ADR 0005,
//! step 2, #723). The operations follow one module per area: status,
//! diff, history (log filters, Bloom filters, describe, blame, name-rev,
//! shortlog), pretty formats, notes, reflogs, signatures, ref-filter
//! formats, grep, index and commit (add, rm, mv, restore, commit, stash,
//! sparse), branches, tags, switch, worktrees, reference updates, merge,
//! the sequencer, apply, bisect, remotes, clone, ls-remote, pull, push,
//! submodules, maintenance and fsck (#725 to #733). The module list with
//! the facade methods that use each is in `docs/library/architecture.md`.
//!
//! # Rules
//!
//! Code in this crate is called by programs that are not `git`, possibly
//! on many repositories and threads at once. It therefore:
//!
//! - **does not print.** What git writes to standard error comes back as
//!   a [`Diagnostic`] (on the handle, [`Repo::take_diagnostics`], or on
//!   the [`Error`]); output is a return value or a `&mut dyn Write`
//!   argument.
//! - **does not exit** and does not panic on bad input. Every failure is
//!   an [`Error`] whose `Display` is the text git prints after `fatal: `.
//! - **does not use the current directory.** It is neither read nor
//!   changed; the directory to work in is an argument ([`Setup::cwd`] of
//!   [`setup::discover`]), and [`setup::make_absolute`] makes a handle
//!   independent of it.
//! - **does not read the environment on its own.** Variables are read
//!   through the [`rgit_config::Environment`] the caller hands over
//!   ([`OpenOptions::new`]); the command line passes the process
//!   environment, a server a fixed [`rgit_config::MapEnv`].
//! - **installs nothing process-wide.** The object database prints
//!   nothing and fetches nothing lazily unless the caller hands it an
//!   error sink and a `rgit_odb::lazy::LazyFetch`; the command line does
//!   so after opening. `GIT_OBJECT_DIRECTORY` and
//!   `GIT_ALTERNATE_OBJECT_DIRECTORIES` come from the environment of the
//!   [`OpenOptions`].
//!
//! Some crates below are still being brought to the same rules (#724).
//!
//! # Example
//!
//! ```no_run
//! use rgit_config::{CommandLine, SystemEnv};
//! use rgit_porcelain::setup::{Discovery, discover, make_absolute};
//! use rgit_porcelain::{OpenOptions, Repo};
//! use rgit_repo::SetupOptions;
//!
//! let env = SystemEnv::default();
//! let opts = SetupOptions::from_env(&env, "/path/to/checkout/src".into());
//! let Discovery::Found(mut setup) = discover(&opts, &env, CommandLine::default(), true)? else {
//!     unreachable!("a required setup finds a repository or fails")
//! };
//! make_absolute(&mut setup);
//! let repo = Repo::open(setup, &OpenOptions::new(&env))?;
//! if let Some(head) = repo.refs.resolve("HEAD") {
//!     println!("HEAD is {}", repo.abbrev(&head, 7));
//! }
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! [`Setup::cwd`]: rgit_repo::Setup::cwd

pub mod add;
pub mod am;
pub mod apply;
pub mod bisect;
pub mod blame;
pub mod bloom;
pub mod branch;
pub mod clone;
pub mod commit;
pub mod commit_graph;
pub mod describe;
pub mod diff;
pub mod error;
pub mod fsck;
pub mod grafts;
pub mod grep;
pub mod history;
pub mod index;
pub mod large;
pub mod ls_remote;
pub mod maintenance;
pub mod merge;
pub mod messages;
pub mod mv;
pub mod name_rev;
pub mod notes;
pub mod object_name;
pub mod objects;
pub mod options;
pub mod patch_id;
pub mod pathspec_attrs;
pub mod pretty;
pub mod pull;
pub mod push;
pub mod ref_filter;
pub mod ref_update;
pub mod reflog;
pub mod refs;
pub mod remote;
mod repo;
pub mod rerere;
pub mod restore;
pub mod revision;
pub mod rm;
pub mod sequencer;
pub mod setup;
pub mod shortlog;
pub mod signature;
pub mod signing;
pub mod sparse;
pub mod sparse_checkout;
pub mod stash;
pub mod status;
pub mod store;
pub mod submodule;
pub mod submodule_dirs;
pub mod switch;
pub mod tag;
pub mod tracking;
pub mod update_ref;
pub mod worktree_content;
pub mod worktrees;

pub use error::{Diagnostic, Error, ErrorKind, Level, Result};
pub use options::{HookContext, OpenOptions, ReusePacks, SharedObjects};
pub use repo::{
    DEFAULT_REPLACE_REF_BASE, MIN_ABBREV, Repo, default_abbrev, load_config, load_replace_refs,
    unique_abbrev,
};
pub use store::{Location, PackStore};
