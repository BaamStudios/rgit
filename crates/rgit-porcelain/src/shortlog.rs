// SPDX-License-Identifier: MIT
//! Grouping commits like `git shortlog` (Documentation/git-shortlog.adoc):
//! by author, committer, trailer or user format, with the mailmap
//! applied to identities, shared by the command and the library (#728).
//!
//! ```
//! use rgit_porcelain::shortlog::{Group, Groups, Settings, parse_group};
//!
//! assert_eq!(parse_group("trailer:Co-authored-by"), Ok(Group::Trailer("Co-authored-by".into())));
//! let mut groups = Groups::default();
//! groups.add(b"Ada".to_vec(), b"second".to_vec());
//! groups.add(b"Ada".to_vec(), b"first".to_vec());
//! let s = Settings { numbered: false, summary: true, email: false, wrap: None };
//! assert_eq!(groups.output(&s), b"     2\tAda\n");
//! ```

use std::collections::{HashMap, HashSet};

use crate::messages::shortlog as msg;
use crate::pretty::{Mailmap, layout};

/// What commits are grouped by.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Group {
    /// `author`
    Author,
    /// `committer`
    Committer,
    /// A trailer key (compared case-insensitively).
    Trailer(String),
    /// A user format.
    Format(String),
}

/// `-w[<width>[,<indent1>[,<indent2>]]]`.
#[derive(Debug, Clone, Copy)]
pub struct Wrap {
    /// The line width.
    pub width: usize,
    /// The indentation of the first line.
    pub indent1: usize,
    /// The indentation of the other lines.
    pub indent2: usize,
}

/// How the groups are shown.
#[derive(Debug, Clone, Copy, Default)]
pub struct Settings {
    /// `-n`: by number of commits, largest first.
    pub numbered: bool,
    /// `-s`: counts only.
    pub summary: bool,
    /// `-e`: identities with their email.
    pub email: bool,
    /// `-w`: descriptions wrapped.
    pub wrap: Option<Wrap>,
}

/// `-w[<width>[,<indent1>[,<indent2>]]]`: `None` for an invalid value.
#[must_use]
pub fn parse_wrap(v: Option<&str>) -> Option<Wrap> {
    let mut w = Wrap {
        width: 76,
        indent1: 6,
        indent2: 9,
    };
    let Some(v) = v else {
        return Some(w);
    };
    let mut parts = v.split(',');
    let mut field = |slot: &mut usize| -> Option<()> {
        if let Some(p) = parts.next() {
            *slot = p.parse().ok()?;
        }
        Some(())
    };
    field(&mut w.width)?;
    field(&mut w.indent1)?;
    field(&mut w.indent2)?;
    if parts.next().is_some() {
        return None;
    }
    Some(w)
}

/// `--group=<type>`.
///
/// # Errors
/// git's message for an unknown type.
pub fn parse_group(v: &str) -> Result<Group, String> {
    if v.eq_ignore_ascii_case("author") {
        Ok(Group::Author)
    } else if v.eq_ignore_ascii_case("committer") {
        Ok(Group::Committer)
    } else if let Some(k) = v.strip_prefix("trailer:") {
        Ok(Group::Trailer(k.to_owned()))
    } else if let Some(f) = v.strip_prefix("format:") {
        Ok(Group::Format(f.to_owned()))
    } else if v.contains('%') {
        Ok(Group::Format(v.to_owned()))
    } else {
        Err(msg::unknown_group(v))
    }
}

/// The first paragraph of `text` on one line (newlines become spaces);
/// empty when it is.
#[must_use]
pub fn first_paragraph(text: &[u8]) -> Vec<u8> {
    let end = text
        .windows(2)
        .position(|w| w == b"\n\n")
        .unwrap_or(text.len());
    let para = &text[..end];
    let para = para.strip_suffix(b"\n").unwrap_or(para);
    para.iter()
        .map(|&b| if b == b'\n' { b' ' } else { b })
        .collect()
}

/// The first paragraph of a commit message on one line, each line
/// trimmed.
#[must_use]
pub fn subject(message: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = Vec::new();
    let mut started = false;
    for line in message.split(|&b| b == b'\n') {
        let line = line.trim_ascii();
        if line.is_empty() {
            if started {
                break;
            }
            continue;
        }
        if started {
            out.push(b' ');
        }
        started = true;
        out.extend_from_slice(line);
    }
    out
}

/// `[PATCH...]` and the whitespace after it removed.
#[must_use]
pub fn strip_patch(s: &[u8]) -> &[u8] {
    if s.starts_with(b"[PATCH")
        && let Some(i) = s.iter().position(|&b| b == b']')
    {
        return s[i + 1..].trim_ascii_start();
    }
    s
}

/// `Name <email>` split into name and email; `None` without `<...>`.
#[must_use]
pub fn split_ident(s: &[u8]) -> Option<(&[u8], &[u8])> {
    let lt = s.iter().position(|&b| b == b'<')?;
    let gt = lt + s[lt..].iter().position(|&b| b == b'>')?;
    Some((s[..lt].trim_ascii(), &s[lt + 1..gt]))
}

/// The group name of an identity: mailmapped, with `<email>` for `-e`.
#[must_use]
pub fn ident_key(mailmap: &Mailmap, name: &[u8], email: &[u8], with_email: bool) -> Vec<u8> {
    let (name, email) = mailmap.map(name, email);
    let mut key = name.to_vec();
    if with_email {
        key.extend_from_slice(b" <");
        key.extend_from_slice(email);
        key.push(b'>');
    }
    key
}

/// The collected groups.
#[derive(Debug, Default)]
pub struct Groups {
    names: Vec<Vec<u8>>,
    index: HashMap<Vec<u8>, usize>,
    /// The descriptions of each group, newest first.
    entries: Vec<Vec<Vec<u8>>>,
}

impl Groups {
    /// Add the description `desc` to the group `key`.
    pub fn add(&mut self, key: Vec<u8>, desc: Vec<u8>) {
        let i = match self.index.get(&key) {
            Some(&i) => i,
            None => {
                self.names.push(key.clone());
                self.entries.push(Vec::new());
                self.index.insert(key, self.names.len() - 1);
                self.names.len() - 1
            }
        };
        self.entries[i].push(desc);
    }

    /// The groups in the order `git shortlog` shows them (by name, or
    /// with [`Settings::numbered`] by size): name and descriptions, newest
    /// first.
    #[must_use]
    pub fn sorted(&self, numbered: bool) -> Vec<(&[u8], &[Vec<u8>])> {
        self.order(numbered)
            .into_iter()
            .map(|i| (self.names[i].as_slice(), self.entries[i].as_slice()))
            .collect()
    }

    fn order(&self, numbered: bool) -> Vec<usize> {
        let mut order: Vec<usize> = (0..self.names.len()).collect();
        order.sort_by(|&a, &b| {
            let by_name = self.names[a].cmp(&self.names[b]);
            if numbered {
                self.entries[b]
                    .len()
                    .cmp(&self.entries[a].len())
                    .then(by_name)
            } else {
                by_name
            }
        });
        order
    }

    /// The text `git shortlog` prints.
    #[must_use]
    pub fn output(&self, s: &Settings) -> Vec<u8> {
        let order = self.order(s.numbered);
        let mut out = Vec::new();
        for i in order {
            let name = &self.names[i];
            let entries = &self.entries[i];
            if s.summary {
                out.extend_from_slice(format!("{:6}\t", entries.len()).as_bytes());
                out.extend_from_slice(name);
                out.push(b'\n');
                continue;
            }
            out.extend_from_slice(name);
            out.extend_from_slice(format!(" ({}):\n", entries.len()).as_bytes());
            for desc in entries.iter().rev() {
                match s.wrap {
                    Some(w) => {
                        out.extend_from_slice(&layout::wrap(desc, w.width, w.indent1, w.indent2));
                    }
                    None => {
                        out.extend_from_slice(b"      ");
                        out.extend_from_slice(desc);
                    }
                }
                out.push(b'\n');
            }
            out.push(b'\n');
        }
        out
    }
}

/// The description of a commit: the first paragraph of `formatted` (the
/// expansion of `--format`) or of the message, `[PATCH...]` removed,
/// `<none>` when empty.
#[must_use]
pub fn description(message: &[u8], formatted: Option<&[u8]>) -> Vec<u8> {
    // Without `--format`: the subject as stored (not sanitized like `%s`).
    let text = match formatted {
        Some(f) => first_paragraph(f),
        None => subject(message),
    };
    if text.is_empty() {
        msg::NONE.as_bytes().to_vec()
    } else {
        strip_patch(text.trim_ascii_start()).to_vec()
    }
}

/// What of a commit [`keys`] looks at.
#[derive(Debug, Clone, Copy)]
pub struct CommitText<'a> {
    /// Name and email of the author.
    pub author: Option<(&'a [u8], &'a [u8])>,
    /// Name and email of the committer.
    pub committer: Option<(&'a [u8], &'a [u8])>,
    /// The message (for trailers).
    pub message: &'a [u8],
}

impl<'a> CommitText<'a> {
    /// The parts of a parsed commit object.
    #[must_use]
    pub fn of(commit: &'a rgit_object::Commit) -> CommitText<'a> {
        CommitText {
            author: commit.author().map(|s| (s.name, s.email)),
            committer: commit.committer().map(|s| (s.name, s.email)),
            message: commit.message(),
        }
    }
}

/// The group names of one commit, each once, in the order of `groups`.
/// `formatted` are the expansions of the [`Group::Format`] groups, in
/// order.
#[must_use]
pub fn keys(
    commit: CommitText<'_>,
    groups: &[Group],
    formatted: &[Vec<u8>],
    mailmap: &Mailmap,
    email: bool,
) -> Vec<Vec<u8>> {
    let trailer_conf = rgit_trailer::Config::default();
    let mut keys: Vec<Vec<u8>> = Vec::new();
    let mut next_format = formatted.iter();
    for g in groups {
        match g {
            Group::Author | Group::Committer => {
                let sig = if *g == Group::Author {
                    commit.author
                } else {
                    commit.committer
                };
                if let Some((name, mail)) = sig {
                    keys.push(ident_key(mailmap, name, mail, email));
                }
            }
            Group::Format(_) => {
                if let Some(f) = next_format.next() {
                    keys.push(f.clone());
                }
            }
            Group::Trailer(key) => {
                let info = rgit_trailer::parse(
                    commit.message,
                    &trailer_conf,
                    &rgit_trailer::ParseOptions::default(),
                );
                for t in info.trailers() {
                    if !t.token.eq_ignore_ascii_case(key.as_bytes()) {
                        continue;
                    }
                    let value = rgit_trailer::unfold_value(&t.value);
                    keys.push(match split_ident(&value) {
                        Some((name, mail)) => ident_key(mailmap, name, mail, email),
                        None => value,
                    });
                }
            }
        }
    }
    let mut seen = HashSet::new();
    keys.retain(|k| seen.insert(k.clone()));
    keys
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn descriptions() {
        assert_eq!(strip_patch(b"[PATCH 2/3] x"), b"x");
        assert_eq!(strip_patch(b"[PATCHx"), b"[PATCHx");
        assert_eq!(first_paragraph(b"two\n lines\n"), b"two  lines");
        assert_eq!(first_paragraph(b"two\n\nlines"), b"two");
    }

    #[test]
    fn wrap_option() {
        let w = parse_wrap(Some("20,2")).unwrap();
        assert_eq!((w.width, w.indent1, w.indent2), (20, 2, 9));
        assert!(parse_wrap(Some("x")).is_none());
        assert!(parse_wrap(Some("1,2,3,4")).is_none());
    }
}
