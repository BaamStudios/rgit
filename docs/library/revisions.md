# Revisions and history sources: replace refs, grafts, shallow, commit-graph

`Repository::rev_parse` and `Repository::log` answer like `git rev-parse`
and `git rev-list`/`git log`, also in repositories whose history is
changed behind the objects' back or described a second time:

| What | Effect | Turned off by |
|---|---|---|
| Replace references (`refs/replace/<id>`, `git replace`) | an object is read as its replacement: `HEAD~1` of a replaced commit follows the parents of the replacement | `core.useReplaceRefs=false`, `GIT_NO_REPLACE_OBJECTS` in the environment of the options |
| The graft file (`info/grafts`, deprecated by git) | a commit gets the parents its line names | removing the file (`git replace --convert-graft-file`) |
| Shallow clones (`shallow`) | the commits at the boundary have no parents | `git fetch --unshallow` |
| The commit-graph (`objects/info/commit-graph`, chains, alternates) | parents and dates of the commits it has come from it without reading the commit objects; merge bases use its generation numbers | `core.commitGraph=false`; not used while one of the three above is in effect, as in git |

The repository handle reads these once, on first use, and keeps them for
its life: the same handle the command line uses (`rgit_porcelain::Repo`).
References are read in the files and in the reftable format alike.

## Reading the history

```rust,no_run
use rgit::{LogOptions, OpenOptions};

fn main() -> rgit::Result<()> {
    let repo = OpenOptions::isolated().open("/srv/git/project.git")?;

    // `Commit::parents` are the parents the walk used: grafted ones, none
    // at a shallow boundary, those of a replacement. `git log --format=%P`
    // prints the same.
    for commit in repo.log(LogOptions::new().max_count(5))? {
        let commit = commit?;
        let parents: Vec<String> = commit.parents.iter().map(|p| p.to_string()).collect();
        println!("{} {}", commit.id, parents.join(" "));
    }

    // Problems git reports and goes on with (a damaged commit-graph, a
    // malformed line of the graft file) are diagnostics, not errors.
    for d in repo.take_diagnostics() {
        eprintln!("{d}");
    }
    Ok(())
}
```

## Reading the stored objects

For tools that must see what is stored (a backup, a mirror, a checker),
switch replacement off when opening:

```rust,no_run
use rgit::{LogOptions, OpenOptions};

fn main() -> rgit::Result<()> {
    let repo = OpenOptions::isolated()
        .config_override("core.useReplaceRefs", Some("false"))
        .open("/srv/git/project.git")?;
    let stored = repo.rev_parse("HEAD~1")?;
    println!("{stored}");
    let _ = repo.log(LogOptions::new())?.count();
    Ok(())
}
```

## Which variables are read

The library opens the repository the caller names. It does not read the
variables that point the `git` command at other files of a repository:
`GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`,
`GIT_INDEX_FILE`, `GIT_GRAFT_FILE`. Variables that change behaviour
(`GIT_NO_REPLACE_OBJECTS`, `GIT_REPLACE_REF_BASE`,
`GIT_COMMIT_GRAPH_PARANOIA`) are read through the `Environment` of the
`OpenOptions`, so `OpenOptions::isolated()` sees none of them.

## Speed

`log` reads and parses every commit it hands out once. Where the
commit-graph has a commit, the walk takes its parents and date from the
memory-mapped graph and reads the object only when the commit is handed
out. Commits the walk reads before it hands them out (the topological
orders read the whole range first) are kept parsed in a bounded cache; what
falls out of it is read again.
