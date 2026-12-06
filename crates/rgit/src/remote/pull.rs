// SPDX-License-Identifier: MIT
//! `Repository::pull` (`git pull`): a fetch, then the merge or rebase of
//! what `FETCH_HEAD` marks for merging, with the settings
//! `rgit_porcelain::pull` reads for `rgit pull` too.

use std::sync::{Arc, Mutex};

use rgit_porcelain::pull::{self as core, Rebase};

use super::{FetchOptions, Messages, Meters, Progress, SharedCredentials, Transfer};
use crate::{
    Error, FastForward, MergeOptions, MergeOutcome, RebaseOptions, RebaseOutcome, Repository,
    Result,
};

/// How [`Repository::pull`] integrates what it fetched.
///
/// ```
/// let options = rgit::PullOptions::new().rebase(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct PullOptions {
    refspecs: Vec<String>,
    rebase: Option<bool>,
    fast_forward: Option<FastForward>,
    transfer: Transfer,
}

transfer_setters!(PullOptions);

impl PullOptions {
    /// The upstream of the current branch, merged or rebased onto as
    /// configured (`branch.<name>.rebase`, `pull.rebase`, `pull.ff`).
    #[must_use]
    pub fn new() -> PullOptions {
        PullOptions::default()
    }

    /// Fetch and integrate this refspec instead of the upstream
    /// (`git pull <remote> <refspec>`); may be given several times (an
    /// octopus merge is not supported by the library).
    #[must_use]
    pub fn refspec(mut self, refspec: impl Into<String>) -> PullOptions {
        self.refspecs.push(refspec.into());
        self
    }

    /// Rebase (`--rebase`) or merge (`--no-rebase`) instead of what the
    /// configuration says.
    #[must_use]
    pub fn rebase(mut self, rebase: bool) -> PullOptions {
        self.rebase = Some(rebase);
        self
    }

    /// How a merge may fast-forward (`--ff`, `--ff-only`, `--no-ff`)
    /// instead of `pull.ff`. [`FastForward::Only`] also overrides a
    /// configured rebase, like git.
    #[must_use]
    pub fn fast_forward(mut self, fast_forward: FastForward) -> PullOptions {
        self.fast_forward = Some(fast_forward);
        self
    }
}

/// What [`Repository::pull`] did after the fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum PullOutcome {
    /// The fetched commit was merged ([`Repository::merge`]).
    Merged(MergeOutcome),
    /// The branch was rebased onto it ([`Repository::rebase`]).
    Rebased(RebaseOutcome),
}

fn step_error(e: rgit_porcelain::Error) -> Error {
    Error::Config {
        message: e.to_string(),
    }
}

impl Repository {
    /// Fetch from `remote` (a configured name, or a URL or path) and
    /// integrate the upstream of the current branch (or the refspecs of
    /// `options`) (`git pull <remote>`): rebase onto it when
    /// `branch.<name>.rebase` / `pull.rebase` (or
    /// [`PullOptions::rebase`]) says so, else merge it with the message
    /// git writes ("Merge branch 'main' of \<url\>").
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/srv/checkout")?;
    /// match repo.pull("origin", rgit::PullOptions::new())? {
    ///     rgit::PullOutcome::Merged(m) => println!("{m:?}"),
    ///     rgit::PullOutcome::Rebased(r) => println!("{r:?}"),
    ///     _ => {}
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// The errors of [`Repository::fetch`], [`Repository::merge`] and
    /// [`Repository::rebase`]; [`Error::Refused`] when the fetch marked
    /// nothing for merging (no upstream configured, a refspec matching
    /// nothing); [`Error::Unsupported`] for several heads to rebase onto
    /// or merge, and for `pull.rebase=merges|interactive`;
    /// [`Error::Config`] for invalid `pull.rebase` / `pull.ff` values.
    pub fn pull(&self, remote: &str, options: PullOptions) -> Result<PullOutcome> {
        self.require_work_dir()?;
        let config = self.fresh_config()?;
        let branch = self.current_branch(&self.refs);
        let mut rebase = match options.rebase {
            Some(true) => Some(Rebase::True),
            Some(false) => Some(Rebase::False),
            None => core::configured_rebase(&config, branch.as_deref()).map_err(step_error)?,
        };
        let fast_forward = match options.fast_forward {
            Some(f) => Some(f),
            None => match core::configured_ff(&config).map_err(step_error)? {
                Some("--ff-only") => Some(FastForward::Only),
                Some("--no-ff") => Some(FastForward::Never),
                Some(_) => Some(FastForward::Allow),
                None => None,
            },
        };
        // `--ff-only` wins over a configured rebase (an explicit one over
        // any).
        if fast_forward == Some(FastForward::Only)
            && (options.fast_forward.is_some() || options.rebase.is_none())
        {
            rebase = Some(Rebase::False);
        }
        if matches!(rebase, Some(Rebase::Merges | Rebase::Interactive)) {
            return Err(Error::Unsupported {
                feature: "pull.rebase=merges|interactive",
                detail: "pull.rebase".to_owned(),
            });
        }

        let fetch = FetchOptions {
            refspecs: options.refspecs.clone(),
            transfer: options.transfer.clone(),
            ..FetchOptions::new()
        };
        let outcome = self.fetch(remote, fetch)?;
        if let Some(e) = outcome.errors.first() {
            return Err(Error::Transfer { message: e.clone() });
        }
        let data = std::fs::read(self.git_dir().join("FETCH_HEAD")).unwrap_or_default();
        let heads = core::merge_heads(&data, self.object_format());
        let Some(&(theirs, _)) = heads.first() else {
            return Err(Error::Refused {
                message: "There is no candidate for merging among the refs that you just fetched."
                    .to_owned(),
                diagnostics: Vec::new(),
            });
        };
        if heads.len() > 1 {
            return Err(Error::Unsupported {
                feature: "pulling several heads",
                detail: "FETCH_HEAD".to_owned(),
            });
        }
        let hex = theirs.to_hex();
        if rebase == Some(Rebase::True) {
            return Ok(PullOutcome::Rebased(
                self.rebase(&RebaseOptions::new(hex.as_str()))?,
            ));
        }
        let into = branch.as_deref().unwrap_or("HEAD");
        let mut title = core::merge_title(&config, &heads, into);
        title.push('\n');
        let mut merge = MergeOptions::new().message(title);
        if let Some(f) = fast_forward {
            merge = merge.fast_forward(f);
        }
        Ok(PullOutcome::Merged(self.merge(hex.as_bytes(), &merge)?))
    }
}
