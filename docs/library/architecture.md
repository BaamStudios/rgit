# Architecture of the library

How the crates of rgit fit together, how a library call travels through
them, where process-wide state is still left, and how the `rgit` command
uses the same code. The decisions behind this are
[ADR 0003](../adr/0003-architecture.md) (one crate per subsystem,
dependencies point downwards, synchronous I/O with threads inside) and
[ADR 0005](../adr/0005-library-api.md) (the library API).

## Tiers

```text
            rgit-cli (the rgit command)        rgit (the facade)
                 |        \                      |
                 |         `---- Error only ---->|
                 v                               v
            rgit-porcelain: the operations, shared by both
                 |
                 v
            plumbing crates (rgit-odb, rgit-refs, rgit-index, rgit-diff, ...)
                 |
                 v
            infrastructure (rgit-fs, rgit-date, rgit-messages, ...)
```

| Tier | Crates | Promise |
|---|---|---|
| Command line | `rgit-cli` | none (it is a program) |
| Facade | `rgit` | the public API, semantic versioning |
| Porcelain | `rgit-porcelain` | internal |
| Plumbing | the subsystem crates below | internal |
| Infrastructure | small shared crates used by many tiers | internal |
| Development | test and CI helpers, never published | none |

A crate may depend only on crates of its own tier or below. The command
line and the facade sit side by side on `rgit-porcelain`: a command parses
its options, calls the porcelain and renders the result in git's format;
a facade method converts its options, calls the same porcelain function
and returns the result as API types. The facade does not depend on
`rgit-cli`; `rgit-cli` depends on the facade only to turn an
`rgit::Error` into its message and exit code (and for the three-way test,
see below).

## Crate map

Every crate in `crates/`, with what it owns and its tier.

| Crate | Tier | Owns |
|---|---|---|
| `rgit` | facade | `Repository`, `OpenOptions`, the option and result types of the API, `Error`, `Cancel`; conversion between API types and the porcelain, documentation |
| `rgit-cli` | command line | the `rgit` binary: argument parsing, the commands, rendering, pager, colour, exit codes; command line features that are not in the library yet (see the [remaining work](api-roadmap.md#remaining-work)) |
| `rgit-porcelain` | porcelain | the operations shared by the command line and the facade, see [below](#rgit-porcelain-modules) |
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
| `rgit-archive` | plumbing | tar and zip archives, the archive engine, `upload-archive` |
| `rgit-server` | plumbing | the server side: `upload-pack`, `receive-pack` (with an in-process backend), `http-backend`, daemon rules |
| `rgit-ingest` | plumbing | receiving a pack: `index-pack --stdin` and `unpack-objects` as library calls, fsck and connectivity checks, the quarantine directory of a push |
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

The facade depends on `rgit-porcelain` and on the plumbing crates whose
types it converts: objects, packs, references, configuration, index,
revision walk, work tree, attributes, conversion, diff, merge, apply,
commit, notes, trailers, hooks, identity, submodules, unpack, remote,
protocol, transport and fetch (plus `bstr` and `thiserror`). It does not
pull in the HTTP client, the server or the mail crates directly; HTTP
comes through the transport.

## rgit-porcelain modules

The operations, one module per area. Each is called by the command named
and by the facade method in the last column.

| Module | What it holds | Facade |
|---|---|---|
| `repo`, `setup`, `options`, `store`, `objects`, `object_name`, `refs`, `revision`, `grafts`, `commit_graph` | the repository handle `Repo` and how it is found and opened (index file, object directories, namespace, the environment of child programs); the object and reference lookups behind the revision parser; grafts, shallow, commit-graph | `open`, `discover`, `rev_parse`, `log` |
| `worktree_content`, `large` | attributes of paths, the content converter (filter drivers, line endings, `ident`, encodings); `core.bigFileThreshold` | `attributes`, `attribute_checker`, `convert_to_git`, `convert_to_worktree` |
| `status` (`head`, `operation`, `renames`, `upstream`) | `HEAD` against the index, assembly per path, renames, upstream, operation in progress | `status`, `refresh_index` |
| `diff` (`collect`, `core`, `patch`, `stat`, `words`, `combined`, `driver`, `format`, `settings`) | the diff machinery: collection, patch, stat, raw, words, combined diff, diff drivers and textconv | `diff` |
| `diff::moved`, `diff::color`, `diff::dirstat`, `diff::order`, `diff::external`, `diff::textconv_cache` | `--color-moved` and `--color-moved-ws`; coloured patches and stats; `--dirstat`; order files, `--rotate-to`, `--skip-to`; external diff programs (`diff.external`, `diff.<driver>.command`); the textconv cache in `refs/notes/textconv/*` | `diff` (`DiffOptions::color_moved`, `color`, `order_file`, `external_diff`; `Diff::write_dirstat`) |
| `history`, `bloom`, `describe`, `blame`, `name_rev`, `shortlog` | path limiting and commit filters, changed-path Bloom filters, `describe` (`--contains`, `--dirty`, `--broken`), `blame` (work tree, `--reverse`, textconv, ignored revisions), `name-rev`, `shortlog` | `log`, `describe`, `blame`, `name_rev`, `shortlog` |
| `pretty`, `notes`, `reflog`, `signature`, `ref_filter` | pretty formats, mailmap, decorations, recoding; notes (reading, writing, copying on rewrite); reflog expiry; signature checks; the `--format` language of references | `commit_format`, `notes`, `add_note`, `expire_reflogs`, `verify_commit`, `for_each_ref` |
| `signing` | making signatures with `gpg`, `gpgsm` and `ssh-keygen` (`gpg.format`, `gpg.program`, `user.signingKey`) for commits, tags and pushes | `commit`, `create_tag`, `rebase`, `cherry_pick`, `push` |
| `grep` | the search of `git grep`: patterns and sources (work tree with untracked files, index, trees, plain directories, submodules) | `grep`, `grep_open_files` |
| `index`, `add`, `rm`, `mv`, `restore`, `commit`, `stash`, `sparse` | the index as commands edit it, `add`, `rm`, `mv`, path checkout, making a commit (signing, post-commit steps, notes rewrite), the stash (also `--patch`), sparse checkout and sparse index | `add`, `remove`, `rename`, `restore`, `commit`, `stash_*` |
| `pathspec_attrs` | the `attr:` magic of pathspecs: attributes read lazily per path | `add`, `remove`, `restore`, `reset`, `grep`, `diff`, ... |
| `sparse_checkout` | changing a sparse checkout: `set`, `add`, `reapply`, `disable`, `list` | `sparse_checkout_*` |
| `submodule_dirs` | where submodules keep their git directories; absorbing them for `rm` and moving them for `mv` | `remove`, `rename`, `submodule_update` |
| `rerere` | whether rerere is on, `MERGE_RR`, the repository side of `rgit_rerere::Host` | `merge`, `rebase`, `cherry_pick`, `am`, `commit`, `stash_apply` |
| `branch`, `tag`, `switch`, `tracking`, `worktrees`, `ref_update`, `update_ref` | branches, tags, switching, upstream tracking, worktrees, reference writes with their hooks, `update-ref --stdin` | `create_branch`, `create_tag`, `switch`, `add_worktree`, `transaction` |
| `merge` (`strategy`, `drivers`, `message`, `resolve`, `session`) | merge strategies (also custom `git-merge-<name>`), drivers, messages and the merge session with hooks and autostash | `merge`, `merge_heads`, `merge_trees` |
| `sequencer` (`engine`, `todo`, `steps`, `pick`, `merges`, `update_refs`) | the sequencer loop of cherry-pick, revert and rebase; the todo list; the todo commands (`pick`, `reword`, `edit`, `squash`, `fixup`, `exec`, `label`, `reset`, `merge`, `update-ref`); one cherry-pick or revert step; the `--rebase-merges` list; `--update-refs` | `cherry_pick`, `revert`, `rebase`, `continue_operation`, ... |
| `am` (`mailbox`, `session`, `state`) | `git am`: mailboxes split into mails, the session loop with its three-way fallback, the state files in `rebase-apply`; also the `apply` back end of rebase | `am`, `am_continue`, `am_skip`, `am_abort`, `rebase` |
| `patch_id`, `apply`, `bisect` | patch ids; the apply session; the bisect state machine (also `run`, `replay`, `visualize`) | `apply`, `bisect_*` |
| `remote`, `clone`, `ls_remote`, `pull`, `push`, `submodule` | remote management (legacy `remotes/` and `branches/` files too), the steps of clone after the fetch, ls-remote, pull integration, push matching and sending (`push::helper` for remote helpers without `connect`, `push::submodules` for `--recurse-submodules`), submodules | `add_remote`, `clone`, `ls_remote`, `pull`, `push`, `submodule_*` |
| `maintenance` (`gc`, `repack`, `prune`, `pack_refs`, `commit_graph`, `count`, `server_info`, `reach`, `store`) | count-objects, gc, repack, prune, pack-refs, commit-graph, server info, reachability | `gc`, `repack`, `prune`, `pack_refs`, `commit_graph_write`, `count_objects` |
| `maintenance::cruft`, `maintenance::geometric`, `maintenance::midx`, `maintenance::auto` | cruft packs; `repack --geometric`; the multi-pack index and its `expire`/`repack` steps (`incremental-repack`); which `git maintenance` tasks run and which are due with `--auto` | `gc`, `repack`, `multi_pack_index_write`, `maintenance_run`, `maintenance_run_auto` |
| `fsck` | the fsck checker | `fsck`, `fsck_each` |
| `error`, `messages` | `Error`, `Diagnostic`, and git's texts of the messages | (all) |

Fetching itself is the plumbing crate `rgit-fetch`, which both call
directly.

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

The status walk, the assembly, renames, the upstream, the operation
banners and the content conversion are the code `rgit status` runs (#725,
#726); the untracked walk of the facade is still its own (the command line
also uses the untracked cache).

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

With paths (`LogOptions::path`), each commit is compared with its parents
in the directories the pathspec can match, after asking the changed-path
Bloom filters of the commit-graph (`rgit_porcelain::bloom`) whether the
path can have changed at all; the message and identity filters
(`grep`, `author`, `committer`) run through the mailmap and the output
encoding (`rgit_porcelain::history`).

The revision parser reads objects through the lookups of
`rgit_porcelain::revision` (`Objects`, `Refs`, `Config`, `WorkTree`), the
same code `rgit rev-parse` and `rgit log` use; generation numbers of the
commit-graph reach it through `commit_summary` (merge bases).

### rev-parse, head, references

`rev_parse` uses the same resolver as `log` and returns the object id as
named (`v1.0` is the tag object, `v1.0^{commit}` the commit). `head`,
`find_reference` and `references` call the reference store directly.
`references` streams: the store reads loose references and `packed-refs`
in name order as the iterator goes. The backend carries names that are not
UTF-8 losslessly in a `str` with the other bytes escaped (`rgit-bstr`,
#214); `crates/rgit-lib/src/refs.rs` converts at the edge, without a copy for
UTF-8 names.

## Process-wide state

ADR 0005 forbids process-wide state in `rgit` and `rgit-porcelain` and sets
it as the target for the plumbing. What is left, and its effect on a
library user:

| Where | State | Effect on the facade today |
|---|---|---|
| `rgit-odb` | the lazy-fetch hook of a partial clone, handed to the object database by its owner | The facade hands none: a missing object of a partial clone is `Error::ObjectNotFound`. The facade opens with `repository_variables(false)`: `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES` and `GIT_INDEX_FILE` are not read, also not from the handle's `Environment`; `OpenOptions::object_dir`, `alternate` and `index_file` set them, the command line passes the variables. |
| `rgit-object` | `GIT_ALLOC_LIMIT`, set once by the host (`alloc::set_limit`) | The library never reads the variable; without the call there is no limit. Only the command line sets it. |
| `rgit-refs` | reftable defaults of the command line's test switch (`set_initial_options`); the registry of open reftable stacks; the registry of resolved reference directories; the quarantine switch of the command line; a per-thread capture of reftable updates for hooks | the facade sets no defaults and no switch; its stores carry their own reftable settings (`OpenOptions::reftable_auto_compaction` plus `reftable.*`), and a handle keeps the stacks of its repository open with them |
| `rgit-date` | `TZ` and `GIT_TEST_DATE_NOW` in the command line helpers (`DateContext::from_env`) | The facade builds its `DateContext` from the handle's `Environment`; when that sets no `TZ`, the zone of the system configuration applies (`/etc/localtime`; on Windows the current rules of `GetTimeZoneInformation` as a POSIX rule), not the `TZ` of the process. |
| `rgit-fetch`, `rgit-http`, `rgit-transport` | promisor remotes accepted in this process; the SIGPIPE guard while writing to a child | `GIT_SHALLOW_FILE` (`LocalRepo::set_shallow_file`), `HOME` for `.netrc` (`HttpOptions::netrc_file`), `GIT_EXEC_PATH`, `GIT_TRANSPORT_HELPER_DEBUG` (`HelperContext::with_env`) and `GIT_OVERRIDE_VIRTUAL_HOST` come from the `Environment` of the transfer settings |
| `rgit-hook` | SIGPIPE ignored while a hook's standard input is fed, restored on drop | when the options ask for hooks |
| `rgit-version` | `GIT_USER_AGENT`, set by the host | not set by the facade: the default agent applies. `transfer.advertiseSID` is a setting of each protocol client and push request (`ConnectOptions::advertise_sid`), the colours and control characters of remote messages one of the command line's `sideband::Progress` |
| `rgit-messages` | the message catalogs and their charset from the process locale | translated messages follow the process locale |
| `rgit-fs` (`spawn::ChildEnv`) | programs started by the library: hooks, filter and merge drivers, textconv, signature programs, credential helpers, `ssh`, remote helpers, local service programs | They start from the handle's environment (`Environment::child_env`, kept as `rgit_porcelain::Repo::child_env`): the process environment for `SystemEnv`, exactly the variables of a `MapEnv`, changes of an `OverlayEnv` (`OpenOptions::env_var`/`env_remove`), plus `GIT_DIR`/`GIT_WORK_TREE` where git sets them. `core.alternateRefsCommand` (`LocalRepo::set_child_env`, its standard error to the sink) and askpass programs (`SystemPrompter::with_child_env`, `HelperCredentials::with_child_env`) too. |
| `rgit-protocol`, `rgit-http`, `rgit-trace` | `GIT_TRACE*`, `GIT_CURL_VERBOSE`, `GIT_TRACE_REDACT` | tracing is a facility of the process: off unless the host turns it on |
| `rgit-fs` | the cleanup registry of lock and temporary files with exit and signal handlers; the fsync batch directory and counters (`GIT_TEST_FSYNC`); `core.hideDotFiles` and `core.unsetEnvVars` (Windows); the start-up directory of the command line (`cwd::record`); the `rgit` binary and the shell found on `PATH` for child programs | The registry is switched on only by the command line; the library's lock and temporary files are removed by `Drop`. The switches and the start-up directory are set only by the command line; the facade sets none of them. |
| `rgit-server` | messages of `receive-pack` and progress of `upload-pack` go to the process's standard error when the client asked for no sideband | none: the facade cannot reach this code. Neither `rgit` nor `rgit-porcelain` nor any crate they depend on depends on `rgit-server` (only `rgit-cli` does, for `upload-pack`, `receive-pack`, `http-backend` and `daemon`); the facade's transfers over local paths and `file://` start the service as a child program (`rgit-transport`, `local`), whose standard error is that program's own. The two occurrences stay in the allowlist (#724) as the server's own output, not as a gap of the library. |
| `rgit-options`, `rgit-ident` (editor), `rgit-pathspec` (`GlobalFlags::from_env`), `rgit-date` (`DateContext::from_env`) | helpers of the command line: usage and help output, `GIT_TEST_DISALLOW_ABBREVIATED_OPTIONS`, the file handed to an editor, the global pathspec flags and the date context from the process | none: the facade parses no options, opens no editor and builds its pathspec flags and dates from the handle's `Environment` |
| `rgit-pack`, `rgit-diff`, `rgit-convert`, `rgit-refs` (`STACKS`), `rgit-odb` | caches without settings: per-thread inflaters and line buffers, immutable lookup tables, pack ids, one open reftable stack per directory, the recursion guard of the lazy fetcher | none observable; they make repeated calls cheaper |

The full list, one line per occurrence and with its issue, is the
allowlist of the purity check (`ci/lib-purity-allow.txt`, see
[purity](purity.md)).

How it is removed (#724), crate by crate. Done already: the object
directories and the lazy fetch hook are arguments of the object database,
`GIT_ALLOC_LIMIT` is set by the host, dates take their clock and zone from
a `DateContext` (without reading the process environment), the `rgit-fs`
cleanup registry is opt-in, the transfer code reads its variables through
the `Environment` of its settings, and every program the library starts
gets the handle's environment through one spawn helper
(`rgit_fs::spawn::ChildEnv`, `command_with`). Left:

- Switches only the command line sets stay statics of the plumbing
  (`core.hideDotFiles`, `core.unsetEnvVars`, the fsync batch, the
  reftable and quarantine switches of git's test suite and of
  `receive-pack`); the facade never sets them, and its reftable stores
  carry their own settings.
- Tracing stays a facility of the process: off unless the host turns it
  on, with a target set by the host.

The purity check (#734, [purity](purity.md)) keeps `crates/rgit-lib` and
`crates/rgit-porcelain` clean and takes in each plumbing crate once it is
cleaned.

## How the command line uses the same code

Goal: one implementation. A command is "parse arguments, call the library,
render the result, choose the exit code".

Since the library waves of December 2026:

- `rgit-cli` and the facade use the **same plumbing crates** and the
  **same repository handle**, `rgit_porcelain::Repo`: the facade's
  `Repository` wraps it, the command line's `repository::Repo` wraps it
  too and adds what is command line only (the directory of `-C`, printing,
  the process-wide switches above).
- For every area of the [roadmap](api-roadmap.md) the logic is in
  `rgit-porcelain` (#723, #725 to #733) with typed errors instead of
  `Die`, `Diagnostic`s and callbacks instead of printing, and arguments
  instead of environment reads and statics. The command file in
  `rgit-cli` keeps the option table, the usage text, the call and the
  rendering; the facade method keeps the API types.
- `rgit-cli` depends on the facade for `src/library.rs`, which turns an
  `rgit::Error` into the command line's error (`impl From<rgit::Error>
  for Die`: print the diagnostics, then `fatal: <message>`, exit 128 or
  130), and `tests/library.rs` asks the same repositories through the
  binary, the library and git (the three-way test). Commands call the
  porcelain, not the facade: the facade's types are made for programs,
  not for git's output formats.
- What is still command line code besides options and rendering is the
  terminal features listed as
  [remaining work](api-roadmap.md#remaining-work) (editors, hunk
  selection, `gitk`); the library answers those through callbacks.
- Output stays byte-identical: the conformance suite and the differential
  tests of the commands must not move in either direction.
