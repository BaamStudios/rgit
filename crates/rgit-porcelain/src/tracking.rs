// SPDX-License-Identifier: MIT
//! Upstream tracking of new branches, shared by `git branch`, `git switch`,
//! `git checkout` and the library (`branch.autoSetupMerge`,
//! `branch.autoSetupRebase`, `--track`; ADR 0005, step 8, #730).
//!
//! Creating a branch with tracking has two phases, like git:
//!
//! 1. [`plan`] before the reference is written: decides from the start
//!    point (as `dwim_ref` resolved it) whether and how the new branch
//!    tracks it. Refuses when `--track` cannot be honoured or the start
//!    point is ambiguous.
//! 2. [`Plan::apply`] after the reference is written: writes
//!    `branch.<name>.remote`, `.merge` and `.rebase`. Ambiguous remotes
//!    are only found here, so the new branch stays behind then, as in git.

use std::path::Path;

use bstr::ByteSlice;
use rgit_config::{ConfigSet, Entry, ValueError};
use rgit_remote::BranchConfig;
use rgit_revwalk::revision::DwimRef;

use crate::{Diagnostic, Error};

/// How a new branch should track its start point (`--track`, `--no-track`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub enum Track {
    /// Nothing said: `branch.autoSetupMerge` decides.
    #[default]
    Unspecified,
    /// Never (`--no-track`).
    Never,
    /// Track the start point (`--track`, `--track=direct`); an error if
    /// it is no branch.
    Direct,
    /// Copy the tracking configuration of the start point
    /// (`--track=inherit`).
    Inherit,
}

/// `branch.autoSetupMerge`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AutoMerge {
    /// `false`: never.
    False,
    /// `true` (the default): when the start point is a remote-tracking
    /// branch.
    True,
    /// `always`: also for local branches.
    Always,
    /// `inherit`: copy the start point's configuration.
    Inherit,
    /// `simple`: a remote-tracking branch of the same name.
    Simple,
}

/// `branch.autoSetupRebase`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum AutoRebase {
    /// `never` (the default).
    Never,
    /// `local`: when tracking a local branch.
    Local,
    /// `remote`: when tracking a remote-tracking branch.
    Remote,
    /// `always`.
    Always,
}

/// `branch.autoSetupMerge` and `branch.autoSetupRebase`.
#[derive(Debug, Clone, Copy)]
pub struct AutoSetup {
    /// `branch.autoSetupMerge`.
    pub merge: AutoMerge,
    /// `branch.autoSetupRebase`.
    pub rebase: AutoRebase,
}

impl Default for AutoSetup {
    fn default() -> Self {
        AutoSetup {
            merge: AutoMerge::True,
            rebase: AutoRebase::Never,
        }
    }
}

/// A bad value of [`AutoSetup`]'s settings.
#[derive(Debug)]
#[non_exhaustive]
pub enum AutoSetupError<'c> {
    /// `branch.autoSetupMerge` is neither a boolean nor a known word.
    Merge(ValueError),
    /// `branch.autoSetupRebase` is not a known word; the entry (without
    /// a value when it is a bare key).
    Rebase(&'c Entry),
}

impl AutoSetup {
    /// Reads both settings (the last value wins). git reads them for
    /// every `branch`, `switch` and `checkout`, so a bad value fails those
    /// early.
    ///
    /// # Errors
    /// The first bad value.
    pub fn from_config(config: &ConfigSet) -> Result<AutoSetup, AutoSetupError<'_>> {
        let mut out = AutoSetup::default();
        for e in config.entries() {
            match e.name.as_slice() {
                b"branch.autosetupmerge" => {
                    out.merge = match e.value.as_deref().map(|v| v.as_bytes()) {
                        Some(b"always") => AutoMerge::Always,
                        Some(b"inherit") => AutoMerge::Inherit,
                        Some(b"simple") => AutoMerge::Simple,
                        _ => match e.bool() {
                            Ok(true) => AutoMerge::True,
                            Ok(false) => AutoMerge::False,
                            Err(err) => return Err(AutoSetupError::Merge(err)),
                        },
                    };
                }
                b"branch.autosetuprebase" => {
                    out.rebase = match e.value.as_deref().map(|v| v.as_bytes()) {
                        Some(b"never") => AutoRebase::Never,
                        Some(b"local") => AutoRebase::Local,
                        Some(b"remote") => AutoRebase::Remote,
                        Some(b"always") => AutoRebase::Always,
                        _ => return Err(AutoSetupError::Rebase(e)),
                    };
                }
                _ => {}
            }
        }
        Ok(out)
    }

    /// Whether a new branch tracking a local (`local`) or remote-tracking
    /// branch is set up to rebase.
    pub fn rebase(&self, local: bool) -> bool {
        match self.rebase {
            AutoRebase::Never => false,
            AutoRebase::Always => true,
            AutoRebase::Local => local,
            AutoRebase::Remote => !local,
        }
    }
}

/// Why tracking cannot be set up as asked.
#[derive(Debug)]
#[non_exhaustive]
pub enum TrackingError {
    /// The start point names several references (git warns
    /// `refname '<start>' is ambiguous.` and dies
    /// `ambiguous object name: '<start>'`).
    Ambiguous(String),
    /// `--track` with a start point that is no branch.
    NotABranch(String),
    /// `--track` with a start point that does not exist (git adds the
    /// `setUpstreamFailure` advice).
    UpstreamMissing(String),
    /// Several remotes map the remote-tracking branch `full`; the new
    /// branch was created without tracking.
    AmbiguousRemotes {
        /// The remote-tracking reference.
        full: String,
        /// The remotes whose fetch refspecs map to it.
        remotes: Vec<String>,
    },
    /// Creating a branch: the start point names no commit (git dies
    /// `not a valid object name: '<start>'`); `warnings` are dangling
    /// symbolic references of its name.
    InvalidStart {
        /// The start point as given.
        start: String,
        /// Printed before the error.
        warnings: Vec<Diagnostic>,
    },
    /// Creating a branch: the reference transaction failed.
    Transaction(rgit_refs::TransactionError),
    /// Anything else.
    Other(Error),
}

impl From<Error> for TrackingError {
    fn from(e: Error) -> Self {
        TrackingError::Other(e)
    }
}

impl std::fmt::Display for TrackingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::messages::tracking as msg;
        match self {
            TrackingError::Ambiguous(s) => f.write_str(&msg::ambiguous_object_name(s)),
            TrackingError::NotABranch(s) => f.write_str(&msg::not_a_branch(s)),
            TrackingError::UpstreamMissing(s) => f.write_str(&msg::upstream_does_not_exist(s)),
            TrackingError::AmbiguousRemotes { full, .. } => {
                f.write_str(&msg::ambiguous_tracking(full))
            }
            TrackingError::InvalidStart { start, .. } => {
                f.write_str(&crate::messages::branch::not_valid_object_name(start))
            }
            TrackingError::Transaction(e) => std::fmt::Display::fmt(e, f),
            TrackingError::Other(e) => std::fmt::Display::fmt(e, f),
        }
    }
}

impl std::error::Error for TrackingError {}

/// How a new branch will track its start point; made by [`plan`] (or
/// [`Plan::local`]) and carried out by [`Plan::apply`].
#[derive(Debug, Clone)]
pub struct Plan {
    kind: Kind,
}

#[derive(Debug, Clone)]
enum Kind {
    /// Track local branch `full` (`refs/heads/...`) with remote `.`.
    Local(String),
    /// Track remote-tracking reference `full` through the remote mapping it.
    Remote(String),
    /// Copy the tracking configuration of `branch.<from>`.
    Inherit(String),
}

/// Decides the tracking of new branch `new_name` from its start point
/// `start` as given (`dwim`: what `dwim_ref` made of it), `track` and
/// `auto`. `resolves` says whether `start` names an object at all; the
/// caller reports a start point that names nothing itself when this
/// returns `Ok`. `git_dir` resolves remotes configured in files.
///
/// # Errors
/// An ambiguous start point; with [`Track::Direct`] a start point that is
/// no branch or does not exist; a bad `remote.*` configuration.
#[allow(clippy::too_many_arguments)]
pub fn plan(
    config: &ConfigSet,
    git_dir: &Path,
    new_name: &str,
    start: &str,
    dwim: DwimRef,
    resolves: bool,
    track: Track,
    auto: &AutoSetup,
) -> Result<Option<Plan>, TrackingError> {
    if dwim.count > 1 {
        return Err(TrackingError::Ambiguous(start.to_owned()));
    }
    let explicit = matches!(track, Track::Direct | Track::Inherit);
    let mode = match track {
        Track::Never => return Ok(None),
        Track::Direct => AutoMerge::Always,
        Track::Inherit => AutoMerge::Inherit,
        Track::Unspecified => auto.merge,
    };
    if mode == AutoMerge::False {
        return Ok(None);
    }
    let full = (dwim.count == 1 && dwim.oid.is_some()).then_some(dwim.full_name);
    let Some(full) = full else {
        if track == Track::Direct {
            if resolves {
                return Err(TrackingError::NotABranch(start.to_owned()));
            }
            return Err(TrackingError::UpstreamMissing(start.to_owned()));
        }
        return Ok(None);
    };
    let mapping = || crate::branch::remotes_mapping(config, git_dir, &full);
    // A remote-tracking branch is any reference a remote's fetch refspec
    // maps to, not only `refs/remotes/...`.
    let local = full.starts_with("refs/heads/") && mapping()?.is_empty();
    if mode == AutoMerge::Inherit {
        if !local && mapping()?.is_empty() {
            return Ok(None);
        }
        let from = full.strip_prefix("refs/heads/").unwrap_or(&full).to_owned();
        return Ok(Some(Plan {
            kind: Kind::Inherit(from),
        }));
    }
    if local {
        if mode != AutoMerge::Always {
            return Ok(None);
        }
        return Ok(Some(Plan {
            kind: Kind::Local(full),
        }));
    }
    let mapped = mapping()?;
    let Some((_, src)) = mapped.first() else {
        if explicit {
            return Err(TrackingError::NotABranch(start.to_owned()));
        }
        return Ok(None);
    };
    if mode == AutoMerge::Simple {
        let short = src.strip_prefix("refs/heads/").unwrap_or(src);
        if short != new_name {
            return Ok(None);
        }
    }
    Ok(Some(Plan {
        kind: Kind::Remote(full),
    }))
}

/// What [`Plan::apply`] set up.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Applied {
    /// The upstreams as git shows them (`origin/main`, or `main` for a
    /// local one); empty when nothing was set up.
    pub upstreams: Vec<String>,
    /// `branch.<name>.rebase` was set.
    pub rebase: bool,
    /// Warnings git prints (an incomplete inherited configuration, several
    /// old values of a variable).
    pub diagnostics: Vec<Diagnostic>,
}

impl Applied {
    /// The line git prints on standard output after setting up tracking
    /// of `branch` (`branch 'x' set up to track 'origin/x'.`); `None`
    /// when nothing was set up.
    pub fn message(&self, branch: &str) -> Option<String> {
        use crate::messages::tracking as msg;
        match self.upstreams.as_slice() {
            [] => None,
            [one] => Some(msg::set_up_to_track(branch, one, self.rebase)),
            many => Some(msg::set_up_to_track_many(branch, many)),
        }
    }
}

impl Plan {
    /// Track the reference `full` (`refs/heads/...` with remote `.`, or a
    /// remote-tracking branch) whatever the configuration says.
    pub fn local(full: impl Into<String>) -> Plan {
        Plan {
            kind: Kind::Local(full.into()),
        }
    }

    /// Whether tracking would make `branch` its own upstream.
    pub fn is_own_upstream(&self, branch: &str) -> bool {
        matches!(&self.kind, Kind::Local(full) if full.strip_prefix("refs/heads/") == Some(branch))
    }

    /// Writes the tracking configuration of `branch` (which must exist by
    /// now) into the configuration file `config_path`.
    ///
    /// # Errors
    /// Several remotes map the start point (the branch stays without
    /// tracking), a configuration file that cannot be read or written.
    pub fn apply(
        &self,
        config: &ConfigSet,
        git_dir: &Path,
        config_path: &Path,
        shared: rgit_fs::SharedRepository,
        branch: &str,
        auto: &AutoSetup,
    ) -> Result<Applied, TrackingError> {
        use crate::messages::tracking as msg;
        let mut out = Applied::default();
        let (remote, merges, local) = match &self.kind {
            Kind::Local(full) => (".".to_owned(), vec![full.clone()], true),
            Kind::Remote(full) => {
                let mapped = crate::branch::remotes_mapping(config, git_dir, full)?;
                if mapped.len() > 1 {
                    return Err(TrackingError::AmbiguousRemotes {
                        full: full.clone(),
                        remotes: mapped.into_iter().map(|(n, _)| n).collect(),
                    });
                }
                let Some((remote, src)) = mapped.into_iter().next() else {
                    return Ok(out);
                };
                (remote, vec![src], false)
            }
            Kind::Inherit(from) => {
                let b = BranchConfig::from_config(config, &rgit_bstr::to_bytes(from))
                    .map_err(|e| Error::fatal(e.to_string()))?;
                let Some(remote) = b.remote else {
                    out.diagnostics
                        .push(Diagnostic::warning(msg::inherit_no_remote(from)));
                    return Ok(out);
                };
                if b.merge.is_empty() {
                    out.diagnostics
                        .push(Diagnostic::warning(msg::inherit_no_merge(from)));
                    return Ok(out);
                }
                let merges = b
                    .merge
                    .iter()
                    .map(|m| rgit_bstr::from_bytes(m).into_owned())
                    .collect();
                (rgit_bstr::from_vec(remote.into()), merges, false)
            }
        };
        out.rebase = auto.rebase(local);
        out.diagnostics.extend(crate::branch::write_upstream(
            config_path,
            shared,
            branch,
            &remote,
            &merges,
            out.rebase,
        )?);
        out.upstreams = merges
            .iter()
            .map(|m| {
                let short = m.strip_prefix("refs/heads/").unwrap_or(m);
                if local {
                    short.to_owned()
                } else {
                    format!("{remote}/{short}")
                }
            })
            .collect();
        Ok(out)
    }
}

/// The start point of a new branch when none is given, as it is looked
/// up: the full name of the branch `HEAD` is on when it has a commit (a
/// tag of the same name must not make it ambiguous), otherwise as
/// [`default_start`].
pub fn default_start_ref(store: &rgit_refs::files::FilesStore) -> String {
    use rgit_refs::{RefStore, Target};
    match store.read_raw("HEAD") {
        // An unborn branch keeps its short name (for the messages).
        Ok(Some(Target::Symbolic(t))) if t.starts_with("refs/heads/") => {
            if matches!(store.resolve_oid(&t), Ok(Some(_))) {
                t
            } else {
                default_start(store)
            }
        }
        _ => "HEAD".to_owned(),
    }
}

/// The start point of a new branch when none is given, as messages show
/// it: the short name of the branch `HEAD` is on, or `HEAD`.
pub fn default_start(store: &rgit_refs::files::FilesStore) -> String {
    use rgit_refs::{RefStore, Target};
    match store.read_raw("HEAD") {
        Ok(Some(Target::Symbolic(t))) => t
            .strip_prefix("refs/heads/")
            .map_or_else(|| "HEAD".to_owned(), str::to_owned),
        _ => "HEAD".to_owned(),
    }
}
