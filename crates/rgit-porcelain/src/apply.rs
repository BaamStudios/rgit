// SPDX-License-Identifier: MIT
//! The parts of applying a patch (`git apply`, `git am`) that do not
//! depend on how the result is reported: modes, submodule texts, the
//! three-way fallback, binary patches and the whitespace checks of added
//! lines. Parsing and hunk matching live in `rgit-apply`; the `apply`
//! command and the library's `Repository::apply` build on both.

use rgit_apply::{ApplyOptions, FilePatch, HunkResult, LineKind};
use rgit_diff::merge::{ConflictStyle, Favor};
use rgit_diff::ws_rule::{self, WsRule};
use rgit_hash::{HashKind, ObjectId};
use rgit_object::ObjectKind;
use rgit_odb::{ObjectDatabase, PrefixMatch};

pub mod session;

use crate::messages::apply as msg;

/// File type bits of a mode.
pub const S_IFMT: u32 = 0o170000;
/// A symbolic link.
pub const S_IFLNK: u32 = 0o120000;
/// A submodule (gitlink).
pub const GITLINK: u32 = 0o160000;

/// The mode git records for a patch mode: symbolic link, gitlink, or a
/// regular file that is executable when the owner execute bit is set.
#[must_use]
pub fn canonical_mode(m: u32) -> u32 {
    match m & S_IFMT {
        S_IFLNK => S_IFLNK,
        GITLINK => GITLINK,
        _ if m & 0o100 != 0 => 0o100755,
        _ => 0o100644,
    }
}

/// The contents of a gitlink in a patch (`Subproject commit <id>`).
#[must_use]
pub fn gitlink_text(id: &ObjectId) -> Vec<u8> {
    format!("Subproject commit {}\n", id.to_hex()).into_bytes()
}

/// The commit named by gitlink contents.
#[must_use]
pub fn gitlink_id(hash: HashKind, data: &[u8]) -> Option<ObjectId> {
    let hex = data.strip_prefix(b"Subproject commit ")?;
    let hex = hex.strip_suffix(b"\n").unwrap_or(hex);
    ObjectId::from_hex(hash, hex).ok()
}

/// `--inaccurate-eof`: the last lines of the last hunk, on both sides,
/// are taken to have no final line feed, whatever the patch says.
#[must_use]
pub fn inaccurate_eof(hunks: &[rgit_apply::Hunk]) -> Vec<rgit_apply::Hunk> {
    let mut hunks = hunks.to_vec();
    if let Some(h) = hunks.last_mut() {
        let pre = h.lines.iter().rposition(|l| l.kind != LineKind::Add);
        let post = h.lines.iter().rposition(|l| l.kind != LineKind::Remove);
        for k in [pre, post].into_iter().flatten() {
            if h.lines[k].text.ends_with(b"\n") {
                h.lines[k].text.pop();
            }
        }
    }
    hunks
}

/// An object name (possibly abbreviated, as on a patch's `index` line)
/// of an existing blob; an ambiguous prefix names the one blob among the
/// candidates.
#[must_use]
pub fn resolve_blob(odb: &ObjectDatabase, hash: HashKind, hex: &str) -> Option<ObjectId> {
    let is_blob =
        |id: &ObjectId| matches!(odb.header(id), Ok(Some(h)) if h.kind == ObjectKind::Blob);
    let id = if hex.len() == hash.hex_len() {
        ObjectId::from_hex(hash, hex.as_bytes()).ok()?
    } else {
        let prefix = rgit_hash::Prefix::from_hex(hash, hex.as_bytes()).ok()?;
        match odb.resolve_prefix(&prefix).ok()? {
            PrefixMatch::Unique(id) => id,
            PrefixMatch::Ambiguous(ids) => {
                let mut blobs = ids.into_iter().filter(is_blob);
                let one = blobs.next()?;
                if blobs.next().is_some() {
                    return None;
                }
                one
            }
            PrefixMatch::None => return None,
        }
    };
    (!id.is_null() && is_blob(&id)).then_some(id)
}

/// How the three-way fallback merges (`--3way` with `--ours`,
/// `--theirs`, `--union` and `merge.conflictStyle`).
#[derive(Debug, Clone, Copy)]
pub struct ThreeWayOptions {
    /// The conflict style.
    pub style: ConflictStyle,
    /// Which side wins conflicting lines.
    pub favor: Favor,
}

/// The outcome of [`three_way`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ThreeWay {
    /// The patch does not apply to the base either: apply it directly.
    NotApplicable,
    /// Merged cleanly into `ours`.
    Clean(Vec<u8>),
    /// Merged with conflict markers; `theirs` is the patched base (index
    /// stage 3).
    Conflicted {
        /// The content with conflict markers.
        content: Vec<u8>,
        /// The patched base.
        theirs: Vec<u8>,
    },
}

/// Merges the change of `patch` from `base` (the preimage named on the
/// `index` line, or empty for two additions) into `ours`, labelled
/// `ours`, `base` and `theirs` as git does.
#[must_use]
pub fn three_way(
    base: &[u8],
    ours: &[u8],
    patch: &FilePatch,
    matching: &ApplyOptions,
    options: ThreeWayOptions,
) -> ThreeWay {
    let applied = rgit_apply::apply_hunks(base, &patch.hunks, matching);
    if applied
        .hunks
        .iter()
        .any(|h| matches!(h, HunkResult::Failed { .. }))
    {
        return ThreeWay::NotApplicable;
    }
    let theirs = applied.content;
    let opts = rgit_diff::merge::MergeOptions {
        style: options.style,
        favor: options.favor,
        marker_size: 0,
        ours_label: b"ours",
        base_label: b"base",
        theirs_label: b"theirs",
        diff: rgit_diff::merge::merge_diff_options(),
    };
    let Ok(result) = rgit_diff::merge::merge(base, ours, &theirs, &opts) else {
        return ThreeWay::NotApplicable;
    };
    if result.is_clean() {
        ThreeWay::Clean(result.content)
    } else {
        ThreeWay::Conflicted {
            content: result.content,
            theirs,
        }
    }
}

/// The result of the binary patch `p` on `image`: the preimage must have
/// the object id of the `index` line, the result the new one; without
/// data the new blob is read with `read_blob`. The error is git's
/// message (`name` is the path as shown).
///
/// # Errors
/// The message of the check that failed.
pub fn binary_result(
    hash: HashKind,
    p: &FilePatch,
    image: &[u8],
    name: &str,
    read_blob: impl FnOnce(&ObjectId) -> Option<Vec<u8>>,
) -> Result<Vec<u8>, String> {
    let full = |o: &Option<String>| {
        o.as_deref()
            .filter(|h| h.len() == hash.hex_len())
            .and_then(|h| ObjectId::from_hex(hash, h.as_bytes()).ok())
    };
    let (old_id, new_id) = (full(&p.old_oid), full(&p.new_oid));
    let blob_id = |data: &[u8]| rgit_hash::hash_object(hash, "blob", data).expect("hashable");
    if p.binary_data.is_none() && (old_id.is_none() || new_id.is_none()) {
        return Err(msg::binary_without_index(name));
    }
    if let Some(old) = old_id {
        let have = blob_id(image);
        let expected = if old.is_null() { blob_id(b"") } else { old };
        if have != expected {
            return Err(msg::binary_preimage_mismatch(name, &have.to_hex()));
        }
    }
    let result = match &p.binary_data {
        Some((hunk, _)) if hunk.delta => {
            rgit_pack::apply_delta(image, &hunk.data).map_err(|_| msg::binary_delta_failed(name))?
        }
        Some((hunk, _)) => hunk.data.clone(),
        None => {
            let id = new_id.expect("checked");
            if id.is_null() {
                Vec::new()
            } else {
                read_blob(&id).ok_or_else(|| msg::binary_without_index(name))?
            }
        }
    };
    if let Some(new) = new_id {
        let got = blob_id(&result);
        let expected = if new.is_null() { blob_id(b"") } else { new };
        if got != expected {
            return Err(msg::binary_wrong_result(name, &new.to_hex(), &got.to_hex()));
        }
    }
    Ok(result)
}

/// `--whitespace=<action>` / `apply.whitespace`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum WsAction {
    /// `nowarn`: no checks.
    #[default]
    NoWarn,
    /// `warn`: report and apply.
    Warn,
    /// `fix` (`strip`): fix added lines and apply.
    Fix,
    /// `error`: report the first few and refuse.
    Error,
    /// `error-all`: report all and refuse.
    ErrorAll,
}

impl WsAction {
    /// The action named `v`.
    #[must_use]
    pub fn parse(v: &str) -> Option<WsAction> {
        Some(match v {
            "nowarn" => WsAction::NoWarn,
            "warn" => WsAction::Warn,
            "fix" | "strip" => WsAction::Fix,
            "error" => WsAction::Error,
            "error-all" => WsAction::ErrorAll,
            _ => return None,
        })
    }

    /// Whether whitespace errors stop the patch.
    #[must_use]
    pub fn is_fatal(self) -> bool {
        matches!(self, WsAction::Error | WsAction::ErrorAll)
    }
}

/// The whitespace error kinds in the order git names them.
pub const WS_KINDS: [u32; 5] = [
    ws_rule::BLANK_AT_EOL,
    ws_rule::SPACE_BEFORE_TAB,
    ws_rule::INDENT_WITH_NON_TAB,
    ws_rule::TAB_IN_INDENT,
    ws_rule::INCOMPLETE_LINE,
];

/// One line with whitespace errors.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WsError {
    /// The line in the patch input (1-based).
    pub line: usize,
    /// The error bits (`ws_rule` constants).
    pub errors: u32,
    /// The line without its line feed (before fixing).
    pub text: Vec<u8>,
    /// Whether it is an added line (fixed with `fix`).
    pub added: bool,
}

/// Looks for whitespace errors of `rule` in the added lines of `p`
/// (and in its context lines when `context`), fixing added lines when
/// `fix`. Binary patches have none.
pub fn check_whitespace(
    p: &mut FilePatch,
    rule: &WsRule,
    fix: bool,
    context: bool,
) -> Vec<WsError> {
    let mut found = Vec::new();
    if p.binary {
        return found;
    }
    // A symbolic link has no final line feed.
    let link = [p.old_mode, p.new_mode].contains(&Some(S_IFLNK));
    let incomplete_rule = rule.has(ws_rule::INCOMPLETE_LINE) && !link;
    for h in &mut p.hunks {
        for l in &mut h.lines {
            if l.kind == LineKind::Remove || (l.kind == LineKind::Context && !context) {
                continue;
            }
            let body = l.text.strip_suffix(b"\n").unwrap_or(&l.text).to_vec();
            let mut errors = ws_rule::check_line(&body, rule).errors;
            let incomplete = l.kind == LineKind::Add && incomplete_rule && !l.text.ends_with(b"\n");
            if incomplete {
                errors |= ws_rule::INCOMPLETE_LINE;
            }
            if fix && l.kind == LineKind::Add {
                l.text = ws_rule::fix_line(&l.text, rule);
                if incomplete {
                    l.text.push(b'\n');
                }
            }
            if WS_KINDS.iter().all(|bit| errors & bit == 0) {
                continue;
            }
            found.push(WsError {
                line: l.line,
                errors,
                text: body,
                added: l.kind == LineKind::Add,
            });
        }
    }
    found
}

/// New blank lines at the end of the file in the last hunk of `p` (when
/// it ends the file: less than the usual trailing context); removed when
/// `fix`. Returns the input line of the first one.
pub fn blank_at_eof(p: &mut FilePatch, fix: bool, unidiff_zero: bool) -> Option<usize> {
    if p.binary {
        return None;
    }
    let h = p.hunks.last_mut()?;
    if h.trailing >= 3 || unidiff_zero {
        return None;
    }
    let run = h
        .lines
        .iter()
        .rev()
        .take_while(|l| l.kind != LineKind::Remove && ws_rule::is_blank(&l.text))
        .count();
    let tail = h.lines.len() - run;
    let blank = h.lines[tail..]
        .iter()
        .filter(|l| l.kind == LineKind::Add)
        .count();
    if blank == 0 {
        return None;
    }
    let line = h.lines[tail..]
        .iter()
        .find(|l| l.kind == LineKind::Add)
        .map_or(0, |l| l.line);
    if fix {
        let mut k = 0;
        h.lines.retain(|l| {
            k += 1;
            k <= tail || l.kind != LineKind::Add
        });
        h.new_count -= blank;
        p.added = p.added.saturating_sub(blank);
        h.finish();
    }
    Some(line)
}

/// The names of the whitespace errors in `errors`, as git lists them
/// (`trailing whitespace, space before tab in indent`).
#[must_use]
pub fn ws_error_names(errors: u32) -> String {
    let names = [
        msg::WS_TRAILING,
        msg::WS_SPACE_BEFORE_TAB,
        msg::WS_INDENT_WITH_SPACES,
        msg::WS_TAB_IN_INDENT,
        msg::WS_INCOMPLETE,
    ];
    WS_KINDS
        .iter()
        .zip(names)
        .filter(|(bit, _)| errors & **bit != 0)
        .map(|(_, n)| n)
        .collect::<Vec<_>>()
        .join(", ")
}
