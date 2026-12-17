# Serving fetch and push from the library

A server that embeds rgit answers fetches and pushes in its own process,
on one shared repository handle, without starting any child process (no
`pack-objects`, `index-pack`, `unpack-objects`, hook scripts, no `git` or
`rgit` binary). The services are in `rgit-server`; the command line
programs (`rgit upload-pack`, `rgit receive-pack`, `rgit pack-objects`) call
the same functions, so what the conformance suite checks is what a server
runs.

## Fetch

`rgit_server::upload_pack::upload_pack` serves protocol v0, v1 and v2
(`gitprotocol-pack`, `gitprotocol-v2`) on any `Read` and `Write`: the
negotiation, shallow requests, filters, `include-tag`, `thin-pack`,
`ofs-delta`, `packfile-uris`. The pack is made by
`rgit_server::pack_gen` (the code behind `rgit pack-objects --revs
--stdout`) on a thread of its own and streamed into the sideband writer:
pack data on band 1, progress on band 2, an empty packet every
`uploadpack.keepAlive` seconds while nothing is ready.

```rust,no_run
# fn demo(repo: &rgit_server::upload_pack::Repository<'_>, input: &[u8]) {
use rgit_server::upload_pack::{Options, upload_pack};
// No command to start: nothing can spawn a process.
let mut opts = Options::in_process();
opts.protocol = rgit_protocol::ProtocolVersion::V2;
opts.stateless_rpc = true;
let mut output = Vec::new();
upload_pack(repo, &opts, input, &mut output).unwrap();
# }
```

`Options::in_process()` is `Options::new(Vec::new())` with the default
`PackBackend::InProcess`. Only two requests need a child: the program named
by `uploadpack.packObjectsHook` and a `sparse:oid=` filter (it names a blob
to read patterns from). With no command to start, the hook is ignored and
the filter is refused with an error; `Options::new(vec![git])` keeps the
child as the fallback for exactly these two, and `PackBackend::Child` makes
`pack-objects` a child for everything (as git does).

### Making a pack without a connection

`pack_gen` is usable on its own:

| Function | What it does |
|---|---|
| `enumerate(&PackRepo, &Selection) -> Result<Enumerated>` | The objects reachable from the wanted tips and not from the ones the reader has (`rev-list --objects`): shallow commits, `--filter`, `--missing`, promisor objects, sparse walk, thin bases. |
| `add_tags(&PackRepo, &Refs, &mut Vec<ListedObject>)` | `include-tag`. |
| `path_groups`, `use_path_walk` | `pack.usePathWalk`. |
| `delta_island_sets`, `island_core_first` | `pack.island`, `pack.islandCore`. |
| `blob_packfile_uris` | `uploadpack.blobPackfileUri` for `packfile-uris`. |
| `pack_options(&ConfigSet) -> Result<WriteOptions, String>` | `pack.window`, `pack.depth`, `pack.windowMemory`, `pack.threads`, `pack.compression`, `core.bigFileThreshold`. |
| `generate(&PackRepo, &Request, &Cancel, lines, out) -> Result<(Generated, W)>` | All of the above in `pack-objects` order, then the delta search and the pack, written to `out`. |

All inputs are explicit: the repository handle (`PackRepo`: hash, object
database, configuration), the references that are needed as a `Refs`
snapshot (read on the calling thread, so the work can move to another one),
a `rgit_progress::Meters` for the progress (hidden meters draw nothing), and
a `rgit_progress::callback::Cancel`. Nothing reads the environment or the
current directory, prints, exits or keeps global state; errors are the
typed `PackError`. A cancelled token stops the enumeration of objects, the delta search at
its next object and the writing at its next entry (`WriteError::Cancelled`).

The library path is the one `rgit pack-objects --revs --stdout` and
`rgit upload-pack` use, so it does everything they do: reachability
bitmaps (walk, order and reuse of packed objects), the `delta` attribute
(`-delta` in `.gitattributes`, read from the index when there is one) and
the pack order of git.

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
| `has_proc_receive() -> bool`, `proc_receive(ctx, &[HookUpdate]) -> Vec<ProcReceiveOutcome>` | `proc-receive` | commands on references matching `receive.procReceiveRefs`, after `pre-receive`; the objects are already in the repository (readable through `ctx.objects`); one outcome per command: `Ok(ProcReceiveOk)` (optionally with a rewritten ref name, old/new id, forced update, as `option` lines of report-status-v2), `Ng(reason)` or `FallThrough` |
| `post_receive(ctx, &[HookUpdate])` | `post-receive` | the references that changed |
| `post_update(ctx, &[String])` | `post-update` | their names |

`ctx.message(text)` sends a line to the user (`remote: <text>`);
`ctx.push_options` holds the `git push -o` options. The command line's backend
keeps running the scripts of `hooks/` and the configured hooks.

Not in the library backend: `receive.denyCurrentBranch =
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

## The facade: `rgit::serve`

A server does not assemble the pieces above itself: the facade crate
(`rgit-lib`, imported as `rgit`) has two calls that serve on an already
open `Repository` handle. They build the object database, reference store
and settings from the handle.

```rust,ignore
pub fn upload_pack<R: Read, W: Write>(
    repo: &Repository, options: &UploadPackOptions,
    input: R, output: W, cancel: &Cancel) -> rgit::Result<()>;

pub fn receive_pack<R: Read, W: Write + Send>(
    repo: &Repository, options: &ReceivePackOptions, hooks: &dyn ReceiveHooks,
    input: R, output: W, cancel: &Cancel) -> rgit::Result<()>;
```

* Protocol version: `options.protocol` (`Protocol::V0`/`V1`/`V2`), made
  from the `GIT_PROTOCOL` value or the `Git-Protocol` header with
  `Protocol::from_git_protocol(Some("version=2"))`. The calls never read
  the environment. A push is served with v0 or v1 (v2 is served as v0, as
  git does).
* Smart HTTP: `GET /info/refs` is the call with `advertise_refs` and
  `stateless_rpc` set and an empty input (the `# service=` header is the
  HTTP layer's, left out for v2); `POST /git-upload-pack` and
  `/git-receive-pack` are the calls with `stateless_rpc` set, the body as
  input. SSH is the call with the options at their defaults, once per
  connection.
* `ReceiveHooks` are the callbacks of "Hooks as callbacks" above
  (`AcceptAll` accepts everything); `Cancel` is the facade's token.
* The namespace is the one the handle was opened with
  (`OpenOptions::namespace`).
* The calls block. From async code run them on `spawn_blocking`.
* Errors are `rgit::Error`: `Refused` (protocol violation, refused
  request), `Io`, `Config`, `Cancelled`. A push the server rejects
  (`ng`, `unpack failed`) is reported to the client and is `Ok` for the
  call.

### The objects of a push in quarantine

A callback that judges the new commits before they are stored builds a
`rgit::serve::QuarantineView::new(&repo, ctx)` from the `HookContext` it
gets (in `pre_receive` and `update`; the repository is the one the push
goes to). The view reads through the quarantine: `commit` and `tag`
(parsed, with author, committer or tagger), `commit_signature` and
`tag_signature` (signature and signed payload), `is_ancestor`,
`merge_base` and `merge_bases` (force-push detection; the generation
numbers of the commit-graph cut the walk, the new commits are read from
the quarantine), `new_objects` (what the push brought, with types),
`rev_list_objects` and `lfs_pointers` (the objects of a range, see the
history guide). The `ReceiveHooks` signatures are not changed by it.

### Concurrency and cancellation

`Repository` is `Send + Sync`: one handle serves any number of fetches
and pushes at the same time (`std::thread::scope`, a thread pool). Every
push has its own quarantine; references change in locked transactions, so
several pushes to one reference have exactly one winner (the others get
`failed to update ref` or a non-fast-forward rejection) and the
repository stays consistent. Give each call a `Cancel` of its own: a
failed write to the client cancels the token the fetch got.

Cancelling stops a fetch during the enumeration of objects, at the next
object of the delta search or at the next entry written, and a push at the next read of the pack. Both return
`Error::Cancelled`. A cancelled push has changed nothing: the quarantine
is removed with its temporary files, no reference moved. (A token
cancelled after a push was complete also makes the call return
`Cancelled`; the push stands.)

### Purity

`scripts/check-lib-purity.py` covers the serving path: besides the
environment, current directory, printing and exit rules that hold for all
library crates, a `spawn` rule forbids `std::process::Command`/`Child`
and `rgit_fs::spawn`/`rgit_hook` in `rgit-ingest`, `rgit_server::pack_gen`,
the library receive-pack backend and `rgit::serve`, and it cannot be
allowed in the allowlist.

### Tests

`crates/rgit-lib/tests/serve.rs` (the `git` binary over a loopback
`git://` connection, server in the test process): clones with protocol
0, 1 and 2; a push with `git fsck --strict` afterwards; advertisement-only
output; 12 threads at once (4 clones, 4 pushes to different references, 4
pushes to one reference: exactly one winner, clean rejections, `fsck`,
no temporary files); a push cancelled in the middle of a 6 MB pack and a
fetch cancelled in the middle of a 20 MB pack leave the object directory
as it was.
