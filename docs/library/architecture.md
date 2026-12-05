# Architecture of the library

How the crates of rgit fit together, how a library call travels through
them, where process-wide state is still left, and how the `rgit` command
uses the same code. The decisions behind this are
[ADR 0003](../adr/0003-architecture.md) (one crate per subsystem,
dependencies point downwards, synchronous I/O with threads inside) and
[ADR 0005](../adr/0005-library-api.md) (the library API).

## Tiers

| Tier | Crates | Promise |
|---|---|---|
| Command line | `rgit-cli` | none (it is a program) |
| Facade | `rgit` | the public API, semantic versioning |
| Porcelain | `rgit-porcelain` (created by step 2, #723) | internal |
| Plumbing | the subsystem crates below | internal |
| Infrastructure | small shared crates used by many tiers | internal |
| Development | test and CI helpers, never published | none |

A crate may depend only on crates of its own tier or below. The facade does
not depend on `rgit-cli`; `rgit-cli` depends on the facade (for the error
mapping and the three-way test, see below).

## Crate map

Every crate in `crates/`, with what it owns and its tier.

| Crate | Tier | Owns |
|---|---|---|
| `rgit` | facade | `Repository`, `OpenOptions`, the value types of the API, `Error`, `Cancel`; composition and documentation, plus the step-1 glue for revisions, content conversion and status |
| `rgit-cli` | command line | the `rgit` binary: argument parsing, the commands, rendering, pager, colour, exit codes; today also the porcelain logic that moves to `rgit-porcelain` |
| `rgit-hash` | plumbing | object ids, collision-detecting SHA-1, SHA-256, hash kinds |
| `rgit-object` | plumbing | parsing and writing blob, tree, commit and tag objects, losslessly |
| `rgit-odb` | plumbing | the object database: loose objects, packs and alternates behind one lookup |
| `rgit-pack` | plumbing | pack and pack index files: reading (memory-mapped), deltas, writing, multi-pack index, bitmaps, `index-pack` |
| `rgit-commitgraph` | plumbing | commit-graph files and chains, changed-path Bloom filters |
| `rgit-config` | plumbing | configuration files, scopes, includes, typed values; the `Environment` trait with `SystemEnv` and `MapEnv` |
| `rgit-refs` | plumbing | references: loose, packed, symbolic, reftable, reflogs, transactions |
| `rgit-repo` | plumbing | repository discovery, layout, format version, extensions, `safe.directory`, `init` |
| `rgit-revwalk` | plumbing | revision syntax (`gitrevisions(7)`) and history walking |
| `rgit-index` | plumbing | the index file format (memory-mapped), extensions, sparse index |
| `rgit-worktree` | plumbing | work tree support: ignore rules, stat comparison of index entries (racy-git) |
| `rgit-unpack` | plumbing | tree unpacking: one- and two-way `read-tree` merges and checkout of the work tree |
| `rgit-attr` | plumbing | `.gitattributes`: parsing, macros, sources and precedence |
| `rgit-convert` | plumbing | content conversion: line endings, `ident`, `working-tree-encoding`, filter drivers |
| `rgit-pathspec` | plumbing | pathspec parsing and matching, wildmatch |
| `rgit-diff` | plumbing | line diff (Myers), unified patch output, three-way text merge |
| `rgit-merge` | plumbing | three-way tree merge with the results of git's `ort` strategy |
| `rgit-commit` | plumbing | creating commits: trees from the index, commit objects, message cleanup |
| `rgit-apply` | plumbing | parsing and applying patches |
| `rgit-rerere` | plumbing | reuse of recorded conflict resolutions |
| `rgit-notes` | plumbing | notes trees, combining notes, notes refs |
| `rgit-trailer` | plumbing | trailers of commit messages |
| `rgit-submodule` | plumbing | `.gitmodules`, `submodule.*` settings, submodule git directories |
| `rgit-hook` | plumbing | finding and running hooks (hook directory and configured hooks) |
| `rgit-ident` | plumbing | author and committer identity, editor and pager selection |
| `rgit-remote` | plumbing | URLs, refspecs, remote configuration |
| `rgit-protocol` | plumbing | pkt-line framing, sideband, capabilities, protocol v0/v1/v2 |
| `rgit-transport` | plumbing | transports (file, SSH), credentials, the transport trait |
| `rgit-http` | plumbing | the smart HTTP client (HTTP/1.1 and HTTP/2 over rustls) |
| `rgit-fetch` | plumbing | fetching objects and references from another repository |
| `rgit-bundle` | plumbing | bundle files and bundle lists |
| `rgit-archive` | plumbing | tar and zip archives, `upload-archive` |
| `rgit-server` | plumbing | the server side: `upload-pack`, `receive-pack`, `http-backend`, daemon rules |
| `rgit-mail` | plumbing | e-mail helpers: encoded words, quoting, header folding |
| `rgit-mailinfo` | plumbing | `mailsplit` and `mailinfo` |
| `rgit-mailnet` | plumbing | minimal SMTP and IMAP clients |
| `rgit-fs` | infrastructure | lock files, temporary files, atomic replacement, fsync, spawning programs, the cleanup registry |
| `rgit-bstr` | infrastructure | byte strings that are not UTF-8 carried losslessly in `String` (#214) |
| `rgit-date` | infrastructure | date parsing and formatting, `DateContext` (clock and time zone) |
| `rgit-messages` | infrastructure | conventions of user-visible messages (`fatal`/`error`/`warning`/`hint`), `advice.*` |
| `rgit-options` | infrastructure | the option parser with git's parse-options semantics (command line only) |
| `rgit-progress` | infrastructure | progress meters on standard error (command line presentation) |
| `rgit-trace` | infrastructure | `GIT_TRACE*` and trace2 output |
| `rgit-version` | infrastructure | the version string and protocol agent |
| `rgit-difftest` | development | differential tests: the same command with git and rgit, compare output and state |
| `rgit-test-tool` | development | MIT stand-ins for git's `test-tool` helpers, used by the conformance suite |
| `rgit-simcheck` | development | license guard: flags code that is suspiciously similar to git's GPL sources |

The facade depends on `rgit-porcelain`, `rgit-hash`, `rgit-object`,
`rgit-odb`, `rgit-refs`, `rgit-config`, `rgit-repo`, `rgit-revwalk`,
`rgit-index`, `rgit-worktree`, `rgit-attr`, `rgit-convert`, `rgit-date`
and `rgit-fs` (plus `bstr` and
`thiserror`). It does not pull in the transport, HTTP, server or mail
crates.

## Data flow

### Open

`Repository::open(path)` and `discover(path)` are
`OpenOptions::new().open/discover(path)`:

1. **Resolve the path once.** `std::path::absolute` and
   `rgit_fs::path::canonicalize` turn `path` into an absolute directory.
   This is the only use of the current directory. For `open`, a path that
   ends in `.git` is replaced by its parent, and the search is limited to
   that directory; for `discover`, the ceiling directories of the options
   apply.
2. **Find the repository** (`rgit-repo`). `rgit_repo::discover` with a
   `SetupOptions` that sets the start directory and leaves `GIT_DIR`,
   `GIT_WORK_TREE`, `GIT_COMMON_DIR`, the object directory and the
   reference backend unset: the library does not read those variables.
   `StandardProtectedConfig` reads the protected configuration
   (`safe.directory`, ...) through the options' `Environment` and the
   `config_override` values. The result is a `Setup`: git directory, common
   directory, work tree, format version and extensions. Failures become
   `Error::NotARepository` or `Error::Open` with git's message and the lines
   before it as diagnostics.
3. **Make the setup absolute.** Every path kept by the handle is absolute;
   the setup's notion of a current directory is set to the top of the work
   tree (or the git directory), and the prefix is cleared.
4. **Load the configuration** (`rgit-config`).
   `sources::load_standard` reads system, global (user), repository and
   work tree configuration and the overrides, through the `Environment`.
   For `includeIf "onbranch:"` and `"gitdir:"` it gets the git directory,
   the work tree and the branch from `HEAD` as explicit facts, not from the
   process. The result is a `ConfigSet`: a snapshot for the life of the
   handle.
5. **Open the repository handle** shared with the command line,
   `rgit_porcelain::Repo::open_with_config` (#723), with
   `repository_variables(false)`: `GIT_OBJECT_DIRECTORY`,
   `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_INDEX_FILE` and
   `GIT_GRAFT_FILE` are not read.
   - The **object database** (`rgit-odb`, `rgit-pack`): the objects
     directory of the common directory with the multi-pack index unless
     `core.multiPackIndex` is false, packs, alternates
     (`objects/info/alternates`), loose-object and large-object settings
     and `core.deltaBaseCacheLimit`. Pack index and pack data are
     memory-mapped (with a plain read as fallback). Objects are read
     through the replace refs (`refs/replace/`, loaded with the first
     object) unless `core.useReplaceRefs` is false or
     `GIT_NO_REPLACE_OBJECTS` is set in the options' environment. The
     database's report of damaged object copies is routed into the
     handle's diagnostics instead of standard error.
   - The **reference store** (`rgit-refs`): the common directory with the
     per-work-tree references of the git directory, in the files or the
     reftable format (the store finds a `reftable/` directory and reads
     the stack).
   - The **history** (`rgit_porcelain::revision::History`), on first use:
     the shallow commits, the graft file and the commit-graph. The graph
     is used when `core.commitGraph` allows it and nothing changes the
     history it describes (replace refs in use, a graft file, a shallow
     repository), as in git.

The handle holds the porcelain `Repo` (setup, configuration, the object
database in an `Arc`, the references, the history), the `Environment`
(in an `Arc`) and the collected diagnostics (a `Mutex<Vec<Diagnostic>>`,
touched only when there is something to report). The index and the work
tree are not read at open time.

### Open, then status

`Repository::status(options)`:

1. Require a work tree (`Error::BareRepository` otherwise).
2. `head()`: read `HEAD` from the reference store and resolve it.
3. Read the index (`rgit-index`) from `<git dir>/index`, by explicit path:
   `GIT_INDEX_FILE` is not consulted. The file is memory-mapped.
4. **`HEAD` against the index** (`rgit_porcelain::status::head_changes`,
   the code of `rgit status`). The tree of `HEAD` is walked directory by
   directory against the sorted index entries; a directory whose tree the
   cache tree of the index records is skipped without being read, and only
   the paths that differ are collected (a sparse index is expanded first).
5. **Index against the work tree** (`rgit-worktree`), assembled per path
   by `rgit_porcelain::status::assemble`. For every stage-0 entry,
   `stat::Checker` compares the cached file data with `lstat` of the file
   (with git's racy-timestamp rules). Only files the cached data does not
   prove unchanged are read; their content goes through the converter of
   `rgit_porcelain::worktree_content` (`rgit-attr` for the attributes,
   `rgit-convert` for filter drivers, line endings, `ident` and encodings)
   and is hashed. A `required` filter driver that fails ends the status
   with `Error::Conversion`. A gitlink compares the checked-out commit of the
   submodule and, unless `ignore_submodules` says otherwise, takes a status
   of the submodule opened with the same environment.
6. **Renames** (with `StatusOptions::renames`):
   `rgit_porcelain::status::renames` over the changed paths only.
7. **Untracked files** (unless `UntrackedFiles::No`). A walk of the work
   tree that skips the git directory and tracked paths, with the ignore
   rules of `rgit-worktree` (`.gitignore` files, `.git/info/exclude`,
   `core.excludesFile` or the default excludes file found through the
   `Environment`).
8. **Branch and operation**: the upstream and ahead/behind through the
   revision resolver (`rgit_porcelain::status::upstream`), the operation in
   progress from the files in the git directory
   (`rgit_porcelain::status::operation`).
9. The result is a `Status` with the entries in the order of `git status
   --short`. Warnings of the ignore machinery go to the handle's
   diagnostics. The index file is not written.

`Cancel` is checked for every tree read, for every index entry of the
work tree comparison and for every directory of the untracked walk.

The status walk, the assembly, renames, the upstream and the operation
banners are the code `rgit status` runs (step 4, #726); the untracked walk
of the facade and its content conversion are still its own (the command
line has the untracked cache and its own conversion).

### Open, then log

`Repository::log(options)`:

1. Each revision argument (or `HEAD`) is resolved with the revision parser
   of `rgit-revwalk` (`try_range` for `A..B` and `A...B`, `resolve` for a
   single revision, `^` for exclusion) through a resolver built on the
   handle's object database, reference store, configuration and index; each
   result is peeled to a commit. Errors here are returned by `log(...)`.
2. The commits are pushed into a `rgit_revwalk::walk::Walk` with the order,
   `first_parent`, `reverse`, `skip` and `max_count` of the options. The walk
   asks a `CommitSource` of the facade for each commit it needs: the source
   checks the `Cancel` token and takes parents and committer time from the
   commit-graph when it has the commit (no object is read). Otherwise it
   reads the commit (through the replace refs), parses it, applies the
   graft file and shallow boundaries to its parents and keeps the parsed
   commit for step 3 (two generations of at most 1,024 commits).
3. The returned `Log` is an iterator. Each `next()` takes the next commit id
   from the walk and turns the kept commit (or, after a commit-graph hit or
   when it fell out of the cache, a freshly read one) into a `Commit` (id,
   tree, the parents the walk used, author, committer, encoding, message):
   every commit is read and parsed once. With the default order and no
   exclusions the walk is lazy; the topological orders and exclusions
   need to see more of the graph before the first commit comes out, as in
   git.

The revision parser reads objects through the lookups of
`rgit_porcelain::revision` (`Objects`, `Refs`, `Config`, `WorkTree`), the
same code `rgit rev-parse` and `rgit log` use; generation numbers of the
commit-graph reach it through `commit_summary` (merge bases).

### rev-parse, head, references

`rev_parse` uses the same resolver as `log` and returns the object id as
named (`v1.0` is the tag object, `v1.0^{commit}` the commit). `head`,
`find_reference` and `references` call the reference store directly; the
only conversion is from the backend's `str` names to `BString`
(`crates/rgit/src/refs.rs`, until #214).

## Process-wide state

ADR 0005 forbids process-wide state in `rgit` and `rgit-porcelain` and sets
it as the target for the plumbing. What is left, and its effect on a
library user:

| Where | State | Effect on the facade today |
|---|---|---|
| `rgit-odb` | `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES` read from the process; the lazy-fetch hook for partial clones (`static FETCHER`) | The facade opens the objects directory explicitly: neither `GIT_OBJECT_DIRECTORY` nor `GIT_ALTERNATE_OBJECT_DIRECTORIES` applies. The fetch hook is not installed by the facade: a missing object of a partial clone is `Error::ObjectNotFound`. |
| `rgit-object` | `GIT_ALLOC_LIMIT`, read once per process | applies to every object read |
| `rgit-index` | `GIT_INDEX_FILE`; `MAX_PATH_LEN`, `PROTECT_NTFS`/`PROTECT_HFS` statics; thread-local sparse-index reader and write transform; a write observer | The facade reads the index by explicit path and does not set the statics or thread-locals (it expands sparse directories itself). |
| `rgit-refs` | reftable options; the registry of open stacks (bounded: stacks in use plus the eight most recent); the reference directories of `extensions.refStorage` (`location`); the host's quarantine switch (`set_process_quarantine`, the command line sets it for `GIT_QUARANTINE_PATH`) | reading only (files and reftable format); the facade sets no reftable options and no switch |
| `rgit-date` | `TZ`, `GIT_TEST_DATE_NOW` in `DateContext::from_env` | dates in revision expressions (`@{yesterday}`) |
| `rgit-config` | `PWD` for `includeIf "gitdir:"` | not used by the facade: it passes the facts explicitly |
| `rgit-pathspec` | `GIT_*_PATHSPECS` in `GlobalFlags::from_env` | not used by the facade yet |
| `rgit-worktree` | the `core.precomposeUnicode` switch | not set by the facade |
| `rgit-convert` | running filter processes and their base environment | per operation: each `ContentConverter` (and each status) owns its `FilterSession`; filters inherit the process environment plus `GIT_DIR`/`GIT_WORK_TREE` |
| `rgit-protocol`, `rgit-http`, `rgit-trace` | `GIT_TRACE*`, `GIT_CURL_VERBOSE` | not used by the facade |
| `rgit-fs` | the lock file registry with an exit hook and signal handlers; fsync counters | the facade writes nothing, so it registers nothing |
| `rgit-messages` | `NO_ADVICE` | not used by the facade |

How it is removed (#724): crate by crate, each time a group of modules that
needs the crate moves into `rgit-porcelain`.

- A variable that selects something for the `git` command (`GIT_DIR`,
  `GIT_INDEX_FILE`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, ...) becomes an
  argument of the plumbing function and, when a caller needs it, a setter
  on `OpenOptions`. The command line translates its environment and global
  options into those arguments in one place.
- A static with a setting (path protection, reftable options, the
  precompose switch, the lazy-fetch hook) becomes a field of the handle or
  an argument.
- Clock and time zone are passed in (`DateContext`); the default reads the
  clock and takes the zone from the injected `Environment`.
- The `rgit-fs` cleanup registry becomes opt-in: lock and temporary files
  are removed by `Drop`; the command line switches the registry on for
  cleanup on `SIGINT` and at exit.
- Tracing stays a facility of the process: off unless the host turns it on,
  with a target set by the host.

The purity check (#734, [purity](purity.md)) keeps `crates/rgit` and
`crates/rgit-porcelain` clean and takes in each plumbing crate once it is
cleaned.

## How the command line uses the same code

Goal: one implementation. A command is "parse arguments, call the library,
render the result, choose the exit code".

Today (step 1):

- `rgit-cli` and the facade use the **same plumbing crates** (objects,
  packs, references, configuration, index, revision parser, ignore rules,
  conversion). Every bug fix and every performance improvement there reaches
  both.
- Both open the **same repository handle**, `rgit_porcelain::Repo`: the
  facade's `Repository` wraps it, the command line's `repository::Repo`
  wraps it too and adds what is still command line code (moving into the
  directory of the command, printing, the process-wide hooks of the index
  and the sparse index). The revision lookups, the graft file and reading
  the commit-graph are porcelain code both call. The facade still has
  glue of its own for conversion and status.
- `rgit-cli` already depends on the facade: `src/library.rs` turns an
  `rgit::Error` into the command line's error (`impl From<rgit::Error> for
  Die`: print the diagnostics, then `fatal: <message>`, exit 128 or 130),
  and `tests/library.rs` asks the same repositories through the binary, the
  library and git (the three-way test). No command runs through the facade
  yet: with two handles in one process a command would open the repository
  twice and lose replace refs, grafts, the commit-graph and the sparse index
  on the library side.

From step 2 (#723) on:

- `rgit-porcelain` holds the repository handle, built from `OpenOptions`
  without process-wide effects. The facade's `Repository` becomes a thin
  wrapper around it, and `rgit-cli` gets an adapter that builds the same
  handle from its global options (`-C`, `--git-dir`, `--work-tree`, `-c`,
  the environment).
- Each later step (#725 to #733) moves a group of modules into
  `rgit-porcelain` with typed errors instead of `Die`, return values or
  `Diagnostic`s instead of printing, and arguments instead of environment
  reads and statics. The command file in `rgit-cli` keeps the option table,
  the usage text, the call and the rendering; the facade grows the methods
  of the area and the facade's own glue for that area is deleted.
- Output stays byte-identical: the conformance suite and the differential
  tests of the commands must not move in either direction.
