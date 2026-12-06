// SPDX-License-Identifier: MIT
//! The inputs of `git am`: mailboxes (`mbox`, `mboxrd`), stgit patches and
//! series, and hg exports, split into one mail each.

use std::path::{Path, PathBuf};

use crate::messages::am as msg;

/// `--patch-format`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Format {
    /// `mbox`.
    Mbox,
    /// `mboxrd`: `>From ` lines unquoted.
    Mboxrd,
    /// One stgit patch.
    Stgit,
    /// An stgit series file naming the patches.
    StgitSeries,
    /// `hg export`.
    Hg,
}

impl Format {
    /// The format named `name` (`--patch-format=<name>`).
    ///
    /// ```
    /// use rgit_porcelain::am::mailbox::Format;
    /// assert_eq!(Format::parse("mboxrd"), Some(Format::Mboxrd));
    /// ```
    #[must_use]
    pub fn parse(name: &str) -> Option<Format> {
        Some(match name {
            "mbox" => Format::Mbox,
            "mboxrd" => Format::Mboxrd,
            "stgit" => Format::Stgit,
            "stgit-series" => Format::StgitSeries,
            "hg" => Format::Hg,
            _ => return None,
        })
    }
}

fn is_header_line(line: &[u8]) -> bool {
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return false;
    };
    colon > 0 && line[..colon].iter().all(|&b| b > b' ' && b < 0x7f)
}

/// Guesses the format of `data` (the first input).
///
/// ```
/// use rgit_porcelain::am::mailbox::{Format, detect_format};
/// assert_eq!(detect_format(b"# HG changeset patch\n"), Some(Format::Hg));
/// ```
#[must_use]
pub fn detect_format(data: &[u8]) -> Option<Format> {
    let mut lines = data
        .split(|&b| b == b'\n')
        .map(|l| l.strip_suffix(b"\r").unwrap_or(l))
        .skip_while(|l| l.iter().all(u8::is_ascii_whitespace));
    let l1 = lines.next()?;
    if l1.is_empty() {
        return None;
    }
    if rgit_mailinfo::split::is_from_line(l1) || l1.starts_with(b"From ") {
        return Some(Format::Mbox);
    }
    if l1.starts_with(msg::STGIT_SERIES_MARK.as_bytes()) {
        return Some(Format::StgitSeries);
    }
    if l1 == msg::HG_MARK.as_bytes() {
        return Some(Format::Hg);
    }
    let l2 = lines.next();
    let l3 = lines.next();
    if l2 == Some(b"".as_slice())
        && l3.is_some_and(|l| {
            l.starts_with(b"From:") || l.starts_with(b"Author:") || l.starts_with(b"Date:")
        })
    {
        return Some(Format::Stgit);
    }
    is_header_line(l1).then_some(Format::Mbox)
}

/// An stgit patch as a mail: `<subject>\n\n<headers>\n\n<body>`.
#[must_use]
pub fn stgit_to_mail(data: &[u8]) -> Vec<u8> {
    let lines: Vec<&[u8]> = data.split_inclusive(|&b| b == b'\n').collect();
    let mut i = 0;
    let mut subject = Vec::new();
    while i < lines.len() && lines[i] != b"\n" {
        subject.extend_from_slice(lines[i].strip_suffix(b"\n").unwrap_or(lines[i]));
        i += 1;
    }
    while i < lines.len() && lines[i] == b"\n" {
        i += 1;
    }
    let mut out = Vec::new();
    while i < lines.len() && lines[i] != b"\n" {
        let l = lines[i];
        if let Some(v) = l.strip_prefix(b"Author:") {
            out.extend_from_slice(b"From:");
            out.extend_from_slice(v);
        } else if l.starts_with(b"From:") || l.starts_with(b"Date:") {
            out.extend_from_slice(l);
        } else {
            break;
        }
        i += 1;
    }
    out.extend_from_slice(b"Subject: ");
    out.extend_from_slice(&subject);
    out.extend_from_slice(b"\n\n");
    while i < lines.len() && lines[i] == b"\n" {
        i += 1;
    }
    for l in &lines[i..] {
        out.extend_from_slice(l);
    }
    out
}

/// An hg export as a mail; `dates` formats the `# Date` line.
#[must_use]
pub fn hg_to_mail(data: &[u8], dates: &rgit_date::DateContext) -> Vec<u8> {
    let lines: Vec<&[u8]> = data.split_inclusive(|&b| b == b'\n').collect();
    let mut out = Vec::new();
    let mut i = 0;
    while i < lines.len() && lines[i].starts_with(b"# ") {
        let l = lines[i].strip_suffix(b"\n").unwrap_or(lines[i]);
        if let Some(user) = l.strip_prefix(b"# User ") {
            out.extend_from_slice(b"From: ");
            out.extend_from_slice(user);
            out.push(b'\n');
        } else if let Some(date) = l.strip_prefix(b"# Date ") {
            let text = String::from_utf8_lossy(date);
            let mut parts = text.split_whitespace();
            let secs: Option<i64> = parts.next().and_then(|s| s.parse().ok());
            let west: Option<i64> = parts.next().and_then(|s| s.parse().ok());
            if let (Some(secs), Some(west)) = (secs, west) {
                let mins = -west / 60;
                let tz = i32::try_from(mins / 60 * 100 + mins % 60).unwrap_or(0);
                let formatted = rgit_date::show_date(
                    u64::try_from(secs.max(0)).unwrap_or(0),
                    tz,
                    &rgit_date::DateMode::new(rgit_date::DateStyle::Rfc2822),
                    dates,
                )
                .unwrap_or_default();
                out.extend_from_slice(b"Date: ");
                out.extend_from_slice(formatted.as_bytes());
                out.push(b'\n');
            }
        }
        i += 1;
    }
    let mut subject = Vec::new();
    while i < lines.len() && lines[i] != b"\n" {
        if !subject.is_empty() {
            subject.push(b' ');
        }
        subject.extend_from_slice(lines[i].strip_suffix(b"\n").unwrap_or(lines[i]));
        i += 1;
    }
    out.extend_from_slice(b"Subject: ");
    out.extend_from_slice(&subject);
    out.extend_from_slice(b"\n\n");
    while i < lines.len() && lines[i] == b"\n" {
        i += 1;
    }
    for l in &lines[i..] {
        out.extend_from_slice(l);
    }
    out
}

/// The mails of the inputs (each with the file it came from, if any), in
/// `format` or the one the first input shows. `None` when the format
/// cannot be told or a mailbox cannot be split. An stgit series names
/// patch files relative to it; `read` reads them.
///
/// ```
/// use rgit_porcelain::am::mailbox::split;
/// let mbox = b"From 1 Mon Sep 17 00:00:00 2001\nSubject: one\n\nbody\n".to_vec();
/// let dates = rgit_date::DateContext::from_vars(|_| None);
/// let mails = split(vec![(None, mbox)], None, false, &dates, |_| unreachable!())
///     .unwrap()
///     .unwrap();
/// assert_eq!(mails.len(), 1);
/// ```
///
/// # Errors
/// The errors of `read`.
pub fn split(
    inputs: Vec<(Option<PathBuf>, Vec<u8>)>,
    format: Option<Format>,
    keep_cr: bool,
    dates: &rgit_date::DateContext,
    mut read: impl FnMut(&Path) -> std::io::Result<Vec<u8>>,
) -> std::io::Result<Option<Vec<Vec<u8>>>> {
    let format = match format {
        Some(f) => f,
        None => match inputs.first().and_then(|(_, d)| detect_format(d)) {
            Some(f) => f,
            None => return Ok(None),
        },
    };
    let mut mails = Vec::new();
    for (path, data) in inputs {
        match format {
            Format::Mbox | Format::Mboxrd => {
                let opts = rgit_mailinfo::split::Options {
                    keep_cr,
                    mboxrd: format == Format::Mboxrd,
                    allow_bare: true,
                };
                match rgit_mailinfo::split::split(&data, &opts) {
                    Ok(m) => mails.extend(m),
                    Err(_) => return Ok(None),
                }
            }
            Format::Stgit => mails.push(stgit_to_mail(&data)),
            Format::Hg => mails.push(hg_to_mail(&data, dates)),
            Format::StgitSeries => {
                let base = path
                    .as_deref()
                    .and_then(Path::parent)
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                for line in String::from_utf8_lossy(&data).lines() {
                    let line = line.trim();
                    if line.is_empty() || line.starts_with('#') {
                        continue;
                    }
                    let d = read(&base.join(line))?;
                    mails.push(stgit_to_mail(&d));
                }
            }
        }
    }
    Ok(Some(mails))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formats() {
        assert!(detect_format(b"From x Mon Sep 17 00:00:00 2001\n") == Some(Format::Mbox));
        assert!(detect_format(b"\n   \nX-Fake: y\nFrom: a\n\nbody\n") == Some(Format::Mbox));
        assert!(detect_format(b"# HG changeset patch\n") == Some(Format::Hg));
        assert!(detect_format(b"subject\n\nFrom: a <a@b>\n\nbody\n") == Some(Format::Stgit));
        assert!(detect_format(b"").is_none());
    }
}
