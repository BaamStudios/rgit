# rgit-only modes

rgit behaves exactly like git by default: same output, same exit codes, same
files on disk. Two settings that git does not have switch rgit into modes of
its own. Both are off by default and only change what their documentation
says.

| Setting | Values | Environment | Documentation |
|---|---|---|---|
| `rgit.correctness` | `git` (default), `strict` | `RGIT_CORRECTNESS` | [correctness.md](correctness.md) |
| `rgit.performance` | `default` (default), `fast`, `max` | `RGIT_PERFORMANCE` | [performance.md](performance.md) |
| `rgit.performance.<knob>` | per knob | none | [performance.md](performance.md) |

Issues: [#704](https://github.com/BaamStudios/rgit/issues/704) (correctness),
[#590](https://github.com/BaamStudios/rgit/issues/590) (performance).

## Configuration

```
rgit.correctness::
	`git` (the default) reproduces git, including the behaviour git's own
	test suite marks as a known breakage (`test_expect_failure`). `strict`
	behaves as those tests say git should, for the cases listed in
	docs/modes/correctness.md. The value is not case sensitive.

rgit.performance::
	The performance profile: `default` (git's limits and checks), `fast`
	(more threads and memory, commits read only as far as a command
	needs them; same result for an intact repository, same durability)
	or `max` (`fast` plus no flushes to disk: unsafe). It sets the
	defaults of the `rgit.performance.<knob>` settings. Not case
	sensitive.

rgit.performance.<knob>::
	One knob of the profile, overriding the profile's value; see
	docs/modes/performance.md for the list.
```

Precedence, highest first:

1. a library caller's choice (`rgit::OpenOptions::correctness`,
   `rgit::OpenOptions::performance`);
2. the environment variables `RGIT_CORRECTNESS` and `RGIT_PERFORMANCE`
   (meant for benchmarks and test runs; an empty value counts as unset);
3. the configuration (`-c`, worktree, local, global, system, as for every
   git setting);
4. the defaults `git` and `default`.

The knobs `rgit.performance.<knob>` are read from the configuration only and
apply on top of whichever profile was chosen. A git setting that controls the
same thing (`core.deltaBaseCacheLimit`, `grep.threads`, `pack.threads`,
`index-pack --threads`, `checkout.workers`) always wins over the knob.

An invalid value is not fatal, unlike git's own settings: rgit prints
`warning: ignoring invalid value '<v>' of <name> (expected one of: ...)`
(for knobs git's text for a bad boolean or number) and uses the default, so
a repository with a typo can still be repaired with `rgit config`.

The modes are resolved once: by the command line once per process (from the
first configuration a command reads), by the library once per opened
repository (`rgit::Repository::modes`). Commands that answer before they look
for a repository (`-h`, `--help-all`) see the configuration outside a
repository (system, global, `-c`) and the environment.

`git` itself ignores all `rgit.*` settings, so a repository configured for
rgit stays usable with git.
