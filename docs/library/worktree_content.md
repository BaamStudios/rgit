# Work tree content: attributes and conversion

What a file looks like in the work tree and what git stores for it are not
always the same bytes. gitattributes(5) decides, path by path, whether line
endings are converted (`text`, `eol`, `core.autocrlf`), whether `$Id$` is
expanded (`ident`), which encoding the file has in the work tree
(`working-tree-encoding`) and which filter driver it goes through
(`filter=<name>` with `filter.<name>.clean`, `.smudge` or `.process`).
This page shows how a program asks the same questions through the
library. Issue #725 (ADR 0005, step 3).

| Task | API |
|---|---|
| Attributes of one path | `Repository::attributes(path, names)` |
| Attributes of many paths | `Repository::attribute_checker(names, AttributeSource)` → `AttributeChecker::check`, `check_all` |
| Blob form of a work tree file (`git add`) | `Repository::convert_to_git(path, data)`, `ContentConverter::to_git` |
| Work tree form of a blob (`git checkout`) | `Repository::convert_to_worktree(path, data)`, `ContentConverter::to_worktree` |
| Many files, one set of filter processes | `Repository::content_converter()` → `ContentConverter` |

Paths are relative to the top of the work tree and `/`-separated, as in
the index. They are byte strings: `&str`, `&[u8]` and `BString` all work.

## Asking for attributes

```rust,no_run
use rgit::{AttrState, Repository};

fn main() -> rgit::Result<()> {
    let repo = Repository::open("/path/to/checkout")?;
    // `git check-attr diff text -- src/main.c`
    for (name, state) in repo.attributes("src/main.c", ["diff", "text"])? {
        match state {
            AttrState::Set => println!("{name} is set"),
            AttrState::Unset => println!("{name} is unset"),
            AttrState::Value(v) => println!("{name} is {v}"),
            AttrState::Unspecified => println!("{name} is not specified"),
        }
    }
    Ok(())
}
```

`attributes` builds a checker for one path. For a list of paths, make the
checker once: it reads every `.gitattributes` once, keeps the stack of
directories of the last path (sorted paths share most of it) and reuses its
buffers, so a check allocates nothing per path except the values of valued
attributes. Values are borrowed from the checker (`AttrValue`); call
`to_state()` for an owned copy.

```rust,no_run
use rgit::{AttributeSource, BStr, Repository};

fn main() -> rgit::Result<()> {
    let repo = Repository::open("/path/to/checkout")?;
    let mut checker = repo.attribute_checker(["export-ignore"], AttributeSource::WorkTree)?;
    for path in ["docs/", "src/lib.rs", "tests/data.bin"] {
        let (_, value) = checker.check(path).next().unwrap();
        if value.is_set() {
            println!("{path} is left out of archives");
        }
    }
    // `git check-attr --all -- README.md`
    for (name, value) in checker.check_all("README.md") {
        println!("README.md: {name}: {}", BStr::new(value.as_bytes()));
    }
    Ok(())
}
```

A trailing `/` makes the path a directory (patterns ending in `/` match
only directories), as with `git check-attr`.

Where the `.gitattributes` files inside the repository come from:

| `AttributeSource` | Like | Files |
|---|---|---|
| `WorkTree` (default) | `git check-attr` | the tree named by `attr.tree` if set, else the work tree with the index as the fall-back; a bare repository only has the files below |
| `Index` | `git check-attr --cached` | the index |
| `Tree(id)` | `git check-attr --source=<id>` | the tree of a commit or tree |

The files outside the repository always apply: the system file
`/etc/gitattributes` (unless `GIT_ATTR_NOSYSTEM` is true in the
environment of the handle), `core.attributesFile` (default
`$XDG_CONFIG_HOME/git/attributes` or `$HOME/.config/git/attributes`) and
`$GIT_DIR/info/attributes`. With `OpenOptions::isolated` the environment
is empty, so only `core.attributesFile` names a global file.

The computed attribute `builtin_objectmode` is the mode of the path, as
`git check-attr builtin_objectmode` gives it: that of the file in the work
tree (`100644`, `100755`, `120000`, `040000` for a directory, `160000` for
a checked-out submodule), else that of its index entry; with
`AttributeSource::Index` (and in a bare repository) the index entry only.
A path that exists in neither is unspecified (git stops with `unable to
stat`):

```rust,no_run
fn main() -> rgit::Result<()> {
    let repo = rgit::Repository::open(".")?;
    let mut checker =
        repo.attribute_checker(["builtin_objectmode", "diff"], rgit::AttributeSource::WorkTree)?;
    for (name, value) in checker.check("run.sh") {
        println!("{name}: {}", rgit::BStr::new(value.as_bytes())); // builtin_objectmode: 100755
    }
    Ok(())
}
```

Errors: `Error::InvalidAttribute` for a name that is not valid (letters,
digits, `-`, `_`, `.`, not starting with `-`). Warnings about the files
(an overlong line, a negative pattern) go to
`Repository::take_diagnostics`.

## Converting content

```rust,no_run
use rgit::Repository;

fn main() -> rgit::Result<()> {
    let repo = Repository::open("/path/to/checkout")?;
    // What `git add` would store for this content of `notes.txt`.
    let blob = repo.convert_to_git("notes.txt", std::fs::read("/path/to/checkout/notes.txt").unwrap())?;
    // What `git checkout` would write for this blob.
    let file = repo.convert_to_worktree("notes.txt", blob)?;
    let _ = file;
    Ok(())
}
```

`convert_to_git` runs the filter driver first, then
`working-tree-encoding`, line endings and `ident`; `convert_to_worktree`
goes the other way round (gitattributes(5), "Interaction between
checkin/checkout attributes"). `core.safecrlf` applies to `to_git` as it
does for `git add`: `true` makes an irreversible line ending conversion an
error, `warn` a warning.

Each of the two methods reads the attributes and starts filters afresh.
For many files make one `ContentConverter`: it keeps the attributes, and a
long-running `process` filter (Git LFS, for example) is started for the
first file that needs it and kept until the converter is dropped.

```rust,no_run
use rgit::Repository;

fn main() -> rgit::Result<()> {
    let repo = Repository::open("/path/to/checkout")?;
    let top = repo.work_dir().unwrap().to_path_buf();
    let converter = repo.content_converter()?;
    for path in ["a.txt", "b.psd", "c.bat"] {
        if !converter.converts(path) {
            continue; // the content is the same in both places
        }
        let data = std::fs::read(top.join(path)).unwrap();
        let blob = converter.to_git(path, data)?;
        println!("{path}: {} bytes as a blob", blob.len());
    }
    drop(converter); // ends the process filters
    for d in repo.take_diagnostics() {
        eprintln!("{d}");
    }
    Ok(())
}
```

Conversions take and return whole buffers (`Vec<u8>`), because the
conversion code below works on whole buffers; content that does not change
is handed back without a copy.

Filters run in the top of the work tree with `GIT_DIR` and
`GIT_WORK_TREE` set to the repository (so a filter that calls `git` finds
it whatever the environment of the host process is) and `GIT_PREFIX`
empty; otherwise they get the environment of the handle (the process
environment for `OpenOptions::new()`, exactly the variables of a `MapEnv`,
see [getting started](getting-started.md#programs-the-library-starts)).

Errors: `Error::Conversion` (with the path, git's message and the
messages before it, such as `error: external filter 'false' failed 1`)
when a `required` filter driver fails, when content is not in its
`working-tree-encoding`, or when `core.safecrlf=true` refuses a
conversion. A driver that is not `required` and fails leaves the content
as it is; its messages go to `Repository::take_diagnostics`, as git
prints them and goes on. `Error::Config` for an invalid `core.autocrlf` or
`core.safecrlf`.

## Status and filters

`Repository::status` reads the files whose cached file times do not prove
them unchanged and compares them after the same conversions, including
`clean` and `process` filter drivers, as `git status` does. A `required`
driver that fails ends the status with `Error::Conversion`.

## Where the code lives

`rgit_porcelain::worktree_content` holds the work: the attribute files
outside the work tree (`attribute_options`), the conversion configuration
(`conversion_config`), the filter drivers (`filter_driver`) and the
`Converter` that runs them for one operation. The `process` filters it
starts, the files a filter driver just wrote (they are not cleaned again
when they are compared) and what filters are told about a checkout live
in a `Filters` value; converters of the same operation share one
(`Converter::share_filters`), so a checkout and the comparison after it
talk to the same filter process. Delayed checkout (`delay` capability of
`process` filters: `Converter::to_worktree_delayable`,
`Converter::finish_delayed`) works the same way.

The command line uses this converter as well: its own `convert` module
only makes it the command's way (filter environment from the global
options, messages printed the moment they happen with
`Converter::report_to`, a failing `required` filter fatal at once) and
keeps one `Filters` for the whole command, which it ends when the
command exits.

Example program: `cargo run -p rgit-lib --example worktree_content -- <dir> <path>...`.
