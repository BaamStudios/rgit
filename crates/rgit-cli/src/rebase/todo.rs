// SPDX-License-Identifier: MIT
//! The todo list of the merge back end: the model and its parser live in
//! [`rgit_porcelain::sequencer::todo`]; this adds what needs the command
//! line's repository handle.

pub(crate) use rgit_porcelain::sequencer::todo::{
    BadLine, Cmd, Item, Line, Named, Todo, add_exec, commits, parse,
};

use crate::repository::Repo;

/// `--autosquash` with the subjects and names of `repo`.
pub(crate) fn autosquash(repo: &mut Repo, todo: &mut Todo) {
    let repo = std::cell::RefCell::new(repo);
    rgit_porcelain::sequencer::todo::autosquash(
        todo,
        |c| {
            let repo = repo.borrow();
            crate::sequencer::read_commit(&repo, c).ok().map(|cm| {
                String::from_utf8_lossy(&rgit_commit::message::subject(cm.message())).into_owned()
            })
        },
        |name| super::resolve_commit(&mut repo.borrow_mut(), name),
    );
}

/// Prints the error lines of `bad`; `advise` shows the hint after the
/// first one.
pub(crate) fn print_bad_line(bad: &BadLine, advise: &dyn Fn(&str)) {
    for (k, e) in bad.errors.iter().enumerate() {
        eprintln!("error: {e}");
        if k == 0
            && let Some(h) = bad.hint
        {
            advise(h);
        }
    }
}
