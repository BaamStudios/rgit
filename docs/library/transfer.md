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

Not supported by the library (the command line does them): the
`pre-push` hook, signed pushes, `--recurse-submodules`, `--follow-tags`,
`--force-if-includes`, `push.negotiate`, and pushing through a remote
helper without `connect` (`Error::Unsupported`).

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

Options: `bare`, `branch`, `depth` (implies `single_branch` when a branch
is given), `single_branch`, `no_checkout`, `remote_name`, `open_options`.
The checkout goes through the unpack machinery with the attribute
conversions of the cloned tree. Not handled: `--reference`, `--shared`,
`--recurse-submodules`, `--filter`, sparse checkouts, bundle URIs.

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

## Errors

`Error::Authentication` (login refused), `Error::Network` (unreachable,
hung up), `Error::Transfer` (protocol, pack, missing remote ref),
`Error::InvalidArgument` (unknown remote, bad refspec), `Error::Refused`
(refspecs matching nothing, `push.default` giving nothing to push).
