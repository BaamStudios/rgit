// SPDX-License-Identifier: MIT
//! The hooks of reference updates when the caller asks for them
//! (`run_hooks(true)`): `reference-transaction` and `post-checkout`. What
//! they write goes to the repository's diagnostics
//! ([`Repository::take_diagnostics`]) as [`Level::HookOutput`] lines.

use std::cell::RefCell;
use std::rc::Rc;

use rgit_porcelain::ref_update::TransactionHook;

use crate::{Diagnostic, Level, Repository, Result};

/// Collects what the hooks write (an [`rgit_hook::Output`] writer).
#[derive(Clone, Default)]
struct Collected(Rc<RefCell<Vec<u8>>>);

impl std::io::Write for Collected {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The hooks of one operation of the facade. Their output is handed to
/// the repository's diagnostics when this is dropped, also after an error.
pub(crate) struct RefHooks<'r> {
    repo: &'r Repository,
    hooks: rgit_hook::Hooks,
    collected: Collected,
}

impl Repository {
    /// The hooks of reference updates, if `run` (the caller's
    /// `run_hooks`); `None` runs none.
    pub(crate) fn ref_hooks(&self, run: bool) -> Result<Option<RefHooks<'_>>> {
        if !run {
            return Ok(None);
        }
        let collected = Collected::default();
        let hooks = self
            .hook_set()?
            .with_output(rgit_hook::Output::writer(collected.clone()));
        Ok(Some(RefHooks {
            repo: self,
            hooks,
            collected,
        }))
    }
}

impl RefHooks<'_> {
    /// The `reference-transaction` hook for the hooks of a transaction.
    pub(crate) fn transaction_hook<'a>(&'a self) -> TransactionHook<'a> {
        Box::new(move |state: rgit_refs::HookState, input: &[u8]| {
            let opts = rgit_hook::RunOptions::with_args([state.as_str()])
                .stdin(rgit_hook::Input::Data(input));
            Ok(self.hooks.run("reference-transaction", &opts)?.ok())
        })
    }

    /// Runs hook `event` without arguments: whether it succeeded (a
    /// missing hook does), or why it could not be run.
    pub(crate) fn run_check(&self, event: &str) -> std::result::Result<bool, String> {
        let opts = rgit_hook::RunOptions::with_args(std::iter::empty::<&str>());
        Ok(self.hooks.run(event, &opts)?.ok())
    }

    /// Runs hook `event` with `args`; a hook that fails or cannot be run
    /// is reported as a warning (the operation is done by then, as in git).
    pub(crate) fn run_after(&self, event: &str, args: &[&str]) {
        let opts = rgit_hook::RunOptions::with_args(args.iter().copied());
        let warning = match self.hooks.run(event, &opts) {
            Ok(outcome) if outcome.ok() => None,
            Ok(outcome) => Some(crate::messages::hook_failed(event, outcome.code)),
            Err(message) => Some(message),
        };
        if let Some(text) = warning {
            self.flush();
            self.repo.push_diagnostics([Diagnostic {
                level: Level::Warning,
                text,
            }]);
        }
    }

    /// Hands what the hooks wrote so far to the diagnostics, one line
    /// each.
    fn flush(&self) {
        let output = std::mem::take(&mut *self.collected.0.borrow_mut());
        if output.is_empty() {
            return;
        }
        let text = String::from_utf8_lossy(&output);
        self.repo
            .push_diagnostics(text.lines().map(|line| Diagnostic {
                level: Level::HookOutput,
                text: line.to_owned(),
            }));
    }
}

impl Drop for RefHooks<'_> {
    fn drop(&mut self) {
        self.flush();
    }
}
