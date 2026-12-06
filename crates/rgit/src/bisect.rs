// SPDX-License-Identifier: MIT
//! Bisecting (`git bisect`, #731): finding the commit that introduced a
//! change by marking commits as new (`bad`) or old (`good`).
//!
//! The state lives where git keeps it (`BISECT_START`, `BISECT_LOG`,
//! `BISECT_TERMS`, `refs/bisect/...`), so a bisection started here can be
//! continued with `git bisect` and the other way round. By default the
//! library does not check out the commits to test (like `git bisect start
//! --no-checkout`): `BISECT_HEAD` names the commit to test, and the caller
//! tests it however it likes (a build in a separate work tree, a lookup in
//! the objects). [`BisectOptions::checkout`] checks them out instead.

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_porcelain::bisect::{self as core, History, State, Step, Terms};
use rgit_porcelain::messages::bisect as msg;

use crate::{Error, LogOptions, Repository, Result, SwitchOptions};

/// How to start a bisection ([`Repository::bisect_start`]).
///
/// ```
/// let options = rgit::BisectOptions::new().bad("HEAD").good("v1.0");
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct BisectOptions {
    bad: Option<BString>,
    good: Vec<BString>,
    terms: Option<(String, String)>,
    checkout: bool,
    first_parent: bool,
}

impl BisectOptions {
    /// No marks yet, the terms `bad` and `good`, no checkout.
    #[must_use]
    pub fn new() -> BisectOptions {
        BisectOptions::default()
    }

    /// The commit known to be new (`bad`).
    #[must_use]
    pub fn bad(mut self, rev: impl AsRef<[u8]>) -> BisectOptions {
        self.bad = Some(rev.as_ref().into());
        self
    }

    /// A commit known to be old (`good`); several calls add more.
    #[must_use]
    pub fn good(mut self, rev: impl AsRef<[u8]>) -> BisectOptions {
        self.good.push(rev.as_ref().into());
        self
    }

    /// Other terms for new and old (`--term-new`, `--term-old`), e.g.
    /// `fast` and `slow`.
    #[must_use]
    pub fn terms(mut self, new: impl Into<String>, old: impl Into<String>) -> BisectOptions {
        self.terms = Some((new.into(), old.into()));
        self
    }

    /// Check out each commit to test (detaching `HEAD`), as `git bisect`
    /// does without `--no-checkout`. Default `false`: only `BISECT_HEAD`
    /// moves.
    #[must_use]
    pub fn checkout(mut self, checkout: bool) -> BisectOptions {
        self.checkout = checkout;
        self
    }

    /// `--first-parent`: follow only the first parent of merges.
    #[must_use]
    pub fn first_parent(mut self, first_parent: bool) -> BisectOptions {
        self.first_parent = first_parent;
        self
    }
}

/// A mark of [`Repository::bisect_mark`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum BisectMark {
    /// The commit has the property (`bad`, `new` or the new term).
    New,
    /// The commit does not have it (`good`, `old` or the old term).
    Old,
    /// The commit cannot be tested (`skip`).
    Skip,
}

/// Where a bisection stands after a call.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum BisectStep {
    /// More marks are needed; git's status line ("status: waiting for
    /// both 'good' and 'bad' commits").
    Waiting {
        /// The status line.
        status: String,
    },
    /// Test `commit` next (`BISECT_HEAD`, or `HEAD` when checking out).
    Test {
        /// The commit to test.
        commit: ObjectId,
        /// Revisions left to test after this one.
        remaining: usize,
        /// Roughly how many steps are left.
        steps: usize,
    },
    /// A merge base of the new commit and the old ones must be tested
    /// first.
    MergeBase {
        /// The merge base to test.
        commit: ObjectId,
    },
    /// The first new commit was found.
    Found {
        /// The first new commit.
        commit: ObjectId,
    },
    /// Only skipped commits are left; the first new commit is one of
    /// them.
    OnlySkipped {
        /// The candidates, best first.
        candidates: Vec<ObjectId>,
    },
}

impl From<core::Error> for Error {
    fn from(e: core::Error) -> Error {
        match e {
            core::Error::Term(message) => Error::InvalidArgument {
                argument: String::new(),
                message,
            },
            core::Error::Write(m) | core::Error::Refs(m) => Error::Refused {
                message: m,
                diagnostics: Vec::new(),
            },
        }
    }
}

/// The history as the bisection asks for it.
struct Hist<'r>(&'r Repository);

impl History for Hist<'_> {
    type Error = Error;

    fn walk(
        &mut self,
        bad: &ObjectId,
        goods: &[ObjectId],
        first_parent: bool,
        paths: &[String],
    ) -> Result<Vec<(ObjectId, Vec<ObjectId>)>> {
        if !paths.is_empty() {
            return Err(Error::Unsupported {
                feature: "bisecting with paths",
                detail: paths.join(" "),
            });
        }
        let mut log = LogOptions::new()
            .rev(bad.to_hex())
            .first_parent(first_parent);
        for g in goods {
            log = log.rev(format!("^{}", g.to_hex()));
        }
        self.0
            .log(log)?
            .map(|c| c.map(|c| (c.id, c.parents)))
            .collect()
    }

    fn merge_bases(&mut self, one: &ObjectId, others: &[ObjectId]) -> Result<Vec<ObjectId>> {
        self.0.merge_bases(one, others)
    }

    fn is_ancestor(&mut self, ancestor: &ObjectId, descendant: &ObjectId) -> bool {
        self.0.is_ancestor(ancestor, descendant).unwrap_or(false)
    }

    fn subject(&mut self, id: &ObjectId) -> String {
        self.0
            .read_kind(id, rgit_object::ObjectKind::Commit)
            .map(|raw| core::log_subject(&raw))
            .unwrap_or_default()
    }
}

impl Repository {
    fn bisect_state(&self) -> State<'_> {
        State::new(self.git_dir().to_path_buf(), &self.repo.refs, &self.refs)
    }

    /// The commit `rev` names (tags peeled).
    fn bisect_commit(&self, rev: &[u8]) -> Result<ObjectId> {
        self.rev_parse([rev, b"^{commit}".as_slice()].concat())
    }

    /// Starts a bisection, as `git bisect start [<bad> [<good>...]]`
    /// does: an earlier one is ended first, `BISECT_START` records where
    /// `HEAD` is, the marks given are recorded, and with both kinds of
    /// marks the first commit to test is chosen.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let mut step = repo.bisect_start(&rgit::BisectOptions::new().bad("HEAD").good("v1.0"))?;
    /// while let rgit::BisectStep::Test { commit, .. } | rgit::BisectStep::MergeBase { commit } = step {
    ///     let broken = commit.to_hex().ends_with('0'); // test the commit here
    ///     let mark = if broken { rgit::BisectMark::New } else { rgit::BisectMark::Old };
    ///     step = repo.bisect_mark(mark, &[commit.to_hex()])?;
    /// }
    /// println!("{step:?}");
    /// repo.bisect_reset()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::RevisionNotFound`] / [`Error::Revision`] for a mark that
    /// names no commit, [`Error::InvalidArgument`] for terms git refuses,
    /// [`Error::Refused`] when the marks contradict each other (a commit
    /// both new and old, old commits that are not ancestors of the new
    /// one, a new merge base) or nothing is left to test; errors of
    /// [`Repository::switch`] when checking out.
    pub fn bisect_start(&self, options: &BisectOptions) -> Result<BisectStep> {
        let state = self.bisect_state();
        let hash = self.object_format();
        let checkout = options.checkout && !self.is_bare();
        if let Some(old) = state.read("BISECT_START").filter(|s| !s.is_empty()) {
            if !state.no_checkout() && checkout {
                self.bisect_switch(old.trim_end_matches('\n'))?;
            }
            state.clean_state(hash);
        }
        let mut revs = Vec::new();
        let mut args: Vec<String> = Vec::new();
        if !checkout {
            args.push("--no-checkout".into());
        }
        if options.first_parent {
            args.push("--first-parent".into());
        }
        let terms = match &options.terms {
            Some((new, old)) => {
                args.push(format!("--term-new={new}"));
                args.push(format!("--term-old={old}"));
                Terms {
                    new: new.clone(),
                    old: old.clone(),
                }
            }
            None => Terms::default(),
        };
        if let Some(bad) = &options.bad {
            revs.push(self.bisect_commit(bad)?);
            args.push(crate::refs::backend_name(bad).into_owned());
            for g in &options.good {
                revs.push(self.bisect_commit(g)?);
                args.push(crate::refs::backend_name(g).into_owned());
            }
        } else if let Some(g) = options.good.first() {
            return Err(Error::InvalidArgument {
                argument: String::from_utf8_lossy(g).into_owned(),
                message: "a good commit needs a bad one".into(),
            });
        }
        let head_id = self.repo.refs.resolve("HEAD");
        let start_head = match self.repo.refs.head_target() {
            Some(t) => t.strip_prefix("refs/heads/").unwrap_or(&t).to_string(),
            None => match head_id {
                Some(id) => id.to_hex(),
                None => return Err(refused(msg::BAD_HEAD)),
            },
        };
        let start = core::Start {
            terms: terms.clone(),
            terms_given: options.terms.is_some(),
            no_checkout: !checkout,
            first_parent: options.first_parent,
            reset_when_found: None,
            names: &[],
        };
        let quoted: String = args
            .iter()
            .map(|a| format!(" {}", core::sq_quote(a)))
            .collect();
        let mut hist = Hist(self);
        let begun = state.begin(&start, &start_head, head_id, &revs, &quoted, &mut |id| {
            hist.subject(id)
        });
        if let Err(e) = begun {
            state.clean_state(hash);
            return Err(e.into());
        }
        let next = state.auto_next(&terms, &mut Hist(self))?;
        self.bisect_go(&state, &terms, next.step)
    }

    /// Marks commits, as `git bisect bad|good|skip [<rev>...]` does, and
    /// goes on: the next commit to test, the first new commit, or the
    /// status while marks are missing. Without `revs` the commit under
    /// test is marked (`BISECT_HEAD`, or `HEAD` when checking out); `Skip`
    /// also takes ranges (`a..b`).
    ///
    /// # Errors
    /// [`Error::Refused`] without a bisection in progress or as
    /// [`Repository::bisect_start`]; [`Error::InvalidArgument`] for more
    /// than one new commit; the revision errors of
    /// [`Repository::rev_parse`].
    pub fn bisect_mark<R: AsRef<[u8]>>(&self, mark: BisectMark, revs: &[R]) -> Result<BisectStep> {
        let state = self.bisect_state();
        if !state.is_bisecting() {
            return Err(refused(msg_need_start()));
        }
        let terms = match state.read_terms() {
            Some(t) => t,
            None => {
                let t = Terms::default();
                if mark != BisectMark::Skip {
                    state.write_terms(&t)?;
                }
                t
            }
        };
        let word = match mark {
            BisectMark::New => terms.new.clone(),
            BisectMark::Old => terms.old.clone(),
            BisectMark::Skip => "skip".to_owned(),
        };
        if mark == BisectMark::New && revs.len() > 1 {
            return Err(Error::InvalidArgument {
                argument: word.clone(),
                message: format!("'git bisect {word}' can take only one argument."),
            });
        }
        let mut ids = Vec::new();
        if revs.is_empty() {
            let head = if state.no_checkout() {
                "BISECT_HEAD"
            } else {
                "HEAD"
            };
            ids.push(self.bisect_commit(head.as_bytes())?);
        }
        for r in revs {
            let r = r.as_ref();
            if mark == BisectMark::Skip && r.windows(2).any(|w| w == b"..") {
                for c in self.log(LogOptions::new().rev(r))? {
                    ids.push(c?.id);
                }
                continue;
            }
            ids.push(self.bisect_commit(r)?);
        }
        state.mark(&terms, &word, &ids, None, &mut Hist(self))?;
        let next = state.auto_next(&terms, &mut Hist(self))?;
        self.bisect_go(&state, &terms, next.step)
    }

    /// The next step without a new mark (`git bisect next`).
    ///
    /// # Errors
    /// As [`Repository::bisect_mark`].
    pub fn bisect_next(&self) -> Result<BisectStep> {
        let state = self.bisect_state();
        if !state.is_bisecting() {
            return Err(refused(msg_need_start()));
        }
        let terms = state.terms();
        let next = state.auto_next(&terms, &mut Hist(self))?;
        self.bisect_go(&state, &terms, next.step)
    }

    /// Ends the bisection (`git bisect reset`): when it checked out
    /// commits, `HEAD` goes back to the branch or commit it started on;
    /// the state is removed. Without a bisection nothing happens.
    ///
    /// # Errors
    /// Errors of [`Repository::switch`] going back.
    pub fn bisect_reset(&self) -> Result<()> {
        let state = self.bisect_state();
        let Some(start) = state.read("BISECT_START").filter(|s| !s.is_empty()) else {
            state.clean_state(self.object_format());
            return Ok(());
        };
        if !state.no_checkout() && !self.is_bare() {
            self.bisect_switch(start.trim_end_matches('\n'))?;
        }
        state.clean_state(self.object_format());
        Ok(())
    }

    /// The new and old terms of the bisection in progress (`git bisect
    /// terms`), `None` without one.
    #[must_use]
    pub fn bisect_terms(&self) -> Option<(String, String)> {
        let state = self.bisect_state();
        if !state.is_bisecting() {
            return None;
        }
        let t = state.terms();
        Some((t.new, t.old))
    }

    /// Goes back to `target` (a branch name or a commit id).
    fn bisect_switch(&self, target: &str) -> Result<()> {
        let branch = format!("refs/heads/{target}");
        let options = if self.repo.refs.resolve(&branch).is_some() {
            SwitchOptions::branch(target)
        } else {
            SwitchOptions::detach(target)
        };
        self.switch(options.ignore_other_worktrees(true))
            .map(|_| ())
    }

    /// Carries out `step`: checks out the commit to test when the
    /// bisection does, logs the first new commit.
    fn bisect_go(&self, state: &State<'_>, terms: &Terms, step: Step) -> Result<BisectStep> {
        let test = |commit: ObjectId| -> Result<()> {
            if state.no_checkout() {
                state.write_pseudo_ref("BISECT_HEAD", &commit)?;
            } else {
                self.switch(SwitchOptions::detach(commit.to_hex()))?;
            }
            Ok(())
        };
        Ok(match step {
            Step::Idle => BisectStep::Waiting {
                status: String::new(),
            },
            Step::Waiting(status) => BisectStep::Waiting { status },
            Step::Test {
                id,
                remaining,
                steps,
            } => {
                test(id)?;
                BisectStep::Test {
                    commit: id,
                    remaining: usize::try_from(remaining).unwrap_or(0),
                    steps,
                }
            }
            Step::MergeBase(id) => {
                test(id)?;
                BisectStep::MergeBase { commit: id }
            }
            Step::Found(id) => {
                let subject = Hist(self).subject(&id);
                state.log_found(terms, &id, &subject)?;
                BisectStep::Found { commit: id }
            }
            Step::OnlySkipped(candidates) => BisectStep::OnlySkipped { candidates },
            Step::BothOldAndNew(id) => {
                return Err(refused(msg::both_good_and_bad(
                    &id.to_hex(),
                    &terms.old,
                    &terms.new,
                )));
            }
            Step::NotAncestors => return Err(refused(msg::not_ancestors(&terms.old, &terms.new))),
            Step::MergeBaseIsNew { base, goods } => {
                return Err(refused(msg::merge_base_is_bad(
                    &base.to_hex(),
                    &terms.new,
                    &terms.old,
                    &goods,
                )));
            }
            Step::NoTestable => return Err(refused(msg::NO_TESTABLE)),
        })
    }
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused {
        message: message.into(),
        diagnostics: Vec::new(),
    }
}

fn msg_need_start() -> &'static str {
    "You need to start by \"git bisect start\""
}
