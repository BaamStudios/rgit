# `rgit.performance`: performance profiles

Issue: [#590](https://github.com/BaamStudios/rgit/issues/590). Overview and
precedence rules: [README.md](README.md).

A profile changes only *how* rgit works: more threads, more memory, less
re-checking of what it reads, fewer flushes to disk. For an intact
repository it never changes output, exit codes or what is written (the
conformance suite and `crates/rgit-cli/tests/modes.rs` check that the
output is the same in every profile). There are two exceptions, both
described below: `fast` and `max` do not notice some damage in a commit
object that `default` (and git) report, and `max` gives up durability.

| Profile | Meaning |
|---|---|
| `default` | git's behaviour and limits (the default). Everything read is checked as git checks it. |
| `fast` | More threads where that measurably helps, and commits decoded only as far as a command needs them (`partialCommits`). Same durability as git. |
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
| `partialCommits` | boolean | false | true | true | none |

`checkoutWorkers` is git's parallel checkout (`checkout.workers`,
`checkout.thresholdForParallelism` still applies): the files of `checkout`,
`switch`, `reset --hard`, `restore`, `clone` and friends are written by
several workers. The result on disk is the same.

`partialCommits` trades a check for speed. `log --oneline` (and the other
one-line entries without a diff) needs the headers and the subject of a
commit, a walk limited to paths (`log -- <path>`, `rev-list -- <path>`)
its tree, parents and committer time: the first few hundred bytes. With
the knob these walks decode only those bytes of a commit that is stored
whole in a pack and stop. Without it (the default) the commit is inflated
to its end, which is what checks that its zlib stream is complete and that
the stream's checksum (Adler-32) matches, as git does. So with
`partialCommits` a commit whose stored data is damaged *behind* its first
bytes is shown by these walks as if it were intact, where `default` and
git stop with an error. Nothing else is skipped: damage in the bytes that
are decoded is still reported, every command that uses more of the commit
(`log` with the full message, `-p`, `--grep`, `show`, `cat-file`) reads
and checks all of it, and `fsck` finds the damage in every profile
(`crates/rgit-cli/tests/modes.rs` has both cases). The knob is honoured by
the command line; the library's walks read whole commits.

`fsync = false` is honoured by the command line (the process skips all
flushes, like `GIT_TEST_FSYNC=0`). The library reads the knob into
`Repository::modes()` but does not act on it yet: library writes flush as
`core.fsync` says.

## Measurements

Desk PC (32 CPUs, NVMe, btrfs), release build, warm cache, median of 7-11
interleaved runs, 2026-12-08. The machine had other load at the time (load
average 10-15 from other builds), so differences below about 10 % are noise.
Outputs were compared by SHA-256 of stdout: identical in every profile.

Kept (final build, median of 9 runs per profile, 2 warm-up runs; the
profiles of one scenario ran one after the other):

| Scenario | Repository | default | fast | max | git 2.56 |
|---|---|---:|---:|---:|---:|
| `checkout -q B` from A (checkout-switch) | gitea.git | 435 ms | 351 ms | 367 ms | 608 ms |
| `checkout -q B` from A (checkout-switch) | git.git | 280 ms | 260 ms | 265 ms | 425 ms |

The same run for scenarios no knob touches, as a check that the profiles
change neither the output (same SHA-256) nor the time beyond noise:

| Scenario | Repository | default | fast | max |
|---|---|---:|---:|---:|
| `status` | gitea.git | 14.8 ms | 14.9 ms | 15.2 ms |
| `status` | git.git | 9.8 ms | 10.0 ms | 9.6 ms |
| `grep -e <pattern>` | gitea.git | 32.4 ms | 33.2 ms | 32.8 ms |
| `grep -e <pattern>` | git.git | 31.8 ms | 36.5 ms | 35.3 ms |

The git column comes from an interleaved run before.

`partialCommits` (same machine and day, load average about 5, minimum of 7
interleaved runs, linux.git: of 3; output compared by SHA-256 with git's in
both profiles for 19 variants of `log` and `rev-list` per repository, all
equal but `log --graph --all --oneline` on linux.git, which draws four
merges that name a parent twice differently from git in every profile and
did so before):

| Scenario | Repository | default | fast | git 2.56 |
|---|---|---:|---:|---:|
| `log --oneline` | git.git | 416 ms | 342 ms | 495 ms |
| `log --oneline -- Makefile` | git.git | 392 ms | 364 ms | 421 ms |
| `rev-list --count HEAD -- builtin` | git.git | 634 ms | 596 ms | 765 ms |
| `log --graph --all --oneline` | git.git | 978 ms | 879 ms | 1101 ms |
| `log --oneline` | gitea.git | 118 ms | 121 ms | 141 ms |
| `log --oneline -- go.mod` | gitea.git | 160 ms | 156 ms | 201 ms |
| `log --oneline` | linux.git | 9.23 s | 8.67 s | 11.03 s |
| `log --oneline -- Makefile` | linux.git | 974 ms | 941 ms | 1229 ms |
| `rev-list --count HEAD -- fs/ext4` | linux.git | 1147 ms | 1080 ms | 1425 ms |
| `log --graph --all --oneline` | linux.git | 20.6 s | 19.6 s | 24.2 s |

gitea.git gains nothing: more than half of its commits are signed, their
headers are longer than what is decoded first, and where the first bytes
were enough for less than three of four commits lately only every
sixteenth commit is tried (a head that is not enough costs more than one
that is saves). Walks that show the whole message or a diff (`log`, `log
-p`, `log -L`) read no knob and take the same time in every profile.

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
