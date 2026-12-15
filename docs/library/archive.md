# Archives

`Repository::archive` writes `git archive` as a library call (rgit-cove
#68): a tar, a gzip-compressed tar or a zip of a commit, a tag or a tree,
to any `std::io::Write`. It is made for forges that offer "download as
..." links.

The command line and the library run the same engine
(`rgit_archive::engine`): the library writes **the same bytes** as `rgit
archive` for the same inputs. Entries, modes, the pax header with the
commit id, the zip comment, the modification times, `export-ignore`,
`export-subst`, submodules as empty directories, prefixes and pathspecs
are one code path; the integration test `crates/rgit-lib/tests/archive.rs`
compares the bytes with the command line (and, for tar and zip, with the
reference `git`).

| Task | `git` | API |
|---|---|---|
| Archive a tree-ish | `git archive --format=tar <tree-ish>` | `Repository::archive(&id, &ArchiveOptions::new(ArchiveFormat::Tar), &mut out)` |
| Compressed tar | `--format=tar.gz -9` | `ArchiveFormat::TarGz { level: 9 }` |
| Zip | `--format=zip -0` | `ArchiveFormat::Zip { level: 0 }` |
| Prefix | `--prefix=proj-1.0/` | `ArchiveOptions::prefix("proj-1.0/")` |
| Only some paths | `-- src docs` | `ArchiveOptions::paths(["src", "docs"])` |
| Time of the entries | `--mtime=<time>` | `ArchiveOptions::mtime(seconds)` |
| Mode mask of tar entries | `tar.umask` | `ArchiveOptions::umask(mask)` |
| Stop it from another thread | | `ArchiveOptions::cancel(Cancel)` |

```rust,no_run
use rgit::{ArchiveFormat, ArchiveOptions, Cancel, Repository};

fn main() -> rgit::Result<()> {
    let repo = Repository::open("/srv/git/project.git")?;
    let id = repo.rev_parse("v1.0")?; // a commit, a tag or a tree

    let cancel = Cancel::new(); // hand a clone to the request handler
    let options = ArchiveOptions::new(ArchiveFormat::TarGz { level: 6 })
        .prefix("project-1.0/")
        .paths(["src", "README.md"])
        .cancel(cancel);

    let file = std::fs::File::create("project-1.0.tar.gz").unwrap();
    let mut out = std::io::BufWriter::new(file);
    let summary = repo.archive(&id, &options, &mut out)?;
    println!("{} bytes of tree {}", summary.bytes, summary.tree);
    Ok(())
}
```

## From an async server

The call is plain blocking code with `Send` arguments, so it runs in
`tokio::task::spawn_blocking`. Write to a pipe or a channel-backed
`Write` and stream the other end to the client; when the client goes
away, cancel the token (the next entry, or the next chunk of a large
blob, stops with `Error::Cancelled`) or let the writer fail
(`Error::Output`).

```rust,ignore
let repo = repo.clone(); // Arc<Repository>
let cancel = Cancel::new();
let options = ArchiveOptions::new(ArchiveFormat::Zip { level: 6 }).cancel(cancel.clone());
let job = tokio::task::spawn_blocking(move || repo.archive(&id, &options, &mut channel_writer));
```

## What is archived

- **Tree-ish.** A commit, a tag (followed to what it points to) or a
  tree. For a commit the commit id goes into the tar (pax header
  `comment`) and the zip comment, and the entries get the committer date;
  for a tree they get the current time unless `mtime` says otherwise.
  Blobs are `Error::InvalidArgument`, missing objects
  `Error::ObjectNotFound`.
- **Attributes** come from the archived tree itself (the `.gitattributes`
  of the tree and the system and global files the repository was opened
  with): `export-ignore` leaves a path out (a directory with all it
  holds), `export-subst` expands `$Format:...$` with the placeholders of
  `--pretty` (the first `%(describe)` of the archive only, as `git
  archive` does), `eol`, `ident` and `working-tree-encoding` convert the
  content as a checkout would, `diff` decides what a zip marks as text.
- **Paths.** The pathspecs have the meaning of `git archive <tree-ish> --
  <path>...` at the top of the tree: a pathspec that matches nothing is
  `Error::PathNotFound`; magic (`:(glob)`, `:(exclude)`, `:(attr:...)`)
  is written in the pathspec, and the `GIT_*_PATHSPECS` variables are not
  read.
- **Trees that are refused.** A tree with a path no checkout would take
  (`..`, `.git/x`, what `core.protectNTFS` and `core.protectHFS` name) or
  deeper than `core.maxTreeDepth` is `Error::Corrupt`, before anything is
  written.

## Settings

Everything `git archive` reads from the configuration is read from the
repository's configuration as opened (so the caller decides whether the
user's and the system's files count; use `OpenOptions::isolated`):
`tar.umask` (an `ArchiveOptions::umask` wins), `core.bigFileThreshold`
(blobs above it are streamed instead of read into memory),
`core.maxTreeDepth`, `core.protectNTFS`, `core.protectHFS`,
`diff.<driver>.binary`. The library reads no environment variable of
the process; the zip's time stamps use the time zone of the repository's
environment (`TZ` through `OpenOptions::env_var`, else the system's, as
the command line does).

## Differences from `rgit archive`

- No `--worktree-attributes`, no `--add-file`/`--add-virtual-file`, no
  `--remote`, no `--list`, no `-o`: the caller owns the output.
- No `tar.<format>.command` filters and no other formats than tar,
  tar.gz and zip (the library starts no process). `filter.<name>`
  drivers of the content conversion are not run either: a blob is
  archived with its `eol`, `ident` and `working-tree-encoding`
  conversions but without the driver (the command line runs the driver's
  `smudge` command).
- `tar.umask = user` (the umask of the process) is read as the default
  `0o002`; pass `ArchiveOptions::umask` to choose.
- An `export-subst` format that is not UTF-8 is `Error::InvalidArgument`.
- Messages (a warning about a path that is not UTF-8 in a zip, attribute
  warnings) go to `Repository::take_diagnostics`.
- Compressed output is byte-identical to the command line, not to
  `git archive`: the deflate implementations differ (tar and zip are
  identical to `git archive`, the zip only as long as every entry
  compresses the same way, which holds for the usual inputs).

## Errors

`Error::Cancelled`, `Error::Output { source }` (the writer failed),
`Error::InvalidArgument` (tree-ish, pathspec syntax, level above 9),
`Error::ObjectNotFound`, `Error::PathNotFound`, `Error::Corrupt`,
`Error::Config`. Bytes may have been written to `out` before an error;
discard them.
