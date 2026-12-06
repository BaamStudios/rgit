# API roadmap

The facade table of [ADR 0005](../adr/0005-library-api.md) ("The facade
API"), turned into a status list. Epic #587, milestone M6. State of
6 December 2026, after the library waves of December 2026.

Status:

- **done**: in `crates/rgit`, documented (rustdoc and a guide in this
  directory), covered by the tests of `crates/rgit/tests`, most of them
  differential tests against `git`.
- **in progress**: being worked on; not merged yet.
- **left**: not in the facade yet. The [remaining work](#remaining-work)
  below says what exactly, collected from the "Not yet" sections of the
  guides.

ADR 0005 names the groups of modules that move from `rgit-cli` to
`rgit-porcelain` in two ways; they correspond like this: group 1 = step 2
(#723, the repository handle), group 2 = step 3 (#725, work tree content),
group 3 = step 4 (#726, status), group 4 = step 5 (#727, diff), group 5 =
step 6 (#728, history), group 6 = step 7 (#729, index and commit), group 7
= step 8 (#730, branches, tags, switch), group 8 = step 9 (#731, merge and
sequencer), group 9 = step 10 (#732, transfer), group 10 = step 11 (#733,
maintenance). Every one of these steps has its facade API now; the command
line and the facade call the same `rgit-porcelain` code for it.

## By area

| Area | API | Status | Issue | Guide |
|---|---|---|---|---|
| Open | `Repository::open`, `discover`; `OpenOptions::{new, isolated, environment, config_override, ceiling_dir}`; one handle shared with the command line (`rgit_porcelain::Repo`) with replace refs, grafts, shallow, commit-graph and sparse index | done | step 1, #723 | [getting started](getting-started.md), [revisions](revisions.md) |
| Facts | `git_dir`, `common_dir`, `work_dir`, `is_bare`, `object_format`, `take_diagnostics` | done | step 1 | [getting started](getting-started.md) |
| Create | `Repository::init(path, InitOptions)` (`RefFormat`); `Repository::clone(url, path, CloneOptions)` | done | #732 | [transfer](transfer.md) |
| Configuration | `config() -> Config` (typed getters), `config_mut(ConfigScope) -> ConfigEditor` | done | | rustdoc |
| Objects | `find_object`, `find_commit`, `find_tree`, `find_blob`, `find_tag`, `blob_reader`, `exists`, `write_blob`, `write_blob_from` | done | | rustdoc |
| References | `head() -> Head`, `find_reference`, `references(prefix)` (a streaming iterator); names are byte strings, also when they are not UTF-8 | done | #730, #214, #736 | [getting started](getting-started.md), [branches](branches.md) |
| References as text | `for_each_ref(RefFilterOptions) -> FormattedRefs`, `format_reference` (the `--format` language of `for-each-ref`, `branch`, `tag`) | done | #728 | [ref_filter](ref_filter.md) |
| Revisions | `rev_parse(spec) -> ObjectId` | done | step 1, #723 | [revisions](revisions.md) |
| History | `log(LogOptions) -> Log`: ranges, order, first-parent, reverse, skip, max-count, paths (with the changed-path Bloom filters), `grep`/`author`/`committer`, mailmap, cancel | done | #728 | [history](history.md) |
| Commits as text | `commit_format(fmt) -> CommitFormat`, `format_commit(id, fmt)` (`--pretty`/`--format`, mailmap, notes, encodings) | done | #728 | [pretty](pretty.md) |
| Merge bases, describe, blame | `merge_base`, `merge_bases`, `is_ancestor`, `describe(DescribeOptions)`, `blame(path, BlameOptions)` | done | #728 | [history](history.md) |
| Notes, reflogs, shortlog, name-rev | `notes_ref`, `notes`, `note`, `note_in`, `add_note`, `copy_note`, `remove_note`; `reflog`, `expire_reflogs`, `delete_reflog_entry`; `shortlog(ShortlogOptions)`; `name_rev`, `name_revs` | done | #728 | [pretty](pretty.md) |
| Signatures | `verify_commit`, `verify_tag` -> `SignatureCheck` | done | #728 | [pretty](pretty.md) |
| Status | `status(StatusOptions) -> Status`: staged, unstaged, conflicted, untracked; renames, upstream and ahead/behind, operation in progress, submodules; filter drivers | done | #725, #726 | [status](status.md) |
| Work tree content | `attributes`, `attribute_checker`, `convert_to_git`, `convert_to_worktree`, `content_converter` | done | #725 | [worktree_content](worktree_content.md) |
| Diff | `diff(DiffOptions) -> Diff` (tree/tree, tree/index, tree/work tree, index/work tree): entries, lazy hunks, patch, stat, numstat, raw, name-status, summary, word diff, combined diff of conflicts, diff drivers and textconv | done | #727 | [diff](diff.md) |
| Search | `grep(GrepOptions) -> GrepMatches` (work tree, index, a tree; patterns, context, counts) | done | #728 | [grep](grep.md) |
| Index and commit | `index`, `index_editor`, `add`, `remove`, `rename`, `reset`, `restore`, `commit(CommitOptions)` (amend, signing callback, hooks, notes rewrite on amend) | done | #729 | [index-and-commit](index-and-commit.md) |
| Stash | `stash_push`, `stashes`, `stash_apply`, `stash_pop`, `stash_drop`, `stash_show`, `stash_branch`, `stash_clear`, `stash_create`, `stash_store` | done | #729 | [stash](stash.md) |
| Sparse checkout | honoured by status, diff, add, reset, restore, switch, merge and every index write | done (changing the patterns is left) | #729 | [sparse](sparse.md) |
| Branches and tags | `branches`, `create_branch`, `create_branch_with`, `delete_branch`, `rename_branch`, `set_upstream`, `tags`, `create_tag`, `delete_tag` | done | #730 | [branches](branches.md) |
| Switch, worktrees, transactions | `switch(SwitchOptions)`, `worktrees`, `add_worktree`, `remove_worktree`, `transaction() -> ReferenceTransaction` | done | #730 | [branches](branches.md) |
| Merge | `merge(rev, MergeOptions) -> MergeOutcome`, `merge_heads` (several heads, strategies `ort`, `recursive`, `resolve`, `octopus`, `ours`, `subtree`), `merge_trees` (in memory) | done | #731 | [merge](merge.md) |
| Cherry-pick, revert, rebase | `cherry_pick`, `revert` (`PickOptions`), `rebase(RebaseOptions)` with every todo command, `RebaseCallbacks`, rebase-merges, autosquash; `rebase_todo`, `operation`, `continue_operation(_with)`, `skip_operation(_with)`, `abort_operation` | done | #731 | [merge](merge.md) |
| Apply | `apply(patch, ApplyOptions) -> ApplyOutcome` (work tree, index or both; three-way, reject) | done | #731 | [apply](apply.md) |
| Bisect | `bisect_start`, `bisect_mark`, `bisect_next`, `bisect_reset`, `bisect_terms` | done | #731 | [bisect](bisect.md) |
| Transfer | `remotes`, `remote`, `add_remote`, `remove_remote`, `rename_remote`, `fetch(FetchOptions)`, `push(PushOptions)`, `pull(PullOptions)`, `ls_remote(LsRemoteOptions)`, `submodules`, `submodule_init`, `submodule_update` | done | #732 | [transfer](transfer.md) |
| Credentials | `Credentials` callback, `HelperCredentials`; `credential_helpers`, `fill_credential`, `approve_credential`, `reject_credential` | done | #732 | [credentials](credentials.md) |
| Maintenance | `gc`, `repack`, `prune`, `prune_each`, `pack_refs`, `commit_graph_write`, `multi_pack_index_write`, `maintenance_run`, `count_objects`, `fsck`, `fsck_each` | done | #733 | [maintenance](maintenance.md) |
| Setters for what `git` takes from `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_NAMESPACE`, an explicit work tree | left, when a caller needs them | #724 | |

## Shared building blocks

| API | Status | Issue |
|---|---|---|
| `Cancel` (shared flag, `Error::Cancelled`) in the options of every long operation | done | step 1 |
| `Error` (`#[non_exhaustive]`), `Diagnostic`, `Level`, `Error::exit_code()`, `Error::diagnostics()` | done | step 1 |
| Error variants for writers and transfer: `Locked`, `Conflict`, `ReferenceNotFound`, `HookFailed`, `NothingToCommit`, `Refused`, `Authentication`, `Network`, `Transfer`, `Maintenance`, `Credential`, and `Create`, `Conversion`, `InvalidAttribute`, `InvalidArgument`, `NoName`, `PathNotFound` | done | #725 to #733 |
| Callbacks `Progress`, `Messages` and `Meters` (re-exported from `rgit_progress`) for transfer and maintenance | done | #723, #732, #733 |
| Re-exports `ObjectId`, `HashKind`, `Environment`, `MapEnv`, `SystemEnv`, `BStr`, `BString` | done | step 1 |
| `Send + Sync` handle, checked at compile time and by a test | done | step 1 |

## Remaining work

Collected from the "Not yet" and "Limits" sections of the guides. Each
item is a gap of the facade; the command line has the feature unless it
says otherwise.

**Process and environment** (#724)

- Programs the library runs (hooks, filter drivers, credential helpers,
  signing programs) inherit the environment of the process, not the
  `Environment` of the handle.
- The local time zone comes from the process when the `Environment` sets
  no `TZ`.
- Transfer still reads `GIT_SHALLOW_FILE`, `HOME` (for `~/.netrc`) and
  `GIT_EXEC_PATH` from the process; reftable defaults and some protocol
  settings are statics set by the host (see
  [architecture](architecture.md#process-wide-state)).
- Setters on `OpenOptions` for an index file, object directory,
  alternates, namespace and an explicit work tree.
- A receiver for progress text (`rgit_progress::callback::Sink`) is used
  by `Meters` but is not part of the stable API yet.
- `Cancel`: the writing operations of the index, branch and merge areas,
  `for_each_ref` and `apply` take no token yet.

**History and text** ([history](history.md), [pretty](pretty.md))

- `describe`: `--contains`, `--dirty`, `--broken` and blobs.
- `blame`: the work tree version, textconv, `--reverse`, `--since`,
  `blame.ignoreRevsFile`.

**Status and diff** ([status](status.md), [diff](diff.md))

- `submodule.<name>.ignore` is not read; `diff.ignoreSubmodules` and
  changes inside a submodule are not used by `diff`.
- `diff`: the textconv cache, external diff programs (`diff.external`,
  `diff.<driver>.command`), `core.bigFileThreshold`, and `--dirstat`,
  `--compact-summary`, colours, `-S`/`-G`, `--diff-filter`, `-B`,
  `--relative`, `-R`, orderfiles (these still live in `rgit-cli`).
- Neither `status` nor `diff` refreshes the index file.
- `worktree_content`: `builtin_objectmode` is not computed.

**Search** ([grep](grep.md))

- `--untracked`, `--no-index`, `--recurse-submodules`, `--textconv`,
  function context (`-p`, `-W`), `--max-depth`, `-O` and the `grep.*`
  settings (the search code is shared already).

**Index, commit, stash, sparse** ([index-and-commit](index-and-commit.md),
[stash](stash.md), [sparse](sparse.md))

- `attr:` pathspec magic.
- `commit`: `commit.gpgSign` and `user.signingKey` are not read (signing
  goes through the callback); the `rerere` and `gc --auto` steps.
- `reset` and `restore` do not recurse into submodules; `remove` does not
  absorb a submodule's git directory; moving a submodule is refused.
- `stash`: `--patch`; `rerere` after a conflicted application;
  `stash_show` does not read `diff.*`/`stash.show*`.
- Sparse checkout: changing the patterns (`sparse-checkout set/add/
  reapply`); `add_worktree` in a sparse checkout; `remove` does not
  refuse paths outside the patterns.

**Branches** ([branches](branches.md))

- Signed tags; hooks for `delete_branch`, `delete_tag`, `rename_branch`
  and `add_worktree`.
- `add_worktree` with reftable, `extensions.worktreeConfig` or a sparse
  checkout; `worktree.useRelativePaths`.

**Merge, sequencer, apply, bisect** ([merge](merge.md), [apply](apply.md),
[bisect](bisect.md))

- Custom merge strategies (`git-merge-<name>`), `--autostash`, merge
  hooks.
- Rebase: octopus `merge` commands in a todo list, the `apply` back end,
  `--fork-point`, `--root`, `--update-refs` for the branches in the range,
  the `patch` file of a stopped pick.
- The steps of cherry-pick and revert are still written twice (command
  line and library) around the shared loop; being unified (in progress).
- `apply`: `--build-fake-ancestor`, `--inaccurate-eof`, `--allow-overlap`,
  `--unsafe-paths`, `--no-add`, `-z`, `--verbose`, and `--ours`/
  `--theirs`/`--union`. `git am` stays with the command line.
- `bisect`: pathspecs; `run`, `replay`, `visualize` and
  `--reset-when-found` stay with the command line.

**Transfer** ([transfer](transfer.md))

- Push: signed pushes, `--recurse-submodules`, `--force-if-includes`,
  `push.negotiate`, remote helpers without `connect`.
- Pull: `pull.rebase=merges|interactive`, several heads to merge.
- Clone: `--recurse-submodules`, `--mirror`, `--revision`,
  `--separate-git-dir`, sparse checkouts, bundle URIs.
- Submodules: `--recursive`, `--remote`, `foreach`, `sync`, `deinit`,
  `extensions.submodulePathConfig`, update modes `merge`, `rebase` and
  `!command`.
- Legacy `remotes/` and `branches/` files.

**Maintenance** ([maintenance](maintenance.md))

- `gc`: cruft packs, reflog expiry, stale work trees, `rerere` records,
  the `pre-auto-gc` hook, `gc.repackFilter`.
- `maintenance_run`: the tasks other than `gc`, `commit-graph` and
  `pack-refs` (`incremental-repack`, `loose-objects`, `prefetch`, ...).

**Performance** ([performance](performance.md))

- `log` hands out owned commits; objects are read into an owned buffer
  per object; the untracked walk of `status` has no untracked cache (see
  "Known gaps" there).

## Cross-cutting work

| Work | Status | Issue |
|---|---|---|
| `rgit-porcelain` with the repository handle; the facade's `Repository` wraps it; the command line builds it from its global options | done | #723 |
| Move the porcelain of each area out of `rgit-cli` (groups 2 to 10) | done for the APIs above; command line features listed in [remaining work](#remaining-work) still live in `rgit-cli` | #725 to #733 |
| Remove process-wide state from the plumbing (environment reads, statics, signal and exit hooks, prints) | in progress | #724 |
| Purity check in CI for `crates/rgit` and `crates/rgit-porcelain` ([purity](purity.md)) | done; the allowlist names the remaining exceptions | #734 |
| Crate name and publication on crates.io | open question (owner) | #735 |
| Documentation of the library (this directory, crate rustdoc, examples); every guide's code is compiled as a doc test of `crates/rgit` | done | library wave |

## Towards 1.0

ADR 0005 proposes `1.0` when the areas above are covered and the commands
of those areas run through the library (#735 tracks the open questions).
The areas are covered; what keeps the facade at `0.x` is the
[remaining work](#remaining-work), the process state of #724 and the
publication question of #735. Until then a minor version may break the
API.
