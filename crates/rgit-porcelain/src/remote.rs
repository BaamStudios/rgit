// SPDX-License-Identifier: MIT
//! Managing remotes (`git remote add`, `rename`, `remove`): name checks,
//! the refspecs a new remote gets, and which remote-tracking refs follow a
//! rename or go with a removal. Writing the configuration and the
//! references is the caller's.

use rgit_remote::{Remote, Remotes};

/// The texts of the messages of this module, as git words them.
pub mod messages {
    /// `remote add` / `rename` to a name that is taken.
    pub fn already_exists(name: &str) -> String {
        format!("remote {name} already exists.")
    }

    /// A name that cannot be part of `refs/remotes/<name>/`.
    pub fn invalid_name(name: &str) -> String {
        format!("'{name}' is not a valid remote name")
    }

    /// A new name inside the ref namespace of another remote.
    pub fn subset_of(name: &str, other: &str) -> String {
        format!("remote name '{name}' is a subset of existing remote '{other}'")
    }

    /// A new name whose ref namespace holds another remote's.
    pub fn superset_of(name: &str, other: &str) -> String {
        format!("remote name '{name}' is a superset of existing remote '{other}'")
    }

    /// `rename` and `remove` of a remote that does not exist.
    pub fn no_such_remote_colon(name: &str) -> String {
        format!("No such remote: '{name}'")
    }

    /// A fetch refspec `rename` leaves alone.
    pub fn not_updating_refspec(spec: &str) -> String {
        format!(
            "Not updating non-default fetch refspec\n\t{spec}\n\tPlease update the configuration manually if necessary."
        )
    }
}

/// Whether `name` can be a remote's name: `refs/remotes/<name>/x` must be
/// a valid ref name.
pub fn valid_name(name: &str) -> bool {
    let mut probe = String::from("refs/remotes/");
    probe.push_str(name);
    probe.push_str("/x");
    rgit_refs::name::is_valid_refname(probe.as_bytes(), rgit_refs::name::RefNameFlags::STRICT)
}

/// The checks of `git remote add` for a new remote `name` next to the
/// remotes `others` (existence is the caller's check): a valid name, not
/// nested in or around another remote's ref namespace.
///
/// # Errors
///
/// git's message for the first problem.
pub fn check_new_name<'a>(
    name: &str,
    others: impl IntoIterator<Item = &'a str>,
) -> Result<(), String> {
    if !valid_name(name) {
        return Err(messages::invalid_name(name));
    }
    for other in others {
        if other == name {
            continue;
        }
        if name.strip_prefix(other).is_some_and(|r| r.starts_with('/')) {
            return Err(messages::subset_of(name, other));
        }
        if other.strip_prefix(name).is_some_and(|r| r.starts_with('/')) {
            return Err(messages::superset_of(name, other));
        }
    }
    Ok(())
}

/// The fetch refspec of remote `name` for one `branch` (`--track`), or
/// for a fetch mirror the refspec of the ref `branch` to itself.
pub fn tracking_refspec(name: &str, branch: &str, mirror: bool) -> String {
    if mirror {
        format!("+refs/{branch}:refs/{branch}")
    } else {
        format!("+refs/heads/{branch}:refs/remotes/{name}/{branch}")
    }
}

/// The fetch refspec a new remote `name` gets: every branch into
/// `refs/remotes/<name>/`, or everything for a fetch mirror.
pub fn default_fetch_refspec(name: &str, mirror: bool) -> String {
    if mirror {
        "+refs/*:refs/*".to_owned()
    } else {
        format!("+refs/heads/*:refs/remotes/{name}/*")
    }
}

/// A fetch refspec of remote `old` after its rename to `new`: the
/// destination `refs/remotes/<old>/` becomes `refs/remotes/<new>/`.
/// `None` for a refspec that stores elsewhere (left alone, with
/// [`messages::not_updating_refspec`]).
pub fn renamed_refspec(spec: &str, old: &str, new: &str) -> Option<String> {
    let from = format!(":refs/remotes/{old}/");
    spec.contains(&from)
        .then(|| spec.replacen(&from, &format!(":refs/remotes/{new}/"), 1))
}

/// Which of `refs` go with the removal of `remote`: the references it
/// fetches into that no other remote of `remotes` fetches into.
/// Remote-tracking refs are returned to be deleted; local branches are
/// kept, their short names returned second, sorted.
pub fn refs_to_remove<T>(
    remotes: &Remotes,
    remote: &Remote,
    refs: impl IntoIterator<Item = (String, T)>,
) -> (Vec<(String, T)>, Vec<String>) {
    let mut others = Vec::new();
    for other in remotes.names() {
        if other == remote.name {
            continue;
        }
        if let Ok(r) = remotes.get(other, None) {
            others.push(r);
        }
    }
    let maps = |r: &Remote, name: &str| {
        r.fetch.positive().any(|s| {
            s.map_dst(name.as_bytes())
                .is_some_and(|src| !r.fetch.is_excluded(&src))
        })
    };
    let mut kept = Vec::new();
    let mut doomed = Vec::new();
    for (name, target) in refs {
        if !maps(remote, &name) || others.iter().any(|o| maps(o, &name)) {
            continue;
        }
        if name.starts_with("refs/remotes/") {
            doomed.push((name, target));
        } else if let Some(b) = name.strip_prefix("refs/heads/") {
            kept.push(b.to_owned());
        }
    }
    kept.sort();
    (doomed, kept)
}
