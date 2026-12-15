# Counting commits and ahead/behind

`count_commits`, `ahead_behind` and `ahead_behind_many` answer "how many
commits" without handing out the commits (rgit-cove issue #69). They give
the numbers of `git rev-list --count` and `git rev-list --left-right
--count a...b`, start no process, read no environment and take `&self`, so
one `Repository` serves many threads (and `spawn_blocking`). The last
argument of each is an optional `Cancel` token (`Error::Cancelled`).

## Counting a range

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let no_paths: &[&str] = &[];
    // git rev-list --count v1.0..main
    let range = rgit::CommitRange::new().rev("v1.0..main");
    let since = repo.count_commits(&range, no_paths, None)?;
    // git rev-list --count main -- src docs
    let touching = repo.count_commits(&rgit::CommitRange::new().rev("main"), &["src", "docs"], None)?;
    println!("{since} since v1.0, {touching} touch src or docs");
    Ok(())
}
```

`CommitRange` takes revision arguments as `rev-list` does (`rev("a..b")`,
`rev("a...b")`, `rev("^a")`, or `include`/`exclude`); an empty range counts
`HEAD`. With paths the history is simplified like `git rev-list` does by
default; the paths are those of `LogOptions::path`.

How the count is found, cheapest first:

1. **Reachability bitmap** (no paths, the repository has a `.bitmap`, no
   grafts, not shallow): the commits of every tip are a stored bitmap or a
   short walk down to the nearest stored one; the answer is a population
   count. Commits newer than the bitmap are walked and counted separately.
2. **Generation numbers** (no paths, commit-graph): a walk newest
   generation first. Every commit carries "reachable from an included tip"
   and "reachable from an excluded tip"; a commit is visited after all of
   its children, so its flags are final, and the walk ends when everything
   left in the queue is excluded. Commits the graph does not know (newer
   than it) get a generation number computed from their parents, so the
   walk is exact for any mix of graph and no graph.
3. **The history walk of `log`**: with paths, and for `count_commits`
   without a commit-graph. This is git's own date-ordered walk.

`rgit commit-graph write` and `repack --write-bitmap-index` (or
`Repository::commit_graph_write` and `Repository::repack`) make the first
two available.

## One pair

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let d = repo.ahead_behind("feature", "origin/main", None)?;
    println!("{} ahead, {} behind", d.ahead, d.behind);
    Ok(())
}
```

`ahead_behind(a, b)` is `rev-list --left-right --count a...b`: `ahead` is
the left count (reachable from `a`, not from `b`), `behind` the right one.
Revisions are expressions as in `rev_parse`; tags are peeled to commits.

## One base against many tips

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let names = ["feature-a", "feature-b", "origin/topic"];
    let counts = repo.ahead_behind_many("origin/main", &names, None)?;
    for (name, d) in names.iter().zip(&counts) {
        println!("{name}: {} ahead, {} behind", d.ahead, d.behind);
    }
    Ok(())
}
```

Entry `i` equals `ahead_behind(tips[i], base)`: `ahead` is what the tip
has and the base lacks, `behind` what the base has and the tip lacks (the
numbers a branch list shows next to a default branch). Note the order
against `ahead_behind(base, tip)`, which counts the other way round.

All tips share one walk. Each commit carries a bit set with one bit per tip
(which tips reach it) and a flag for the base. A commit reached by the base
and by every tip ends its branch of the walk, as everything below it is
reached by all. Per tip the walk adds up the commits only that tip reaches
(`ahead`) and the base commits the tip does not reach (`behind`, counted as
the base's commits minus those the tip reaches). The cost is one walk over
the union of the histories between the tips and their merge bases with the
base, plus a bit set operation per commit and edge. Memory is one bit set
of `ceil(tips / 64)` words per visited commit.

### Measurements

Release build, one thread, warm cache, commit-graph written, 1,000
branches (`dv/N`: a branch off a commit spread evenly over the history of
the default branch, with one commit of its own, two for every fifth), scratch
copies of the reference repositories:

| Repository | Commits | `ahead_behind_many`, 1,000 tips | Loop of 1,000 `git rev-list --left-right --count` |
|---|---|---|---|
| `git.git` | 83,079 | 125 ms (109 ms with a bitmap too) | 40.6 s |
| `gitea.git` | 22,113 | 60 ms | 5.4 s |
| `gitea.git`, no commit-graph | 22,113 | 178 ms | not measured |

The sums over all 1,000 results equal those of the git loop (ahead 1,200;
behind 42,593,173 in `git.git`, 11,047,474 in `gitea.git`). One pair
(`ahead_behind`) takes about 0.1 ms with a commit-graph and about 110 ms
without, where the generation numbers of the whole history have to be
computed first (write a commit-graph for big repositories).

## What does not change the answer

The result equals git's with or without commit-graph and bitmaps (the
differential tests in `crates/rgit-lib/tests/count.rs` run generated
histories with merges, criss-cross merges and disjoint roots through six
setups: plain, graph, graph older than the history, bitmap, bitmap older
than the history, both). Grafts and shallow boundaries are honoured; with
them bitmaps are not used. Errors are typed: an unknown revision is
`RevisionNotFound`/`Revision`, a missing or damaged commit `ObjectNotFound`
or `Corrupt`, never a panic.
