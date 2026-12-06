// SPDX-License-Identifier: MIT
//! The state file `rebase-merge/update-refs` of `--update-refs` (#731),
//! shared by the command line and the library.
//!
//! The file holds three lines per ref, sorted by name: the ref, its value
//! when the rebase started (the null id when it did not exist) and the
//! commit its `update-ref` command recorded (the null id until then). It
//! follows the edits of the todo list ([`sync`]): refs whose `update-ref`
//! command was removed are dropped, new ones are added.

use std::collections::BTreeMap;
use std::path::Path;

use rgit_hash::{HashKind, ObjectId};

use super::todo::{Cmd, Todo};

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
