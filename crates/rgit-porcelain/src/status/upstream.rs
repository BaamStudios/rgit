// SPDX-License-Identifier: MIT
//! The upstream of the current branch and how it relates to it.

use rgit_hash::ObjectId;
use rgit_revwalk::revision::Resolver;

use crate::Error;

/// How the branch relates to its upstream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Tracking {
    /// The upstream ref does not exist (or the branch has no commit yet).
    Gone,
    /// Commits ahead of and behind the upstream.
    Counts(usize, usize),
    /// Different commits, not counted (`--no-ahead-behind`).
    Different,
}

/// The upstream of a branch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Upstream {
    /// Full ref name (`refs/remotes/origin/main`).
    pub full: String,
    /// Short name as git shows it (`origin/main`).
    pub short: String,
    /// How the branch relates to it.
    pub tracking: Tracking,
}

/// The upstream of the local branch `branch` (short name) whose commit is
/// `head` (`None`: no commit yet), from `branch.<name>.remote` and
/// `branch.<name>.merge` mapped through the remote's fetch refspecs.
/// `resolve(name)` resolves a full ref name to its object. With `count`
/// the commits ahead and behind are counted, else only whether they
/// differ. `None` without a usable upstream configuration.
///
/// # Errors
/// A commit of the history cannot be read.
pub fn upstream(
    r: &Resolver<'_>,
    resolve: impl Fn(&str) -> Option<ObjectId>,
    branch: &str,
    head: Option<ObjectId>,
    count: bool,
) -> Result<Option<Upstream>, Error> {
    let Some(full) = r.upstream_ref(branch) else {
        let _ = r.take_diagnostics();
        return Ok(None);
    };
    let short = r.shorten_ref(&full, false).unwrap_or_else(|_| full.clone());
    let _ = r.take_diagnostics();
    let tracking = match (resolve(&full), head) {
        (None, _) => Tracking::Gone,
        (Some(u), Some(h)) if u == h => Tracking::Counts(0, 0),
        (Some(_), Some(_)) if !count => Tracking::Different,
        (Some(u), Some(h)) => {
            let fatal = |e: rgit_revwalk::revision::Error| Error::fatal(e.to_string());
            let u = r.peel_to_commit(&u).map_err(fatal)?;
            let h = r.peel_to_commit(&h).map_err(fatal)?;
            let (ahead, behind) = r.ahead_behind(&h, &u).map_err(fatal)?;
            Tracking::Counts(ahead, behind)
        }
        // git reports the upstream of an unborn branch as gone.
        (Some(_), None) => Tracking::Gone,
    };
    Ok(Some(Upstream {
        full,
        short,
        tracking,
    }))
}
