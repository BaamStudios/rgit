# Remotes, fetch, push and clone

The transfer API of the `rgit` facade (ADR 0005, step 10, #732). It runs
the same code as `rgit fetch`, `rgit push`, `rgit clone` and `rgit remote`
(`rgit_fetch::fetch`, `rgit_porcelain::push`, `rgit_porcelain::remote`,
`rgit_porcelain::clone`) and returns what the command line prints as data.

Operations of this part of the API read the configuration files again on
every call, so a remote added through one handle is seen by the next
`fetch` on any handle.

## Managing remotes

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
repo.add_remote("upstream", "https://example.com/project.git")?;
for remote in repo.remotes()? {
    println!("{} {:?} {:?}", remote.name, remote.urls, remote.fetch_refspecs);
}
repo.rename_remote("upstream", "mirror")?;
repo.remove_remote("mirror")?;
# Ok(())
# }
```

`add_remote` checks the name like `git remote add` (valid, not taken, not
nested in another remote's `refs/remotes/<name>/`). `remove_remote` also
drops the upstream settings of branches tracking the remote and the
remote-tracking refs only it fetches into; `rename_remote` moves those
refs and rewrites the default fetch refspec. Legacy `remotes/` and
`branches/` files are not handled.

## Fetch

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
let outcome = repo.fetch("origin", rgit::FetchOptions::new().prune(true))?;
for u in &outcome.updates {
    if u.status.is_error() {
        eprintln!("{:?} was not updated: {:?}", u.local, u.status);
    }
}
# Ok(())
# }
```

`remote` is a configured name or a URL/path. Options: `refspec` (instead
of `remote.<name>.fetch`), `prune`, `tags` (`TagFetch::Auto | All | None`),
`depth`, `unshallow`, `force`, `dry_run`, `write_fetch_head`. Every ref
comes back as a `FetchUpdate` with old and new value and a `FetchStatus`
(`NewBranch`, `FastForward`, `Forced`, `RejectedNonFastForward`,
`Pruned`, ...). A refused ref is part of the outcome
(`FetchOutcome::has_errors`), not an `Err`.

## Push

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
let outcome = repo.push(
    "origin",
    rgit::PushOptions::new()
        .refspec("refs/heads/main")
        .force_with_lease("refs/heads/main", None),
)?;
if outcome.has_rejections() {
    for u in outcome.updates.iter().filter(|u| u.status.is_rejected()) {
        eprintln!("{}: {:?} {:?}", u.remote, u.status, u.message);
    }
}
# Ok(())
# }
```

Without refspecs `remote.<name>.push` applies, else `push.default` for the
current branch. Options: `force`, `force_with_lease(dst, expect)`,
`force_with_lease_all`, `atomic`, `dry_run`, `prune`, `push_option`.
Rejections by the client-side checks (`RejectedNonFastForward`,
`RejectedFetchFirst`, `RejectedStale`, ...) or by the server
(`RemoteRejected` with its message) are in the `PushOutcome`. The
remote-tracking refs of a configured remote follow the pushed values.

`follow_tags(true)` (default `push.followTags`) adds the annotated tags
that point into the pushed history; `run_hooks(true)` runs the
`pre-push` hook before anything is sent (a refusal is
`Error::HookFailed` with the hook's output; its output otherwise goes
to `take_diagnostics` as `Level::HookOutput`). Both use the code of
`rgit push` (`rgit_porcelain::push::follow_tags`, `pre_push_input`).

Not supported by the library (the command line does them): signed
pushes, `--recurse-submodules`, `--force-if-includes`, `push.negotiate`,
and pushing through a remote helper without `connect`
(`Error::Unsupported`).

## Listing a remote

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
let options = rgit::LsRemoteOptions::new().branches(true).pattern("main");
for r in repo.ls_remote("origin", options)? {
    println!("{} {} {:?}", r.id, r.name, r.symref_target);
}
# Ok(())
# }
```

`ls_remote` is `git ls-remote --symref`: the references in the server's
order, the peeled value of an annotated tag in `peeled` (git's
`<name>^{}` line), unborn references left out. It runs
`rgit_porcelain::ls_remote::list` like the command (bundles, remote
helpers, protocol v0/v1/v2, dumb HTTP).

## Pull

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
match repo.pull("origin", rgit::PullOptions::new())? {
    rgit::PullOutcome::Merged(outcome) => println!("merged: {outcome:?}"),
    rgit::PullOutcome::Rebased(outcome) => println!("rebased: {outcome:?}"),
    _ => {}
}
# Ok(())
# }
```

`pull` fetches (`FETCH_HEAD` marks the upstream of the current branch,
or the `refspec`s given) and then calls `Repository::merge` with git's
title ("Merge branch 'main' of <url>") or `Repository::rebase`. The mode
comes from `rebase(bool)`, else `branch.<name>.rebase` / `pull.rebase`;
`fast_forward` (else `pull.ff`) is passed to the merge, and
`FastForward::Only` wins over a configured rebase, as in git.
`pull.rebase=merges|interactive` and several heads to merge are
`Error::Unsupported`; nothing marked for merging is `Error::Refused`.

## Clone

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::clone(
    "https://example.com/project.git",
    "/tmp/project",
    rgit::CloneOptions::new().branch("main").depth(1),
)?;
println!("checked out {:?}", repo.head()?.id());
# Ok(())
# }
```

Options: `bare`, `branch`, `depth` (implies `single_branch`: the branch
given, else the one the remote's `HEAD` names, as in git),
`single_branch`, `no_checkout`, `remote_name`, `open_options`,
`reference(path)` (borrow objects, `objects/info/alternates`),
`shared` (borrow from a local source), `dissociate` (copy the borrowed
objects afterwards and drop the alternates), `filter(spec)` (a partial
clone: `blob:none`, `tree:0`, ...; the remote becomes a promisor remote).

The clone runs the steps of `rgit clone` from `rgit_porcelain::clone`:
`ref_prefixes`, `clean_advertised`, `head_target`, `choose_head`,
`map_initial_refs`, `wants`, `follow_tags`, `packed_refs`,
`write_alternates`, `dissociate`, then the initial checkout through the
unpack machinery with the attribute conversions of the cloned tree. The
refs are written as one `packed-refs` file; the remote's object format
is taken over. Not handled by the library: `--recurse-submodules` (call
`submodule_update(..init(true))` afterwards), `--mirror`, `--revision`,
`--separate-git-dir`, sparse checkouts, bundle URIs.

## Submodules

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
for s in repo.submodules()? {
    println!("{:?} {} {:?} {:?}", s.state, s.path, s.recorded, s.checked_out);
}
repo.submodule_update(rgit::SubmoduleUpdateOptions::new().init(true).depth(1))?;
# Ok(())
# }
```

`submodules()` is `git submodule status` as data: name and URL
(configuration, else `.gitmodules`), recorded and checked-out commit,
`SubmoduleState::{Unmerged, Uninitialized, Current, Modified}`.
`submodule_init(paths)` writes `submodule.<name>.active`, `.url`
(relative URLs resolved against the default remote) and `.update` like
`git submodule init`. `submodule_update` clones missing submodules (the
repository below `.git/modules/<name>`, connected with a `.git` file and
`core.worktree`), fetches a missing commit and detaches `HEAD` at the
recorded commit (checkout mode; `none` is skipped, `merge`, `rebase` and
`!command` are `Error::Unsupported`). The steps are those of
`rgit submodule` in `rgit_porcelain::submodule` (`gitlinks`,
`Gitmodules`, `state`, `init_plan`, `url_base`, `connect`,
`relocate_git_dir`). Not handled: `--recursive`, `--remote`,
`foreach`, `sync`, `deinit` and `extensions.submodulePathConfig`.

## Callbacks, credentials, cancelling

Every option type has the same transfer settings:

```rust,no_run
use std::sync::Arc;

struct Lines;
impl rgit::Messages for Lines {
    fn message(&self, _level: rgit::MessageLevel, text: &str) {
        println!("remote: {text}");
    }
}

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
let cancel = rgit::Cancel::new();
let options = rgit::FetchOptions::new()
    .credentials(rgit::shared_credentials(repo.credential_helpers()))
    .remote_messages(Arc::new(Lines))
    .cancel(cancel.clone());
repo.fetch("origin", options)?;
# Ok(())
# }
```

- `credentials(SharedCredentials)`: where HTTP asks for a login. Default:
  the configured credential helpers only; the library never prompts.
- `meters(Meters)`: local progress meters (hidden by default).
- `messages(Arc<dyn Messages>)`: local warnings and errors; default: the
  handle's `take_diagnostics`.
- `remote_messages(Arc<dyn Messages>)`: the server's `remote:` text, one
  finished line at a time; `progress(Arc<Mutex<dyn Progress>>)` gets it raw.
- `cancel(Cancel)`: stop at the next packet (`Error::Cancelled`).

`ssh`, remote helpers, credential helpers and the service programs of
local transfers start with the environment of the handle; `HOME` (for
`~/.netrc`), `GIT_SHALLOW_FILE`, `GIT_EXEC_PATH` and `GIT_SSH*` are read
from it too, never from the process unless the handle uses the process
environment (`OpenOptions::new()`).

## Errors

`Error::Authentication` (login refused), `Error::Network` (unreachable,
hung up), `Error::Transfer` (protocol, pack, missing remote ref),
`Error::InvalidArgument` (unknown remote, bad refspec), `Error::Refused`
(refspecs matching nothing, `push.default` giving nothing to push).
