// SPDX-License-Identifier: MIT
//! What a merge of the facade does beyond the built-in strategies when
//! the caller asks for it: a custom strategy through a callback
//! ([`MergeOptions::custom_strategy`](super::MergeOptions::custom_strategy)),
//! the merge hooks (`run_hooks`) and `--autostash`.

use std::cell::RefCell;
use std::ffi::OsString;
use std::path::Path;
use std::rc::Rc;
use std::sync::Arc;

use bstr::{BString, ByteSlice};
use rgit_hash::ObjectId;

use crate::{Diagnostic, Error, Level, Repository, Result, StashOptions, StashOutcome};

/// The message of the stash `--autostash` creates (and of its entry
/// when applying it fails).
pub(super) const AUTOSTASH_MESSAGE: &str = "autostash";
const AUTOSTASH_CONFLICTS: &str = "Applying autostash resulted in conflicts.\n\
Your changes are safe in the stash.\n\
You can run \"git stash pop\" or \"git stash drop\" at any time.";
const AUTOSTASH_APPLIED_WITH_CONFLICTS: &str = "Applied autostash.\n\
Applying autostash resulted in conflicts.\n\
Your changes are safe in the stash.\n\
You can run \"git stash pop\" or \"git stash drop\" at any time.";

/// What a custom merge strategy reports back
/// ([`MergeOptions::custom_strategy`](super::MergeOptions::custom_strategy)),
/// the exit codes of a `git-merge-<name>` program.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StrategyResult {
    /// The merge is in the index and the work tree, without conflicts
    /// (exit code 0).
    Clean,
    /// The index holds conflicts (exit code 1); the merge stops as with
    /// a built-in strategy.
    Conflicts,
    /// The strategy cannot merge these heads (any other exit code); the
    /// next strategy is tried, or the merge fails.
    Failed,
}

impl StrategyResult {
    /// The exit code of a `git-merge-<name>` program with this result
    /// (0, 1 or 2).
    ///
    /// ```
    /// assert_eq!(rgit::StrategyResult::Conflicts.exit_code(), 1);
    /// ```
    #[must_use]
    pub fn exit_code(self) -> i32 {
        match self {
            StrategyResult::Clean => 0,
            StrategyResult::Conflicts => 1,
            StrategyResult::Failed => 2,
        }
    }

    /// The result of a `git-merge-<name>` program that exited with
    /// `code` (`None`: killed by a signal).
    ///
    /// ```
    /// use rgit::StrategyResult;
    /// assert_eq!(StrategyResult::from_exit_code(Some(0)), StrategyResult::Clean);
    /// assert_eq!(StrategyResult::from_exit_code(None), StrategyResult::Failed);
    /// ```
    #[must_use]
    pub fn from_exit_code(code: Option<i32>) -> StrategyResult {
        match code {
            Some(0) => StrategyResult::Clean,
            Some(1) => StrategyResult::Conflicts,
            _ => StrategyResult::Failed,
        }
    }
}

/// What a custom merge strategy is asked to merge: the arguments git
/// gives a `git-merge-<name>` program.
///
/// The strategy merges `heads` into `HEAD` (whose tree is in the index)
/// from the merge `bases`, and leaves the result (with any conflicts) in
/// the index and the work tree. It must not commit: the merge commit is
/// made by the library afterwards, from the index.
#[derive(Debug)]
#[non_exhaustive]
pub struct StrategyRequest<'a> {
    /// The name of the strategy (`-s <name>`).
    pub name: &'a str,
    /// The strategy options (`-X<option>`), without the leading `--`
    /// git's programs get.
    pub options: &'a [String],
    /// The merge bases.
    pub bases: &'a [ObjectId],
    /// The commits to merge, in order.
    pub heads: Vec<ObjectId>,
    /// How each head was named (`GITHEAD_<id>` of git's programs), in the
    /// order of `heads`.
    pub head_names: Vec<&'a str>,
    /// The reflog action (`GIT_REFLOG_ACTION`, "merge topic").
    pub reflog_action: &'a str,
    /// The top of the work tree.
    pub work_dir: &'a Path,
    /// The git directory.
    pub git_dir: &'a Path,
    /// The environment of the library handle for programs it starts.
    pub(crate) child_env: &'a rgit_config::ChildEnv,
}

impl StrategyRequest<'_> {
    /// The command line git uses for the program `git-merge-<name>`:
    /// `--<option>`s, the bases, `--`, `HEAD` and the heads (hex ids).
    ///
    /// [`StrategyRequest::command`] builds the whole command.
    #[must_use]
    pub fn program_args(&self) -> Vec<String> {
        let mut args: Vec<String> = self.options.iter().map(|o| format!("--{o}")).collect();
        args.extend(self.bases.iter().map(ObjectId::to_hex));
        args.push("--".into());
        args.push("HEAD".into());
        args.extend(self.heads.iter().map(ObjectId::to_hex));
        args
    }

    /// The program `git-merge-<name>` as git starts it: with
    /// [`StrategyRequest::program_args`], in the work tree, with the
    /// environment of the library handle (its variables, `GIT_DIR`,
    /// `GIT_REFLOG_ACTION` and a `GITHEAD_<id>` variable naming each
    /// head). The program is looked up in the `PATH`.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let options = rgit::MergeOptions::new().custom_strategy("mine", |request| {
    ///     let status = request.command().status();
    ///     rgit::StrategyResult::from_exit_code(status.ok().and_then(|s| s.code()))
    /// });
    /// repo.merge("topic", &options)?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn command(&self) -> std::process::Command {
        let mut c = rgit_fs::spawn::command_with(
            format!("git-merge-{}", self.name),
            Some(self.work_dir),
            self.child_env,
        );
        c.args(self.program_args())
            .env("GIT_DIR", self.git_dir)
            .env("GIT_REFLOG_ACTION", self.reflog_action);
        for (id, name) in self.heads.iter().zip(&self.head_names) {
            c.env(format!("GITHEAD_{}", id.to_hex()), name);
        }
        c
    }
}

/// The callback of a custom strategy.
pub(crate) type StrategyFn = dyn Fn(&StrategyRequest<'_>) -> StrategyResult + Send + Sync;

/// A custom strategy: its name and the callback that runs it.
#[derive(Clone)]
pub(crate) struct Custom {
    pub(crate) name: String,
    pub(crate) run: Arc<StrategyFn>,
}

impl std::fmt::Debug for Custom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Custom")
            .field("name", &self.name)
            .finish_non_exhaustive()
    }
}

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

/// The hooks of a merge (`pre-merge-commit`, `prepare-commit-msg`,
/// `commit-msg`, `post-merge`) when the caller asked for them.
pub(super) struct MergeHooks {
    hooks: rgit_hook::Hooks,
    collected: Collected,
    /// The hook that refused the commit, for [`Error::HookFailed`].
    pub(super) failed: Option<Error>,
}

impl Repository {
    /// After a rebase: the notes of the rewritten commits (`list`, the
    /// `<old> <new>` lines of `post-rewrite`) are copied as
    /// `notes.rewrite.rebase` says, with the reflog message
    /// `notes_message`, and with `run_hooks` the `post-rewrite` hook runs
    /// with `rebase` and the list.
    pub(super) fn after_rewrite(
        &self,
        list: &[u8],
        run_hooks: bool,
        notes_message: &str,
    ) -> Result<()> {
        let pairs = rgit_porcelain::notes::rewritten_pairs(list);
        if pairs.is_empty() {
            return Ok(());
        }
        let author = self.identity(rgit_ident::ident::Role::Author)?;
        let committer = self.identity(rgit_ident::ident::Role::Committer)?;
        self.rewrite_notes("rebase", &pairs, notes_message, &author, &committer)?;
        if let Some(mut hooks) = self.merge_hooks(run_hooks)? {
            hooks.run_after(self, "post-rewrite", &["rebase"], list)?;
        }
        Ok(())
    }

    /// The merge hooks if `run`.
    pub(super) fn merge_hooks(&self, run: bool) -> Result<Option<MergeHooks>> {
        if !run {
            return Ok(None);
        }
        let collected = Collected::default();
        let hooks = self
            .hook_set()?
            .with_output(rgit_hook::Output::writer(collected.clone()));
        Ok(Some(MergeHooks {
            hooks,
            collected,
            failed: None,
        }))
    }

    /// `--autostash`: stashes the local changes (as `git stash create
    /// autostash`) and resets the index and the work tree to `HEAD`;
    /// the stash commit, `None` without local changes.
    pub(super) fn create_autostash(&self) -> Result<Option<String>> {
        let Some(w) = self.stash_create(StashOptions::new().message(AUTOSTASH_MESSAGE))? else {
            return Ok(None);
        };
        let head = self.head_state()?.0;
        let tree = match head {
            Some(h) => Some(self.merge_commit_tree(&h)?),
            None => None,
        };
        self.reset_hard(tree, false)?;
        Ok(Some(w.to_hex()))
    }

    /// Applies the autostash `hex`; when that fails or leaves conflicts
    /// it is stored in the stash list instead (with a warning).
    pub(super) fn apply_autostash(&self, hex: &str) -> Result<()> {
        let w = ObjectId::from_hex(self.object_format(), hex.as_bytes()).map_err(Error::corrupt)?;
        let warning = match self.stash_apply_commit(w) {
            Ok(StashOutcome::Applied) => return Ok(()),
            Ok(_) => AUTOSTASH_APPLIED_WITH_CONFLICTS,
            Err(_) => AUTOSTASH_CONFLICTS,
        };
        self.stash_store(w, Some(AUTOSTASH_MESSAGE))?;
        self.push_diagnostics([Diagnostic {
            level: Level::Warning,
            text: warning.to_owned(),
        }]);
        Ok(())
    }

    /// The autostash a stopped merge left (`MERGE_AUTOSTASH`), applied
    /// when the merge is concluded or aborted.
    pub(super) fn finish_merge_autostash(&self) -> Result<()> {
        match rgit_porcelain::merge::session::take_autostash(self.git_dir()) {
            Some(hex) => self.apply_autostash(&hex),
            None => Ok(()),
        }
    }
}

impl MergeHooks {
    /// Runs hook `name` with `args` and `input` on its standard input,
    /// whose result does not matter (`post-rewrite`); its output goes to
    /// the diagnostics.
    pub(super) fn run_after(
        &mut self,
        repo: &Repository,
        name: &str,
        args: &[&str],
        input: &[u8],
    ) -> Result<()> {
        let mut opts = rgit_hook::RunOptions::with_args(args.iter().copied());
        opts.stdin = rgit_hook::Input::Data(input);
        self.hooks
            .run(name, &opts)
            .map_err(|message| Error::Config { message })?;
        let output: BString = std::mem::take(&mut *self.collected.0.borrow_mut()).into();
        repo.push_diagnostics(output.lines().map(|line| Diagnostic {
            level: Level::HookOutput,
            text: String::from_utf8_lossy(line).into_owned(),
        }));
        Ok(())
    }

    /// Runs hook `name` with `args` for a merge; whether it succeeded (or
    /// there is none). A failure is kept in [`MergeHooks::failed`].
    pub(super) fn run(
        &mut self,
        repo: &Repository,
        name: &str,
        args: &[&str],
        editor: Option<bool>,
        index: bool,
        action: &str,
    ) -> Result<bool> {
        let mut opts = rgit_hook::RunOptions::with_args(args.iter().copied());
        opts.env
            .push(("GIT_REFLOG_ACTION".into(), OsString::from(action)));
        if editor == Some(false) {
            opts.env.push(("GIT_EDITOR".into(), ":".into()));
        }
        if index {
            opts.env.push((
                "GIT_INDEX_FILE".into(),
                repo.git_dir().join("index").into_os_string(),
            ));
        }
        let outcome = self
            .hooks
            .run(name, &opts)
            .map_err(|message| Error::Config { message })?;
        let output: BString = std::mem::take(&mut *self.collected.0.borrow_mut()).into();
        if !outcome.ok() {
            if self.failed.is_none() {
                self.failed = Some(Error::HookFailed {
                    hook: name.to_owned(),
                    code: outcome.code,
                    output,
                });
            }
            return Ok(false);
        }
        if !output.is_empty() {
            repo.push_diagnostics(output.lines().map(|line| Diagnostic {
                level: Level::HookOutput,
                text: String::from_utf8_lossy(line).into_owned(),
            }));
        }
        Ok(true)
    }
}
