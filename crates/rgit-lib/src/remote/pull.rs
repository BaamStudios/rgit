// SPDX-License-Identifier: MIT
//! `Repository::pull` (`git pull`): a fetch, then the merge or rebase of
//! what `FETCH_HEAD` marks for merging, with the settings
//! `rgit_porcelain::pull` reads for `rgit pull` too.

use std::sync::{Arc, Mutex};

use rgit_hash::ObjectId;
use rgit_porcelain::messages::pull as msg;
use rgit_porcelain::pull::{self as core, Rebase};

use super::{FetchOptions, Messages, Meters, Progress, SharedCredentials, Transfer};
use crate::{
    Error, FastForward, MergeOptions, MergeOutcome, RebaseCallbacks, RebaseOptions, RebaseOutcome,
    RebaseTodo, Repository, Result, StashApplyOptions, StashOptions, StashOutcome,
};

/// Edits the todo list of an interactive rebase
/// ([`PullOptions::interactive`]): it gets the list the rebase would
/// work through and returns the one to use.
pub type TodoEditor = Arc<dyn Fn(RebaseTodo) -> Result<RebaseTodo> + Send + Sync>;

/// How a rebasing pull rebases ([`PullOptions::rebase_mode`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PullRebase {
    /// Merge instead (`--no-rebase`, `pull.rebase=false`).
    No,
    /// Rebase the local commits (`--rebase`, `pull.rebase=true`).
    Yes,
    /// Rebase keeping local merges (`--rebase=merges`).
    Merges,
    /// Rebase interactively (`--rebase=interactive`); needs a
    /// [`PullOptions::interactive`] todo editor.
    Interactive,
}

#[derive(Clone)]
struct Interactive {
    todo: TodoEditor,
    callbacks: RebaseCallbacks,
}

impl std::fmt::Debug for Interactive {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Interactive")
            .field("callbacks", &self.callbacks)
            .finish_non_exhaustive()
    }
}

/// How [`Repository::pull`] integrates what it fetched.
///
/// ```
/// let options = rgit::PullOptions::new().rebase(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct PullOptions {
    refspecs: Vec<String>,
    rebase: Option<Rebase>,
    fast_forward: Option<FastForward>,
    autostash: Option<bool>,
    interactive: Option<Interactive>,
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
    /// (`git pull <remote> <refspec>`); may be given several times: the
    /// heads are then merged together (an octopus merge,
    /// [`Repository::merge_heads`]).
    #[must_use]
    pub fn refspec(mut self, refspec: impl Into<String>) -> PullOptions {
        self.refspecs.push(refspec.into());
        self
    }

    /// Rebase (`--rebase`) or merge (`--no-rebase`) instead of what the
    /// configuration says.
    #[must_use]
    pub fn rebase(mut self, rebase: bool) -> PullOptions {
        self.rebase = Some(if rebase { Rebase::True } else { Rebase::False });
        self
    }

    /// How to rebase (`--rebase=<mode>`) instead of what the
    /// configuration says; [`PullRebase::Merges`] keeps local merges
    /// ([`RebaseOptions::rebase_merges`]), [`PullRebase::Interactive`]
    /// asks the [`PullOptions::interactive`] editor for the todo list.
    ///
    /// ```
    /// let options = rgit::PullOptions::new().rebase_mode(rgit::PullRebase::Merges);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn rebase_mode(mut self, mode: PullRebase) -> PullOptions {
        self.rebase = Some(match mode {
            PullRebase::No => Rebase::False,
            PullRebase::Yes => Rebase::True,
            PullRebase::Merges => Rebase::Merges,
            PullRebase::Interactive => Rebase::Interactive,
        });
        self
    }

    /// The editor of an interactive rebase (`--rebase=interactive`, also
    /// when `pull.rebase=interactive` is configured): `todo` gets the
    /// todo list ([`Repository::rebase_todo`]) and returns the one to
    /// work through; `callbacks` edits messages and runs `exec`
    /// commands. Without it an interactive pull is
    /// [`Error::InvalidArgument`]: the library never starts an editor.
    ///
    /// ```
    /// let options = rgit::PullOptions::new()
    ///     .rebase_mode(rgit::PullRebase::Interactive)
    ///     .interactive(
    ///         std::sync::Arc::new(|todo: rgit::RebaseTodo| Ok(todo)),
    ///         rgit::RebaseCallbacks::new(),
    ///     );
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn interactive(mut self, todo: TodoEditor, callbacks: RebaseCallbacks) -> PullOptions {
        self.interactive = Some(Interactive { todo, callbacks });
        self
    }

    /// Stash local changes before the merge or rebase and apply them
    /// again afterwards (`--autostash`); default `pull.autostash`, else
    /// `rebase.autostash` for a rebase and `merge.autostash` for a merge.
    /// The stash is an entry of the stash list while the pull runs; when
    /// it cannot be applied cleanly (or the merge or rebase stops on a
    /// conflict) it stays there and the diagnostics say so.
    ///
    /// ```
    /// let options = rgit::PullOptions::new().rebase(true).autostash(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn autostash(mut self, autostash: bool) -> PullOptions {
        self.autostash = Some(autostash);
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
    /// The branch was unborn: it now starts at the fetched commit, which
    /// is checked out (staged new files stay).
    Started(ObjectId),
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
    /// git writes ("Merge branch 'main' of \<url\>"); several heads are
    /// merged together, an unborn branch starts at the fetched commit
    /// ([`PullOutcome::Started`]). With [`PullOptions::autostash`] local
    /// changes are stashed around it.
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
    /// nothing), for several heads to rebase onto, fast-forward to or
    /// pull into an unborn branch, and for a rebasing pull into an unborn
    /// branch with staged files; [`Error::InvalidArgument`] for an
    /// interactive rebase without [`PullOptions::interactive`];
    /// [`Error::Config`] for invalid `pull.rebase` / `pull.ff` values.
    pub fn pull(&self, remote: &str, options: PullOptions) -> Result<PullOutcome> {
        self.require_work_dir()?;
        let config = self.fresh_config()?;
        let branch = self.current_branch(&self.refs);
        let mut rebase = match options.rebase {
            Some(r) => Some(r),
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
        let rebasing = matches!(
            rebase,
            Some(Rebase::True | Rebase::Merges | Rebase::Interactive)
        );
        if rebase == Some(Rebase::Interactive) && options.interactive.is_none() {
            return Err(Error::InvalidArgument {
                argument: "pull.rebase=interactive".to_owned(),
                message: "an interactive rebase needs a todo editor (PullOptions::interactive)"
                    .to_owned(),
            });
        }
        let orig_head = self.head()?.id();
        if rebasing && orig_head.is_none() && !self.read_index()?.entries().is_empty() {
            return Err(Error::Refused {
                message: msg::UNBORN_WITH_STAGED.to_owned(),
                diagnostics: Vec::new(),
            });
        }
        let autostash = options.autostash.unwrap_or_else(|| {
            let flag = |key: &str| config.bool(key).ok().flatten();
            flag("pull.autostash")
                .or_else(|| {
                    flag(if rebasing {
                        "rebase.autostash"
                    } else {
                        "merge.autostash"
                    })
                })
                .unwrap_or(false)
        });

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
        let refused = |message: &str| Error::Refused {
            message: message.to_owned(),
            diagnostics: Vec::new(),
        };
        let Some(&(theirs, _)) = heads.first() else {
            return Err(refused(
                "There is no candidate for merging among the refs that you just fetched.",
            ));
        };
        if orig_head.is_none() {
            if heads.len() > 1 {
                return Err(refused(msg::MULTIPLE_INTO_EMPTY));
            }
            return self.pull_into_void(theirs, branch.as_deref());
        }
        if heads.len() > 1 {
            if rebasing {
                return Err(refused(msg::REBASE_MULTIPLE));
            }
            if fast_forward == Some(FastForward::Only) {
                return Err(refused(msg::FF_MULTIPLE));
            }
        }

        let stashed = if autostash {
            self.stash_push(StashOptions::new().message(msg::AUTOSTASH))?
        } else {
            None
        };
        let result = self.integrate(rebase, fast_forward, &options, &config, &heads, &branch);
        if stashed.is_some() {
            self.pull_apply_autostash(&result);
        }
        result
    }

    /// The merge or rebase of a pull.
    fn integrate(
        &self,
        rebase: Option<Rebase>,
        fast_forward: Option<FastForward>,
        options: &PullOptions,
        config: &rgit_config::ConfigSet,
        heads: &[(ObjectId, &str)],
        branch: &Option<String>,
    ) -> Result<PullOutcome> {
        let hex = heads[0].0.to_hex();
        match rebase {
            Some(Rebase::True | Rebase::Merges | Rebase::Interactive) => {
                let mut ropts = RebaseOptions::new(hex.as_str());
                if rebase == Some(Rebase::Merges) {
                    ropts = ropts.rebase_merges(false);
                }
                if let (Some(Rebase::Interactive), Some(i)) = (rebase, &options.interactive) {
                    let todo = (i.todo)(self.rebase_todo(&ropts)?)?;
                    ropts = ropts.todo(todo).callbacks(i.callbacks.clone());
                }
                Ok(PullOutcome::Rebased(self.rebase(&ropts)?))
            }
            _ => {
                let into = branch.as_deref().unwrap_or("HEAD");
                let mut title = core::merge_title(config, heads, into);
                title.push('\n');
                let mut merge = MergeOptions::new().message(title);
                if let Some(f) = fast_forward {
                    merge = merge.fast_forward(f);
                }
                if heads.len() == 1 {
                    return Ok(PullOutcome::Merged(self.merge(hex.as_bytes(), &merge)?));
                }
                let revs: Vec<String> = heads.iter().map(|(id, _)| id.to_hex()).collect();
                Ok(PullOutcome::Merged(self.merge_heads(&revs, &merge)?))
            }
        }
    }

    /// Apply the automatic stash of a pull again, unless the pull stopped
    /// (then it stays in the stash list). When the changes are not back
    /// cleanly, a warning in the diagnostics says where they are.
    fn pull_apply_autostash(&self, result: &Result<PullOutcome>) {
        let stopped = match result {
            Ok(PullOutcome::Merged(MergeOutcome::Conflicts { .. })) => true,
            Ok(PullOutcome::Rebased(
                RebaseOutcome::Stopped { .. } | RebaseOutcome::Conflicts { .. },
            )) => true,
            Ok(_) => false,
            Err(_) => true,
        };
        let text = if stopped {
            msg::AUTOSTASH_PENDING.to_owned()
        } else {
            match self.stash_pop(0, StashApplyOptions::new()) {
                Ok(StashOutcome::Applied) => return,
                Ok(_) => msg::AUTOSTASH_APPLIED_WITH_CONFLICTS.to_owned(),
                Err(e) => format!("{e}\n{}", msg::AUTOSTASH_PENDING),
            }
        };
        self.push_diagnostics(std::iter::once(crate::Diagnostic {
            level: crate::Level::Warning,
            text,
        }));
    }

    /// A pull into an unborn branch: check `commit` out from the empty
    /// tree (staged new files stay, nothing is overwritten) and start the
    /// branch there.
    fn pull_into_void(&self, fetched: ObjectId, branch: Option<&str>) -> Result<PullOutcome> {
        let commit = self.rev_parse(format!("{fetched}^{{commit}}"))?;
        let tree = self.tree_of_commit(&commit)?;
        let top = self.require_work_dir()?.to_path_buf();
        let empty = ObjectId::empty_tree(self.object_format());
        self.move_index(
            &top,
            empty,
            (tree, commit, branch.map(|b| format!("refs/heads/{b}"))),
            false,
        )?;
        let store = self.ref_store()?;
        self.run_updates(
            &store,
            vec![rgit_refs::RefUpdate::create("HEAD", commit).message(msg::REFLOG_INITIAL)],
            &[],
        )?;
        Ok(PullOutcome::Started(commit))
    }
}
