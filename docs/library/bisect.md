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
| `BisectOptions::paths(["src"])` | `git bisect start ... -- src`: only commits that change the paths are offered |
| `BisectOptions::reset_when_found(ResetWhenFound::Original / Found)` | `--reset-when-found[=found]` (with `checkout(true)`) |
| `bisect_run(test)` | `git bisect run <cmd>`, with a callback instead of a program |
| `bisect_replay(log)` | `git bisect replay <file>` |
| `bisect_mark(BisectMark::New / Old / Skip, revs)` | `git bisect bad / good / skip <rev>...` (skip takes ranges) |
| `bisect_next()` | `git bisect next` |
| `bisect_reset()` | `git bisect reset` (back to the start when checking out) |
| `bisect_terms()` | `git bisect terms` |

## Only some paths

`paths` limits the bisection to commits that change the given paths, as
`git bisect start -- <paths>` does (`BISECT_NAMES`); a bisection git
started with paths goes on the same way.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::BisectOptions;
let repo = rgit::Repository::open(".")?;
let step = repo.bisect_start(
    &BisectOptions::new().bad("HEAD").good("v1.0").paths(["src/parser"]),
)?;
println!("{step:?}");
# Ok(())
# }
```

## Running a test: `bisect_run`

`bisect_run` is `git bisect run`: it calls the callback for each commit
to test (with the commit and the top of the work tree, where the commit
is checked out with `checkout(true)`), marks the commit by the
`BisectVerdict` and goes on until the first bad commit is found.
`BisectVerdict::from_exit_code` reads an exit code as git does (0 old,
125 skip, 1 to 127 new, anything else stops). Both kinds of marks must be
given first.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{BisectOptions, BisectStep, BisectVerdict, ResetWhenFound};
let repo = rgit::Repository::open(".")?;
repo.bisect_start(
    &BisectOptions::new()
        .bad("HEAD")
        .good("v1.0")
        .checkout(true)
        .reset_when_found(ResetWhenFound::Original),
)?;
let step = repo.bisect_run(|_commit, work_dir| {
    let status = std::process::Command::new("make")
        .arg("test")
        .current_dir(work_dir)
        .status();
    BisectVerdict::from_exit_code(status.ok().and_then(|s| s.code()))
})?;
if let BisectStep::Found { commit } = step {
    println!("{commit} is the first bad commit");
}
# Ok(())
# }
```

`reset_when_found` ends the bisection when the first bad commit is found
(`--reset-when-found`): `Original` goes back to where it started (as
`bisect_reset`), `Found` checks out the bad commit, detached.

## Replaying a log

`bisect_replay` takes the text of `git bisect log` (or `.git/BISECT_LOG`),
resets the bisection in progress and carries out the `start` line and the
marks of the log, as `git bisect replay` does:

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let log = std::fs::read("bisect.log").unwrap();
let step = repo.bisect_replay(&log)?;
println!("{step:?}");
# Ok(())
# }
```

## The commits still in question

`bisect_visualize` is `git bisect visualize` (`view`) without a graphical
viewer: a `Log` of the new commit's history without the old commits and
their ancestors (`git log --bisect`). The `LogOptions` give the order,
`max_count`, path and text filters; their revisions are replaced by the
bisection's. As in git, the paths the bisection was started with do not
limit it. Before both a new and an old commit are marked there is nothing
to show (git exits with 1): `Error::Refused` with git's status line.

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let left = repo.bisect_visualize(&rgit::LogOptions::new().max_count(20))?;
for commit in left {
    let commit = commit?;
    println!("{:.7} {}", commit.id, commit.summary());
}
# Ok(())
# }
```

Starting `gitk` stays with the command line.
