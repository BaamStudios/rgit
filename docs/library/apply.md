# Applying patches

`git apply` as a library call (#731): `Repository::apply` applies a
patch (the output of `git diff`, `git format-patch` or `diff -u`; also
binary patches, renames, copies and mode changes) to the work tree, the
index, or both.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{ApplyOptions, ApplyTarget, FileResult};

let repo = rgit::Repository::open(".")?;
let patch = std::fs::read("fix.patch").unwrap();
let outcome = repo.apply(&patch, &ApplyOptions::new().target(ApplyTarget::Both))?;
for file in &outcome.files {
    if let FileResult::Rejected { hunks } = &file.result {
        println!("{:?}: {} hunks left out", file.path, hunks.len());
    }
}
# Ok(())
# }
```

As git does, every file of the patch is checked before anything is
written. When one does not apply, the call returns `Error::Conflict` with
the failing paths and git's messages (`patch failed: a.txt:3`,
`a.txt: patch does not apply`), and nothing changes.

Parsing and hunk matching are `rgit-apply`; the three-way merge, binary
results and whitespace checks are `rgit_porcelain::apply`, shared with
the `rgit apply` command.

## Options

| `ApplyOptions` | git |
|---|---|
| `target(ApplyTarget::WorkTree)` (default) | `git apply` |
| `target(ApplyTarget::Index)` | `--cached` (also in a bare repository) |
| `target(ApplyTarget::Both)` | `--index`: the work tree files must match the index |
| `three_way(true)` | `--3way` (implies `--index` unless `--cached`); conflicts in the file and in index stages 1-3 |
| `reject(true)` | `--reject`, but the hunks left out are returned instead of written to `.rej` files |
| `reverse(true)` | `-R` |
| `whitespace(WhitespaceAction::Warn / Fix / Error)` | `--whitespace=warn / fix / error-all` |
| `ignore_space_change(true)` | `--ignore-space-change` |
| `context(n)` | `-C<n>` |
| `unidiff_zero(true)` | `--unidiff-zero` |
| `recount(true)` | `--recount` |
| `strip(n)` | `-p<n>` |
| `directory(root)` | `--directory=<root>` |
| `allow_empty(true)` | `--allow-empty` |

## Outcome

`ApplyOutcome::files` lists the files in patch order with their
`FileResult`: `Applied`, `Merged` and `Conflicted` (with `three_way`),
`Rejected { hunks }` (with `reject`). `whitespace_errors` and
`whitespace_fixed` count the lines with whitespace errors. Warnings
(a file mode that differs from the patch, whitespace errors with
`WhitespaceAction::Warn`) go to `Repository::take_diagnostics`.

## Not yet

- `--stat`, `--numstat`, `--summary`, `--check` and
  `--build-fake-ancestor` (only applying); `--include`/`--exclude`,
  `--intent-to-add`, `--inaccurate-eof`, `--allow-overlap`,
  `--unsafe-paths`.
- `--ours`/`--theirs`/`--union` for the three-way merge; adding the same
  new file on both sides (`--3way` on a path already in the index) is
  refused as `already exists in index`.
- `git am` stays with the command line (mailbox splitting and parsing);
  it applies each message with the command's `apply`.
