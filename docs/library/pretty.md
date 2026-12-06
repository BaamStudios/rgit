# Commits as text, notes, reflogs, signatures, shortlog

This page shows the parts of the `rgit-lib` facade that turn history into
text and the data that hangs off commits (ADR 0005, step 6, #728): pretty
formats, notes, reflogs, signature verification, shortlog groups and
name-rev names. The command line runs the same code (`rgit_porcelain::
{pretty, notes, reflog, signature, shortlog, name_rev}`); only printing,
paging and colour decisions are its own.

## Pretty formats

`Repository::format_commit(id, format)` returns what `git log -1
--pretty=<format> <id>` prints: the built-in formats (`oneline`, `short`,
`medium`, `full`, `fuller`, `reference`, `raw`, `email`, `mboxrd`),
`format:`/`tformat:` user formats with every placeholder of git
(`%(trailers:...)`, `%(describe)`, `%G?`, `%w()`, `%<()`, ...), and
`pretty.<name>` aliases. `Repository::commit_format` parses a format once
for many commits and takes the options of `log`:

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let format = repo
        .commit_format("%h %ad %aN%n%(trailers:key=Signed-off-by,valueonly)")?
        .date_format("short")?
        .mailmap(true);
    let mut out = Vec::new();
    for commit in repo.log(rgit::LogOptions::new().max_count(10))? {
        format.write(&commit?.id, &mut out)?;
    }
    print!("{}", String::from_utf8_lossy(&out));
    Ok(())
}
```

The mailmap (`.mailmap`, `mailmap.file`, `mailmap.blob`) applies as with
`log.mailmap` (on unless configured off). Messages are converted to the
output encoding (`i18n.logOutputEncoding`, else UTF-8; `encoding` sets
another). The author and committer filters of `LogOptions` match the
mailmapped identities, and the text filters match the converted message,
as `git log --author/--grep` do (`use_mailmap(false)` turns the mailmap
off).

A path-limited `log` reads the changed-path Bloom filters of the
commit-graph (`git commit-graph write --changed-paths`) and skips the tree
comparison for commits the filter rules out.

## Notes

`notes(None)` lists the notes of the default notes ref
(`GIT_NOTES_REF` of the open environment, `core.notesRef`, else
`refs/notes/commits`, which `notes_ref()` returns); `note(id)` and
`note_in(ref, id)` read one.
`add_note`, `copy_note` and `remove_note` write a commit on the notes ref
with git's messages and reflog entries; `NoteOptions` chooses the ref and
whether an existing note may be replaced.

## Reflogs

`reflog(name)` iterates the entries of a reflog, newest first
(`name@{0}` first), with the old and new value, the identity and time, and
the message. `expire_reflogs(&ReflogExpireOptions)` prunes like `git reflog
expire` (configured `gc.*reflogExpire*` limits, reachability, `rewrite`,
`updateref`, `stale_fix`, `dry_run`), `delete_reflog_entry(name, n, ...)`
like `git reflog delete name@{n}`.

## Signatures

`verify_commit(id)` and `verify_tag(id)` run the configured program
(`gpg.format`, `gpg.program`, `gpg.ssh.allowedSignersFile`, ...) and
return a `SignatureCheck`: the status (`%G?` letter via `letter()`), trust
level, key, signer, fingerprints and the program's output. An unsigned
object is `SignatureStatus::Unsigned`, not an error.

## Shortlog and name-rev

`shortlog(LogOptions, &ShortlogOptions)` groups the commits of a `log` by
author (default), committer, trailer or user format, with the mailmap,
sorted by name or by size (`numbered`). Each `ShortlogEntry` has the group
name and the subjects, oldest first, as `git shortlog` prints them.

`name_rev(id)` names a commit relative to the references (`main~2`,
`tags/v1^2~1`); `name_revs(ids, &NameRevOptions)` names several in one
walk, from tags only, from references matching `refs` patterns or without
those matching `exclude`. The walk always cuts off by commit date (git
uses generation numbers when a commit-graph exists; the names differ only
for commits with skewed dates).

The `--format` atoms of `for-each-ref`, `branch` and `tag` are a
language of their own: `Repository::for_each_ref` and
`Repository::format_reference`, see [ref_filter](ref_filter.md).
