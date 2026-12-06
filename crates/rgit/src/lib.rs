// SPDX-License-Identifier: MIT
//! rgit as a library: open git repositories and ask them questions from
//! your own Rust program, without starting `git`.
//!
//! rgit is a clean-room reimplementation of git in Rust. This crate is its
//! documented, versioned entry point for other programs: forges and CI
//! servers that serve many repositories from one process, editors that
//! show the status of a work tree on a background thread, build and
//! release tools that need "which commit is this" without parsing the
//! output of a command. It is a small facade over the internal `rgit-*`
//! crates, which stay free to change.
//!
//! # Quick start
//!
//! ```no_run
//! use rgit::{LogOptions, Repository, StatusOptions};
//!
//! fn main() -> rgit::Result<()> {
//!     // The top of a work tree, its `.git` directory or a bare repository.
//!     let repo = Repository::open("/path/to/checkout")?;
//!
//!     // Where are we?
//!     let head = repo.head()?;
//!     match (head.shorthand(), head.id()) {
//!         (Some(branch), _) => println!("on branch {branch}"),
//!         (None, Some(id)) => println!("HEAD detached at {id:.7}"),
//!         (None, None) => {}
//!     }
//!
//!     // What has changed? (`git status --short`)
//!     for entry in repo.status(StatusOptions::new())?.entries {
//!         let [x, y] = entry.code();
//!         println!("{}{} {}", x as char, y as char, entry.path);
//!     }
//!
//!     // What happened lately? (`git log --oneline -5`)
//!     for commit in repo.log(LogOptions::new().max_count(5))? {
//!         let commit = commit?;
//!         println!("{:.7} {}", commit.id, commit.summary());
//!     }
//!
//!     // Any revision expression of gitrevisions(7).
//!     let tree = repo.rev_parse("HEAD~1^{tree}")?;
//!     println!("tree of HEAD~1: {tree}");
//!     Ok(())
//! }
//! ```
//!
//! More complete programs are in the `examples/` directory of this crate
//! (`cargo run -p rgit --example status -- <dir>`).
//!
//! # The API at a glance
//!
//! | Task | API |
//! |---|---|
//! | Open a repository | [`Repository::open`], [`Repository::discover`], [`OpenOptions`] ([`OpenOptions::isolated`], [`OpenOptions::environment`], [`OpenOptions::config_override`], [`OpenOptions::ceiling_dir`]) |
//! | Facts | [`Repository::git_dir`], [`Repository::common_dir`], [`Repository::work_dir`], [`Repository::is_bare`], [`Repository::object_format`] |
//! | `HEAD` and references | [`Repository::head`] ([`Head`]), [`Repository::find_reference`], [`Repository::references`] ([`Reference`], [`Target`]) |
//! | Revisions | [`Repository::rev_parse`] |
//! | History | [`Repository::log`] with [`LogOptions`] and [`Order`]; an iterator ([`Log`]) of [`Commit`] |
//! | Status | [`Repository::status`] with [`StatusOptions`] and [`UntrackedFiles`]; a [`Status`] of [`StatusEntry`] ([`State`], [`Change`], [`Conflict`]) |
//! | Create a repository | [`Repository::init`] with [`InitOptions`] ([`RefFormat`]) |
//! | Configuration | [`Repository::config`] ([`Config`], [`ConfigEntry`]), [`Repository::config_mut`] ([`ConfigEditor`], [`ConfigScope`]) |
//! | Objects | [`Repository::find_object`], [`Repository::find_commit`], [`Repository::find_tree`], [`Repository::find_blob`], [`Repository::find_tag`], [`Repository::blob_reader`], [`Repository::exists`], [`Repository::write_blob`], [`Repository::write_blob_from`] |
//! | Cancelling | [`Cancel`], passed in the options of [`Repository::status`] and [`Repository::log`] |
//! | Errors and warnings | [`Error`], [`Result`], [`Diagnostic`] ([`Level`]), [`Repository::take_diagnostics`] |
//!
//! Further areas (diff, commit, branches, merge, fetch and push) are added step by step; the
//! [API roadmap] lists each with its status and issue.
//!
//! # What a library call does not do
//!
//! - **It does not print.** Messages the `git` command would write to
//!   standard error come back as [`Diagnostic`]s
//!   ([`Repository::take_diagnostics`], [`Error::diagnostics`]).
//! - **It does not exit or panic on bad input.** Every failure is an
//!   [`Error`]; a damaged repository is ordinary input.
//! - **It does not depend on the process.** The repository is the
//!   directory given to [`Repository::open`]; the current directory is
//!   read once to resolve a relative path and never changed, and
//!   `GIT_DIR` and its relatives play no part. Environment variables are
//!   read through the [`Environment`] of [`OpenOptions`], which
//!   [`OpenOptions::isolated`] leaves empty. (A few plumbing crates still
//!   read `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_ALLOC_LIMIT` and `TZ`
//!   from the process; issue #724 removes that.)
//! - **It does not write unless asked to.** Only [`Repository::init`],
//!   [`Repository::write_blob`], the [`ConfigEditor`], the
//!   [`IndexEditor`] and the operations of the index and commit area
//!   ([`Repository::add`], [`Repository::remove`],
//!   [`Repository::commit`], [`Repository::reset`],
//!   [`Repository::restore`]) write; [`Repository::status`] does not
//!   refresh the index file. Hooks run only when asked
//!   ([`CommitOptions::run_hooks`]).
//!
//! The exact state of each guarantee, and what is planned, is in the
//! [library overview].
//!
//! # Names are byte strings
//!
//! git does not require reference names and file names to be UTF-8, so
//! this API hands them out as [`BString`] and takes `impl AsRef<[u8]>`
//! (a `&str` works). Paths in the file system are [`std::path::Path`].
//!
//! # Threads
//!
//! [`Repository`] is `Send + Sync`: open once, use from many threads;
//! every operation takes `&self`. Long operations take a [`Cancel`] token
//! in their options and stop with [`Error::Cancelled`] when another thread
//! cancels it. There is no async API; move a handle into your runtime's
//! blocking pool.
//!
//! # Stability
//!
//! The crate is at step 1 of ADR 0005 and is not published yet (the name
//! on crates.io is open, #735). Until version 1.0, minor versions (`0.x`)
//! may change the API; enums and structs that will grow are
//! `#[non_exhaustive]` already, options are builders. Only this crate and
//! its re-exports ([`ObjectId`], [`HashKind`], [`Environment`],
//! [`MapEnv`], [`SystemEnv`], [`BStr`], [`BString`]) are API; the other
//! `rgit-*` crates make no promise.
//!
//! # Documentation
//!
//! - [Library overview][library overview]: purpose, tiers, stability,
//!   guarantees.
//! - [Getting started]: the dependency, opening, environments, every
//!   operation with examples, cancellation, errors.
//! - [Architecture]: the crates and how a call flows through them.
//! - [Performance]: the rules for the library layer.
//! - [API roadmap]: what is done, in progress and planned.
//! - [ADR 0005]: the decision and the plan.
//!
//! [library overview]: https://github.com/BaamStudios/rgit/blob/main/docs/library/README.md
//! [Getting started]: https://github.com/BaamStudios/rgit/blob/main/docs/library/getting-started.md
//! [Architecture]: https://github.com/BaamStudios/rgit/blob/main/docs/library/architecture.md
//! [Performance]: https://github.com/BaamStudios/rgit/blob/main/docs/library/performance.md
//! [API roadmap]: https://github.com/BaamStudios/rgit/blob/main/docs/library/api-roadmap.md
//! [ADR 0005]: https://github.com/BaamStudios/rgit/blob/main/docs/adr/0005-library-api.md

// The code of the guides in docs/library is compiled with the doc tests,
// so the guides cannot drift from the API.
#[cfg(doctest)]
macro_rules! guides {
    ($($name:ident = $file:literal;)*) => {
        $(
            #[doc = include_str!(concat!("../../../docs/library/", $file))]
            struct $name;
        )*
    };
}
#[cfg(doctest)]
guides! {
    GettingStartedGuide = "getting-started.md";
    ApplyGuide = "apply.md";
    BisectGuide = "bisect.md";
    BranchesGuide = "branches.md";
    CredentialsGuide = "credentials.md";
    DiffGuide = "diff.md";
    GrepGuide = "grep.md";
    HistoryGuide = "history.md";
    IndexAndCommitGuide = "index-and-commit.md";
    MaintenanceGuide = "maintenance.md";
    MergeGuide = "merge.md";
    PrettyGuide = "pretty.md";
    RefFilterGuide = "ref_filter.md";
    RevisionsGuide = "revisions.md";
    SparseGuide = "sparse.md";
    StashGuide = "stash.md";
    StatusGuide = "status.md";
    TransferGuide = "transfer.md";
    WorktreeContentGuide = "worktree_content.md";
}

mod apply;
mod bisect;
mod branch;
mod cancel;
mod config;
mod convert;
mod credentials;
mod diff;
mod error;
mod grep;
mod history;
mod index;
mod init;
mod log;
mod maintenance;
mod merge;
mod messages;
mod name_rev;
mod notes;
mod object;
mod pretty;
mod ref_filter;
mod reflog;
mod refs;
mod remote;
mod repository;
mod revision;
mod shortlog;
mod signature;
mod status;
mod worktree_content;

pub use apply::{
    AppliedFile, ApplyOptions, ApplyOutcome, ApplyTarget, FileResult, RejectedHunk,
    WhitespaceAction,
};
pub use bisect::{BisectMark, BisectOptions, BisectStep};
pub use branch::{
    Branch, BranchCreated, BranchFilter, BranchKind, BranchOptions, Branches, Expected,
    ReferenceTransaction, SwitchOptions, SwitchOutcome, TagOptions, TagReference, Tags, Tracking,
    Worktree, WorktreeAddOptions,
};
pub use cancel::Cancel;
pub use config::{Config, ConfigEditor, ConfigEntry, ConfigScope};
pub use credentials::{Credential, CredentialError, Credentials, HelperCredentials};
pub use diff::{
    Diff, DiffAlgorithm, DiffEntry, DiffLine, DiffOptions, DiffStats, DiffStatus, FileStats, Hunk,
    HunkLines, Hunks, LineOrigin, Patch, StatOptions, WordDiff,
};
pub use error::{Diagnostic, Error, Level, Result, Source};
pub use grep::{GrepFile, GrepLine, GrepLines, GrepMatches, GrepOptions, GrepSource};
pub use history::{
    Blame, BlameHunk, BlameLine, BlameOptions, DescribeOptions, Description, PatternSyntax,
};
pub use index::{
    AddOptions, AddOutcome, CommitOptions, Index, IndexEditor, IndexEntries, IndexEntry,
    MessageCleanup, MoveOptions, RemoveOptions, ResetMode, RestoreOptions, Stash,
    StashApplyOptions, StashOptions, StashOutcome, StashShow,
};
pub use init::{InitOptions, RefFormat};
pub use log::{Commit, Log, LogOptions, Order, Signature, Time};
pub use maintenance::{
    CommitGraphOptions, CommitGraphReport, FsckFinding, FsckOptions, FsckReport, GcOptions,
    GcReport, MaintenanceTask, MultiPackIndexOptions, ObjectCounts, PackRefsOptions, PruneOptions,
    PruneReport, Pruned, RepackOptions, RepackReport,
};
pub use merge::{
    ConflictSide, FastForward, MergeConflict, MergeOptions, MergeOutcome, MergeStrategy, Operation,
    PickOptions, RebaseCommand, RebaseOptions, RebaseOutcome, RebaseTodo, SequenceOutcome,
    TreeMerge,
};
pub use merge::{FixupMessage, MessageKind, MessageRequest, RebaseCallbacks};
pub use name_rev::NameRevOptions;
pub use notes::{Note, NoteOptions};
pub use object::{
    Blob, BlobReader, EntryMode, Object, ObjectKind, Tag, Tree, TreeEntries, TreeEntry,
};
pub use pretty::CommitFormat;
pub use ref_filter::{FormattedRef, FormattedRefs, RefFilterOptions, RefQuoting};
pub use reflog::{Reflog, ReflogEntry, ReflogExpireOptions, ReflogExpireReport};
pub use refs::{Head, Reference, References, Target};
pub use remote::{
    CloneOptions, FetchOptions, FetchOutcome, FetchStatus, FetchUpdate, LsRemoteOptions,
    MessageLevel, Messages, Meters, Progress, PullOptions, PullOutcome, PushOptions, PushOutcome,
    PushStatus, PushUpdate, Remote, RemoteReference, SharedCredentials, Submodule, SubmoduleState,
    SubmoduleUpdateOptions, TagFetch, shared_credentials,
};
pub use repository::{OpenOptions, Repository};
pub use shortlog::{ShortlogEntry, ShortlogGroup, ShortlogOptions};
pub use signature::{SignatureCheck, SignatureStatus, TrustLevel};
pub use status::{
    AheadBehind, BranchStatus, Change, Conflict, IgnoreSubmodules, InProgress, RebaseInProgress,
    RenameSource, Renames, State, Status, StatusEntry, StatusOptions, SubmoduleStatus,
    UntrackedFiles, UpstreamStatus,
};
pub use worktree_content::{
    AttrState, AttrValue, AttributeChecker, AttributeSource, ContentConverter,
};

/// Byte strings: the type of reference names and repository paths.
pub use bstr::{BStr, BString};
/// The environment a repository is opened with, and two implementations:
/// the process ([`SystemEnv`]) and a fixed map ([`MapEnv`]).
pub use rgit_config::{Environment, MapEnv, SystemEnv};
/// Object names.
pub use rgit_hash::{HashKind, ObjectId};

// A repository handle is shared between threads (ADR 0005, "Threads").
const _: () = {
    const fn shared<T: Send + Sync>() {}
    shared::<Repository>();
    shared::<OpenOptions>();
    shared::<Error>();
    shared::<Cancel>();
    shared::<InitOptions>();
    shared::<ConfigEditor>();
    shared::<Blob>();
    shared::<Tree>();
    const fn sendable<T: Send>() {}
    sendable::<BlobReader>();
};
