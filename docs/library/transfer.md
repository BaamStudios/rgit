# Remotes, fetch, push and clone

The transfer API of the `rgit-lib` facade (ADR 0005, step 10, #732). It runs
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
refs and rewrites the default fetch refspec.

### Legacy `remotes/` and `branches/` files

A remote can still come from a file `.git/remotes/<name>` (`URL:`,
`Pull:`, `Push:` lines) or `.git/branches/<name>` (`<url>#<branch>`).
`remote(name)` resolves it like git and names the file in
`Remote::legacy_file`; `fetch` and `push` use it. `remotes()` lists only
configured remotes, as `git remote` does. Renaming such a remote to its
own name moves it into the configuration and removes the file (git's way
to migrate); another name is `Error::Refused`, and `remove_remote` refuses
it too, like git.

```rust,no_run
# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
if repo.remote("old")?.legacy_file.is_some() {
    repo.rename_remote("old", "old")?;
}
assert_eq!(repo.remote("old")?.legacy_file, None);
# Ok(())
# }
```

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
`depth`, `unshallow`, `force`, `dry_run`, `write_fetch_head`, `prefetch`
(store below `refs/prefetch/`, as the maintenance task does). Every ref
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

### Signed pushes, submodules, negotiation

```rust,no_run
use std::sync::Arc;

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
// The signer gets the push certificate and returns the signature; the
// library runs no `gpg` itself.
let signer: rgit::PushSigner = Arc::new(|certificate: &[u8]| {
    Ok(format!("-----BEGIN PGP SIGNATURE-----\n{} bytes\n", certificate.len()).into_bytes())
});
let outcome = repo.push(
    "origin",
    rgit::PushOptions::new()
        .refspec("refs/heads/main")
        .force_with_lease("refs/heads/main", None)
        .force_if_includes(true)
        .sign_if_asked(signer)
        .negotiate(true)
        .recurse_submodules(rgit::SubmodulePush::Check),
)?;
println!("{} refs", outcome.updates.len());
# Ok(())
# }
```

- `sign(signer)` (`--signed`) builds the push certificate (pusher from
  the committer identity, the server's nonce) and has `signer` sign it; a
  server without `push-cert` is `Error::Refused`. `sign_if_asked`
  (`--signed=if-asked`) signs only when the server offers it and warns
  otherwise.
- `force_if_includes(true)` (`--force-if-includes`, default
  `push.useForceIfIncludes`): a forced lease without an expected value
  also needs the remote-tracking value in the local branch's reflog,
  else `PushStatus::RejectedRemoteUpdated`.
- `negotiate(true)` (default `push.negotiate`) asks the server which
  commits it has before packing (a failed negotiation is a warning).
- `recurse_submodules(SubmodulePush::Check | OnDemand | Only | No)`
  (default `push.recurseSubmodules`): `Check` refuses the push when a
  pushed commit records a submodule commit that no remote of the
  submodule has; `OnDemand` pushes those submodules first (with the
  submodule's default remote); `Only` pushes the submodules alone.

A remote helper without `connect` (`git-remote-<transport>` speaking
`push` or `export`) is used like git does it (`rgit_porcelain::push::
helper`, shared with `rgit push`); `atomic` and `push_option` need the
helper's support.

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
`FastForward::Only` wins over a configured rebase, as in git. Nothing
marked for merging is `Error::Refused`.

```rust,no_run
use std::sync::Arc;

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
// `pull.rebase=interactive`: the caller edits the todo list (here kept
// as it is) and answers the message requests; no editor is started.
let options = rgit::PullOptions::new()
    .rebase_mode(rgit::PullRebase::Interactive)
    .interactive(
        Arc::new(|todo: rgit::RebaseTodo| Ok(todo)),
        rgit::RebaseCallbacks::new(),
    )
    .autostash(true);
match repo.pull("origin", options)? {
    rgit::PullOutcome::Started(commit) => println!("new branch at {commit}"),
    other => println!("{other:?}"),
}
# Ok(())
# }
```

- `rebase_mode(PullRebase::No | Yes | Merges | Interactive)` (default
  `branch.<name>.rebase`, `pull.rebase`): `Merges` keeps merge commits
  (`--rebase-merges`); `Interactive` needs `interactive(todo, callbacks)`
  (else `Error::InvalidArgument`).
- Several heads (several `refspec`s, or several `branch.<name>.merge`)
  are merged as an octopus; with a rebase or `FastForward::Only` they are
  `Error::Refused`, as in git.
- `autostash(true)` (default `pull.autostash`, else
  `rebase.autostash`/`merge.autostash`) stashes local changes first and
  applies them afterwards; when that conflicts, or the pull stops, the
  stash stays in the list and a warning says so.
- On an unborn branch the fetched commit becomes the branch
  (`PullOutcome::Started`), staged new files stay; several heads are
  refused there.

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
is taken over. A clone that fails before the checkout removes what it
created (`rgit_porcelain::clone::Cleanup`, shared with `rgit clone`; an
empty directory that existed stays); a local source is copied with
hard-linked object files (`LocalCopy`, `no_hardlinks(true)` copies).

```rust,no_run
# fn main() -> rgit::Result<()> {
// `git clone --mirror`: a bare repository with every ref of the remote.
rgit::Repository::clone(
    "https://example.com/project.git",
    "/srv/mirror.git",
    rgit::CloneOptions::new().mirror(true),
)?;
// One revision, detached; the work tree apart from the repository; a
// sparse checkout of the top level; submodules too.
let repo = rgit::Repository::clone(
    "https://example.com/project.git",
    "/tmp/release",
    rgit::CloneOptions::new()
        .revision("refs/tags/v1.0")
        .separate_git_dir("/var/lib/release.git")
        .sparse(true)
        .recurse_submodules(true)
        .bundle_uri("https://cdn.example.com/project.bundle"),
)?;
println!("{:?}", repo.head()?.id());
# Ok(())
# }
```

- `mirror(true)`: bare, `+refs/*:refs/*`, `remote.<name>.mirror`.
- `revision(rev)`: fetch only `rev` (a ref or commit) and detach `HEAD`
  there, without fetch refspec or tags; with `branch` or `mirror` it is
  `Error::InvalidArgument`, as is a revision that is not a commit.
- `separate_git_dir(path)`: the repository goes there, the work tree
  gets a `.git` file naming it.
- `sparse(true)`: a cone-mode sparse checkout of the top-level files
  (`core.sparseCheckout` in `config.worktree`, like git).
- `bundle_uri(uri)`: the bundles at `uri` come first, the server sends
  the rest.
- `recurse_submodules(true)`: `submodule.active=.` and then
  `submodule_update` with `init` and `recursive`.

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
repository below `.git/modules/<name>`, or with
`extensions.submodulePathConfig` where `submodule.<name>.gitdir` says,
assigned like git when missing; connected with a `.git` file and
`core.worktree`), fetches a missing commit and brings the submodule to
it by its update mode. The steps are those of `rgit submodule` in
`rgit_porcelain::submodule` (`gitlinks`, `Gitmodules`, `state`,
`init_plan`, `url_base`, `connect`, `relocate_git_dir`).

```rust,no_run
use std::sync::Arc;

# fn main() -> rgit::Result<()> {
let repo = rgit::Repository::open("/srv/checkout")?;
repo.submodule_update(
    rgit::SubmoduleUpdateOptions::new()
        .init(true)
        .recursive(true)
        .remote(true)
        .mode(rgit::SubmoduleUpdateMode::Rebase),
)?;
// `submodule.<name>.update=!<command>` runs only through a callback.
repo.submodule_update(rgit::SubmoduleUpdateOptions::new().command(Arc::new(
    |dir: &std::path::Path, command: &str, commit: rgit::ObjectId| {
        println!("would run {command} {commit} in {}", dir.display());
        Ok(())
    },
)))?;
repo.submodule_foreach(true, &mut |visit, sub| {
    println!("Entering '{}' ({:?})", visit.display_path, sub.head()?.id());
    Ok(())
})?;
repo.submodule_sync(&[], true)?;
repo.submodule_deinit(&["vendor/lib"], false)?;
# Ok(())
# }
```

- Update modes: `checkout` (detach `HEAD`, the default), `merge`,
  `rebase` and `none` from `submodule.<name>.update` or `mode(..)`; a
  conflict is `Error::Refused`. A submodule cloned by the update is
  always checked out. `!command` needs `command(..)`, else it is
  `Error::Unsupported`.
- `recursive(true)` updates the submodules of the submodules with the
  same options; `remote(true)` fetches the submodule's default remote
  and takes `refs/remotes/<remote>/<branch>` (`submodule.<name>.branch`,
  `.` for the superproject's branch, else the remote's `HEAD`).
- `submodule_foreach(recursive, f)` calls `f` for every populated,
  active submodule with git's `$name`, `$sm_path`, `$displaypath`,
  `$sha1`, `$toplevel` (`SubmoduleVisit`) and the opened submodule.
- `submodule_sync(paths, recursive)` copies the `.gitmodules` URLs into
  `submodule.<name>.url` and the submodule's remote again.
- `submodule_deinit(paths, force)` empties the work trees (the
  repositories stay below `modules/`) and removes `submodule.<name>.*`;
  local modifications are `Error::Refused` without `force`.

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
