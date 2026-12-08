# `rgit.performance`: performance profiles

Issue: [#590](https://github.com/BaamStudios/rgit/issues/590). Overview and
precedence rules: [README.md](README.md).

A profile changes only *how* rgit works: more threads, more memory, fewer
flushes to disk. It never changes output, exit codes or what is written
(the conformance suite and `crates/rgit-cli/tests/modes.rs` check that the
output is the same in every profile). The one exception is durability in
`max`, described below.

| Profile | Meaning |
|---|---|
| `default` | git's behaviour and limits (the default). |
| `fast` | More threads where that measurably helps. Same durability as git. |
| `max` | `fast` plus no `fsync`: **unsafe**. A crash or power loss shortly after a command can lose or damage what it wrote (objects, packs, the index, references), as with `GIT_TEST_FSYNC=0`. Meant for scratch clones, CI checkouts and benchmarks. |

Select it with `rgit config rgit.performance fast`, `rgit -c
rgit.performance=max ...`, `RGIT_PERFORMANCE=fast` in the environment, or
`rgit::OpenOptions::performance` in the library.

## Knobs

Each knob is `rgit.performance.<knob>` and overrides the profile's value. A
git setting for the same thing always wins over the knob.

| Knob | Type | `default` | `fast` | `max` | git setting that wins |
|---|---|---|---|---|---|
| `checkoutWorkers` | count, 0 = one per CPU | 1 (no parallel checkout, as git) | 0 | 0 | `checkout.workers` (and `GIT_TEST_CHECKOUT_WORKERS`) |
| `fsync` | boolean | true | true | false | none: `false` skips every flush of the process, also those `core.fsync` asks for |

`checkoutWorkers` is git's parallel checkout (`checkout.workers`,
`checkout.thresholdForParallelism` still applies): the files of `checkout`,
`switch`, `reset --hard`, `restore`, `clone` and friends are written by
several workers. The result on disk is the same.

`fsync = false` is honoured by the command line (the process skips all
flushes, like `GIT_TEST_FSYNC=0`). The library reads the knob into
`Repository::modes()` but does not act on it yet: library writes flush as
`core.fsync` says.

## Measurements

Desk PC (32 CPUs, NVMe, btrfs), release build, warm cache, median of 7-11
interleaved runs, 2026-12-08. The machine had other load at the time (load
average 10-15 from other builds), so differences below about 10 % are noise.
Outputs were compared by SHA-256 of stdout: identical in every profile.

Kept:

| Scenario | Repository | default | fast | max | git 2.56 |
|---|---|---:|---:|---:|---:|
| `checkout -q B` from A (checkout-switch) | gitea.git | 384 ms | 348 ms | 368 ms | 608 ms |
| `checkout -q B` from A (checkout-switch) | git.git | 309 ms | 271 ms | 265 ms | 425 ms |
| `status` | gitea.git | 11.6 ms | 11.7 ms | 11.6 ms | |

Tried and **not** kept (no gain or slower; the code was removed again):

| Candidate | Scenario | Result |
|---|---|---|
| `grep` threads: all CPUs instead of 4 | `grep -e context.Context` (gitea.git), `grep -e strbuf_addf` (git.git) | slower: 4 threads 31 / 26 ms, 8 threads 36 / 28 ms, 16 threads 62 / 45 ms, 32 threads 110 ms (thread start-up and per-thread caches dominate) |
| `index-pack` threads: all CPUs instead of 3 | `index-pack` of the gitea.git pack (384 MB) | 8.2 s with 3, 8.8 s with 32 threads: the sequential first pass dominates |
| delta base cache 512 MiB / 2 GiB instead of 96 MiB | `rev-list --all --objects`, `log -p -n 200`, `log --oneline`, `blame Makefile` (git.git) | within noise (2733 / 2647 / 2742 ms; 54 / 52 ms; 578 / 573 ms; 625 / 660 ms) |
| bitmap writer threads: all CPUs instead of 8 (`pack.threads=32`) | `repack -a -d` (gitea.git, bare) | within noise (1.9-2.2 s either way) |
| no `fsync` | `repack -a -d` (gitea.git) | within noise on btrfs; kept in `max` anyway because it is the documented durability trade-off of #590 and helps on file systems with expensive flushes |

Ideas for later (#590): parallel `lstat` beyond 20 threads for `status` on
large trees (linux.git), an in-memory working set for `repack`/`gc`,
io_uring for bulk `stat`; each to be measured on linux.git and titan before
it becomes part of a profile.
