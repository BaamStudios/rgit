# rgit as a library

rgit is a clean-room reimplementation of git in Rust. Besides the `rgit`
command, it is a set of Rust crates that a program can link against to read
and (later) change git repositories in its own process, without starting
`git` or `rgit` and without parsing their output.

The decision and the plan are in
[ADR 0005](../adr/0005-library-api.md) (epic #587, milestone M6). This
directory documents the library for the people who use it and for the
people who work on it.

| Page | For |
|---|---|
| [Getting started](getting-started.md) | Adding the dependency, opening a repository, the operations of today, cancellation, errors |
| [Work tree content](worktree_content.md) | Attributes of paths, converting content between work tree and repository, filter drivers |
| [Revisions and history sources](revisions.md) | `rev_parse` and `log` with replace refs, grafts, shallow clones, the commit-graph and reftable; which variables are read |
| [Index and commit](index-and-commit.md) | Staging, removing, committing (identity, amend, hooks), reset and restore; the index handle and its lock |
| [Stash](stash.md) | `stash_push`, `stashes`, `stash_apply`, `stash_pop`, `stash_drop`: how entries are stored and applied |
| [Architecture](architecture.md) | The crates, the data flow of `open`, `status` and `log`, process-wide state, how the command line uses the same code |
| [Status](status.md) | `Repository::status`: entries, renames, upstream and ahead/behind, operations in progress, submodules, cost |
| [Merge, cherry-pick, revert, rebase](merge.md) | `merge`, `merge_trees`, `cherry_pick`, `revert`, `rebase`, and going on with `continue_operation`, `skip_operation`, `abort_operation` (#731) |
| [Commits as text](pretty.md) | `format_commit`, mailmap and encodings, notes, reflogs, signature verification, shortlog, name-rev (#728) |
| [Performance](performance.md) | The rules that keep the library layer as fast as the command line, and how they relate to M8 |
| [API roadmap](api-roadmap.md) | Every area of the API with its status (done, in progress, planned) and issue |
| [Purity](purity.md) | What "no printing, no exit, no process state" means in code, and the check that enforces it (#734) |

The API reference is the rustdoc of the facade crate: `cargo doc -p rgit
--open`. Runnable programs are in [`crates/rgit/examples`](../../crates/rgit/examples/).

## What it is for

The library is meant for programs that work with many repositories, for a
long time, from many threads, and that must not be disturbed by what a
command line tool does to its process:

- **Forges and CI servers**: list references, resolve revisions, walk
  history, compute the status of a checkout, for thousands of repositories
  in one long-running server process, with settings given by the server and
  not taken from the user who happens to run it.
- **Editors and IDEs**: the status of the open work tree and the history of
  the current branch on a background thread, cancelled when the user moves
  on.
- **Build, release and developer tools**: "which commit am I building",
  "what changed since the last tag", "is the work tree clean", without
  spawning a process and parsing text.

## Three tiers

```
rgit-cli          the rgit command: arguments, help, pager, colour,
   |              rendering of results, exit codes
   v
rgit              the facade: Repository and a few value types;
   |              documented, semantic versioning, small
   v
rgit-porcelain    the operations (status, history, checkout, sequencer,
   |              transfer ...) moved out of rgit-cli; typed errors,
   |              no printing; no stability promise
   v
rgit-repo, rgit-odb, rgit-refs, rgit-index, rgit-revwalk, rgit-diff, ...
                  the plumbing: one crate per subsystem; no stability promise
```

- **Plumbing crates** (`rgit-hash`, `rgit-object`, `rgit-odb`, `rgit-pack`,
  `rgit-refs`, `rgit-config`, `rgit-index`, `rgit-revwalk`, ...): file
  formats and algorithms, one crate per subsystem
  ([ADR 0003](../adr/0003-architecture.md)). They are complete enough to run
  every git command, but their APIs follow what the command line needs and
  change whenever that is convenient. See the
  [crate map](architecture.md#crate-map).
- **`rgit-porcelain`**: the operations a git user thinks in (status, log,
  commit, switch, merge, fetch, push). Today they live in `rgit-cli` and are
  written for one process that runs one command: they print, exit, read the
  environment and change the current directory. Step 2 of ADR 0005 creates
  `rgit-porcelain` with the repository handle (#723, being done now); the
  other groups of modules follow one at a time (#725 to #733).
- **`rgit` (the facade)**: the crate other programs depend on. One handle,
  `rgit::Repository`, operations as methods, options as builders, results as
  plain data, one error enum. It holds API types, composition and
  documentation, not algorithms. Until the porcelain has moved, the facade
  has about 1,200 lines of its own glue for revisions, content conversion
  and the status walk; the steps above replace that glue with calls into
  `rgit-porcelain`.

Dependencies point downwards only. The command line may use all three lower
tiers: the facade where its data is enough, `rgit-porcelain` for what only
git's output formats need.

## What is stable

| Crate | Promise |
|---|---|
| `rgit` | The public API. Semantic versioning: `0.x` while ADR 0005 is carried out (a minor version may break the API), `1.0` once the areas of the [roadmap](api-roadmap.md) are covered and their commands run through the library. Enums and result structs that will grow are `#[non_exhaustive]`, options are builders without public fields, so growth is not a breaking change. |
| Re-exports of `rgit` | `ObjectId`, `HashKind` (from `rgit-hash`), `Environment`, `MapEnv`, `SystemEnv` (from `rgit-config`), `BStr`, `BString` (from `bstr`). These are part of the API: a breaking change to one of them is a breaking change of `rgit`. |
| `rgit-porcelain`, all other `rgit-*` crates | Internal. No promise; any release may change any API. If they are published (the facade needs them on crates.io), each release is a new `0.x` and the facade pins exact versions. |

Nothing is published to crates.io yet: `crates/rgit` has `publish = false`.
The name `rgit` on crates.io belongs to another project; how the facade will
be published is open (#735). Until then, depend on the repository (see
[Getting started](getting-started.md#adding-the-dependency)).

The minimum supported Rust version is the `rust-version` of the workspace
(1.88 today); raising it is a minor release.

## Guarantees

ADR 0005 promises that a library call leaves the host process alone. The
table says exactly what is true for the facade today and what is still
missing. "The facade" means the code in `crates/rgit` *and* the plumbing it
calls for the operations it offers.

| Guarantee | Today | Planned |
|---|---|---|
| **No printing.** Messages git would write to standard error come back as `Diagnostic`s (on the error, or from `Repository::take_diagnostics`). | True for the facade. `crates/rgit` has no `print!`/`eprint!`; the object database's report of damaged object copies is redirected into the handle's diagnostics. About 85 print sites remain in plumbing crates (`rgit-fetch`, `rgit-convert`, `rgit-transport`, `rgit-pack`, ...), on paths the facade does not use yet. | Removed crate by crate (#724); enforced in CI by the purity check (#734, [purity](purity.md)). |
| **No exit, no panic on bad input.** Every failure is an `rgit::Error`; a damaged repository is ordinary input. | True for the facade: no `process::exit`, no `Die`. | `rgit-porcelain` follows the same rule from the first module that moves (#723). |
| **No change of the current directory.** | True. `Repository::open` resolves a relative path once against the current directory; every path the handle keeps is absolute, and nothing reads the current directory afterwards. Paths in revisions (`HEAD:src/lib.rs`) count from the top of the work tree. | The command line's handle still changes directory during setup; it goes away with step 2 (#723). |
| **No implicit environment.** Variables are read through the `Environment` the repository was opened with; `OpenOptions::isolated()` reads nothing from the process. `GIT_DIR`, `GIT_WORK_TREE`, `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, `GIT_CEILING_DIRECTORIES` are never read; they are options. | True for the facade's own code and for configuration, attributes and ignore files. Still read from the process by plumbing on the facade's paths: `GIT_ALTERNATE_OBJECT_DIRECTORIES` (`rgit-odb`, when the object database opens), `GIT_ALLOC_LIMIT` (`rgit-object`, once per process), `TZ` and `GIT_TEST_DATE_NOW` (`rgit-date`, for dates in revisions such as `@{yesterday}`). | Each becomes an argument or a field of the handle (#724). |
| **No process-wide state.** No statics with settings, no signal handlers, no exit hooks, no threads that outlive a call. | The facade installs nothing. Process-wide statics still exist in plumbing crates (lazy-fetch hook in `rgit-odb`, path protection and sparse-index hooks in `rgit-index`, the lock file registry of `rgit-fs`, ...); the facade does not set them, but the command line does, so a program that links both sees them. | Fields of the handle or arguments; the `rgit-fs` cleanup registry becomes opt-in (#724). See [architecture](architecture.md#process-wide-state). |
| **Cancellable.** Long operations take a `Cancel` token and return `Error::Cancelled` at the next check. | `status` (between tree entries, index entries and directories) and `log` (between commits). `head`, `references`, `find_reference` and `rev_parse` are short and take no token. | Every long operation of the later steps takes `cancel` and a `Progress` callback in its options (#723 onwards). |
| **Thread-safe handles.** One `Repository` serves many threads; operations take `&self`. | True. `Repository`, `OpenOptions`, `Error` and `Cancel` are `Send + Sync`, checked at compile time in `crates/rgit/src/lib.rs`, and a test shares one handle between threads. The `Log` iterator borrows the handle and is used on one thread. | Writers (group 6 onwards, #729) exclude each other through git's on-disk locks; a lock held elsewhere becomes `Error::Locked`, not a wait. |
| **Read only unless asked.** | True: every operation today only reads. `status` does not refresh the index file (the `git` command does, as a side effect). | Writing operations arrive with steps 7 to 10 (#729 to #732). |
| **No terminal, no prompts.** | Nothing in the facade asks the user. | Transfer (#732) takes a `Credentials` callback; without one, only the configured `credential.helper` is asked, never the terminal or an askpass program. |
| **Byte-string names.** Reference names and repository paths are `BString`; `&str` works as input. | True for the API. Reference names that are not UTF-8 are refused with `Error::InvalidRefName` because the reference backend still takes `str`. | #214 changes the backend, then #736 lifts the limit in the facade. |

## Not goals

- Byte-identical output. Output formats (`--porcelain`, `--format`, the
  long status, colours, columns, the pager) belong to the command line. The
  library returns data. Error messages use git's text where git has one, so
  the command line stays compatible.
- An async API. Calls are synchronous; inside an operation the library may
  use scoped threads. Async programs move a handle into their runtime's
  blocking pool (`spawn_blocking`).
- Compatibility with libgit2 or gitoxide, or bindings for other languages
  (a C API can be put on top of the facade later).
