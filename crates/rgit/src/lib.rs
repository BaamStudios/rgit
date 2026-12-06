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
//! | Area | API |
//! |---|---|
//! | Open a repository | [`Repository::open`], [`Repository::discover`], [`OpenOptions`] ([`OpenOptions::isolated`], [`OpenOptions::environment`], [`OpenOptions::config_override`], [`OpenOptions::ceiling_dir`]) |
//! | Facts | [`Repository::git_dir`], [`Repository::common_dir`], [`Repository::work_dir`], [`Repository::is_bare`], [`Repository::object_format`] |
//! | Create a repository | [`Repository::init`] with [`InitOptions`] ([`RefFormat`]); [`Repository::clone`] with [`CloneOptions`] |
//! | Configuration | [`Repository::config`] ([`Config`], [`ConfigEntry`]), [`Repository::config_mut`] ([`ConfigEditor`], [`ConfigScope`]) |
//! | Objects | [`Repository::find_object`], [`Repository::find_commit`], [`Repository::find_tree`], [`Repository::find_blob`], [`Repository::find_tag`], [`Repository::blob_reader`], [`Repository::exists`], [`Repository::write_blob`], [`Repository::write_blob_from`] ([`Object`], [`Tree`], [`Blob`], [`Tag`]) |
//! | `HEAD` and references | [`Repository::head`] ([`Head`]), [`Repository::find_reference`], [`Repository::references`] ([`References`] of [`Reference`], [`Target`]); names are bytes |
//! | References as text | [`Repository::for_each_ref`] with [`RefFilterOptions`] ([`FormattedRefs`], [`RefQuoting`]), [`Repository::format_reference`] |
//! | Revisions | [`Repository::rev_parse`] |
//! | History | [`Repository::log`] with [`LogOptions`] ([`Order`], paths, `--grep`/`--author`, mailmap; changed-path Bloom filters); an iterator ([`Log`]) of [`Commit`] |
//! | Commits as text | [`Repository::commit_format`] ([`CommitFormat`]), [`Repository::format_commit`] |
//! | Merge bases, describe, blame | [`Repository::merge_base`], [`Repository::merge_bases`], [`Repository::is_ancestor`], [`Repository::describe`] ([`DescribeOptions`], [`Description`]), [`Repository::blame`] ([`BlameOptions`], [`Blame`]) |
//! | Naming and summarising history | [`Repository::name_rev`], [`Repository::name_revs`] ([`NameRevOptions`]), [`Repository::shortlog`] ([`ShortlogOptions`], [`ShortlogEntry`]) |
//! | Notes | [`Repository::notes`], [`Repository::note`], [`Repository::note_in`], [`Repository::add_note`], [`Repository::copy_note`], [`Repository::remove_note`] ([`Note`], [`NoteOptions`]) |
//! | Reflogs | [`Repository::reflog`] ([`Reflog`], [`ReflogEntry`]), [`Repository::expire_reflogs`] ([`ReflogExpireOptions`]), [`Repository::delete_reflog_entry`] |
//! | Signatures | [`Repository::verify_commit`], [`Repository::verify_tag`] ([`SignatureCheck`], [`SignatureStatus`]) |
//! | Status | [`Repository::status`] with [`StatusOptions`]; a [`Status`] of [`StatusEntry`] ([`State`], [`Change`], [`Conflict`]), renames, upstream ([`UpstreamStatus`]), operation in progress ([`InProgress`]), submodules |
//! | Work tree content | [`Repository::attributes`], [`Repository::attribute_checker`] ([`AttributeChecker`]), [`Repository::convert_to_git`], [`Repository::convert_to_worktree`], [`Repository::content_converter`] ([`ContentConverter`]) |
//! | Diff | [`Repository::diff`] with [`DiffOptions`]: a [`Diff`] of [`DiffEntry`]; patches ([`Patch`], [`Hunk`]), stat and numstat ([`DiffStats`], [`StatOptions`]), raw, name-status, words ([`WordDiff`]), combined diffs of conflicts, diff drivers and textconv |
//! | Search | [`Repository::grep`] with [`GrepOptions`] ([`GrepSource`]); an iterator ([`GrepMatches`]) of [`GrepFile`] |
//! | Index and commit | [`Repository::index`] ([`Index`]), [`Repository::index_editor`] ([`IndexEditor`]), [`Repository::add`], [`Repository::remove`], [`Repository::rename`], [`Repository::reset`] ([`ResetMode`]), [`Repository::restore`], [`Repository::commit`] with [`CommitOptions`] (amend, signing callback, hooks, notes rewrite) |
//! | Stash | [`Repository::stash_push`] ([`StashOptions`]), [`Repository::stashes`] ([`Stash`]), [`Repository::stash_apply`], [`Repository::stash_pop`] ([`StashApplyOptions`]), [`Repository::stash_drop`], [`Repository::stash_show`], [`Repository::stash_branch`], [`Repository::stash_clear`], [`Repository::stash_create`], [`Repository::stash_store`] |
//! | Branches and tags | [`Repository::branches`] ([`Branch`]), [`Repository::create_branch`] ([`BranchOptions`], [`Tracking`]), [`Repository::delete_branch`], [`Repository::rename_branch`], [`Repository::set_upstream`], [`Repository::tags`], [`Repository::create_tag`] ([`TagOptions`]), [`Repository::delete_tag`] |
//! | Switch, worktrees, transactions | [`Repository::switch`] ([`SwitchOptions`]), [`Repository::worktrees`], [`Repository::add_worktree`] ([`WorktreeAddOptions`]), [`Repository::remove_worktree`], [`Repository::transaction`] ([`ReferenceTransaction`]) |
//! | Merge | [`Repository::merge`] and [`Repository::merge_heads`] with [`MergeOptions`] ([`MergeStrategy`], [`FastForward`]) giving a [`MergeOutcome`]; [`Repository::merge_trees`] ([`TreeMerge`]) |
//! | Cherry-pick, revert, rebase | [`Repository::cherry_pick`], [`Repository::revert`] ([`PickOptions`]), [`Repository::rebase`] ([`RebaseOptions`], [`RebaseTodo`], [`RebaseCommand`], [`RebaseCallbacks`]), [`Repository::continue_operation`], [`Repository::skip_operation`], [`Repository::abort_operation`] ([`SequenceOutcome`]) |
//! | Patches | [`Repository::apply`] with [`ApplyOptions`] ([`ApplyTarget`]) giving an [`ApplyOutcome`] |
//! | Bisect | [`Repository::bisect_start`] ([`BisectOptions`]), [`Repository::bisect_mark`] ([`BisectMark`]), [`Repository::bisect_next`] ([`BisectStep`]), [`Repository::bisect_reset`], [`Repository::bisect_terms`] |
//! | Remotes and transfer | [`Repository::remotes`] ([`Remote`]), [`Repository::add_remote`], [`Repository::fetch`] ([`FetchOptions`], [`FetchOutcome`]), [`Repository::push`] ([`PushOptions`], [`PushOutcome`]), [`Repository::pull`] ([`PullOptions`]), [`Repository::ls_remote`] ([`LsRemoteOptions`]), [`Repository::submodules`], [`Repository::submodule_update`] |
//! | Credentials | [`Credentials`] (callback), [`HelperCredentials`], [`Repository::fill_credential`], [`Repository::approve_credential`], [`Repository::reject_credential`] |
//! | Maintenance | [`Repository::gc`] ([`GcOptions`]), [`Repository::repack`], [`Repository::prune`], [`Repository::pack_refs`], [`Repository::commit_graph_write`], [`Repository::multi_pack_index_write`], [`Repository::maintenance_run`] ([`MaintenanceTask`]), [`Repository::fsck`] ([`FsckOptions`], [`FsckReport`]), [`Repository::count_objects`] |
//! | Progress and cancelling | [`Cancel`] in the options of long operations; [`Progress`], [`Messages`] and [`Meters`] for transfer and maintenance |
//! | Errors and warnings | [`Error`], [`Result`], [`Diagnostic`] ([`Level`]), [`Repository::take_diagnostics`] |
//!
//! Sparse checkouts and the sparse index are honoured by every operation
//! that reads or writes the index. Each area has a guide in
//! `docs/library`; the [API roadmap] lists what is done and what is left.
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
//!   [`OpenOptions::isolated`] leaves empty. (Programs the library runs,
//!   such as hooks, filter drivers and credential helpers, still inherit
//!   the environment of the process, and the local time zone comes from
//!   the process when the [`Environment`] sets no `TZ`; #724.)
//! - **It does not write unless asked to.** Reading operations
//!   ([`Repository::status`], [`Repository::diff`], [`Repository::log`],
//!   ...) never write; [`Repository::status`] does not refresh the index
//!   file. Writing is what the writing operations of the table above do,
//!   under git's lock files ([`Error::Locked`] when another writer holds
//!   one). Hooks run only when the options ask for them (for example
//!   [`CommitOptions::run_hooks`]).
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
//! The crate covers the areas of ADR 0005 (status of 6 December 2026 in
//! the [API roadmap]) and is not published yet (the name on crates.io is
//! open, #735). Until version 1.0, minor versions (`0.x`)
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
//! - [Getting started]: the dependency, opening, environments, the
//!   reading operations with examples, cancellation, errors; links to
//!   the guide of every area.
//! - [Architecture]: the crates and how a call flows through them.
//! - [Performance]: the rules for the library layer.
//! - [API roadmap]: what is done and what is left.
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
mod diff_select;
mod error;
mod grep;
mod history;
mod index;
mod init;
mod layout;
mod log;
mod maintenance;
mod merge;
mod messages;
mod name_rev;
mod notes;
mod object;
mod pretty;
mod progress;
mod ref_filter;
mod reflog;
mod refs;
mod remote;
mod repository;
mod revision;
mod shortlog;
mod signature;
mod signing;
mod status;
mod worktree_content;

pub use apply::{
    AppliedFile, ApplyFavor, ApplyOptions, ApplyOutcome, ApplyTarget, FileResult, RejectedHunk,
    WhitespaceAction,
};
pub use bisect::{BisectMark, BisectOptions, BisectStep, BisectVerdict, ResetWhenFound};
pub use branch::{
    Branch, BranchCreated, BranchFilter, BranchKind, BranchOptions, Branches, DeleteBranchOptions,
    DeleteTagOptions, Expected, ReferenceTransaction, RenameBranchOptions, SwitchOptions,
    SwitchOutcome, TagOptions, TagReference, TagSigner, Tags, Tracking, Worktree,
    WorktreeAddOptions,
};
pub use cancel::Cancel;
pub use config::{Config, ConfigEditor, ConfigEntry, ConfigScope};
pub use credentials::{Credential, CredentialError, Credentials, HelperCredentials};
pub use diff::{ColorMoved, ColorMovedWs};
pub use diff::{
    Diff, DiffAlgorithm, DiffEntry, DiffLine, DiffOptions, DiffStats, DiffStatus, DirstatOptions,
    FileStats, Hunk, HunkLines, Hunks, LineOrigin, Patch, StatOptions, WordDiff,
};
pub use error::{Diagnostic, Error, Level, Result, Source};
pub use grep::{GrepFile, GrepLine, GrepLines, GrepMatches, GrepOptions, GrepSource};
pub use history::{
    Blame, BlameHunk, BlameLine, BlameOptions, DescribeOptions, Description, PatternSyntax,
};
pub use index::{
    AddOptions, AddOutcome, CommitOptions, CommitSigner, Index, IndexEditor, IndexEntries,
    IndexEntry, MessageCleanup, MoveOptions, RemoveOptions, ResetMode, ResetOptions,
    RestoreOptions, SparseCheckoutOptions, SparsePatterns, Stash, StashApplyOptions, StashHunk,
    StashOptions, StashOutcome, StashShow, StashShowSettings,
};
pub use init::{InitOptions, RefFormat};
pub use log::{Commit, Log, LogOptions, Order, Signature, Time};
pub use maintenance::{
    CommitGraphOptions, CommitGraphReport, FsckFinding, FsckOptions, FsckReport, GcOptions,
    GcReport, MaintenanceAutoOptions, MaintenanceAutoReport, MaintenanceTask,
    MultiPackIndexOptions, ObjectCounts, PackRefsOptions, PruneOptions, PruneReport, Pruned,
    RepackOptions, RepackReport,
};
pub use merge::{
    AmEmpty, AmFormat, AmOptions, AmOutcome, OperationCallbacks, PickCallbacks, RebaseEmpty,
};
pub use merge::{
    ConflictSide, FastForward, MergeConflict, MergeOptions, MergeOutcome, MergeStrategy, Operation,
    PickOptions, RebaseCommand, RebaseOptions, RebaseOutcome, RebaseTodo, SequenceOutcome,
    TreeMerge,
};
pub use merge::{FixupMessage, MessageKind, MessageRequest, PickEmpty, RebaseCallbacks};
pub use merge::{StrategyRequest, StrategyResult};
pub use name_rev::NameRevOptions;
pub use notes::{Note, NoteOptions};
pub use object::{
    Blob, BlobReader, EntryMode, Object, ObjectKind, Tag, Tree, TreeEntries, TreeEntry,
};
pub use pretty::CommitFormat;
pub use progress::Sink;
pub use ref_filter::{FormattedRef, FormattedRefs, RefFilterOptions, RefQuoting};
pub use reflog::{Reflog, ReflogEntry, ReflogExpireOptions, ReflogExpireReport};
pub use refs::{Head, Reference, References, Target};
pub use remote::{
    CloneOptions, FetchOptions, FetchOutcome, FetchStatus, FetchUpdate, LsRemoteOptions,
    MessageLevel, Messages, Meters, Progress, PullOptions, PullOutcome, PushOptions, PushOutcome,
    PushStatus, PushUpdate, Remote, RemoteReference, SharedCredentials, Submodule, SubmoduleState,
    SubmoduleUpdateOptions, TagFetch, shared_credentials,
};
pub use remote::{
    PullRebase, PushSigner, SubmodulePush, SubmoduleUpdateMode, SubmoduleVisit, TodoEditor,
    UpdateCommand,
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
