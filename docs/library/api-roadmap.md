# API roadmap

The facade table of [ADR 0005](../adr/0005-library-api.md) ("The facade
API"), turned into a status list. Epic #587, milestone M6.

Status:

- **done**: in `crates/rgit` on `main`, documented, covered by the
  differential tests of `crates/rgit/tests`.
- **in progress**: being worked on in the current library wave
  (December 2026); not merged yet.
- **planned**: scheduled with the step named; nothing exists yet.

ADR 0005 names the groups of modules that move from `rgit-cli` to
`rgit-porcelain` in two ways; they correspond like this: group 1 = step 2
(#723, the repository handle), group 2 = step 3 (#725, work tree content),
group 3 = step 4 (#726, status), group 4 = step 5 (#727, diff), group 5 =
step 6 (#728, history), group 6 = step 7 (#729, index and commit), group 7
= step 8 (#730, branches, tags, switch), group 8 = step 9 (#731, merge and
sequencer), group 9 = step 10 (#732, transfer), group 10 = step 11 (#733,
maintenance).

## By area

### Open

| API | Status | Issue |
|---|---|---|
| `Repository::open(path)`, `Repository::discover(path)` | done | step 1 (#587) |
| `OpenOptions::{new, isolated, environment, config_override, ceiling_dir}` | done | step 1 |
| Setters for what `git` takes from `GIT_INDEX_FILE`, `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`, `GIT_NAMESPACE`, an explicit work tree | planned, when a caller needs them | #724 |
| One handle shared with the command line (`rgit-porcelain`), with replace refs, grafts, commit-graph and sparse index | in progress | #723 |

### Facts

| API | Status | Issue |
|---|---|---|
| `git_dir()`, `common_dir()`, `work_dir()`, `is_bare()`, `object_format()` | done | step 1 |
| `take_diagnostics()` | done | step 1 |

### References

| API | Status | Issue |
|---|---|---|
| `head() -> Head`, `find_reference(name)`, `references(prefix)` | done | step 1 |
| Reference names that are not UTF-8 | planned | #214, then #736 |

### Revisions

| API | Status | Issue |
|---|---|---|
| `rev_parse(spec) -> ObjectId` | done (without replace refs, grafts) | step 1; full with #723 |

### History

| API | Status | Issue |
|---|---|---|
| `log(LogOptions) -> Log` (iterator of `Commit`): revisions and ranges, order, first-parent, reverse, skip, max-count, cancel | done (without commit-graph, replace refs, grafts) | step 1; full with #723 |
| Path limiting, `--grep`/`--author`, merge bases, `describe`, blame | planned | step 6, #728 |

### Status

| API | Status | Issue |
|---|---|---|
| `status(StatusOptions) -> Status`: staged, unstaged, conflicted, untracked; untracked modes; cancel | done | step 1 |
| Files that need a `filter.<name>.clean`/`.process` driver (today `Error::Unsupported`) | planned | step 3, #725 |
| Renames, ahead/behind, state of a merge or rebase in progress, submodule detail | planned | step 4, #726 |

### Create

| API | Status | Issue |
|---|---|---|
| `Repository::init(path, InitOptions)` | done (library wave 2026-12-06) | the `init` command moves with step 10 (#732) |
| `Repository::clone(url, path, CloneOptions)` | planned | step 10, #732 |

### Configuration

| API | Status | Issue |
|---|---|---|
| `config() -> Config` (typed getters) | done (library wave 2026-12-06) | |
| `config_mut(ConfigScope) -> ConfigEditor` (set and unset in a chosen file) | done (library wave 2026-12-06) | |

### Objects

| API | Status | Issue |
|---|---|---|
| `find_object(id)`, `find_commit`, `find_tree`, `find_blob`, `find_tag`, `blob_reader`, `exists`, `write_blob`, `write_blob_from` | done (library wave 2026-12-06) | |

### Diff

| API | Status | Issue |
|---|---|---|
| `diff(DiffOptions) -> Diff` (tree/tree, tree/index, index/work tree): entries, hunks, stats; `Diff::write_patch(&mut impl Write)` | planned | step 5, #727 |

### Index and commit

| API | Status | Issue |
|---|---|---|
| `add(paths)`, `remove(paths)`, `commit(CommitOptions) -> ObjectId`, `reset(..)`, `restore(..)` | planned | step 7, #729 |

### Branches and tags

| API | Status | Issue |
|---|---|---|
| `branches()`, `create_branch`, `delete_branch`, `rename_branch`, `switch(..)`, `tags()`, `create_tag`, `delete_tag`, `update_reference` (transaction) | planned | step 8, #730 |

### Merge and rebase

| API | Status | Issue |
|---|---|---|
| `merge(revs, MergeOptions) -> MergeOutcome`, `cherry_pick`, `revert`, `rebase(RebaseOptions) -> RebaseOutcome`, `continue_/abort_/skip_operation()` | planned | step 9, #731 |

### Transfer

| API | Status | Issue |
|---|---|---|
| `remotes()`, `fetch(remote, FetchOptions)`, `push(remote, PushOptions) -> PushOutcome` | planned | step 10, #732 |
| `Credentials` callback; without one only `credential.helper` is asked | planned | step 10, #732 |

### Maintenance and object plumbing

| API | Status | Issue |
|---|---|---|
| (gc, repack, fsck, pack and object plumbing; no facade API sketched yet) | planned | step 11, #733 |

## Shared building blocks

| API | Status | Issue |
|---|---|---|
| `Cancel` (shared flag, `Error::Cancelled`) | done | step 1 |
| `Error` (`#[non_exhaustive]`), `Diagnostic`, `Level`, `Error::exit_code()`, `Error::diagnostics()` | done | step 1 |
| Error variants `Conflict`, `Locked`, `NonFastForward`, `Rejected`, `Authentication`, `Network`, `HookFailed` | planned, with the operation that needs each | steps 7 to 10 |
| `Progress` callback (`start`, `advance`, `finish`, `remote_message`) in the options of long operations | planned | from #723 on, needed by #732 |
| Re-exports `ObjectId`, `HashKind`, `Environment`, `MapEnv`, `SystemEnv`, `BStr`, `BString` | done | step 1 |
| `Send + Sync` handle, checked at compile time and by a test | done | step 1 |

## Cross-cutting work

| Work | Status | Issue |
|---|---|---|
| Create `rgit-porcelain` with the repository handle; the facade's `Repository` wraps it; the command line builds it from its global options | in progress | #723 |
| Remove process-wide state from the plumbing (environment reads, statics, signal and exit hooks, prints) | in progress | #724 |
| Purity check in CI for `crates/rgit` and `crates/rgit-porcelain` ([purity](purity.md)) | in progress | #734 |
| Crate name and publication on crates.io | open question (owner) | #735 |
| Documentation of the library (this directory, crate rustdoc, examples) | in progress | library wave |

## Towards 1.0

ADR 0005 proposes `1.0` when the areas above are covered and the commands
of those areas run through the library (#735 tracks the open questions).
Until then the facade is `0.x`: a minor version may break the API.
