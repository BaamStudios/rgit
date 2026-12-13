# Serving fetch and push in-process

A server that embeds rgit can serve `git fetch` and `git push` on one shared
repository without starting a child process: no `pack-objects`, `index-pack`,
`unpack-objects`, hook scripts, `git` or `rgit` binary. The command line's
`pack-objects`, `index-pack`, `unpack-objects`, `upload-pack` and
`receive-pack` call the same library functions, so the library path and the
command line behave alike and the same tests cover both.

## Fetch

(written by the fetch work)

## Push

A push has three parts, each a library call with explicit inputs (no
environment variables, no current directory, no printing, no `exit`, no
global state; typed errors).

### Receiving the pack (`rgit-ingest`)

| Call | What it does | Command line |
|---|---|---|
| `rgit_ingest::store_pack(reader, &StoreParams, progress, cancel)` | `index-pack --stdin`: reads a pack, completes a thin pack from the object database, runs the checks, writes `pack-<id>.pack`, `.idx`, `.rev`, optionally `.keep` / `.promisor` | `index-pack --stdin` |
| `rgit_ingest::unpack_objects(reader, &UnpackParams, cancel)` | `unpack-objects`: stores the objects of a pack as loose objects (large blobs streamed); `strict` checks every object and its links first | `unpack-objects` |
| `rgit_ingest::Checks` + `FsckSettings` | fsck of every object (`--strict`, `--fsck-objects`), the `.gitmodules` blobs trees name, the links of every object; severities and skip lists from `receive.fsck.*` | `index-pack --strict` |
| `rgit_ingest::check_connected(odb, tips, known, shallow)` | everything reachable from the new tips except what `known` (the references) reach is present: `rev-list --objects --stdin --not --all` without a child | the connectivity check of `receive-pack` |
| `rgit_ingest::Quarantine` | the temporary object directory `objects/tmp_objdir-incoming-*`; `open()` gives an object database that writes into it and reads the repository too; `migrate()` moves the objects in (`.idx` last), dropping it removes them | the quarantine of `receive-pack` |

Diagnostics of the checks go to a `Report` the caller gives (the sideband of
the push, standard error for the command line). Operations take a `Cancel`
token and an optional progress callback.

### The receive-pack backend (`rgit-server`)

`rgit_server::receive_pack::serve` is the protocol: advertisement, commands,
push options, pack, checks, hooks, reference updates, report-status v1 and v2,
atomic and non-atomic pushes. It reaches the repository through the `Backend`
trait. Two backends exist:

* the command line's, which runs hook scripts (and may start children), and
* `LibraryBackend`, which starts nothing.

```rust,ignore
let store = FilesStore::new(&git_dir, HashKind::Sha1);       // references
let cfg = LibraryConfig { git_dir, objects_dir, hash: HashKind::Sha1,
                          bare: true, loose: LooseOptions::default(),
                          pack: PackSettings::default() };
let mut backend = LibraryBackend::new(cfg, &store, &my_hooks);
receive_pack::serve(&mut backend, &settings, &options, reader, writer)?;
```

One backend serves one push. Several pushes can run on one repository at the
same time: each has its own quarantine and its own object database, and
references change through the `RefStore`'s transactions, which lock them.

### Hooks as callbacks

`ReceiveHooks` replaces the hook scripts (all methods accept by default):

| Callback | Hook | Notes |
|---|---|---|
| `pre_receive(ctx, &[HookUpdate]) -> HookVerdict` | `pre-receive` | all updates; the new objects are readable through `ctx.objects` (still in quarantine); refusing refuses the push and removes the quarantine |
| `update(ctx, &HookUpdate) -> HookVerdict` | `update` | one reference; refusing refuses it (and all of them with `--atomic`) |
| `post_receive(ctx, &[HookUpdate])` | `post-receive` | the references that changed |
| `post_update(ctx, &[String])` | `post-update` | their names |

`ctx.message(text)` sends a line to the user (`remote: <text>`);
`ctx.push_options` holds the `git push -o` options. The command line's backend
keeps running the scripts of `hooks/` and the configured hooks.

Not in the library backend: `proc-receive`, `receive.denyCurrentBranch =
updateInstead` (the push is refused), push certificates, and the maintenance
after a push (`receive.autogc`, `receive.updateServerInfo`: the embedding
program runs it when it likes). A non-bare repository refuses pushes to its
checked-out branch as `receive.denyCurrentBranch` says.

### Tests

`crates/rgit-server/tests/library_receive_pack.rs` pushes with the `git`
binary into a library-served receive-pack (over a loopback connection, the
server in the test process) with `PATH` emptied and hook scripts in the
repository that must not run: accepting and refusing hooks, quarantine
cleanup on refusal, atomic pushes, push options, thin packs, a pack without
its tree. `crates/rgit-ingest/tests/ingest.rs` covers the ingestion calls.
