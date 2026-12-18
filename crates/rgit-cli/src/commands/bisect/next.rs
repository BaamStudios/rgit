// SPDX-License-Identifier: MIT
//! The next step of a bisection: what [`rgit_porcelain::bisect`] decides
//! (the merge base checks, the choice of the commit to test with the skip
//! algorithm), carried out and reported: a checkout, the first new commit,
//! or only skipped commits.

use std::io::Write;

use rgit_hash::ObjectId;
use rgit_porcelain::bisect::{History, Next, Step};

use super::{Bisect, Outcome, Terms};
use crate::refs_support;
use crate::messages::bisect as msg;
use crate::prelude::*;

/// The history of the repository as the bisection asks for it.
pub(super) struct Hist<'a, 'c>(pub &'a Bisect<'c>);

impl History for Hist<'_, '_> {
    type Error = Die;

    fn walk(
        &mut self,
        bad: &ObjectId,
        goods: &[ObjectId],
        first_parent: bool,
        paths: &[String],
    ) -> Result<Vec<rgit_revwalk::bisect::Candidate>, Die> {
        let mut args: Vec<String> = Vec::new();
        if first_parent {
            args.push("--first-parent".into());
        }
        args.push(bad.to_hex());
        for g in goods.iter().chain(self.0.carry.iter()) {
            args.push(format!("^{}", g.to_hex()));
        }
        args.push("--".into());
        args.extend(paths.iter().cloned());
        crate::history::walk_bisect_candidates(self.0.ctx, &args)
    }

    fn carried(&self) -> &[ObjectId] {
        &self.0.carry
    }

    fn merge_bases(&mut self, one: &ObjectId, others: &[ObjectId]) -> Result<Vec<ObjectId>, Die> {
        self.0
            .revs
            .with_resolver(|r| r.merge_bases_many(one, others))
            .map_err(|e| Die::from_error(&e))
    }

    fn is_ancestor(&mut self, ancestor: &ObjectId, descendant: &ObjectId) -> bool {
        self.0.revs.is_ancestor(ancestor, descendant)
    }

    fn subject(&mut self, id: &ObjectId) -> String {
        self.0.subject(id)
    }
}

impl Bisect<'_> {
    /// Choose and check out the next commit to test (both kinds of marks
    /// exist).
    pub fn next_step(&mut self, terms: &Terms) -> Result<Outcome, Die> {
        let next = {
            let state = self.state();
            state.next(terms, &mut Hist(self))?
        };
        self.render(terms, next)
    }

    /// Reports the decision `next` and carries it out.
    pub(super) fn render(&mut self, terms: &Terms, next: Next) -> Result<Outcome, Die> {
        for w in &next.warnings {
            self.flush();
            eprintln!("warning: {w}");
        }
        match next.step {
            Step::Idle => Ok(Outcome::Continue),
            Step::Waiting(st) => {
                self.say(&st);
                Ok(Outcome::Continue)
            }
            Step::BothOldAndNew(bad) => {
                self.say(&msg::both_good_and_bad(&bad.to_hex(), &terms.old, &terms.new));
                Ok(Outcome::Failed(1))
            }
            Step::NotAncestors => {
                self.flush();
                eprintln!("{}", msg::not_ancestors(&terms.old, &terms.new));
                Ok(Outcome::Failed(1))
            }
            Step::NoTestable => {
                self.flush();
                eprintln!("{}", msg::NO_TESTABLE);
                Ok(Outcome::Failed(4))
            }
            Step::MergeBaseIsNew { base, goods } => {
                self.flush();
                let m = msg::merge_base_is_bad(&base.to_hex(), &terms.new, &terms.old, &goods);
                eprintln!("{m}");
                Ok(Outcome::Failed(3))
            }
            Step::MergeBase(mb) => {
                self.say(msg::MERGE_BASE_MUST_BE_TESTED);
                self.check_out(&mb)
            }
            Step::Test { id, remaining, steps } => {
                self.say(&msg::bisecting(remaining, steps));
                self.check_out(&id)
            }
            Step::Found(id) => self.found(terms, &id),
            Step::OnlySkipped(list) => {
                self.say(&msg::only_skipped(&terms.new));
                for id in &list {
                    self.say(&id.to_hex());
                }
                self.say(msg::CANNOT_BISECT_MORE);
                Ok(Outcome::OnlySkipped)
            }
        }
    }

    /// Check out `id` for testing (or point `BISECT_HEAD` at it).
    pub fn check_out(&mut self, id: &ObjectId) -> Result<Outcome, Die> {
        self.write_pseudo_ref("BISECT_EXPECTED_REV", id)?;
        if self.no_checkout() {
            self.write_pseudo_ref("BISECT_HEAD", id)?;
        } else {
            self.flush();
            let code = self.checkout(&id.to_hex(), true)?;
            if code != 0 {
                return Ok(Outcome::Failed(code));
            }
        }
        let line = format!("[{}] {}", id.to_hex(), self.subject(id));
        self.say(&line);
        Ok(Outcome::Continue)
    }

    /// The first new commit is `id`.
    fn found(&mut self, terms: &Terms, id: &ObjectId) -> Result<Outcome, Die> {
        let hex = id.to_hex();
        self.say(&msg::first_bad(&hex, &terms.new));
        let show = match self.show(id)? {
            Ok(text) => text,
            Err(stderr) => {
                // The diffstat could not be computed (a broken tree): its
                // error, then git's, and nothing is logged.
                self.flush();
                let _ = std::io::stderr().write_all(&stderr);
                return Err(Die::Fatal(msg::unable_to_start_show(&hex)));
            }
        };
        self.out.push_str(&show);
        let subject = self.subject(id);
        self.state().log_found(terms, id, &subject)?;
        if let Some(w) = self.read("BISECT_RESET_WHEN_FOUND") {
            self.flush();
            if w.trim_end() == "found" {
                // git leaves HEAD at the first new commit.
                if !self.no_checkout() {
                    let _ = self.checkout("refs/bisect/bad", true)?;
                }
                self.clean_state();
            } else {
                self.reset_to_start()?;
            }
        }
        Ok(Outcome::Found)
    }

    /// End the bisection where it started.
    pub fn reset_to_start(&mut self) -> Result<(), Die> {
        if let Some(start) = self.read("BISECT_START") {
            let start = start.trim_end_matches('\n').to_string();
            if !self.no_checkout() && self.setup.work_tree.is_some() && !start.is_empty() {
                let _ = self.checkout(&start, true)?;
            }
        }
        self.clean_state();
        Ok(())
    }

    /// The log entry of the first new commit with its diffstat and
    /// summary; `Err` with the error output of `diff-tree` when the
    /// diffstat fails.
    fn show(&self, id: &ObjectId) -> Result<Result<String, Vec<u8>>, Die> {
        let hex = id.to_hex();
        let _ = rgit_fs::stdio::stdout().flush();
        let head = self
            .child(&["--no-pager", "log", "-1", "--no-decorate", "--format=medium", &hex])
            .output()
            .map_err(|e| Die::from_error(&e))?;
        let mut text = String::from_utf8_lossy(&head.stdout).into_owned();
        let parents = self
            .revs
            .with_resolver(|r| r.peel_to_commit(id).ok())
            .and_then(|_| {
                let (_, data) = self.objects.read(id)?;
                let c = rgit_object::Commit::parse(self.setup.format.object_format, &data).ok()?;
                c.parents().ok()
            })
            .unwrap_or_default();
        let base = match parents.first() {
            Some(p) => p.to_hex(),
            None => ObjectId::empty_tree(self.setup.format.object_format).to_hex(),
        };
        // Renames as `diff.renames` says (default on).
        let detect = match refs_support::load_config(self.ctx, &self.setup) {
            Ok(config) => match config.get("diff.renames") {
                Some(e) => {
                    let v = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
                    if matches!(v.to_ascii_lowercase().as_str(), "copy" | "copies") {
                        Some("-C")
                    } else if e.bool().unwrap_or(true) {
                        Some("-M")
                    } else {
                        None
                    }
                }
                None => Some("-M"),
            },
            Err(_) => Some("-M"),
        };
        let mut args = vec!["--no-pager", "diff-tree", "--stat", "--summary"];
        args.extend(detect);
        args.extend([base.as_str(), hex.as_str()]);
        let stat = self
            .child(&args)
            .output()
            .map_err(|e| Die::from_error(&e))?;
        if !stat.status.success() {
            return Ok(Err(stat.stderr));
        }
        if !stat.stdout.is_empty() {
            text.push('\n');
            text.push_str(&String::from_utf8_lossy(&stat.stdout));
        }
        Ok(Ok(text))
    }
}

#[cfg(test)]
mod tests {
    use rgit_porcelain::bisect::skip_index;

    #[test]
    fn skip_indices() {
        // Observed choices of the reference git for small lists.
        assert_eq!(skip_index(5), 1);
        assert_eq!(skip_index(4), 0);
        assert_eq!(skip_index(3), 0);
        assert_eq!(skip_index(2), 0);
        assert_eq!(skip_index(1), 0);
        // Where the order of the integer scaling shows (merge-heavy
        // histories, git 2.56).
        let observed = [
            (7, 3),
            (9, 3),
            (11, 5),
            (13, 6),
            (14, 0),
            (15, 8),
            (17, 10),
            (18, 1),
            (19, 12),
            (21, 14),
            (23, 16),
            (25, 19),
        ];
        for (m, i) in observed {
            assert_eq!(skip_index(m), i, "{m}");
        }
    }
}
