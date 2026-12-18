// SPDX-License-Identifier: MIT
//! The state machine of `git bisect` (#731), shared by the command line
//! and the library: the state files in the (per-worktree) git directory
//! (`BISECT_START`, `BISECT_TERMS`, `BISECT_LOG`, `BISECT_NAMES`,
//! `BISECT_EXPECTED_REV`, `BISECT_HEAD`, ...), the marks below
//! `refs/bisect/`, and the choice of the next commit to test with the
//! merge base checks (git-bisect-lk2009.adoc, "Checking merge bases") and
//! the skip algorithm.
//!
//! Checking out the commit to test, running `git log` / `git show` and
//! printing stay with the caller: [`State::next`] says what to do, and the
//! messages of the outcomes are in [`crate::messages::bisect`].

use std::path::{Path, PathBuf};

use rgit_hash::ObjectId;
use rgit_refs::files::FilesStore;
use rgit_refs::{NoHooks, RefUpdate, Transaction};
use rgit_revwalk::bisect;

use crate::messages::bisect as msg;
use crate::refs::Refs;

/// The words `git bisect` takes as commands, which cannot be terms.
pub const BUILTINS: &[&str] = &[
    "help",
    "start",
    "skip",
    "next",
    "reset",
    "visualize",
    "view",
    "replay",
    "log",
    "run",
    "terms",
];

/// The two terms: `new` (default `bad`) and `old` (default `good`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Terms {
    /// The term of the commits with the property (`bad`, `new`).
    pub new: String,
    /// The term of the commits without it (`good`, `old`).
    pub old: String,
}

impl Default for Terms {
    fn default() -> Self {
        Terms {
            new: "bad".into(),
            old: "good".into(),
        }
    }
}

impl Terms {
    /// `new` and `old`.
    pub fn new_old() -> Terms {
        Terms {
            new: "new".into(),
            old: "old".into(),
        }
    }

    /// The terms of the bisection in the (per-worktree) git directory
    /// `git_dir` (`BISECT_TERMS`); `bad`/`good` without one.
    pub fn of(git_dir: &Path) -> Terms {
        let text = std::fs::read_to_string(git_dir.join("BISECT_TERMS"));
        let mut lines = text.as_deref().unwrap_or("").lines();
        match (lines.next(), lines.next()) {
            (Some(new), Some(old)) => Terms {
                new: new.to_string(),
                old: old.to_string(),
            },
            _ => Terms::default(),
        }
    }
}

/// Why a term given to `start` cannot be used (git's message).
///
/// `orig` is `bad` for the new term, `good` for the old one.
///
/// # Errors
/// The message: not a valid reference name component, a command word,
/// or a default term in the other role.
pub fn check_term(term: &str, orig: &str) -> Result<(), String> {
    let full = format!("refs/bisect/{term}");
    if rgit_refs::name::check_refname_format(full.as_bytes(), Default::default()).is_err() {
        return Err(msg::not_a_valid_term(term));
    }
    if BUILTINS.contains(&term) {
        return Err(msg::builtin_as_term(term));
    }
    let changes = match orig {
        "bad" => term == "good" || term == "old",
        _ => term == "bad" || term == "new",
    };
    if changes {
        return Err(msg::change_meaning(term));
    }
    Ok(())
}

/// A failure of a bisect step.
#[derive(Debug)]
pub enum Error {
    /// A state file could not be written (git's message).
    Write(String),
    /// A reference could not be updated.
    Refs(String),
    /// A term given to `start` cannot be used (git's message).
    Term(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Write(m) | Error::Refs(m) | Error::Term(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for Error {}

/// What the bisection needs to know about the history.
pub trait History {
    /// The error of the caller.
    type Error: From<Error>;

    /// The candidates of `rev-list [--first-parent] <bad> ^<good>... --
    /// <paths>` as `rev-list --bisect` counts them
    /// ([`rgit_revwalk::bisect::from_walk`]: with paths also the commits
    /// history simplification hid, which do not count).
    ///
    /// # Errors
    /// As the walk fails.
    fn walk(
        &mut self,
        bad: &ObjectId,
        goods: &[ObjectId],
        first_parent: bool,
        paths: &[String],
    ) -> Result<Vec<bisect::Candidate>, Self::Error>;

    /// Commits a `skip <A>..<B>` of this command carries into the walk as
    /// further old ones (the bottoms of ranges without commits). A bottom that
    /// reaches the new commit ends the bisection with the "both" error.
    fn carried(&self) -> &[ObjectId] {
        &[]
    }

    /// The merge bases of `one` and `others`.
    ///
    /// # Errors
    /// When the history cannot be read.
    fn merge_bases(
        &mut self,
        one: &ObjectId,
        others: &[ObjectId],
    ) -> Result<Vec<ObjectId>, Self::Error>;

    /// Whether `ancestor` is reachable from `descendant`.
    fn is_ancestor(&mut self, ancestor: &ObjectId, descendant: &ObjectId) -> bool;

    /// The subject of commit `id` (for the log).
    fn subject(&mut self, id: &ObjectId) -> String;
}

/// What [`State::next`] decided.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Nothing to do (no new commit marked, or no best commit).
    Idle,
    /// Not both kinds of marks yet: the status line (logged already).
    Waiting(String),
    /// Test `id` (`BISECT_EXPECTED_REV` written): `remaining` revisions
    /// are left after it, roughly `steps` steps.
    Test {
        /// The commit to test.
        id: ObjectId,
        /// Revisions left to test after this one.
        remaining: i64,
        /// Roughly how many steps are left.
        steps: usize,
    },
    /// A merge base of the new commit and the old ones must be tested
    /// first (`BISECT_EXPECTED_REV` written).
    MergeBase(ObjectId),
    /// The first new commit (to be logged with [`State::log_found`]).
    Found(ObjectId),
    /// Only skipped commits are left (logged already): sorted by
    /// distance.
    OnlySkipped(Vec<ObjectId>),
    /// The new commit is also marked old (git: printed on standard
    /// output, exit 1).
    BothOldAndNew(ObjectId),
    /// Some old commits are not ancestors of the new one (exit 1).
    NotAncestors,
    /// A merge base is new: the change is on the other side (exit 3).
    MergeBaseIsNew {
        /// The merge base.
        base: ObjectId,
        /// The old commits, comma-separated.
        goods: String,
    },
    /// Nothing to test (bad paths; exit 4).
    NoTestable,
}

/// What [`State::next`] returns: warnings to print first (whole lines
/// after `warning: `), then the step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Next {
    /// The merge bases that were skipped.
    pub warnings: Vec<String>,
    /// The decision.
    pub step: Step,
}

/// The index into `m` candidates that the skip algorithm takes: a
/// pseudo-random number `p` in [0, 32768) from the classic `rand()`
/// linear congruential step seeded with `m`, biased towards 0 by its
/// square root (git-bisect-lk2009.adoc, "Skip algorithm"). The scaling
/// was matched against the `git` binary on many generated histories:
/// `m * p / 32768` in integers, then times `sqrt(p / 32768)`.
pub fn skip_index(m: usize) -> usize {
    fn sqrti(v: i32) -> i32 {
        if v == 0 {
            return 0;
        }
        let v = v as f32;
        let mut x = v;
        loop {
            let y = (x + v / x) / 2.0;
            let d = (y - x).abs();
            x = y;
            if d < 0.5 {
                break;
            }
        }
        x as i32
    }
    let count = m as u32;
    let prn = ((count.wrapping_mul(1_103_515_245).wrapping_add(12_345)) / 65_536) % 32_768;
    let (c, p) = (count as i32, prn as i32);
    let idx = (c.wrapping_mul(p) / 32_768).wrapping_mul(sqrti(p)) / sqrti(32_768);
    idx.max(0) as usize
}

/// The revisions of `git bisect visualize`
/// ([`State::visualize_range`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VisualizeRange {
    /// `refs/bisect/<new>`, where the walk starts.
    pub tip: String,
    /// The `refs/bisect/<old>-<id>` refs whose history is left out.
    pub exclude: Vec<String>,
}

/// The state of a bisection in a repository.
pub struct State<'a> {
    /// The per-worktree git directory (absolute).
    pub git_dir: PathBuf,
    /// The references (read).
    pub refs: &'a Refs,
    /// The reference store (written).
    pub store: &'a FilesStore,
}

impl<'a> State<'a> {
    /// The bisection of the per-worktree git directory `git_dir`.
    pub fn new(git_dir: PathBuf, refs: &'a Refs, store: &'a FilesStore) -> State<'a> {
        State {
            git_dir,
            refs,
            store,
        }
    }

    /// The path of the state file `name`.
    pub fn path(&self, name: &str) -> PathBuf {
        self.git_dir.join(name)
    }

    // `BISECT_HEAD` and `BISECT_EXPECTED_REV` are references, which a
    // reftable repository keeps in its stack; the other names are files.
    /// The content of the state file `name`.
    pub fn read(&self, name: &str) -> Option<String> {
        rgit_refs::read_root_ref_file(&self.git_dir, name)
            .ok()
            .and_then(|b| String::from_utf8(b).ok())
    }

    /// Whether the state file `name` exists.
    pub fn exists(&self, name: &str) -> bool {
        if rgit_refs::is_stack_root_ref(name) {
            return rgit_refs::root_ref_exists(&self.git_dir, name);
        }
        self.path(name).exists()
    }

    /// Writes the state file `name`.
    ///
    /// # Errors
    /// git's message when it cannot be written.
    pub fn write(&self, name: &str, text: &str) -> Result<(), Error> {
        rgit_refs::write_root_ref_file(&self.git_dir, name, text.as_bytes(), self.store.shared())
            .map_err(|e| {
                Error::Write(msg::could_not_write(
                    &self.path(name).display().to_string(),
                    &e.to_string(),
                ))
            })
    }

    /// Removes the state file `name`.
    pub fn remove(&self, name: &str) {
        let _ = rgit_refs::remove_root_ref_file(&self.git_dir, name);
    }

    /// Whether a bisection is in progress (`BISECT_START`).
    pub fn is_bisecting(&self) -> bool {
        self.read("BISECT_START").is_some_and(|s| !s.is_empty())
    }

    /// The terms of this bisection (`BISECT_TERMS`), if written.
    pub fn read_terms(&self) -> Option<Terms> {
        let text = self.read("BISECT_TERMS")?;
        let mut lines = text.lines();
        let new = lines.next()?.to_string();
        let old = lines.next()?.to_string();
        Some(Terms { new, old })
    }

    /// The terms of this bisection, `bad`/`good` by default.
    pub fn terms(&self) -> Terms {
        self.read_terms().unwrap_or_default()
    }

    /// Writes `BISECT_TERMS`.
    ///
    /// # Errors
    /// When it cannot be written.
    pub fn write_terms(&self, terms: &Terms) -> Result<(), Error> {
        self.write("BISECT_TERMS", &format!("{}\n{}\n", terms.new, terms.old))
    }

    /// Appends `text` to `BISECT_LOG`.
    ///
    /// # Errors
    /// When it cannot be written.
    pub fn append_log(&self, text: &str) -> Result<(), Error> {
        use std::io::Write as _;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(self.path("BISECT_LOG"))
            .map_err(|e| Error::Write(e.to_string()))?;
        f.write_all(text.as_bytes())
            .map_err(|e| Error::Write(e.to_string()))
    }

    /// Points the reference `name` at `id`.
    ///
    /// # Errors
    /// When the update fails.
    pub fn update_ref(&self, name: &str, id: &ObjectId) -> Result<(), Error> {
        let mut tx = Transaction::new(self.store);
        tx.push(RefUpdate::update(name, *id, None).no_deref(true))
            .map_err(|e| Error::Refs(e.to_string()))?;
        tx.commit(&mut NoHooks)
            .map_err(|e| Error::Refs(e.to_string()))
    }

    fn delete_ref(&self, name: &str, hash: rgit_hash::HashKind) {
        let mut tx = Transaction::new(self.store);
        if tx
            .push(RefUpdate::delete(name, hash, None).no_deref(true))
            .is_ok()
        {
            let _ = tx.commit(&mut NoHooks);
        }
    }

    /// The refs below `refs/bisect/`.
    pub fn bisect_refs(&self) -> Vec<(String, ObjectId)> {
        self.refs.list("refs/bisect/")
    }

    /// `refs/bisect/<new>`, the `<old>` commits and the skipped ones.
    pub fn marks(&self, terms: &Terms) -> (Option<ObjectId>, Vec<ObjectId>, Vec<ObjectId>) {
        let mut bad = None;
        let mut good = Vec::new();
        let mut skip = Vec::new();
        let new_ref = format!("refs/bisect/{}", terms.new);
        let old_prefix = format!("refs/bisect/{}-", terms.old);
        for (name, id) in self.bisect_refs() {
            if name == new_ref {
                bad = Some(id);
            } else if name.starts_with(&old_prefix) {
                good.push(id);
            } else if name.starts_with("refs/bisect/skip-") {
                skip.push(id);
            }
        }
        (bad, good, skip)
    }

    /// What `git bisect visualize` shows: the history of
    /// `refs/bisect/<new>` without the `<old>` commits and their
    /// ancestors (like git, not limited to the paths of `BISECT_NAMES`;
    /// `log --bisect`). `None` until
    /// both a new and an old commit are marked (git then shows nothing
    /// and exits with 1).
    pub fn visualize_range(&self, terms: &Terms) -> Option<VisualizeRange> {
        let new_ref = format!("refs/bisect/{}", terms.new);
        let old_prefix = format!("refs/bisect/{}-", terms.old);
        let mut tip = None;
        let mut exclude = Vec::new();
        for (name, _) in self.bisect_refs() {
            if name == new_ref {
                tip = Some(name);
            } else if name.starts_with(&old_prefix) {
                exclude.push(name);
            }
        }
        if exclude.is_empty() {
            return None;
        }
        Some(VisualizeRange { tip: tip?, exclude })
    }

    /// Writes the pseudo-reference `name` (`BISECT_EXPECTED_REV`,
    /// `BISECT_HEAD`).
    ///
    /// # Errors
    /// When it cannot be written.
    pub fn write_pseudo_ref(&self, name: &str, id: &ObjectId) -> Result<(), Error> {
        self.write(name, &format!("{}\n", id.to_hex()))
    }

    /// Whether the bisection does not check out (`BISECT_HEAD`).
    pub fn no_checkout(&self) -> bool {
        self.exists("BISECT_HEAD")
    }

    /// Whether only first parents count (`BISECT_FIRST_PARENT`).
    pub fn first_parent(&self) -> bool {
        self.path("BISECT_FIRST_PARENT").exists()
    }

    /// The pathspec of `BISECT_NAMES`.
    pub fn names(&self) -> Vec<String> {
        let text = self.read("BISECT_NAMES").unwrap_or_default();
        split_words(text.trim_end_matches('\n'))
    }

    /// Removes the bisection state (`hash` is the object format).
    pub fn clean_state(&self, hash: rgit_hash::HashKind) {
        for (name, _) in self.bisect_refs() {
            self.delete_ref(&name, hash);
        }
        for f in [
            "BISECT_EXPECTED_REV",
            "BISECT_ANCESTORS_OK",
            "BISECT_LOG",
            "BISECT_TERMS",
            "BISECT_NAMES",
            "BISECT_RUN",
            "BISECT_FIRST_PARENT",
            "BISECT_HEAD",
            "BISECT_RESET_WHEN_FOUND",
            "BISECT_START",
        ] {
            self.remove(f);
        }
    }

    /// Records a new bisection (after an earlier one was ended): where it
    /// started (`start_head`: the branch or the commit of `HEAD`),
    /// `BISECT_HEAD` without checkout (`head` is `HEAD`'s commit), the
    /// pathspec, the options, the terms (written when given or with
    /// marks), and the marks `revs` (the first new, the others old); the
    /// log gets the marks and `git bisect start <args>` (`args` quoted).
    ///
    /// # Errors
    /// A file or a reference that cannot be written, and git's message
    /// for terms it refuses ([`Error::Term`]).
    #[allow(clippy::too_many_arguments)]
    pub fn begin(
        &self,
        start: &Start<'_>,
        start_head: &str,
        head: Option<ObjectId>,
        revs: &[ObjectId],
        quoted_args: &str,
        subject: &mut dyn FnMut(&ObjectId) -> String,
    ) -> Result<(), Error> {
        self.write("BISECT_START", &format!("{start_head}\n"))?;
        if start.no_checkout {
            if let Some(id) = head {
                self.write_pseudo_ref("BISECT_HEAD", &id)?;
            }
        }
        let quoted: Vec<String> = start
            .names
            .iter()
            .map(|n| format!(" {}", sq_quote(n)))
            .collect();
        self.write("BISECT_NAMES", &format!("{}\n", quoted.concat()))?;
        if start.first_parent {
            self.write("BISECT_FIRST_PARENT", "\n")?;
        }
        let terms = &start.terms;
        check_term(&terms.new, "bad").map_err(Error::Term)?;
        check_term(&terms.old, "good").map_err(Error::Term)?;
        if terms.new == terms.old {
            return Err(Error::Term(msg::TWO_TERMS.into()));
        }
        if start.terms_given || !revs.is_empty() {
            self.write_terms(terms)?;
        }
        if let Some(w) = start.reset_when_found {
            self.write("BISECT_RESET_WHEN_FOUND", &format!("{w}\n"))?;
        }
        let mut log = String::new();
        for (n, id) in revs.iter().enumerate() {
            let word = if n == 0 { &terms.new } else { &terms.old };
            let name = if n == 0 {
                format!("refs/bisect/{word}")
            } else {
                format!("refs/bisect/{word}-{}", id.to_hex())
            };
            self.update_ref(&name, id)?;
            log.push_str(&format!("# {word}: [{}] {}\n", id.to_hex(), subject(id)));
        }
        log.push_str("git bisect start");
        log.push_str(quoted_args);
        log.push('\n');
        self.append_log(&log)
    }

    /// Marks the commits `ids` with `word` (a term or `skip`) and logs
    /// them; `names` are how the log names them (`None`: their ids). An
    /// old commit that is not an ancestor of the new one makes the merge
    /// bases be checked again.
    ///
    /// # Errors
    /// A reference or the log that cannot be written.
    pub fn mark<H: History>(
        &self,
        terms: &Terms,
        word: &str,
        ids: &[ObjectId],
        names: Option<&[String]>,
        history: &mut H,
    ) -> Result<(), H::Error> {
        let mut log = String::new();
        if word == "skip"
            && let Some(expected) = self.read("BISECT_EXPECTED_REV")
            && !ids.iter().any(|i| i.to_hex() == expected.trim_end())
        {
            // Skipping a commit other than the one asked for drops the
            // expectation (a bad merge base is then not reported as such).
            self.remove("BISECT_EXPECTED_REV");
        }
        for (i, id) in ids.iter().enumerate() {
            let hex = id.to_hex();
            let shown = names.map_or(hex.as_str(), |n| n[i].as_str());
            let name = if word == terms.new {
                format!("refs/bisect/{word}")
            } else {
                format!("refs/bisect/{word}-{shown}")
            };
            self.update_ref(&name, id)?;
            log.push_str(&format!("# {word}: [{hex}] {}\n", history.subject(id)));
            log.push_str(&format!("git bisect {word} {shown}\n"));
            if names.is_none() && word == terms.old {
                let (bad, _, _) = self.marks(terms);
                if let Some(bad) = bad
                    && !history.is_ancestor(id, &bad)
                {
                    self.remove("BISECT_ANCESTORS_OK");
                }
            }
        }
        Ok(self.append_log(&log)?)
    }

    /// The status line while marks are missing.
    pub fn status_line(terms: &Terms, bad: bool, goods: usize) -> String {
        match (bad, goods) {
            (false, 0) => msg::waiting_both(&terms.old, &terms.new),
            (true, _) => msg::waiting_old(&terms.old, &terms.new),
            (false, n) => msg::waiting_new(&terms.new, n, &terms.old),
        }
    }

    /// After a mark: the next step when both kinds of marks exist, else
    /// the status (also logged).
    ///
    /// # Errors
    /// As [`State::next`].
    pub fn auto_next<H: History>(&self, terms: &Terms, history: &mut H) -> Result<Next, H::Error> {
        let (bad, goods, _) = self.marks(terms);
        if bad.is_none() || goods.is_empty() {
            let st = Self::status_line(terms, bad.is_some(), goods.len());
            self.append_log(&format!("# {st}\n"))?;
            return Ok(Next {
                warnings: Vec::new(),
                step: Step::Waiting(st),
            });
        }
        self.next(terms, history)
    }

    /// Chooses the next commit to test (both kinds of marks exist; else
    /// [`Step::Idle`]): the merge bases first, then
    /// the commit that halves the suspects, avoiding skipped ones.
    ///
    /// # Errors
    /// As the history fails, or a state file cannot be written.
    pub fn next<H: History>(&self, terms: &Terms, history: &mut H) -> Result<Next, H::Error> {
        let mut warnings = Vec::new();
        let (Some(bad), goods, skips) = self.marks(terms) else {
            return Ok(Next {
                warnings,
                step: Step::Idle,
            });
        };
        let done = |warnings, step| Ok(Next { warnings, step });
        if goods.contains(&bad) {
            return done(warnings, Step::BothOldAndNew(bad));
        }
        if !goods.is_empty() && !self.path("BISECT_ANCESTORS_OK").exists() {
            if let Some(step) =
                self.check_merge_bases(&bad, &goods, &skips, history, &mut warnings)?
            {
                return done(warnings, step);
            }
        }
        let first_parent = self.first_parent();
        let names: Vec<String> = self.names().into_iter().filter(|n| n != "--").collect();
        let cands = history.walk(&bad, &goods, first_parent, &names)?;
        // Every commit of the walk (also those that do not count), in
        // walk order: the possible first new commits when only skipped
        // ones are left.
        let ids: Vec<ObjectId> = cands.iter().map(|c| c.id).collect();
        let all = bisect::counted(&cands);
        if all == 0 {
            // The bottom of a `skip` range without commits stands for an
            // old commit; one that reaches the new commit leaves nothing.
            let carried = history.carried().to_vec();
            if carried.iter().any(|c| history.is_ancestor(&bad, c)) {
                return done(warnings, Step::BothOldAndNew(bad));
            }
            if goods.iter().any(|g| history.is_ancestor(&bad, g)) {
                self.remove("BISECT_EXPECTED_REV");
                self.remove("BISECT_ANCESTORS_OK");
                return done(warnings, Step::NotAncestors);
            }
            return done(warnings, Step::NoTestable);
        }
        let skipped = |i: usize| skips.contains(&cands[i].id);
        let any_skipped = (0..cands.len()).any(|i| !cands[i].treesame && skipped(i));
        let (chosen, weight, order) = if !skips.is_empty() {
            // Sorted by distance; the best unless it is skipped, then one
            // of the others, biased towards the better ones.
            let full = bisect::find(&cands, true);
            let order = bisect::sorted(&cands, &full.weights);
            let top = order[0];
            let chosen = if skipped(top) {
                let filtered: Vec<usize> = order.iter().copied().filter(|&i| !skipped(i)).collect();
                if filtered.is_empty() {
                    // Every candidate, the new commit included, is skipped.
                    let sorted: Vec<ObjectId> = order.iter().map(|&i| cands[i].id).collect();
                    let step = self.only_skipped(terms, sorted, &ids, history)?;
                    return done(warnings, step);
                }
                {
                    let i = skip_index(filtered.len());
                    match filtered.get(i) {
                        Some(&c) if cands[c].id != bad => c,
                        Some(_) if i > 0 => filtered[i - 1],
                        _ => filtered[0],
                    }
                }
            } else {
                top
            };
            (chosen, full.weights[top], Some(order))
        } else {
            let found = bisect::find(&cands, false);
            let Some(best) = found.best else {
                return done(warnings, Step::Idle);
            };
            (best, found.weights[best], None)
        };
        let id = cands[chosen].id;
        if id == bad {
            return match order.filter(|_| any_skipped) {
                Some(order) => {
                    let sorted: Vec<ObjectId> = order.iter().map(|&i| cands[i].id).collect();
                    let step = self.only_skipped(terms, sorted, &ids, history)?;
                    done(warnings, step)
                }
                None => done(warnings, Step::Found(bad)),
            };
        }
        self.write_pseudo_ref("BISECT_EXPECTED_REV", &id)?;
        let remaining = all as i64 - weight - 1;
        done(
            warnings,
            Step::Test {
                id,
                remaining,
                steps: bisect::estimate_steps(all),
            },
        )
    }

    /// The merge bases of the new commit and the old ones must be old:
    /// test them first. `None` when they are.
    fn check_merge_bases<H: History>(
        &self,
        bad: &ObjectId,
        goods: &[ObjectId],
        skips: &[ObjectId],
        history: &mut H,
        warnings: &mut Vec<String>,
    ) -> Result<Option<Step>, H::Error> {
        let bases = history.merge_bases(bad, goods)?;
        let good_list = goods
            .iter()
            .map(ObjectId::to_hex)
            .collect::<Vec<_>>()
            .join(",");
        let terms = self.terms();
        for mb in bases {
            if goods.contains(&mb) {
                continue;
            }
            if mb == *bad {
                let expected = self
                    .read("BISECT_EXPECTED_REV")
                    .map(|s| s.trim_end().to_string());
                if expected.as_deref() == Some(bad.to_hex().as_str()) {
                    return Ok(Some(Step::MergeBaseIsNew {
                        base: mb,
                        goods: good_list,
                    }));
                }
                self.remove("BISECT_EXPECTED_REV");
                return Ok(Some(Step::NotAncestors));
            }
            if skips.contains(&mb) {
                warnings.push(msg::skipped_merge_base(
                    &bad.to_hex(),
                    &good_list,
                    &terms.new,
                    &mb.to_hex(),
                ));
                continue;
            }
            self.write_pseudo_ref("BISECT_EXPECTED_REV", &mb)?;
            return Ok(Some(Step::MergeBase(mb)));
        }
        self.write("BISECT_ANCESTORS_OK", "")?;
        // git leaves this marker private to the user.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                self.path("BISECT_ANCESTORS_OK"),
                std::fs::Permissions::from_mode(0o600),
            );
        }
        Ok(None)
    }

    /// Only skipped commits are left between the old and the new ones.
    /// `list` is sorted by distance, `walk` in walk order (for the log).
    fn only_skipped<H: History>(
        &self,
        terms: &Terms,
        list: Vec<ObjectId>,
        walk: &[ObjectId],
        history: &mut H,
    ) -> Result<Step, H::Error> {
        let mut log = format!("{}\n", msg::ONLY_SKIPPED_LOG);
        for id in walk {
            let subject = history.subject(id);
            log.push_str(&msg::possible_first_bad_log(
                &terms.new,
                &id.to_hex(),
                &subject,
            ));
            log.push('\n');
        }
        self.append_log(&log)?;
        Ok(Step::OnlySkipped(list))
    }

    /// Logs the first new commit `id` with its subject.
    ///
    /// # Errors
    /// When the log cannot be written.
    pub fn log_found(&self, terms: &Terms, id: &ObjectId, subject: &str) -> Result<(), Error> {
        self.append_log(&format!(
            "{}\n",
            msg::first_bad_log(&terms.new, &id.to_hex(), subject)
        ))
    }
}

/// What `git bisect start` was given.
#[derive(Debug, Clone, Default)]
pub struct Start<'a> {
    /// The terms.
    pub terms: Terms,
    /// Whether terms were given (`--term-*`).
    pub terms_given: bool,
    /// `--no-checkout` (or a bare repository).
    pub no_checkout: bool,
    /// `--first-parent`.
    pub first_parent: bool,
    /// `--reset-when-found[=original|found]`.
    pub reset_when_found: Option<&'a str>,
    /// The pathspec.
    pub names: &'a [String],
}

/// The arguments of `git bisect start` (as the command line and a
/// replayed log give them), parsed ([`parse_start_args`]).
#[derive(Debug, Clone, Default)]
pub struct StartArgs {
    /// The terms (`--term-new`/`--term-bad`, `--term-old`/`--term-good`).
    pub terms: Terms,
    /// Whether terms were given.
    pub terms_given: bool,
    /// `--no-checkout`.
    pub no_checkout: bool,
    /// `--first-parent`.
    pub first_parent: bool,
    /// `--reset-when-found[=original|found]`.
    pub reset_when_found: Option<String>,
    /// The marks: the first new, the others old.
    pub revs: Vec<ObjectId>,
    /// The pathspec, from the `--` or the first argument that is not a
    /// revision on (empty for a lone such argument, as git ignores it).
    pub names: Vec<String>,
}

/// Why [`parse_start_args`] refused the arguments.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum StartArgError {
    /// An empty term.
    Term(String),
    /// An option `git bisect start` does not know.
    Unrecognized(String),
    /// An argument before `--` that names no commit.
    NotARevision(String),
    /// `--reset-when-found` with a value other than `original` and
    /// `found`.
    ResetWhenFound(String),
    /// `--reset-when-found` with `--no-checkout`.
    ResetWhenFoundNoCheckout,
}

/// Parses the arguments of `git bisect start`; `commit` names the commit
/// an argument names, if any.
///
/// ```
/// use rgit_porcelain::bisect::parse_start_args;
/// let args = ["--no-checkout".to_owned(), "--".to_owned(), "src".to_owned()];
/// let parsed = parse_start_args(&args, |_| None).unwrap();
/// assert!(parsed.no_checkout);
/// assert_eq!(parsed.names, ["--", "src"]);
/// ```
///
/// # Errors
/// [`StartArgError`].
pub fn parse_start_args(
    args: &[String],
    mut commit: impl FnMut(&str) -> Option<ObjectId>,
) -> Result<StartArgs, StartArgError> {
    let mut out = StartArgs::default();
    let has_dashdash = args.iter().any(|a| a == "--");
    let mut names_at: Option<usize> = None;
    let term = |t: &str| {
        if t.is_empty() {
            Err(StartArgError::Term(t.to_owned()))
        } else {
            Ok(t.to_owned())
        }
    };
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        let value = |prefix: &str| a.strip_prefix(prefix).and_then(|r| r.strip_prefix('='));
        if a == "--" {
            names_at = Some(i);
            break;
        } else if a == "--no-checkout" {
            out.no_checkout = true;
        } else if a == "--first-parent" {
            out.first_parent = true;
        } else if a == "--term-good" || a == "--term-old" {
            i += 1;
            out.terms.old = term(args.get(i).map_or("", String::as_str))?;
            out.terms_given = true;
        } else if a == "--term-bad" || a == "--term-new" {
            i += 1;
            out.terms.new = term(args.get(i).map_or("", String::as_str))?;
            out.terms_given = true;
        } else if let Some(v) = value("--term-good").or_else(|| value("--term-old")) {
            out.terms.old = term(v)?;
            out.terms_given = true;
        } else if let Some(v) = value("--term-bad").or_else(|| value("--term-new")) {
            out.terms.new = term(v)?;
            out.terms_given = true;
        } else if a == "--reset-when-found" {
            out.reset_when_found = Some("original".into());
        } else if let Some(v) = value("--reset-when-found") {
            out.reset_when_found = Some(v.to_string());
        } else if a.starts_with("--") {
            return Err(StartArgError::Unrecognized(a.to_owned()));
        } else if let Some(id) = commit(a) {
            out.revs.push(id);
        } else if has_dashdash {
            return Err(StartArgError::NotARevision(a.to_owned()));
        } else {
            names_at = Some(i);
            break;
        }
        i += 1;
    }
    if let Some(w) = &out.reset_when_found {
        if w != "original" && w != "found" {
            return Err(StartArgError::ResetWhenFound(w.clone()));
        }
        if out.no_checkout {
            return Err(StartArgError::ResetWhenFoundNoCheckout);
        }
    }
    // A lone argument after the revisions is not kept as a pathspec.
    if let Some(n) = names_at.filter(|n| args.len() - n > 1) {
        out.names = args[n..].to_vec();
    }
    Ok(out)
}

/// The subject of the raw commit `data` as the bisect log shows it: the
/// first paragraph of the message, lines trimmed and joined by spaces.
pub fn log_subject(data: &[u8]) -> String {
    let text = String::from_utf8_lossy(data);
    let body = text.split_once("\n\n").map(|(_, b)| b).unwrap_or("");
    body.lines()
        .skip_while(|l| l.trim().is_empty())
        .take_while(|l| !l.trim().is_empty())
        .map(str::trim)
        .collect::<Vec<_>>()
        .join(" ")
}

/// Quote `s` for the shell like git's `sq_quote`: `'...'`, with `'` and
/// `!` escaped outside the quotes.
pub fn sq_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\'' | '!' => {
                out.push('\'');
                out.push('\\');
                out.push(c);
                out.push('\'');
            }
            _ => out.push(c),
        }
    }
    out.push('\'');
    out
}

/// The words of `s` if it consists of single-quoted words only (git's
/// `sq_dequote_to_argv`).
pub fn sq_dequote(s: &str) -> Option<Vec<String>> {
    let mut out = Vec::new();
    let mut chars = s.chars().peekable();
    loop {
        while chars.peek().is_some_and(|c| c.is_whitespace()) {
            chars.next();
        }
        let Some(c) = chars.next() else {
            return Some(out);
        };
        if c != '\'' {
            return None;
        }
        let mut word = String::new();
        loop {
            match chars.next() {
                None => return None,
                Some('\'') => match chars.peek() {
                    Some('\\') => {
                        chars.next();
                        let e = chars.next()?;
                        if e != '\'' && e != '!' {
                            return None;
                        }
                        word.push(e);
                        if chars.next() != Some('\'') {
                            return None;
                        }
                    }
                    Some(c) if !c.is_whitespace() => return None,
                    _ => break,
                },
                Some(c) => word.push(c),
            }
        }
        out.push(word);
    }
}

/// Split shell words as `sq_quote` writes them (`'a b' 'c'\''d'`, plain
/// words, backslash escapes).
pub fn split_words(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_word = false;
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '\'' => {
                in_word = true;
                for q in chars.by_ref() {
                    if q == '\'' {
                        break;
                    }
                    cur.push(q);
                }
            }
            '\\' => {
                in_word = true;
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            c if c.is_whitespace() => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            c => {
                in_word = true;
                cur.push(c);
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn skip_indices() {
        assert_eq!(skip_index(0), 0);
        assert_eq!(skip_index(1), 0);
        assert!(skip_index(10) < 10);
    }

    #[test]
    fn words() {
        assert_eq!(split_words(" '--' 'f'"), ["--", "f"]);
        assert_eq!(split_words("'a b' c 'd'\\''e'"), ["a b", "c", "d'e"]);
        assert_eq!(split_words("'x '\\!'= y'"), ["x != y"]);
        assert!(split_words("").is_empty());
    }

    #[test]
    fn dequote() {
        assert_eq!(
            sq_dequote("'a' 'b c'"),
            Some(vec!["a".into(), "b c".into()])
        );
        assert_eq!(sq_dequote("'d'\\''e'"), Some(vec!["d'e".into()]));
        assert_eq!(sq_dequote("t7 t1"), None);
        assert_eq!(sq_dequote(""), Some(vec![]));
    }
}
