# Bisecting

`git bisect` as a library call (step 9 of ADR 0005, #731): mark a commit
that has a property ("bad", "new") and one that does not ("good", "old"),
and the library offers commits to test until it finds the first one with
the property.

The state is git's own: `BISECT_START`, `BISECT_LOG`, `BISECT_TERMS`,
`BISECT_HEAD` and the refs below `refs/bisect/`. A bisection started by
the library can be continued, logged and reset with `git bisect`, and the
other way round. The state machine is shared with the `rgit bisect`
command (`rgit_porcelain::bisect`).

## Without a checkout (default)

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{BisectMark, BisectOptions, BisectStep};

let repo = rgit::Repository::open(".")?;
let mut step = repo.bisect_start(&BisectOptions::new().bad("HEAD").good("v1.0"))?;
loop {
    match step {
        BisectStep::Test { commit, .. } | BisectStep::MergeBase { commit } => {
            // Test `commit` however you like: build it in another work
            // tree, read a file of it with `repo.read_blob`, ...
            let broken = false;
            let mark = if broken { BisectMark::New } else { BisectMark::Old };
            step = repo.bisect_mark(mark, &[commit.to_hex()])?;
        }
        BisectStep::Found { commit } => {
            println!("first bad commit: {commit}");
            break;
        }
        other => {
            println!("{other:?}");
            break;
        }
    }
}
repo.bisect_reset()?;
# Ok(())
# }
```

Like `git bisect start --no-checkout`, the work tree and `HEAD` stay as
they are; `BISECT_HEAD` names the commit to test, and
`bisect_mark(mark, &[] as &[&str])` marks it.

## Steps

| `BisectStep` | git |
|---|---|
| `Waiting { status }` | "status: waiting for both 'good' and 'bad' commits" and friends |
| `Test { commit, remaining, steps }` | "Bisecting: N revisions left to test after this (roughly S steps)" |
| `MergeBase { commit }` | "Bisecting: a merge base must be tested" |
| `Found { commit }` | "<id> is the first 'bad' commit" |
| `OnlySkipped { candidates }` | "There are only 'skip'ped commits left to test." |

Marks that contradict each other (a commit both old and new, old commits
that are not ancestors of the new one, a new merge base) are
`Error::Refused` with git's message.

## Options and calls

| Call | git |
|---|---|
| `BisectOptions::bad(rev)`, `good(rev)` | `git bisect start <bad> <good>...` |
| `BisectOptions::terms("broken", "fine")` | `--term-new=broken --term-old=fine` |
| `BisectOptions::checkout(true)` | without `--no-checkout`: each commit to test is checked out (detached `HEAD`) |
| `BisectOptions::first_parent(true)` | `--first-parent` |
| `bisect_mark(BisectMark::New / Old / Skip, revs)` | `git bisect bad / good / skip <rev>...` (skip takes ranges) |
| `bisect_next()` | `git bisect next` |
| `bisect_reset()` | `git bisect reset` (back to the start when checking out) |
| `bisect_terms()` | `git bisect terms` |

## Not yet

- Pathspecs (`git bisect start -- <paths>`): `Error::Unsupported`, also for
  a bisection started with paths by `git`.
- `run`, `replay`, `visualize` and `--reset-when-found` stay with the
  command line; the library does not run programs to test commits.
