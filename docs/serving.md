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
typed `PackError`. A cancelled token stops the delta search at its next
object and the writing at its next entry (`WriteError::Cancelled`).

What the library path leaves to the caller or does not do: the `delta`
attribute (`-delta` in `.gitattributes`) is not applied (a server rarely
has a work tree), reachability bitmaps are not used to reuse packs, and the
enumeration itself is not interruptible (the token is checked before and
after it).
