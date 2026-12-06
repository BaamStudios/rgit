// SPDX-License-Identifier: MIT
//! State and messages of the sequencer behind `cherry-pick`, `revert` and
//! `rebase` (#731): the files below `.git/sequencer` and
//! `.git/rebase-merge` that the command line, the library and git read
//! back, and the messages of picked and reverted commits.

pub mod engine;
pub mod merges;
pub mod pick;
pub mod steps;
pub mod todo;
pub mod update_refs;

use std::path::Path;

use crate::messages::sequencer as msg;

/// Text or bytes for a state file: text that is UTF-8 goes in with the
/// bytes [`rgit_bstr`] escaped in it restored (names that are not UTF-8),
/// other data as it is.
pub fn unescape(data: &[u8]) -> std::borrow::Cow<'_, [u8]> {
    match std::str::from_utf8(data) {
        Ok(s) => rgit_bstr::to_bytes(s),
        Err(_) => std::borrow::Cow::Borrowed(data),
    }
}

/// Writes a state file of `.git/rebase-merge` ([`unescape`]d).
///
/// # Errors
/// The file cannot be written.
pub fn write_state(path: &Path, data: impl AsRef<[u8]>) -> std::io::Result<()> {
    std::fs::write(path, unescape(data.as_ref()))
}

/// The pseudo-refs of a pick or revert that stopped.
pub const PICK_HEADS: [&str; 2] = ["CHERRY_PICK_HEAD", "REVERT_HEAD"];

/// The first line of a commit message (a leading empty line is skipped).
pub fn subject_line(message: &[u8]) -> &[u8] {
    let m = message.strip_prefix(b"\n").unwrap_or(message);
    let end = m.iter().position(|&b| b == b'\n').unwrap_or(m.len());
    &m[..end]
}

/// Whether the sequence in `git_dir` stops at its last commit (the todo
/// list holds at most one line): committing or resetting then ends it.
pub fn at_last_pick(git_dir: &Path) -> bool {
    let Ok(data) = std::fs::read(git_dir.join("sequencer/todo")) else {
        return false;
    };
    let count = String::from_utf8_lossy(&data)
        .lines()
        .map(|l| l.trim())
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .count();
    count <= 1
}

/// After a commit concluded a stopped pick (or a reset dropped it):
/// removes the pseudo-ref, and the sequencer state when that was the last
/// commit of the sequence.
pub fn post_commit_cleanup(git_dir: &Path) {
    let had = PICK_HEADS
        .iter()
        .any(|f| rgit_refs::root_ref_exists(git_dir, f));
    for f in PICK_HEADS {
        let _ = rgit_refs::remove_root_ref_file(git_dir, f);
    }
    if had && at_last_pick(git_dir) {
        let _ = std::fs::remove_dir_all(git_dir.join("sequencer"));
    }
}

/// `v` in single quotes for a shell (`'` becomes `'\''`), as in
/// `rebase-merge/author-script`.
pub fn sq_quote(v: &[u8]) -> String {
    let mut out = String::from("'");
    for c in String::from_utf8_lossy(v).chars() {
        if c == '\'' {
            out.push_str("'\\''");
        } else {
            out.push(c);
        }
    }
    out.push('\'');
    out
}

/// The value of a shell word written by [`sq_quote`].
pub fn sq_unquote(v: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        match c {
            '\'' => quoted = !quoted,
            '\\' if !quoted => {
                if let Some(n) = chars.next() {
                    out.push(n);
                }
            }
            c => out.push(c),
        }
    }
    out
}

/// `rebase-merge/author-script`: the author of the commit being applied.
pub fn author_script(author: &rgit_object::Signature) -> String {
    format!(
        "GIT_AUTHOR_NAME={}\nGIT_AUTHOR_EMAIL={}\nGIT_AUTHOR_DATE={}\n",
        sq_quote(&author.name),
        sq_quote(&author.email),
        sq_quote(format!("@{}", author.time).as_bytes()),
    )
}

/// The assignments of an `author-script` (unquoted values).
pub fn parse_author_script(text: &str) -> Vec<(String, String)> {
    text.lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.trim().to_owned(), sq_unquote(v)))
        .collect()
}

/// The list in `rebase-merge/strategy_opts`: words in double quotes,
/// separated by spaces.
pub fn parse_quoted_list(s: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quoted = false;
    let mut any = false;
    let mut chars = s.trim_end().chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => {
                quoted = !quoted;
                any = true;
            }
            '\\' if quoted => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
            }
            ' ' if !quoted => {
                if any {
                    out.push(std::mem::take(&mut cur));
                    any = false;
                }
            }
            c => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        out.push(cur);
    }
    out
}

/// The content of `rebase-merge/strategy_opts` for `xopts` (read back by
/// [`parse_quoted_list`]).
pub fn quoted_list(xopts: &[String]) -> String {
    let quoted: Vec<String> = xopts
        .iter()
        .map(|x| format!("\"{}\"", x.replace('\\', "\\\\").replace('"', "\\\"")))
        .collect();
    format!("{}\n", quoted.join(" "))
}

/// The start of the message of a revert of the commit with `message`:
/// `Revert "<subject>"`, or `Reapply "<subject>"` for a revert of a
/// revert (git-revert(1), DISCUSSION).
pub fn revert_title(message: &[u8]) -> Vec<u8> {
    let subject = subject_line(message);
    if let Some(rest) = subject
        .strip_prefix(b"Revert ")
        .filter(|s| s.starts_with(b"\"") && !s.starts_with(b"\"Revert \""))
    {
        [msg::REAPPLY.as_bytes(), rest].concat()
    } else {
        msg::revert_subject(subject)
    }
}

/// The body of a revert: `This reverts commit <name>` with
/// `, reversing changes made to <parent>` for a merge, then `.`.
pub fn revert_body(name: &str, mainline_parent: Option<&str>) -> Vec<u8> {
    let mut m = msg::this_reverts(name).into_bytes();
    if let Some(p) = mainline_parent {
        m.extend_from_slice(msg::reversing_changes(p).as_bytes());
    }
    m.extend_from_slice(b".\n");
    m
}

/// A value for a configuration file (`sequencer/opts`), quoted when
/// needed.
pub fn config_quote(v: &str) -> String {
    let needs =
        v.starts_with(' ') || v.ends_with(' ') || v.contains(['"', '\\', '#', ';', '\n', '\t']);
    if !needs {
        return v.to_owned();
    }
    let mut out = String::from("\"");
    for c in v.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The value of a configuration file line written by [`config_quote`].
pub fn config_unquote(v: &str) -> String {
    let mut out = String::new();
    let mut quoted = false;
    let mut chars = v.chars();
    while let Some(c) = chars.next() {
        match c {
            '"' => quoted = !quoted,
            '\\' => match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some(c) => out.push(c),
                None => {}
            },
            '#' | ';' if !quoted => break,
            c => out.push(c),
        }
    }
    if !quoted {
        let trimmed = out.trim_end().len();
        out.truncate(trimmed);
    }
    out
}

/// The `key = value` lines of the `[options]` section of
/// `sequencer/opts`, keys in lower case, values unquoted (a key without
/// value is `true`).
pub fn options_file_entries(data: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(data);
    let mut out = Vec::new();
    let mut in_options = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') {
            in_options = line
                .trim_start_matches('[')
                .trim_end_matches(']')
                .trim()
                .eq_ignore_ascii_case("options");
            continue;
        }
        if !in_options || line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        out.push(match line.split_once('=') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), config_unquote(v.trim())),
            None => (line.to_ascii_lowercase(), "true".to_owned()),
        });
    }
    out
}
