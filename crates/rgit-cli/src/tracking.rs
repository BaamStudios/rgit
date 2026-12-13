// SPDX-License-Identifier: MIT
//! Upstream tracking for new branches, shared by `branch`, `switch` and
//! `checkout` (Documentation/git-branch.adoc `--track`,
//! Documentation/config/branch.adoc `branch.autoSetupMerge` and
//! `branch.autoSetupRebase`, Documentation/git-switch.adoc `--guess`,
//! Documentation/config/checkout.adoc `checkout.defaultRemote`).
//!
//! Creating a branch with tracking has two phases, like git:
//!
//! 1. [`plan`] before the ref is written: resolves the start point as a ref
//!    and decides whether (and how) the new branch tracks it. Refuses with
//!    git's messages when `--track` cannot be honoured (start point not a
//!    branch, requested upstream missing) or the start point is ambiguous.
//! 2. [`Plan::apply`] after the ref is written: writes `branch.<name>.remote`,
//!    `.merge` and `.rebase` and prints "branch 'x' set up to track ...".
//!    Ambiguous remotes are only detected here, so git leaves the new
//!    branch behind in that case, and so does this.
//!
//! `switch`/`checkout` additionally use [`guess_remote_branch`] (the
//! `--guess` DWIM) and [`derive_branch_name`] (`-t` without `-c`/`-b`).

use std::cell::Cell;
use std::path::PathBuf;

use bstr::ByteSlice;
use rgit_config::ConfigSet;
use rgit_options::{CallbackError, Opt};
use rgit_refs::files::FilesStore;
use rgit_refs::{RefStore, Target};
use rgit_remote::Remotes;
use rgit_repo::Setup;

use crate::Die;
use crate::messages::tracking as msg;
use crate::refs_support::Revs;

/// `-t`/`--track[=direct|inherit]`/`--no-track` as given on the command
/// line.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Track {
    /// Neither option: `branch.autoSetupMerge` decides.
    #[default]
    Unspecified,
    /// `--no-track`.
    Never,
    /// `-t`, `--track`, `--track=direct`.
    Direct,
    /// `--track=inherit`.
    Inherit,
}

impl Track {
    /// The `-t, --[no-]track[=(direct|inherit)]` option storing into
    /// `slot`; the last of `--track`/`--no-track` wins.
    pub fn option(slot: &Cell<Track>) -> Opt<'_> {
        Self::option_with_help(slot, msg::HELP_TRACK)
    }

    /// [`Track::option`] with another help text.
    pub fn option_with_help<'a>(slot: &'a Cell<Track>, help: &'a str) -> Opt<'a> {
        Opt::callback(
            't',
            "track",
            Some(msg::TRACK_ARGH),
            help,
            move |arg, neg| {
                let t = match (neg, arg) {
                    (true, _) => Track::Never,
                    (false, None | Some("direct")) => Track::Direct,
                    (false, Some("inherit")) => Track::Inherit,
                    (false, Some(_)) => {
                        return Err(CallbackError::Error(msg::TRACK_EXPECTS.to_owned()));
                    }
                };
                slot.set(t);
                Ok(())
            },
        )
        .literal_argh()
        .optional(None)
    }

    /// Whether the option was given at all (`switch`/`checkout`: `-t` and
    /// `--no-track` imply branch creation).
    pub fn is_given(self) -> bool {
        self != Track::Unspecified
    }
}

/// `branch.autoSetupMerge` and `branch.autoSetupRebase`
/// ([`rgit_porcelain::tracking::AutoSetup`]).
pub type AutoSetup = rgit_porcelain::tracking::AutoSetup;

impl Track {
    /// The library's value.
    pub fn porcelain(self) -> rgit_porcelain::tracking::Track {
        use rgit_porcelain::tracking::Track as T;
        match self {
            Track::Unspecified => T::Unspecified,
            Track::Never => T::Never,
            Track::Direct => T::Direct,
            Track::Inherit => T::Inherit,
        }
    }
}

/// Read both settings. An invalid value ends the command like in git,
/// which reads them for every `branch`, `switch` and `checkout`, so call
/// this early (before the command does anything).
pub fn auto_setup(config: &ConfigSet) -> Result<AutoSetup, Die> {
    use rgit_porcelain::tracking::AutoSetupError;
    match AutoSetup::from_config(config) {
        Ok(a) => Ok(a),
        Err(AutoSetupError::Merge(err)) => Err(Die::Fatal(err.to_string())),
        Err(AutoSetupError::Rebase(e)) => {
            match e.string() {
                Ok(_) => eprintln!("error: {}", msg::malformed_auto_setup_rebase()),
                Err(err) => eprintln!("error: {err}"),
            }
            Err(Die::Fatal(crate::revisions::unable_to_parse(
                "branch.autosetuprebase",
                e,
            )))
        }
        Err(_) => Err(Die::Fatal(msg::malformed_auto_setup_rebase())),
    }
}

/// What the tracking code needs of the repository.
pub struct Repo<'a> {
    pub setup: &'a Setup,
    pub config: &'a ConfigSet,
    /// `core.sharedRepository` of the repository.
    pub shared: rgit_fs::SharedRepository,
    pub store: &'a FilesStore,
    pub revs: &'a Revs,
}

impl Repo<'_> {
    fn config_path(&self) -> PathBuf {
        rgit_fs::path::join(&self.setup.common_dir, "config")
    }

    fn remotes(&self) -> Result<Remotes, Die> {
        Remotes::from_config(self.config).map_err(|e| Die::Fatal(e.to_string()))
    }

    fn ref_exists(&self, full: &str) -> bool {
        match self.store.read_raw(full) {
            Ok(Some(Target::Object(_))) => true,
            Ok(Some(Target::Symbolic(t))) => self.revs.resolve(&t).is_some(),
            _ => false,
        }
    }
}

/// How a new branch will track its start point
/// ([`rgit_porcelain::tracking::Plan`]).
pub type Plan = rgit_porcelain::tracking::Plan;

/// Prints what git prints for a tracking error and returns the error to
/// end the command with.
pub fn die(e: rgit_porcelain::tracking::TrackingError, config: &ConfigSet) -> Die {
    use rgit_porcelain::tracking::TrackingError as E;
    match e {
        E::Ambiguous(start) => {
            eprintln!("warning: {}", msg::refname_ambiguous(&start));
            Die::Fatal(msg::ambiguous_object_name(&start))
        }
        E::NotABranch(start) => Die::Fatal(msg::not_a_branch(&start)),
        E::UpstreamMissing(start) => {
            eprintln!("fatal: {}", msg::upstream_does_not_exist(&start));
            // `--no-advice` reaches this advisor through
            // `crate::global::advisor`.
            let advised = crate::global::advisor(config).and_then(|a| {
                a.advise(
                    rgit_messages::Advice::SetUpstreamFailure,
                    msg::HINT_SET_UPSTREAM_FAILURE,
                )
            });
            match advised {
                Ok(()) => Die::Exit(128),
                Err(e) => Die::Fatal(e),
            }
        }
        E::AmbiguousRemotes { full, remotes } => {
            eprintln!("fatal: {}", msg::ambiguous_tracking(&full));
            eprint!("{}", msg::hint_ambiguous_tracking(&full, &remotes));
            Die::Exit(128)
        }
        E::InvalidStart { start, warnings } => {
            crate::repo_objects::print_diagnostics(&warnings);
            Die::Fatal(crate::messages::branch::not_valid_object_name(&start))
        }
        E::Transaction(e) => Die::Fatal(e.to_string()),
        E::Other(e) => crate::repo_objects::die(e),
        _ => Die::Fatal(e.to_string()),
    }
}

/// Resolve `start` (as given by the user, `HEAD` or the current branch name
/// when none was given) for a new branch `new_name`, and decide its
/// tracking from `track` and `auto` ([`rgit_porcelain::tracking::plan`]).
/// `resolves` says whether `start` names an object at all; the caller
/// reports an unresolvable start point itself when this returns `Ok`.
pub fn plan(
    repo: &Repo<'_>,
    new_name: &str,
    start: &str,
    resolves: bool,
    track: Track,
    auto: &AutoSetup,
) -> Result<Option<Plan>, Die> {
    let dwim = repo
        .revs
        .with_resolver(|r| r.dwim_ref(start))
        .map_err(|e| Die::Fatal(e.to_string()))?;
    rgit_porcelain::tracking::plan(
        repo.config,
        &repo.setup.git_dir,
        new_name,
        start,
        dwim,
        resolves,
        track.porcelain(),
        auto,
    )
    .map_err(|e| die(e, repo.config))
}

/// Prints the warnings of setting up tracking of `branch` and, unless
/// `quiet`, "branch '<branch>' set up to track '<upstream>'." on standard
/// output.
pub fn report(applied: &rgit_porcelain::tracking::Applied, branch: &str, quiet: bool) {
    crate::repo_objects::print_diagnostics(&applied.diagnostics);
    if !quiet {
        if let Some(line) = applied.message(branch) {
            crate::argv::outln(&line);
        }
    }
}

/// Write the tracking configuration of `branch` (which must exist by
/// now) and report it ([`report`]).
pub fn apply(
    plan: &Plan,
    repo: &Repo<'_>,
    branch: &str,
    auto: &AutoSetup,
    quiet: bool,
) -> Result<(), Die> {
    let applied = plan
        .apply(
            repo.config,
            &repo.setup.git_dir,
            &repo.config_path(),
            repo.shared,
            branch,
            auto,
        )
        .map_err(|e| die(e, repo.config))?;
    report(&applied, branch, quiet);
    Ok(())
}

/// The configuration key `branch.<name>.<var>` as the bytes git uses
/// ([`rgit_porcelain::branch::config_key`]).
pub fn branch_key(name: &str, var: &str) -> Vec<u8> {
    rgit_porcelain::branch::config_key(name, var)
}

/// Result of [`guess_remote_branch`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Guess {
    /// No remote has a matching remote-tracking branch.
    None,
    /// The remote-tracking ref to create the branch from, e.g.
    /// `refs/remotes/origin/topic`.
    Unique(String),
    /// Several remotes match and `checkout.defaultRemote` does not pick one;
    /// the remote names. Report with [`ambiguous_guess`].
    Ambiguous(Vec<String>),
}

/// `switch <name>`/`checkout <name>` when no branch `<name>` exists: the
/// remote-tracking branch for `refs/heads/<name>` in exactly one remote
/// (through the remotes' fetch refspecs), or in the remote named by
/// `checkout.defaultRemote` when several have one.
pub fn guess_remote_branch(repo: &Repo<'_>, name: &str) -> Result<Guess, Die> {
    let remotes = repo.remotes()?;
    let names: Vec<String> = remotes
        .names()
        .map(|n| n.to_str_lossy().into_owned())
        .collect();
    let src = format!("refs/heads/{name}");
    let mut found: Vec<(String, String)> = Vec::new();
    for n in names {
        let Ok(r) = remotes.get(n.as_bytes(), Some(&repo.setup.git_dir)) else {
            continue;
        };
        let Some(dst) = r.fetch.map_src(src.as_bytes()) else {
            continue;
        };
        let dst = dst.to_str_lossy().into_owned();
        if repo.ref_exists(&dst) {
            found.push((n, dst));
        }
    }
    Ok(match found.len() {
        0 => Guess::None,
        1 => Guess::Unique(found.remove(0).1),
        _ => {
            let default = repo
                .config
                .string("checkout.defaultremote")
                .ok()
                .flatten()
                .map(|v| v.to_str_lossy().into_owned());
            match found.iter().position(|(n, _)| Some(n) == default.as_ref()) {
                Some(i) => Guess::Unique(found.remove(i).1),
                None => Guess::Ambiguous(found.into_iter().map(|(n, _)| n).collect()),
            }
        }
    })
}

/// Print the hint (advice `checkoutAmbiguousRemoteBranchName`) for
/// [`Guess::Ambiguous`] and return the fatal error. `command` is `switch`
/// or `checkout`, used in the hint.
pub fn ambiguous_guess(config: &ConfigSet, name: &str, remotes: &[String], command: &str) -> Die {
    let advised = crate::global::advisor(config).and_then(|a| {
        a.advise_without_footer(
            rgit_messages::Advice::CheckoutAmbiguousRemoteBranchName,
            &msg::hint_ambiguous_remote_branch(name, remotes, command),
        )
    });
    if let Err(e) = advised {
        return Die::Fatal(e);
    }
    Die::Fatal(msg::matched_multiple_remotes(name, remotes.len()))
}

/// `switch -t <start>`/`checkout -t <start>` without a branch name: the
/// name after the remote part (`origin/hack`, `remotes/origin/hack` and
/// `refs/remotes/origin/hack` all give `hack`). `None` when there is no
/// slash or nothing after it; report that with [`missing_branch_name`].
pub fn derive_branch_name(start: &str) -> Option<String> {
    let s = start.strip_prefix("refs/").unwrap_or(start);
    let s = s.strip_prefix("remotes/").unwrap_or(s);
    let (_, rest) = s.split_once('/')?;
    (!rest.is_empty()).then(|| rest.to_owned())
}

/// "fatal: missing branch name; try -c" (`create_option` `c` for switch,
/// `b` for checkout).
pub fn missing_branch_name(create_option: &str) -> Die {
    Die::Fatal(msg::missing_branch_name(create_option))
}

/// The full name of the default start point
/// ([`rgit_porcelain::tracking::default_start_ref`]).
pub fn default_start_ref(store: &FilesStore) -> String {
    rgit_porcelain::tracking::default_start_ref(store)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derive() {
        assert_eq!(derive_branch_name("origin/hack").as_deref(), Some("hack"));
        assert_eq!(
            derive_branch_name("refs/remotes/origin/a/b").as_deref(),
            Some("a/b")
        );
        assert_eq!(
            derive_branch_name("remotes/origin/hack").as_deref(),
            Some("hack")
        );
        assert_eq!(derive_branch_name("main"), None);
        assert_eq!(derive_branch_name("origin/"), None);
        assert_eq!(
            derive_branch_name("refs/heads/main").as_deref(),
            Some("main")
        );
    }
}
