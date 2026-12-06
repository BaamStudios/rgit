# References as text (`for-each-ref`)

`git for-each-ref`, `git branch --format` and `git tag --format` share one
format language (git-for-each-ref(1), "FIELD NAMES"). The `rgit-lib` facade
offers it as `Repository::for_each_ref` and `Repository::format_reference`
(#728); the command line runs the same engine (`rgit_porcelain::ref_filter`)
and prints the same bytes.

## Listing references

`RefFilterOptions` holds what `for-each-ref` takes on its command line:
the format, name patterns, `--exclude`, `--sort` keys, `--count`, the
reachability filters and quoting. `for_each_ref` returns an iterator of
`FormattedRef` (name, object id, symbolic target, text):

```rust,no_run
use rgit::{RefFilterOptions, Repository};

fn main() -> rgit::Result<()> {
    let repo = Repository::open(".")?;
    let options = RefFilterOptions::new()
        .pattern("refs/heads")
        .format("%(HEAD) %(refname:short) %(upstream:short) %(upstream:track)");
    for branch in repo.for_each_ref(&options)? {
        println!("{}", branch?.text);
    }
    Ok(())
}
```

The format supports every atom of git: `%(refname:short|lstrip=<n>|rstrip=<n>)`,
`%(objectname:short=<n>)`, `%(objecttype)`, `%(objectsize[:disk])`,
`%(upstream...)`, `%(push...)`, `%(HEAD)`, `%(contents:subject|body|signature|lines=<n>)`,
`%(trailers:...)`, the person atoms (`%(authorname:mailmap)`,
`%(taggerdate:iso)`, ...), `%(describe[:...])`, `%(signature[:...])`,
`%(ahead-behind:<rev>)`, `%(is-base:<rev>)`, `%(worktreepath)`,
`%(color:...)` and the control atoms `%(if)`, `%(then)`, `%(else)`,
`%(end)`, `%(align:...)`. `%(*atom)` shows the value for the object an
annotated tag points to.

## Sorting and filtering

Sort keys are given as on the command line; the last one is the primary
key, ties go by name. `version:refname` orders `v1.10` after `v1.9` and
honours `versionsort.suffix`:

```rust,no_run
use rgit::{RefFilterOptions, Repository};

fn main() -> rgit::Result<()> {
    let repo = Repository::open(".")?;
    // Release tags reachable from main, newest version first, at most 5.
    let options = RefFilterOptions::new()
        .pattern("refs/tags/v*")
        .merged("main")
        .sort("-version:refname")
        .count(5)
        .format("%(refname:short) %(*objectname:short) %(contents:subject)");
    for tag in repo.for_each_ref(&options)? {
        println!("{}", tag?.text);
    }
    Ok(())
}
```

`points_at`, `merged`, `no_merged`, `contains` and `no_contains` take
revisions; a revision that does not resolve gives the error of
`Repository::rev_parse`, one that is not a commit (for the reachability
filters) `Error::InvalidArgument`.

## One reference

`format_reference` formats a single reference by its full name:

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let text = repo.format_reference("refs/heads/main", "%(objectname:short) %(upstream:trackshort)")?;
    println!("{text}");
    Ok(())
}
```

## Performance

References are read from the store in name order as the iterator goes.
When that is the requested order (no sort key, or only `refname`, case
sensitive, and no `%(is-base)`), each reference is filtered and
formatted as it is reached, so `count(n)` or stopping early reads only
what is shown. Other sort keys read and sort all matching references on
the first call to `next`. Objects are read through the repository's
object database without trait objects; what one reference's atoms read
(its object, the peeled tag target, signature checks) is read once.

## Errors and messages

A format or sort key that does not parse is an `Error::InvalidArgument`
with git's message (`unknown field name: ...`). A missing object a
format needs ends the iteration with `Error::Corrupt`. What git prints as
`warning:`/`error:` while it goes on (broken references, a tag pointing
to an object of another type) is collected in
`Repository::take_diagnostics`.

`%(describe)` is computed in-process with `Repository::describe`;
`%(signature)` runs the configured signing program like
`Repository::verify_commit`.
