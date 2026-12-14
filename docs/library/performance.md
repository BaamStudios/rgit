# Performance of the library layer

rgit is to be faster than git and to use less memory (milestone M8). The
library must not get in the way of that: a program that calls
`rgit::Repository::log` must get the same speed as `rgit log`, and moving
code from `rgit-cli` into `rgit-porcelain` must not make the command line
slower. This page states the rules for code in `rgit`, `rgit-porcelain` and
the plumbing crates they call, and how they relate to the M8 work.

## Rules

**1. Zero cost in hot paths.** A hot path is anything that runs per object,
per commit, per tree entry, per index entry, per path, per line or per
byte. The library layer adds nothing there:

- no allocation that the command line would not do (no `String`/`Vec`
  per item just to satisfy an API shape, no `to_vec()` of data that can be
  borrowed);
- no cloning of options, configuration or context per item; context is
  passed as `&Context` once, not rebuilt;
- no `Box<dyn Trait>`, no trait-object call, no `Arc` clone and no lock per
  item. Generics (monomorphised) are the way to make code reusable in a hot
  path; `dyn` is fine for things called once per operation;
- no extra `stat`, `open` or read per item compared with what the work
  needs (#950 is an example of what this costs: one failed `open` in the
  loose object store per object and one `statx` per commit made up 30 % of
  the time of `log --oneline`).

**2. Stream.** Data that can be produced one item at a time is handed out
one item at a time: iterators (`Repository::log` returns a lazy iterator of
commits), callbacks, or `&mut impl Write` for text such as patches. An API
does not collect into a `Vec` what the code below already streams. Where a
result is a list by nature (the entries of a status), it is built once, in
its final order, without intermediate copies.

**3. Callbacks at coarse granularity.** `Progress` is called when
the displayed value changes or at a time interval, not per object; the check
that decides is a counter comparison. `Cancel` is one relaxed atomic load;
operations check it between units of work that are large compared with
that load (a commit, a file, a directory), never inside byte loops.
Diagnostics are collected only when there is something to report; the
`Mutex` on the handle is not touched otherwise.

**4. Reuse buffers.** A loop that reads objects, inflates data or formats
lines keeps its buffers across iterations (`clear()` and reuse, not a new
`Vec`). APIs that produce many items take or own a buffer the caller can
reuse, or borrow from one, instead of returning a fresh allocation per item.

**5. Map, do not read.** Pack indexes, pack data, the multi-pack index, the
commit-graph and the index file are memory-mapped (`memmap2`, isolated
`unsafe` as ADR 0003 allows), with a plain read as fallback where mapping is
not possible. Opening a handle maps nothing up front that the operation
does not use.

**6. Pay at open time, once.** Work that does not depend on the call
(configuration, pack list, settings derived from configuration) is done when
the handle is opened or on first use, and cached in the handle with
thread-safe lazy initialisation (`OnceLock`), not repeated per call. A
long-lived library handle therefore amortises what a `git` process pays on
every start (#952: process start costs 1 to 2 ms and 10 MB more than git
today).

**7. Thread-safety without contention.** A `Repository` is `Send + Sync`.
Shared caches (such as the delta base cache of the packs) are taken per
lookup of a whole object, never per byte or per line; per-operation state (the
index, attribute and ignore stacks, tree caches) lives in the operation, not
in the handle, so threads using one handle do not contend for it.

**8. When purity and speed conflict, choose speed and write it down.** For
example: a hook passed as a generic parameter instead of a boxed callback,
or a process-wide cache that stays process-wide because a per-handle copy
would cost memory. The choice gets a comment at the code and a line in the
pull request.

## How to check a change

- Compare the command line before and after with the benchmark suite
  (`bench/run.sh`, hyperfine; #77). A move of porcelain code must not change
  the numbers beyond noise. Run on an idle machine; for the reference
  numbers, on the benchmark host.
- Look at allocation counts and peak memory, not only time: `heaptrack` or
  `valgrind --tool=dhat` on the same command before and after.
- `perf record` on the hot command when a change touches a loop.

The benchmark suite measures the binary only; calls through the facade are
not benchmarked yet. Until they are, a facade method that wraps a
porcelain operation must do no per-item work of its own (rule 1), so the
binary's numbers stand for it.

## Relation to M8

M8 (#950 to #956, after the benchmark baseline of #77) makes the plumbing
faster. The library layer sits on top of the same plumbing, so every M8 fix
reaches library users as well; the rules above make sure the layer does not
eat the gain.

| Issue | Finding | What it means for the library |
|---|---|---|
| #950 | one failed `open` per object in the loose store, one `statx` per commit (30 % kernel time in `log --oneline`) | rule 1: no per-object system calls; the facade's `log` runs into the same costs until it is fixed |
| #951 | `cat-file --batch-check` writes every line separately | rule 4 and streaming output: writers are buffered, the library writes into the caller's `Write` without flushing per item |
| #952 | process start 1 to 2 ms and 10 MB over git: the allocator reads the whole environment, `packed-refs` is parsed completely, the path is resolved six times | rule 6: a library handle is opened once; opening must still not parse all of `packed-refs` or resolve the same path repeatedly, since servers open many repositories |
| #953 | `log -- <path>` 8.2 times slower | the facade's path-limited `log` asks the changed-path Bloom filters of the commit-graph (#728) |
| #954 | `rev-list --objects` 3.9 times, `fsck --connectivity-only` 5.9 times slower and 7 GB | rules 1 and 4: no per-object allocation in walks; per-object state in compact, reused structures |
| #955 | `describe` 11.7 times, `for-each-ref` 4.4 times slower, `blame` 4 times the memory | `references()`, `describe` and `blame` of the facade must not add to this; `for-each-ref`-like listings should stream |
| #956 | inflating small objects 1.6 times slower than zlib-ng | plumbing only; reaches the library unchanged |

## Known gaps in the facade today

The facade calls the porcelain code of the command line for every area
(status, diff, history, transfer, maintenance, ...), which the benchmark
suite measures. What is still the facade's own and not tuned:

- **`log` hands out owned commits**: each `Commit` owns its parents, names
  and message (several allocations per commit). That is the price of a
  simple, `'static` result type; a borrowed or lazily parsed view for
  callers that only need the id or the summary is an option for later.
- **Objects are read into an owned `Vec<u8>`** per object
  (`find_object`, `find_blob`); `blob_reader` streams large blobs.
- **The untracked walk of `status`** is the facade's own; the command line
  also uses the untracked cache.

These are listed so that nobody measures the facade against `rgit` and
draws conclusions about the design; they are not design decisions.

## Resident memory of the pack commands (#654)

Owner decision of 2026-12-10: the commands that read through whole packs
(`cat-file`, `fsck`, `index-pack`, `pack-objects`, `repack`,
`verify-pack`, and `cherry-pick`, `revert`, `rebase`, `merge` and `am`;
`PACK_COMMANDS` in `crates/rgit-cli/src/main.rs`) never use
more resident memory than git, with and without `core.packedGitLimit` /
`core.packedGitWindowSize`. Two measures, which partly reverse the #952
choice of transparent huge pages for the commands that walk history:

- **No transparent huge pages** for them (`prctl(PR_SET_THP_DISABLE)` before
  the allocator starts). Huge pages cost them 4 to 6 MiB of heap, and a
  `core.packedGit*` setting turns them off for every command.
- **A thread gives the pages of the executable back every millisecond**
  (`trim_code_pages`): the 30 MB executable keeps 5 to 7 MiB of code
  resident, git's 1 to 2. The code that runs is read from the page cache
  again (a minor fault each). Dropping it needs no change in the code that
  runs and costs a few per cent of one core.

Where `core.packedGitLimit` is set, the pages of the packs are given back
too (`rgit-pack`, `mmap.rs`): the windows read last are kept, up to three
quarters of limit / window size, the pages of the others are dropped.

`rev-list` keeps huge pages: on linux.git its peak is already below git's
(3.9 against 4.0 GiB) and without them it is 13 % slower (45.6 s against
51.6 s; git 84 s). `cat-file --batch-all-objects --batch-check` on the same
repository takes 12.5 s instead of 11.5 s (git 21 s) and 4.1 GiB instead of
4.7 GiB (git 4.1).

The numbers are in the pull request; they were taken on a 400 MiB pack and
on linux.git with the release build, against git 2.56.
