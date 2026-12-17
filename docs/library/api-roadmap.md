# API roadmap

The facade table of [ADR 0005](../adr/0005-library-api.md) ("The facade
API"), turned into a status list. Epic #587, milestone M6. State of
6 December 2026 (evening), after the library waves of December 2026
and wave 8, which closed the remaining-work list.

Status:

- **done**: in `crates/rgit-lib`, documented (rustdoc and a guide in this
  directory), covered by the tests of `crates/rgit-lib/tests`, most of them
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

| Area | API | Signed payload | `commit_signature`, `tag_signature` -> `Option<SignedPayload>` (`SignatureFormat`: OpenPGP, SSH, X.509; signature and signed bytes, no program run) | done | rgit-cove#70 | [signatures](signatures.md) |
| Status | Issue | Guide |
|---|---|---|---|---|
| Open | `Repository::open`, `discover`; `OpenOptions::{new, isolated, environment, env_var, env_remove, config_override, ceiling_dir, index_file, object_dir, alternate, namespace, work_tree, reftable_auto_compaction, open, discover}` (what `git` takes from `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_NAMESPACE`, `GIT_WORK_TREE`; the environment of the programs the handle starts); one handle shared with the command line (`rgit_porcelain::Repo`) with replace refs, grafts, shallow, commit-graph and sparse index | done | step 1, #723, #724 | [getting started](getting-started.md), [revisions](revisions.md) |
| Facts | `git_dir`, `common_dir`, `work_dir`, `is_bare`, `object_format`, `namespace`, `namespace_prefix`, `index_path`, `take_diagnostics` | done | step 1 | [getting started](getting-started.md) |
| Create | `Repository::init(path, InitOptions)` (`RefFormat`); `Repository::clone(url, path, CloneOptions)` | done | #732 | [transfer](transfer.md) |
| Configuration | `config() -> Config` (typed getters), `config_mut(ConfigScope) -> ConfigEditor` | done | | rustdoc |
| Objects | `find_object`, `find_commit`, `find_tree`, `find_blob`, `find_tag`, `blob_reader`, `exists`, `write_blob`, `write_blob_from` | done | | rustdoc |
| References | `head() -> Head`, `find_reference`, `references(prefix)` (a streaming iterator); names are byte strings, also when they are not UTF-8 | done | #730, #214, #736 | [getting started](getting-started.md), [branches](branches.md) |
| References as text | `for_each_ref(RefFilterOptions) -> FormattedRefs`, `format_reference` (the `--format` language of `for-each-ref`, `branch`, `tag`) | done | #728 | [ref_filter](ref_filter.md) |
| Revisions | `rev_parse(spec) -> ObjectId` | done | step 1, #723 | [revisions](revisions.md) |
| History | `log(LogOptions) -> Log`: ranges, order, first-parent, reverse, skip, max-count, paths (with the changed-path Bloom filters), `grep`/`author`/`committer`, mailmap, cancel | done | #728 | [history](history.md) |
| Counting commits | `count_commits(CommitRange, paths, cancel)` (`rev-list --count`: bitmaps, generation numbers, paths), `ahead_behind(a, b, cancel)`, `ahead_behind_many(base, tips, cancel)` (`rev-list --left-right --count`, one shared walk) | done | rgit-cove #69 | [count](count.md) |
| Last commit per entry | `last_commits(commit, dir, LastCommitOptions) -> LastCommits`: one walk for all entries of a directory (`git log -1 -- <dir>/<entry>` each), changed-path Bloom filters, time budget with partial result, cancel | done | rgit-cove#67 | [history](history.md) |
| Commits as text | `commit_format(fmt) -> CommitFormat`, `format_commit(id, fmt)` (`--pretty`/`--format`, mailmap, notes, encodings) | done | #728 | [pretty](pretty.md) |
| Merge bases, describe, blame | `merge_base`, `merge_bases`, `is_ancestor`, `describe(DescribeOptions)` (`--contains`, `--dirty`, `--broken`, blobs), `blame(path, BlameOptions)` (work tree, contents, `--reverse`, `--since`, textconv, `blame.ignoreRevsFile`) | done | #728 | [history](history.md) |
| Notes, reflogs, shortlog, name-rev | `notes_ref`, `notes`, `note`, `note_in`, `add_note`, `copy_note`, `remove_note`; `reflog`, `expire_reflogs`, `delete_reflog_entry`; `shortlog(ShortlogOptions)`; `name_rev`, `name_revs` | done | #728 | [pretty](pretty.md) |
| Signatures | `verify_commit`, `verify_tag` -> `SignatureCheck` | done | #728 | [pretty](pretty.md) |
| Status | `status(StatusOptions) -> Status`: staged, unstaged, conflicted, untracked; renames, upstream and ahead/behind, operation in progress, submodules (`submodule.<name>.ignore`, `diff.ignoreSubmodules`); filter drivers; `refresh_index` (also as an option of `status` and `diff`) | done | #725, #726 | [status](status.md) |
| Work tree content | `attributes`, `attribute_checker` (with `builtin_objectmode`), `convert_to_git`, `convert_to_worktree`, `content_converter` | done | #725 | [worktree_content](worktree_content.md) |
| Diff | `diff(DiffOptions) -> Diff` (tree/tree, tree/index, tree/work tree, index/work tree): entries, lazy hunks, patch, stat, numstat, raw, name-status, summary, word diff, combined diff of conflicts, diff drivers, textconv and its cache, colours, dirstat, pickaxe, `--diff-filter`, `-B`, `--relative`, `-R`, order files, external diff programs, `core.bigFileThreshold`, `--color-moved`, `--compact-summary`, submodule ignore rules | done | #727 | [diff](diff.md) |
| Search | `grep(GrepOptions) -> GrepMatches` (work tree with untracked files, index, a tree, a plain directory; submodules; patterns, context, function context, `--max-depth`, counts, textconv, `grep.*` settings), `grep_open_files` (`-O`) | done | #728 | [grep](grep.md) |
| Index and commit | `index`, `index_editor`, `add`, `remove`, `rename`, `reset`, `reset_with`, `restore`, `commit(CommitOptions)` (amend, signing by callback or the configured program, hooks, rerere, automatic maintenance, notes rewrite on amend); `attr:` pathspec magic; `reset --hard` and `restore` recurse into submodules, `remove` absorbs their git directories | done | #729 | [index-and-commit](index-and-commit.md) |
| Archives | `archive(&id, &ArchiveOptions, &mut impl Write) -> ArchiveSummary` (`ArchiveFormat`: `Tar`, `TarGz { level }`, `Zip { level }`; prefix, pathspecs, `export-ignore`, `export-subst`, `tar.umask`, mtime, `cancel`); one engine with `rgit archive`, so the bytes are the same | done | rgit-cove#68 | [archive](archive.md) |
| Trees and commits without an index | `tree_editor(base) -> TreeEditor` (`insert`, `set`, `replace`, `remove`, `rename`, `mode`, `apply(TreeEdit)`, `write`; `with_cancel`), `commit_tree(NewCommit)` (parents, encoding, signing callback); bare repositories, SHA-1 and SHA-256, no index or work tree | done | rgit-cove#66 | [index-and-commit](index-and-commit.md) |
| Cherry-pick and rebase without a work tree | `cherry_pick_tree(commit, onto, PickTreeOptions) -> PickTree` (mainline, `-X` options, cancel), `replay(commits, onto, ReplayOptions) -> ReplayOutcome` (committer and time from the caller, original author kept, empty commits dropped or kept, stops at the first conflict); git's merge labels, no index, no work tree, no reference | done | rgit-cove#71 | [replay](replay.md) |
| Stash | `stash_push`, `stashes`, `stash_apply`, `stash_pop`, `stash_drop`, `stash_show`, `stash_branch`, `stash_clear`, `stash_create`, `stash_store` (and the `_with` forms with a `Cancel`); `--patch` through a hunk callback, `stash_show_settings` (`diff.*`, `stash.show*`), `write_stash_show`; rerere after a conflicted application | done | #729 | [stash](stash.md) |
| Sparse checkout | honoured by status, diff, add, remove (`Error::OutsideSparse`), reset, restore, switch, merge, `add_worktree` and every index write; `sparse_checkout_set`, `sparse_checkout_add`, `sparse_checkout_reapply`, `sparse_checkout_disable`, `sparse_checkout_list` | done | #729 | [sparse](sparse.md) |
| Branches and tags | `branches`, `create_branch`, `create_branch_with`, `delete_branch(_with)`, `rename_branch(_with)`, `set_upstream`, `set_upstream_bytes`, `tags`, `create_tag` (signed too), `delete_tag(_with)`; the hooks git runs for them | done | #730 | [branches](branches.md) |
| Switch, worktrees, transactions | `switch(SwitchOptions)`, `worktrees`, `add_worktree` (reftable, `extensions.worktreeConfig`, sparse checkouts, relative paths, hooks), `remove_worktree`, `transaction() -> ReferenceTransaction` | done | #730 | [branches](branches.md) |
| Merge | `merge(rev, MergeOptions) -> MergeOutcome`, `merge_heads` (several heads, strategies `ort`, `recursive`, `resolve`, `octopus`, `ours`, `subtree` and custom `git-merge-<name>` through `StrategyRequest`), hooks, autostash, `merge_trees` (in memory) | done | #731 | [merge](merge.md) |
| Cherry-pick, revert, rebase | `cherry_pick`, `revert` (`PickOptions`), `rebase(RebaseOptions)` with every todo command, `RebaseCallbacks`, rebase-merges, autosquash, the `apply` back end, `--root`, `--fork-point`, `--update-refs`, the options that change the commits (signoff, dates, trailers, signing, `--empty`), hooks, autostash, notes, `post-rewrite`, rerere; cherry-pick and revert with message callbacks, cleanup, signing and every strategy; `rebase_todo`, `operation`, `continue_operation(_with)`, `skip_operation(_with)`, `abort_operation` | done | #731 | [merge](merge.md) |
| Apply and am | `apply(patch, ApplyOptions) -> ApplyOutcome` (work tree, index or both; three-way, reject, every option of `git apply` for a library); `am(mailbox, AmOptions) -> AmOutcome`, `am_continue`, `am_skip`, `am_abort` | done | #731 | [apply](apply.md) |
| Apply to a tree | `apply_to_tree(base, patch, ApplyOptions) -> TreeApplyOutcome` (`git apply --cached` + `git write-tree` in memory: `Applied`, `Rejected` (`FileRejects`), `Conflicted` (`ApplyConflict`, `ConflictStage`); three-way incl. binary, reject, whitespace, `-p`, `--directory`, `-C`, `--unidiff-zero`, `--recount`, `-R`; `Cancel`); bare repositories, SHA-1 and SHA-256 | done | rgit-cove#72 | [apply-tree](apply-tree.md) |
| Bisect | `bisect_start` (with paths, `--reset-when-found`), `bisect_mark`, `bisect_next`, `bisect_run`, `bisect_replay`, `bisect_visualize`, `bisect_reset`, `bisect_terms` | done | #731 | [bisect](bisect.md) |
| Transfer | `remotes` (legacy `remotes/` and `branches/` files too), `remote`, `add_remote`, `remove_remote`, `rename_remote`, `fetch(FetchOptions)`, `push(PushOptions)` (signed pushes, `--force-if-includes`, `push.negotiate`, submodules, remote helpers), `pull(PullOptions)` (every `pull.rebase` mode, several heads, autostash), `clone` (submodules, mirror, revision, separate git dir, sparse, bundle URIs), `ls_remote(LsRemoteOptions)`, `submodules`, `submodule_init`, `submodule_update` (recursive, remote, every update mode), `submodule_foreach`, `submodule_sync`, `submodule_deinit` | done | #732 | [transfer](transfer.md) |
| Transport | `in_process_local(bool)` serves local paths and `file://` URLs without `git-upload-pack`; `resolver(Resolver)` pins the addresses of every HTTP(S) connection (redirects, proxy, bundle and pack downloads); `connector(Arc<dyn Connector>)` on the options of `fetch`, `push`, `pull`, `clone`, `ls_remote` and `submodule_update`: `Connector`, `ConnectRequest`, `Streams` open the stream of `ssh://` and scp-like URLs without an `ssh` child process; `http_proxy` and `tls_roots` options replace the environment and `http.*` for HTTP | done | rgit-cove #268 | [transport](transport.md) |
| Alternates and pools | `alternates`, `add_alternate`, `remove_alternate`, `dissociate` (`clone --dissociate`), `move_objects_to_pool(pool) -> PoolMove` (hard-link or copy the objects into a pool repository, read them as alternate) | done | rgit-cove #994 | [transport](transport.md) |
| Credentials | `Credentials` callback, `HelperCredentials`; `credential_helpers`, `fill_credential`, `approve_credential`, `reject_credential` | done | #732 | [credentials](credentials.md) |
| Maintenance | `gc` (cruft packs, reflog expiry, stale work trees, rerere records, `pre-auto-gc`, `gc.repackFilter`), `repack` (geometric, filtered, incremental), `prune`, `prune_each`, `pack_refs`, `commit_graph_write`, `multi_pack_index_write`, `maintenance_run` (every task), `maintenance_run_auto` (also after `commit`), `count_objects`, `fsck`, `fsck_each` | done | #733 | [maintenance](maintenance.md) |

## Shared building blocks

| API | Status | Issue |
|---|---|---|
| `Cancel` (shared flag, `Error::Cancelled`) in the options of the long and the writing operations | done (not yet in `multi_pack_index_write`, `maintenance_run`, `maintenance_run_auto` and `sparse_checkout_*`) | step 1, #724 |
| `Error` (`#[non_exhaustive]`), `Diagnostic`, `Level`, `Error::exit_code()`, `Error::diagnostics()` | done | step 1 |
| Error variants for writers and transfer: `Locked`, `Conflict`, `ReferenceNotFound`, `HookFailed`, `NothingToCommit`, `Refused`, `Authentication`, `Network`, `Transfer`, `Maintenance`, `Credential`, and `Create`, `Conversion`, `InvalidAttribute`, `InvalidArgument`, `NoName`, `PathNotFound`, `OutsideSparse` | done | #725 to #733 |
| Callbacks `Progress`, `Messages`, `Meters` and `Sink` (re-exported from `rgit_progress`) for transfer and maintenance | done | #723, #724, #732, #733 |
| Re-exports `ObjectId`, `HashKind`, `Environment`, `MapEnv`, `SystemEnv`, `BStr`, `BString` | done | step 1 |
| `Send + Sync` handle, checked at compile time and by a test | done | step 1 |

## Remaining work

Collected from the "Not yet", "Limits" and "Differences from git"
sections of the guides. Wave 8 (6 December 2026) closed every gap of the
facade that the list named; what is left is of two kinds.

**Stays with the command line: features that need a terminal.** The
library never opens an editor or asks a question on a terminal; where an
answer is needed it takes a callback (`RebaseCallbacks`, `PickCallbacks`,
the hunk callback of `StashOptions::patch`, `PullOptions::interactive`,
`Credentials`). These stay in `rgit-cli`:

- An editor for a message or a todo list: `commit` without `-m`,
  `rebase -i` without a list and `rebase --edit-todo` (the library takes
  the list as `RebaseOptions::todo` and edits through callbacks), `am -i`.
- Hunk selection on the terminal: `add -p`/`-i`, `reset -p`,
  `restore -p`, `checkout -p`, `commit -p` (a program builds the same with
  `diff` hunks and an `IndexEditor`; `stash -p` has a callback).
- Showing things: `rebase --show-current-patch` and `am
  --show-current-patch` (the patch is a file of the state directory),
  `rebase --stat`/`-v`, `bisect visualize` starting `gitk` (the library
  returns the commits, `bisect_visualize`), the pager, colour decisions and
  the output formats of the commands.

**Performance** (M8, [performance](performance.md))

- `log` hands out owned commits; objects are read into an owned buffer
  per object; the untracked walk of `status` has no untracked cache; the
  facade does not keep sparse directory entries in memory as the command
  line does ([sparse](sparse.md#performance)) (see "Known gaps" in
  performance).

## Cross-cutting work

| Work | Status | Issue |
|---|---|---|
| `rgit-porcelain` with the repository handle; the facade's `Repository` wraps it; the command line builds it from its global options | done | #723 |
| Move the porcelain of each area out of `rgit-cli` (groups 2 to 10) | done; what still lives in `rgit-cli` is argument parsing, output and the terminal features of [remaining work](#remaining-work) | #725 to #733 |
| Remove process-wide state from the plumbing (environment reads, statics, signal and exit hooks, prints) | done for everything the facade calls; the statics left are switches the command line alone sets and facilities of the process ([architecture](architecture.md#process-wide-state)) | #724 |
| Purity check in CI for `crates/rgit-lib` and `crates/rgit-porcelain` ([purity](purity.md)) | done; the allowlist names the remaining exceptions | #734 |
| Crate name | done: package `rgit-lib` (owner decision 06.12.2026), imported as `rgit` | #735 |
| Publication on crates.io | open question (owner) | #735 |
| Documentation of the library (this directory, crate rustdoc, examples); every guide's code is compiled as a doc test of `crates/rgit-lib` | done | library wave |

## Towards 1.0

ADR 0005 proposes `1.0` when the areas above are covered and the commands
of those areas run through the library (#735 tracks the publication question).
The areas are covered and their commands call the same `rgit-porcelain`
code as the facade; the process state of #724 is gone from everything the
facade calls. What keeps the facade at `0.x` is the publication question
of #735 (and, before a promise of stability, the
[remaining work](#remaining-work) on performance). Until then a minor
version may break the API.
