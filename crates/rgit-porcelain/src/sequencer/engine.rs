// SPDX-License-Identifier: MIT
//! The operation loop of `cherry-pick`, `revert` and `rebase` (#731),
//! shared by the command line and the library.
//!
//! The loop owns the order of the work and the bookkeeping git and other
//! tools read back: the todo list with the current command first
//! (`.git/sequencer/todo`) or moved to `done` (`.git/rebase-merge`),
//! `msgnum`/`end`, `abort-safety`, and the removal of the state at the
//! end. What a command does (merging, committing, the editor, hooks,
//! signing, printing) belongs to the caller: it implements [`PickSteps`]
//! or [`TodoSteps`], whose methods the loop calls with the command at
//! hand. The command line supplies the editor, hooks and messages; the
//! library supplies none unless asked.
//!
//! The traits are generic parameters of the loops (no dynamic dispatch);
//! the loops call them once per command.

use std::io::Write as _;
use std::path::Path;

use rgit_hash::ObjectId;

use super::todo::{BadLine, Item, Line, Todo};
use crate::messages::sequencer as msg;

/// What a command of a cherry-pick or revert sequence does with its
/// commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Apply the commit's change (`pick`).
    Pick,
    /// Apply the reverse of the commit's change (`revert`).
    Revert,
}

impl Action {
    /// The command: `cherry-pick` or `revert`.
    pub fn name(self) -> &'static str {
        match self {
            Action::Pick => "cherry-pick",
            Action::Revert => "revert",
        }
    }

    /// The word in the todo list: `pick` or `revert`.
    pub fn word(self) -> &'static str {
        match self {
            Action::Pick => "pick",
            Action::Revert => "revert",
        }
    }

    /// The pseudo-ref of a stopped step: `CHERRY_PICK_HEAD` or
    /// `REVERT_HEAD`.
    pub fn head_file(self) -> &'static str {
        match self {
            Action::Pick => "CHERRY_PICK_HEAD",
            Action::Revert => "REVERT_HEAD",
        }
    }
}

/// One command of a cherry-pick or revert sequence.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pick {
    /// Pick or revert.
    pub action: Action,
    /// The commit.
    pub commit: ObjectId,
    /// The rest of the line as written (abbreviated name and subject).
    pub line: String,
}

/// How a command ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Flow<S> {
    /// Done: go on with the next command.
    Next,
    /// The run stops here with `S` (a conflict, an edit, a failed hook,
    /// `break`, ...).
    Stop(S),
    /// The command could not run at all (local changes in the way): it
    /// goes back to the front of the todo list and the run stops through
    /// [`TodoSteps::reschedule`].
    Reschedule,
}

/// The commands of a cherry-pick or revert sequence, for [`run_picks`].
pub trait PickSteps {
    /// `core.sharedRepository` of the repository.
    fn shared(&self) -> rgit_fs::SharedRepository;
    /// How a run ends when it does not fail.
    type Stop;
    /// How a run fails.
    type Error;

    /// The state directory, `.git/sequencer`.
    fn dir(&self) -> &Path;

    /// An error for a state file that could not be written.
    fn io_error(&self, path: &Path, error: std::io::Error) -> Self::Error;

    /// Applies one command (the todo file lists it first): `None` when it
    /// is done, the stop when the run ends here.
    ///
    /// # Errors
    /// Whatever stops the run; `abort-safety` is written first.
    fn pick(&mut self, pick: &Pick) -> Result<Option<Self::Stop>, Self::Error>;

    /// The commit `HEAD` is at, for `abort-safety`.
    ///
    /// # Errors
    /// `HEAD` cannot be read.
    fn head(&mut self) -> Result<Option<ObjectId>, Self::Error>;

    /// The result when every command is done (the state is removed
    /// already).
    ///
    /// # Errors
    /// As the implementation decides.
    fn completed(&mut self) -> Result<Self::Stop, Self::Error>;
}

/// Writes `.git/sequencer/todo` for `picks`: `<word> <line>` each.
///
/// # Errors
/// The file cannot be written.
pub fn write_pick_todo(
    dir: &Path,
    picks: &[Pick],
    shared: rgit_fs::SharedRepository,
) -> std::io::Result<()> {
    let mut out = String::new();
    for p in picks {
        out.push_str(p.action.word());
        out.push(' ');
        out.push_str(&p.line);
        out.push('\n');
    }
    let path = dir.join("todo");
    std::fs::write(&path, out)?;
    // git gives the todo list the `core.sharedRepository` permissions.
    shared.apply(&path)
}

/// Writes `.git/sequencer/abort-safety`: the commit `HEAD` is at after
/// the last step (empty for an unborn branch). Nothing happens when the
/// directory is gone (a commit run for `--edit` ended the sequence).
///
/// # Errors
/// The file cannot be written.
pub fn write_abort_safety(dir: &Path, head: Option<ObjectId>) -> std::io::Result<()> {
    if !dir.is_dir() {
        return Ok(());
    }
    let data = head
        .map(|h| format!("{}\n", h.to_hex()))
        .unwrap_or_default();
    std::fs::write(dir.join("abort-safety"), data)
}

/// Whether `HEAD` (now at `head`) moved since the sequence in `dir` last
/// touched it (`abort-safety`).
pub fn head_moved(dir: &Path, head: Option<ObjectId>) -> bool {
    let safety = std::fs::read_to_string(dir.join("abort-safety")).unwrap_or_default();
    let safety = safety.trim();
    match head {
        Some(h) => h.to_hex() != safety,
        None => !safety.is_empty(),
    }
}

/// Parses `.git/sequencer/todo`; `resolve` names the commits. Comment and
/// blank lines come back as `None`.
///
/// # Errors
/// The lines that could not be parsed.
pub fn parse_pick_todo(
    data: &[u8],
    mut resolve: impl FnMut(&str) -> Option<ObjectId>,
) -> Result<Vec<Option<Pick>>, Vec<BadLine>> {
    let text = String::from_utf8_lossy(data);
    let mut items = Vec::new();
    let mut bad = Vec::new();
    for (n, raw) in text.lines().enumerate() {
        let line = raw.trim_start_matches([' ', '\t']);
        if line.is_empty() || line.starts_with('#') {
            items.push(None);
            continue;
        }
        let word_end = line.find([' ', '\t']).unwrap_or(line.len());
        let word = &line[..word_end];
        let action = match word {
            "pick" | "p" => Action::Pick,
            "revert" => Action::Revert,
            _ => {
                bad.push(BadLine {
                    errors: vec![msg::invalid_command(word), msg::invalid_line(n + 1, raw)],
                    hint: None,
                });
                continue;
            }
        };
        let rest = line[word_end..].trim_start_matches([' ', '\t']);
        let id_end = rest.find([' ', '\t']).unwrap_or(rest.len());
        let name = &rest[..id_end];
        let found = if name.is_empty() { None } else { resolve(name) };
        let Some(commit) = found else {
            bad.push(BadLine {
                errors: vec![msg::could_not_parse(name), msg::invalid_line(n + 1, raw)],
                hint: None,
            });
            continue;
        };
        items.push(Some(Pick {
            action,
            commit,
            line: rest.to_owned(),
        }));
    }
    if bad.is_empty() { Ok(items) } else { Err(bad) }
}

/// Applies `picks` one after the other, keeping `todo` (with the current
/// command first) and `abort-safety` up to date; removes the state
/// directory when all are done.
///
/// # Errors
/// The errors of `steps`, and state files that cannot be written.
pub fn run_picks<S: PickSteps>(steps: &mut S, picks: &[Pick]) -> Result<S::Stop, S::Error> {
    let mut first = 0;
    while first < picks.len() {
        write_pick_todo(steps.dir(), &picks[first..], steps.shared())
            .map_err(|e| steps.io_error(&steps.dir().join("todo"), e))?;
        let r = steps.pick(&picks[first]);
        let head = steps.head()?;
        write_abort_safety(steps.dir(), head)
            .map_err(|e| steps.io_error(&steps.dir().join("abort-safety"), e))?;
        if let Some(stop) = r? {
            return Ok(stop);
        }
        first += 1;
    }
    let _ = std::fs::remove_dir_all(steps.dir());
    steps.completed()
}

/// The commands of a rebase todo list, for [`run_todo`].
pub trait TodoSteps {
    /// How a run ends when it does not fail.
    type Stop;
    /// How a run fails.
    type Error;

    /// The state directory, `.git/rebase-merge`.
    fn dir(&self) -> &Path;

    /// An error for a state file that could not be written.
    fn io_error(&self, path: &Path, error: std::io::Error) -> Self::Error;

    /// Command number `done` of `total` starts (after the state files
    /// were written).
    fn progress(&mut self, done: usize, total: usize) {
        let _ = (done, total);
    }

    /// Runs one command; `todo` holds the commands after it.
    ///
    /// # Errors
    /// Whatever stops the run.
    fn step(&mut self, item: &Item, todo: &mut Todo) -> Result<Flow<Self::Stop>, Self::Error>;

    /// The todo file changed on disk while a command ran (an editor or
    /// `exec` edited it): the list read back, or the stop when it does not
    /// parse.
    ///
    /// # Errors
    /// As the implementation decides.
    fn reread(&mut self) -> Result<Result<Todo, Self::Stop>, Self::Error>;

    /// `todo` (with the command that could not run first) was written;
    /// the run stops.
    ///
    /// # Errors
    /// As the implementation decides.
    fn reschedule(&mut self, todo: &Todo) -> Result<Self::Stop, Self::Error>;

    /// Every command is done: finish the rebase.
    ///
    /// # Errors
    /// As the implementation decides.
    fn finish(&mut self) -> Result<Self::Stop, Self::Error>;
}

/// Writes a state file of `.git/rebase-merge` from text: names that are
/// not UTF-8 (escaped by [`rgit_bstr`]) go in as their raw bytes, as git
/// writes them.
///
/// # Errors
/// The file cannot be written.
pub fn write_state_text(path: &Path, text: &str) -> std::io::Result<()> {
    std::fs::write(path, rgit_bstr::to_bytes(text))
}

/// A state file of `.git/rebase-merge` as text, bytes that are not UTF-8
/// escaped ([`rgit_bstr::from_vec`]); the counterpart of
/// [`write_state_text`].
///
/// # Errors
/// The file cannot be read.
pub fn read_state_text(path: &Path) -> std::io::Result<String> {
    std::fs::read(path).map(rgit_bstr::from_vec)
}

/// The number of commands in the `done` file of `dir`.
pub fn count_done(dir: &Path) -> usize {
    read_state_text(&dir.join("done"))
        .unwrap_or_default()
        .lines()
        .filter(|l| {
            let l = l.trim();
            !l.is_empty() && !l.starts_with('#')
        })
        .count()
}

/// Runs the commands of `todo` one after the other: each moves to `done`
/// (with the comment lines before it), the rest is written back to
/// `git-rebase-todo`, `msgnum` and `end` count, then the command runs.
/// After the last command [`TodoSteps::finish`] ends the rebase.
///
/// # Errors
/// The errors of `steps`, and state files that cannot be written.
pub fn run_todo<S: TodoSteps>(steps: &mut S, mut todo: Todo) -> Result<S::Stop, S::Error> {
    let mut done = count_done(steps.dir());
    loop {
        // Blank and comment lines go to `done` with the next command.
        let mut skipped = Vec::new();
        while let Some(Line::Comment(c)) = todo.lines.first() {
            skipped.push(c.clone());
            todo.lines.remove(0);
        }
        let Some(item) = todo.pop() else {
            break;
        };
        let done_path = steps.dir().join("done");
        let appended = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&done_path)
            .and_then(|mut f| {
                for c in &skipped {
                    writeln!(f, "{c}")?;
                }
                writeln!(f, "{}", item.line())
            });
        appended.map_err(|e| steps.io_error(&done_path, e))?;
        let todo_path = steps.dir().join("git-rebase-todo");
        write_state_text(&todo_path, &todo.text()).map_err(|e| steps.io_error(&todo_path, e))?;
        done += 1;
        let total = done + todo.count();
        for (name, n) in [("msgnum", done), ("end", total)] {
            let path = steps.dir().join(name);
            std::fs::write(&path, format!("{n}\n")).map_err(|e| steps.io_error(&path, e))?;
        }
        steps.progress(done, total);
        match steps.step(&item, &mut todo)? {
            Flow::Next => {
                // An editor or `exec` may have edited the list.
                let now = read_state_text(&todo_path).unwrap_or_default();
                if now != todo.text() {
                    todo = match steps.reread()? {
                        Ok(t) => t,
                        Err(stop) => return Ok(stop),
                    };
                }
            }
            Flow::Stop(s) => return Ok(s),
            Flow::Reschedule => {
                todo.push_front(item);
                return steps.reschedule(&todo);
            }
        }
    }
    steps.finish()
}
