// SPDX-License-Identifier: MIT
//! The state file `rebase-merge/update-refs` of `--update-refs` (#731),
//! shared by the command line and the library.
//!
//! The file holds three lines per ref, sorted by name: the ref, its value
//! when the rebase started (the null id when it did not exist) and the
//! commit its `update-ref` command recorded (the null id until then). It
//! follows the edits of the todo list ([`sync`]): refs whose `update-ref`
//! command was removed are dropped, new ones are added.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use rgit_hash::{HashKind, ObjectId};

use super::todo::{Cmd, Item, Line, Todo};

/// The name of the file below `.git/rebase-merge`.
pub const FILE: &str = "update-refs";

/// One ref of the file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    /// The value when the rebase started (`None`: the ref did not exist).
    pub before: Option<ObjectId>,
    /// The commit recorded by `update-ref` (`None`: not reached yet).
    pub after: Option<ObjectId>,
}

/// The records of the file in `dir` (none when it is missing).
pub fn read(dir: &Path, hash: HashKind) -> BTreeMap<String, Record> {
    let text = super::engine::read_state_text(&dir.join(FILE)).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let parse = |s: &str| {
        ObjectId::from_hex(hash, s.trim().as_bytes())
            .ok()
            .filter(|id| !id.is_null())
    };
    let mut out = BTreeMap::new();
    for chunk in lines.chunks(3) {
        if let [name, before, after] = chunk {
            out.insert(
                (*name).to_owned(),
                Record {
                    before: parse(before),
                    after: parse(after),
                },
            );
        }
    }
    out
}

/// Writes `records` to the file in `dir` (removes it when there are
/// none).
///
/// # Errors
/// The file cannot be written.
pub fn write(
    dir: &Path,
    hash: HashKind,
    records: &BTreeMap<String, Record>,
) -> std::io::Result<()> {
    let path = dir.join(FILE);
    if records.is_empty() {
        let _ = std::fs::remove_file(path);
        return Ok(());
    }
    let null = ObjectId::null(hash);
    let mut text = String::new();
    for (name, r) in records {
        text.push_str(&format!(
            "{name}\n{}\n{}\n",
            r.before.unwrap_or(null).to_hex(),
            r.after.unwrap_or(null).to_hex()
        ));
    }
    super::write_state(&path, text)
}

/// The refs of the `update-ref` commands in `text` (a todo or done list).
fn names_in(text: &str) -> Vec<String> {
    text.lines()
        .filter_map(|l| {
            let l = l.trim_start();
            let (word, rest) = l.split_once([' ', '\t'])?;
            matches!(word, "update-ref" | "u").then(|| rest.trim().to_owned())
        })
        .filter(|n| !n.is_empty())
        .collect()
}

/// Makes the file in `dir` follow the `update-ref` commands of the done
/// list and `todo`: removed refs are dropped, new ones recorded with their
/// value (`resolve`).
///
/// # Errors
/// The file cannot be written.
pub fn sync(
    dir: &Path,
    hash: HashKind,
    todo: &Todo,
    mut resolve: impl FnMut(&str) -> Option<ObjectId>,
) -> std::io::Result<()> {
    let done = super::engine::read_state_text(&dir.join("done")).unwrap_or_default();
    let mut wanted = names_in(&done);
    wanted.extend(
        todo.items()
            .filter(|i| i.cmd == Cmd::UpdateRef)
            .map(|i| i.arg.clone()),
    );
    let old = read(dir, hash);
    if wanted.is_empty() && old.is_empty() {
        return Ok(());
    }
    let mut records = BTreeMap::new();
    for name in wanted {
        if records.contains_key(&name) {
            continue;
        }
        let r = old.get(&name).cloned().unwrap_or_else(|| Record {
            before: resolve(&name),
            after: None,
        });
        records.insert(name, r);
    }
    write(dir, hash, &records)
}

/// `update-ref <ref>`: records `head` for `name` in the file in `dir`
/// (`resolve` gives the value of a ref not listed yet).
///
/// # Errors
/// The file cannot be written.
pub fn record(
    dir: &Path,
    hash: HashKind,
    name: &str,
    head: ObjectId,
    resolve: impl FnOnce(&str) -> Option<ObjectId>,
) -> std::io::Result<()> {
    let mut records = read(dir, hash);
    records
        .entry(name.to_owned())
        .or_insert_with(|| Record {
            before: resolve(name),
            after: None,
        })
        .after = Some(head);
    write(dir, hash, &records)
}

/// `--update-refs`: adds `update-ref` commands after each commit (or
/// merge, or dropped commit) of `todo` that local branches point to
/// (`branches`: the full names and their commits). A branch
/// `checked_out` in a worktree (the path it is checked out at) gets the
/// comment `comment` instead (made from the name and the path). The
/// branch being rebased (`head_name`) is left out, unless its commit also
/// has a branch checked out in another worktree; then it gets the
/// comment too (observed with the git binary).
///
/// ```
/// use rgit_hash::{HashKind, ObjectId};
/// use rgit_porcelain::sequencer::todo::{Cmd, Item, Todo};
/// use rgit_porcelain::sequencer::update_refs::add_commands;
///
/// let id = ObjectId::from_hex(HashKind::Sha1, b"1111111111111111111111111111111111111111").unwrap();
/// let mut pick = Item::new(Cmd::Pick, "1111111 subject");
/// pick.commit = Some(id);
/// let mut todo = Todo::from_items(vec![pick]);
/// add_commands(
///     &mut todo,
///     [("refs/heads/topic".to_owned(), id)],
///     "refs/heads/main",
///     |_| None,
///     |name, path| format!("# Ref {name} checked out at '{path}'"),
/// );
/// assert!(todo.text().contains("update-ref refs/heads/topic"));
/// ```
pub fn add_commands(
    todo: &mut Todo,
    branches: impl IntoIterator<Item = (String, ObjectId)>,
    head_name: &str,
    checked_out: impl Fn(&str) -> Option<String>,
    comment: impl Fn(&str, &str) -> String,
) {
    let mut at: HashMap<ObjectId, Vec<String>> = HashMap::new();
    for (name, id) in branches {
        at.entry(id).or_default().push(name);
    }
    let lines = std::mem::take(&mut todo.lines);
    for line in lines {
        let commit = line
            .item()
            .filter(|i| i.cmd.picks() || matches!(i.cmd, Cmd::Drop | Cmd::Merge))
            .and_then(|i| i.commit);
        todo.lines.push(line);
        let Some(names) = commit.and_then(|c| at.get(&c)) else {
            continue;
        };
        let mut names = names.clone();
        names.sort();
        let used: Vec<Option<String>> = names.iter().map(|n| checked_out(n)).collect();
        let elsewhere = names
            .iter()
            .zip(&used)
            .any(|(n, u)| n != head_name && u.is_some());
        // git lists the branches of a commit in reverse order.
        for (name, used) in names.iter().zip(&used).rev() {
            if name == head_name && !elsewhere {
                continue;
            }
            match used {
                Some(path) => todo.lines.push(Line::Comment(comment(name, path))),
                None => todo
                    .lines
                    .push(Line::Cmd(Item::new(Cmd::UpdateRef, name.clone()))),
            }
            todo.lines.push(Line::Comment(String::new()));
        }
    }
}
