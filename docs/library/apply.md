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

Parsing and hunk matching are `rgit-apply`; the loop over the input
(filtering, whitespace checks, checking every file before writing, the
writing itself, `.rej` files and the descriptions) is
`rgit_porcelain::apply::session`, which the `rgit apply` command runs
too: the command prints what the session reports, the library turns it
into diagnostics.

## Options

| `ApplyOptions` | git |
|---|---|
| `target(ApplyTarget::WorkTree)` (default) | `git apply` |
| `target(ApplyTarget::Index)` | `--cached` (also in a bare repository) |
| `target(ApplyTarget::Both)` | `--index`: the work tree files must match the index |
| `three_way(true)` | `--3way` (implies `--index` unless `--cached`); conflicts in the file and in index stages 1-3 |
| `reject(true)` | `--reject`: the hunks left out are returned in the outcome |
| `reject_files(true)` | with `reject`: also write them to `<path>.rej`, as git does |
| `check(true)` | `--check`: nothing is written |
| `stat(true)`, `numstat(true)`, `summary(true)` | `--stat`, `--numstat`, `--summary`: the text git prints is `ApplyOutcome::report`; nothing is applied |
| `include(pattern)`, `exclude(pattern)` | `--include=<pattern>`, `--exclude=<pattern>` (in the order given) |
| `intent_to_add(true)` | `--intent-to-add` (with `ApplyTarget::WorkTree`) |
| `reverse(true)` | `-R` |
| `whitespace(WhitespaceAction::Warn / Fix / Error)` | `--whitespace=warn / fix / error-all` |
| `ignore_space_change(true)` | `--ignore-space-change` |
| `context(n)` | `-C<n>` |
| `unidiff_zero(true)` | `--unidiff-zero` |
| `recount(true)` | `--recount` |
| `strip(n)` | `-p<n>` |
| `directory(root)` | `--directory=<root>` |
| `allow_empty(true)` | `--allow-empty` |
| `favor(ApplyFavor::Ours / Theirs / Union)` | `--ours` / `--theirs` / `--union` (with `three_way`) |
| `build_fake_ancestor(file)` | `--build-fake-ancestor=<file>`: writes the index of the preimages; nothing is applied |
| `inaccurate_eof(true)` | `--inaccurate-eof` |
| `allow_overlap(true)` | `--allow-overlap` |
| `unsafe_paths(true)` | `--unsafe-paths` (only with `ApplyTarget::WorkTree`, as git) |
| `no_add(true)` | `--no-add`: the added lines of the hunks are left out |
| `nul_terminated(true)` | `-z` for `numstat` |
| `verbose(true)` | `--verbose`: git's `Checking patch ...` lines go to `take_diagnostics` |

### Three-way with a side preferred

`--3way` leaves conflict markers where both sides changed the same lines.
`favor` resolves them the way the `merge` attribute drivers do: our side,
their side (the patch), or both one after the other.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{ApplyFavor, ApplyOptions};
let repo = rgit::Repository::open(".")?;
let patch = std::fs::read("fix.patch").unwrap();
let options = ApplyOptions::new().three_way(true).favor(ApplyFavor::Theirs);
let outcome = repo.apply(&patch, &options)?;
println!("{} files", outcome.files.len());
# Ok(())
# }
```

### A fake ancestor for a three-way merge

`git am -3` builds a temporary index from the blob ids of a patch's
`index` lines before it merges. `build_fake_ancestor` writes that index
(a relative path is taken from the top of the work tree); the patch is
not applied, and every blob it names must be in the object database.

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open(".")?;
let patch = std::fs::read("fix.patch").unwrap();
let tmp = std::env::temp_dir().join("fake-ancestor.index");
repo.apply(&patch, &rgit::ApplyOptions::new().build_fake_ancestor(&tmp))?;
# Ok(())
# }
```

### Patches with odd endings and checks

`inaccurate_eof(true)` takes a patch whose last hunk lost the final line
feed of the file (`diff` output that was copied by hand) as git does;
`allow_overlap(true)` lets hunks overlap; `no_add(true)` applies only the
removed lines (`git apply --no-add`); `verbose(true)` reports each file
in `take_diagnostics`; `numstat(true).nul_terminated(true)` gives the
`-z` form of `--numstat` in `ApplyOutcome::report`.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::ApplyOptions;
let repo = rgit::Repository::open(".")?;
let patch = std::fs::read("fix.patch").unwrap();
let numstat = repo.apply(&patch, &ApplyOptions::new().numstat(true).nul_terminated(true))?;
for record in numstat.report.split(|&b| b == 0) {
    println!("{}", String::from_utf8_lossy(record));
}
repo.apply(&patch, &ApplyOptions::new().verbose(true).allow_overlap(true))?;
for d in repo.take_diagnostics() {
    println!("{}", d.text);
}
# Ok(())
# }
```

## Outcome

`ApplyOutcome::files` lists the files in patch order with their
`FileResult`: `Applied`, `Merged` and `Conflicted` (with `three_way`),
`Rejected { hunks }` (with `reject`). `whitespace_errors` and
`whitespace_fixed` count the lines with whitespace errors. Warnings
(a file mode that differs from the patch, whitespace errors with
`WhitespaceAction::Warn`, the messages of `--3way` and `--reject`) go to
`Repository::take_diagnostics`. `report` holds the output of `stat`,
`numstat` and `summary`.

## Mailboxes: `am`

`Repository::am` is `git am`: it splits a mailbox (an mbox as `git
format-patch` writes it, an mboxrd, a StGit patch or an `hg export`) into
mails and makes one commit of each, with the author, date and message of
the mail and its patch applied to the index and the work tree.

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{AmOptions, AmOutcome};

let repo = rgit::Repository::open(".")?;
let mbox = std::fs::read("series.mbox").unwrap();
let options = AmOptions::new().three_way(true).signoff(true);
match repo.am(&mbox, &options)? {
    AmOutcome::Applied { head } => println!("all applied, now at {head:?}"),
    AmOutcome::Conflicts { patch, subject, conflicts } => {
        println!("patch {patch} ({subject}): {} conflicts", conflicts.len());
    }
    AmOutcome::Failed { patch, .. } => println!("patch {patch} does not apply"),
    AmOutcome::Empty { patch, .. } => println!("patch {patch} is empty"),
    _ => {}
}
# Ok(())
# }
```

The session lives in `.git/rebase-apply` in git's layout, so `git am
--continue` can pick up a session the library started and the other way
round. A stop leaves it in progress (`Repository::operation` says
`Operation::Am`); then:

```rust,no_run
# fn main() -> rgit::Result<()> {
use rgit::{AmOptions, AmOutcome};

let repo = rgit::Repository::open(".")?;
// After the conflicts are resolved and the files added to the index:
match repo.am_continue(&AmOptions::new())? {
    AmOutcome::Applied { .. } => {}
    // A later patch stopped; or give up on this one ...
    _ => {
        repo.am_skip(&AmOptions::new())?;
    }
}
// ... or go back to where the session started:
if repo.operation() == Some(rgit::Operation::Am) {
    repo.am_abort()?;
}
# Ok(())
# }
```

The options are those of `git am`: `three_way` (`-3`, falling back to a
three-way merge from the blobs the patch names), `signoff`,
`keep_subject` and `keep_non_patch` (`-k`, `--keep-non-patch`),
`message_id`, `scissors`, `utf8`, `empty` (`--empty=stop|drop|keep`),
`ignore_date`, `committer_date_is_author_date`, the `apply` options
`whitespace`, `strip`, `context`, `ignore_space_change`, `directory`,
`include` and `exclude`, `format` and `keep_cr` for the mailbox, and
`run_hooks` for `applypatch-msg`, `pre-applypatch` and
`post-applypatch`. `am.threeWay`, `am.messageId` and `am.keepCR` give the
defaults. Options given to `am_continue` or `am_skip` hold for the
current mail only, as with `git am --continue -3`. The interactive mode
(`-i`) and `--show-current-patch` stay with the command line: the
current patch is `.git/rebase-apply/patch`. With rerere on
(`rerere.enabled`) a conflicted three-way merge records its conflicts and
replays earlier resolutions (`rerere.autoupdate` stages them),
`am_continue` records the resolutions and `am_skip`/`am_abort` forget
them, as with git. `Repository::continue_operation` and `skip_operation`
go on with a session too ([merge](merge.md#going-on)). The library prints nothing;
what `git am` reports goes to `Repository::take_diagnostics`.

The session itself is `rgit_porcelain::am`, shared with the `rgit am`
command and with the `apply` back end of rebase
([merge](merge.md#the-apply-back-end)): the mailbox formats, the state
files, the loop over the mails, the three-way fallback and `--continue`,
`--skip` and `--abort` run the same code, with a `Host` for applying,
merging, committing, hooks and output.
