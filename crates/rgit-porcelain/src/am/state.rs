// SPDX-License-Identifier: MIT
//! The files of an `am` session in `.git/rebase-apply`: the options, the
//! counters, `info` and `author-script` (layout of the `git` binary).

use std::path::Path;

use rgit_hash::{HashKind, ObjectId};
use rgit_mailinfo::QuotedCr;

/// `keep` of the state directory (`-k`, `--keep-non-patch`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keep {
    /// Strip `[PATCH]` and the like from the subject.
    No,
    /// `-k`: keep the subject as it is.
    Yes,
    /// `--keep-non-patch`: strip only `[PATCH]`.
    NonPatch,
}

/// `--empty`: what happens to a mail without a patch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Empty {
    /// Stop (the default).
    Stop,
    /// Skip the mail.
    Drop,
    /// Record an empty commit.
    Keep,
}

/// The options saved in the state directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Settings {
    /// `-3`.
    pub threeway: bool,
    /// `-q`.
    pub quiet: bool,
    /// `-s`.
    pub sign: bool,
    /// `-u` (default) / `--no-utf8`.
    pub utf8: bool,
    /// `-k` / `--keep-non-patch`.
    pub keep: Keep,
    /// `-m`.
    pub message_id: bool,
    /// `-c` / `--no-scissors` (`None`: `mailinfo.scissors`).
    pub scissors: Option<bool>,
    /// `--quoted-cr`.
    pub quoted_cr: Option<QuotedCr>,
    /// The options passed on to `apply`.
    pub apply_opts: Vec<String>,
    /// `--[no-]rerere-autoupdate`.
    pub rerere: Option<bool>,
}

impl Default for Settings {
    fn default() -> Settings {
        Settings {
            threeway: false,
            quiet: false,
            sign: false,
            utf8: true,
            keep: Keep::No,
            message_id: false,
            scissors: None,
            quoted_cr: None,
            apply_opts: Vec::new(),
            rerere: None,
        }
    }
}

/// Options given on the command line (`None`: not given).
#[derive(Debug, Clone, Default)]
pub struct Given {
    /// `-3`.
    pub threeway: Option<bool>,
    /// `-q`.
    pub quiet: Option<bool>,
    /// `-s`.
    pub sign: Option<bool>,
    /// `-u`.
    pub utf8: Option<bool>,
    /// `-k` / `--keep-non-patch`.
    pub keep: Option<Keep>,
    /// `-m`.
    pub message_id: Option<bool>,
    /// `-c`.
    pub scissors: Option<bool>,
    /// `--quoted-cr`.
    pub quoted_cr: Option<QuotedCr>,
    /// The `apply` options.
    pub apply_opts: Option<Vec<String>>,
    /// `--[no-]rerere-autoupdate`.
    pub rerere: Option<bool>,
}

impl Settings {
    /// The options of `g` that were given replace these.
    pub fn apply(&mut self, g: &Given) {
        if let Some(v) = g.threeway {
            self.threeway = v;
        }
        if let Some(v) = g.quiet {
            self.quiet = v;
        }
        if let Some(v) = g.sign {
            self.sign = v;
        }
        if let Some(v) = g.utf8 {
            self.utf8 = v;
        }
        if let Some(v) = g.keep {
            self.keep = v;
        }
        if let Some(v) = g.message_id {
            self.message_id = v;
        }
        if let Some(v) = g.scissors {
            self.scissors = Some(v);
        }
        if let Some(v) = g.quoted_cr {
            self.quoted_cr = Some(v);
        }
        if let Some(v) = &g.apply_opts {
            self.apply_opts.clone_from(v);
        }
        if let Some(v) = g.rerere {
            self.rerere = Some(v);
        }
    }
}

fn tf(b: bool) -> &'static str {
    if b { "t" } else { "f" }
}

fn read(dir: &Path, name: &str) -> Option<String> {
    std::fs::read_to_string(dir.join(name)).ok()
}

/// Whether a session is in progress in `dir` (`last` and `next` exist).
#[must_use]
pub fn in_progress(dir: &Path) -> bool {
    dir.join("last").is_file() && dir.join("next").is_file()
}

/// The number in the file `name` of `dir` (0 when missing).
#[must_use]
pub fn number(dir: &Path, name: &str) -> usize {
    read(dir, name)
        .and_then(|s| s.trim().parse().ok())
        .unwrap_or(0)
}

/// The file name of mail `n` (`0001`; `prec` digits, 4 to 9).
#[must_use]
pub fn msgnum(dir: &Path, n: usize) -> String {
    let prec = number(dir, "prec").clamp(4, 9);
    format!("{n:0prec$}")
}

/// Writes the options to `dir`.
///
/// # Errors
/// When a file cannot be written.
pub fn save(dir: &Path, s: &Settings) -> std::io::Result<()> {
    // A value ends with a line feed; an empty one is an empty file.
    let write = |name: &str, data: &str| {
        let data = if data.is_empty() {
            String::new()
        } else {
            format!("{data}\n")
        };
        std::fs::write(dir.join(name), data)
    };
    write("threeway", tf(s.threeway))?;
    write("quiet", tf(s.quiet))?;
    write("sign", tf(s.sign))?;
    write("utf8", tf(s.utf8))?;
    write(
        "keep",
        match s.keep {
            Keep::No => "f",
            Keep::Yes => "t",
            Keep::NonPatch => "b",
        },
    )?;
    write("messageid", tf(s.message_id))?;
    write(
        "scissors",
        match s.scissors {
            None => "",
            Some(b) => tf(b),
        },
    )?;
    write("quoted-cr", s.quoted_cr.map_or("", QuotedCr::name))?;
    let mut opts = String::new();
    for o in &s.apply_opts {
        opts.push(' ');
        opts.push_str(&crate::bisect::sq_quote(o));
    }
    write("apply-opt", &opts)?;
    if let Some(r) = s.rerere {
        write("rerere-autoupdate", tf(r))?;
    }
    Ok(())
}

/// The options saved in `dir`.
#[must_use]
pub fn load(dir: &Path) -> Settings {
    let flag = |name: &str| read(dir, name).is_some_and(|s| s.trim() == "t");
    Settings {
        threeway: flag("threeway"),
        quiet: flag("quiet"),
        sign: flag("sign"),
        utf8: read(dir, "utf8").is_none_or(|s| s.trim() != "f"),
        keep: match read(dir, "keep").as_deref().map(str::trim) {
            Some("t") => Keep::Yes,
            Some("b") => Keep::NonPatch,
            _ => Keep::No,
        },
        message_id: flag("messageid"),
        scissors: match read(dir, "scissors").as_deref().map(str::trim) {
            Some("t") => Some(true),
            Some("f") => Some(false),
            _ => None,
        },
        quoted_cr: read(dir, "quoted-cr").and_then(|s| QuotedCr::parse(s.trim())),
        apply_opts: sq_dequote_words(&read(dir, "apply-opt").unwrap_or_default()),
        rerere: match read(dir, "rerere-autoupdate").as_deref().map(str::trim) {
            Some("t") => Some(true),
            Some("f") => Some(false),
            _ => None,
        },
    }
}

/// Splits `'a' 'b\''c'` into its words.
#[must_use]
pub fn sq_dequote_words(s: &str) -> Vec<String> {
    sq_dequote_bytes(s.as_bytes())
        .into_iter()
        .map(|w| String::from_utf8_lossy(&w).into_owned())
        .collect()
}

/// [`sq_dequote_words`] on bytes (author names keep their encoding).
#[must_use]
pub fn sq_dequote_bytes(s: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let mut cur = Vec::new();
    let mut in_word = false;
    let mut chars = s.iter().copied();
    while let Some(c) = chars.next() {
        match c {
            b'\'' => {
                in_word = true;
                for d in chars.by_ref() {
                    if d == b'\'' {
                        break;
                    }
                    cur.push(d);
                }
            }
            b'\\' => {
                if let Some(d) = chars.next() {
                    cur.push(d);
                }
                in_word = true;
            }
            b' ' | b'\t' | b'\n' => {
                if in_word {
                    out.push(std::mem::take(&mut cur));
                    in_word = false;
                }
            }
            _ => {
                cur.push(c);
                in_word = true;
            }
        }
    }
    if in_word {
        out.push(cur);
    }
    out
}

/// What the `info` file of a mail says.
#[derive(Debug, Clone, Default)]
pub struct MailInfo {
    /// `Author:`.
    pub author: Vec<u8>,
    /// `Email:`.
    pub email: Vec<u8>,
    /// `Date:`.
    pub date: Vec<u8>,
    /// `Subject:` (several lines joined).
    pub subject: Vec<u8>,
}

/// Parses an `info` file.
#[must_use]
pub fn parse_info(data: &[u8]) -> MailInfo {
    let mut out = MailInfo::default();
    let mut subjects: Vec<&[u8]> = Vec::new();
    for line in data.split(|&b| b == b'\n') {
        if let Some(v) = line.strip_prefix(b"Author: ") {
            out.author = v.to_vec();
        } else if let Some(v) = line.strip_prefix(b"Email: ") {
            out.email = v.to_vec();
        } else if let Some(v) = line.strip_prefix(b"Date: ") {
            out.date = v.to_vec();
        } else if let Some(v) = line.strip_prefix(b"Subject: ") {
            subjects.push(v);
        }
    }
    out.subject = subjects.join(&b'\n');
    out
}

/// The author of the current mail (`author-script`). The values are
/// bytes: a name in the commit encoding need not be UTF-8.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Author {
    /// `GIT_AUTHOR_NAME`.
    pub name: Vec<u8>,
    /// `GIT_AUTHOR_EMAIL`.
    pub email: Vec<u8>,
    /// `GIT_AUTHOR_DATE` (as the mail gives it, or `@<seconds>`).
    pub date: Vec<u8>,
}

/// `'<value>'` with `'` and `!` escaped like git's shell quoting.
fn sq_bytes(v: &[u8]) -> Vec<u8> {
    let mut out = vec![b'\''];
    for &b in v {
        if b == b'\'' || b == b'!' {
            out.extend_from_slice(b"'\\");
            out.push(b);
            out.push(b'\'');
        } else {
            out.push(b);
        }
    }
    out.push(b'\'');
    out
}

/// The text of `author-script`.
///
/// ```
/// use rgit_porcelain::am::Author;
/// use rgit_porcelain::am::state::{author_script, read_author_script};
/// let a = Author { name: b"O'Neil".to_vec(), email: b"o@x".to_vec(), date: b"@1 +0000".to_vec() };
/// assert_eq!(read_author_script(&author_script(&a)), a);
/// ```
#[must_use]
pub fn author_script(a: &Author) -> Vec<u8> {
    let mut out = Vec::new();
    for (k, v) in [
        ("GIT_AUTHOR_NAME", &a.name),
        ("GIT_AUTHOR_EMAIL", &a.email),
        ("GIT_AUTHOR_DATE", &a.date),
    ] {
        out.extend_from_slice(k.as_bytes());
        out.push(b'=');
        out.extend_from_slice(&sq_bytes(v));
        out.push(b'\n');
    }
    out
}

/// Parses `author-script`.
#[must_use]
pub fn read_author_script(data: &[u8]) -> Author {
    let mut a = Author::default();
    for line in data.split(|&b| b == b'\n') {
        let Some(eq) = line.iter().position(|&b| b == b'=') else {
            continue;
        };
        let v = sq_dequote_bytes(&line[eq + 1..]).join(&b' ');
        match &line[..eq] {
            b"GIT_AUTHOR_NAME" => a.name = v,
            b"GIT_AUTHOR_EMAIL" => a.email = v,
            b"GIT_AUTHOR_DATE" => a.date = v,
            _ => {}
        }
    }
    a
}

/// The commit named by the `From <commit> <date>` line a mail of
/// `format-patch` starts with.
#[must_use]
pub fn original_commit(mail: &[u8], hash: HashKind) -> Option<ObjectId> {
    let line = mail.split(|&b| b == b'\n').next()?;
    let rest = line.strip_prefix(b"From ")?;
    let hex = rest.split(|&b| b == b' ').next()?;
    ObjectId::from_hex(hash, hex).ok()
}

/// The first line of `m`.
#[must_use]
pub fn first_line(m: &[u8]) -> &[u8] {
    let end = m.iter().position(|&b| b == b'\n').unwrap_or(m.len());
    &m[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dequote() {
        assert_eq!(
            sq_dequote_words(" '-p1' '--include=*' 'a'\\''b'"),
            vec!["-p1", "--include=*", "a'b"]
        );
        let a = Author {
            name: b"O'Neil \xc1!".to_vec(),
            email: b"o@x".to_vec(),
            date: b"Thu, 7 Apr 2005 15:13:13 -0700".to_vec(),
        };
        let back = read_author_script(&author_script(&a));
        assert_eq!(back.name, a.name);
        assert_eq!(back.date, a.date);
    }
}
