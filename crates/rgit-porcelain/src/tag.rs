// SPDX-License-Identifier: MIT
//! Creating and deleting tags, shared by `git tag` and the library
//! (ADR 0005, step 8, #730): the name check, the message (cleanup,
//! trailers, the editor template), the tag object (signed by the caller's
//! callback), the reflog message, the reference update and deletion.
//! Running an editor and signing stay with the caller.

use rgit_commit::message::{self as cmsg, Cleanup};
use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_object::fsck::{self, Control, Severity};
use rgit_object::{Object, ObjectKind, Signature, Tag};
use rgit_refs::files::FilesStore;
use rgit_refs::name::{RefNameFlags, check_refname_format};
use rgit_refs::{RefHooks, RefStore, RefUpdate, Target, Transaction, TransactionError};

use crate::messages::tag as msg;
use crate::{Error, Repo, Result};

/// Where tags live.
pub const PREFIX: &str = "refs/tags/";

/// The reference of tag `name` (`refs/tags/<name>`).
///
/// # Errors
/// `name` is no valid tag name (git's message).
pub fn refname(name: &str) -> Result<String> {
    let refname = format!("{PREFIX}{name}");
    if name.starts_with('-')
        || name == "HEAD"
        || check_refname_format(&rgit_bstr::to_bytes(&refname), RefNameFlags::STRICT).is_err()
    {
        return Err(Error::fatal(msg::invalid_name(name)));
    }
    Ok(refname)
}

/// `--cleanup=<mode>` of `git tag` (`None`: `strip`).
///
/// # Errors
/// An unknown mode.
pub fn parse_cleanup(mode: Option<&str>) -> Result<Cleanup> {
    match mode {
        None | Some("strip") => Ok(Cleanup::Strip),
        Some("whitespace") => Ok(Cleanup::Whitespace),
        Some("verbatim") => Ok(Cleanup::Verbatim),
        Some(m) => Err(Error::fatal(msg::invalid_cleanup(m))),
    }
}

/// The comment string of the message (`core.commentChar` /
/// `core.commentString`, the last one wins; `auto` falls back to `#`).
pub fn comment_string(config: &ConfigSet) -> String {
    let v = config
        .entries()
        .iter()
        .rev()
        .find(|e| e.name == "core.commentchar" || e.name == "core.commentstring")
        .and_then(|e| e.value.as_ref())
        .map(|v| String::from_utf8_lossy(v).into_owned());
    match v.as_deref() {
        Some(s) if !s.is_empty() && s != "auto" => s.to_owned(),
        _ => "#".into(),
    }
}

/// Appends the commented instructions of the editor template for tag
/// `name` to `message`.
pub fn append_template(message: &mut Vec<u8>, name: &str, comment: &str, cleanup: Cleanup) {
    let text = if cleanup == Cleanup::Strip {
        msg::template_strip(name, comment)
    } else {
        msg::template_keep(name, comment)
    };
    for l in text.lines() {
        message.extend_from_slice(comment.as_bytes());
        if !l.is_empty() {
            message.push(b' ');
        }
        message.extend_from_slice(l.as_bytes());
        message.push(b'\n');
    }
}

/// Whether `line` looks like a trailer (`<token>: <value>`).
fn is_trailer(line: &[u8]) -> bool {
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return false;
    };
    colon > 0
        && line[..colon]
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || *b == b'-')
}

/// `--trailer <token>[(=|:)<value>]...`: appended to the trailer block at
/// the end of `message`, or as a new paragraph.
pub fn add_trailers(message: &[u8], trailers: &[String]) -> Vec<u8> {
    let mut lines = Vec::new();
    for t in trailers {
        let (token, value) = match t.find(['=', ':']) {
            Some(i) => (t[..i].trim(), t[i + 1..].trim()),
            None => (t.trim(), ""),
        };
        lines.push(format!("{token}: {value}\n"));
    }
    let trimmed_len = message
        .iter()
        .rposition(|b| !b.is_ascii_whitespace())
        .map_or(0, |p| p + 1);
    let mut out;
    if trimmed_len == 0 {
        out = message.to_vec();
    } else {
        let body = &message[..trimmed_len];
        let last_para = match body.windows(2).rposition(|w| w == b"\n\n") {
            Some(p) => &body[p + 2..],
            None => body,
        };
        let has_block = body.windows(2).any(|w| w == b"\n\n")
            && last_para.split(|&b| b == b'\n').all(is_trailer);
        out = body.to_vec();
        out.extend_from_slice(if has_block { b"\n" } else { b"\n\n" });
    }
    for l in lines {
        out.extend_from_slice(l.as_bytes());
    }
    out
}

/// Cleans up a tag message as `mode` says ([`cmsg::cleanup`]).
pub fn cleanup(message: &[u8], mode: Cleanup, comment: &str) -> Vec<u8> {
    cmsg::cleanup(message, mode, comment)
}

/// Why [`write_object`] made no tag object.
#[derive(Debug)]
#[non_exhaustive]
pub enum ObjectError<E> {
    /// The signing callback failed.
    Sign(E),
    /// The object would not pass the checks of `git mktag`, or it could
    /// not be written; the text is git's message.
    Fatal(Error),
}

/// A new tag object.
#[derive(Debug, Clone, Copy)]
pub struct NewTag<'a> {
    /// The tag's name (short).
    pub name: &'a str,
    /// The tagged object.
    pub target: ObjectId,
    /// Its type.
    pub kind: ObjectKind,
    /// The tagger.
    pub tagger: &'a Signature,
    /// The message, cleaned up.
    pub message: &'a [u8],
}

/// Signs the bytes of a tag object: returns the signature to append.
pub type Sign<'a, E> = &'a mut dyn FnMut(&[u8]) -> std::result::Result<Vec<u8>, E>;

/// Writes the tag object `tag` into the object database of `repo` and
/// returns its id. `sign` gets the object without signature and returns
/// the signature to append (`git tag -s`).
///
/// # Errors
/// The signing callback failed; the object fails the checks of
/// `git mktag`; the object could not be written.
pub fn write_object<E>(
    repo: &Repo,
    tag: &NewTag<'_>,
    sign: Option<Sign<'_, E>>,
) -> std::result::Result<ObjectId, ObjectError<E>> {
    let mut data = Tag::new(
        tag.target,
        tag.kind,
        // A name that is not UTF-8 (escaped) goes in as its raw bytes.
        rgit_bstr::to_bytes(tag.name).into_owned(),
        Some(tag.tagger),
        tag.message.to_vec(),
    )
    .serialize();
    if let Some(sign) = sign {
        let signature = sign(&data).map_err(ObjectError::Sign)?;
        data.extend_from_slice(&signature);
    }
    check_object(repo.hash, &data).map_err(ObjectError::Fatal)?;
    repo.odb()
        .write(ObjectKind::Tag, &data)
        .map_err(|e| ObjectError::Fatal(Error::fatal(e.to_string())))
}

/// The checks of `git mktag` on a tag object.
///
/// # Errors
/// The first problem (git's message).
pub fn check_object(hash: HashKind, data: &[u8]) -> Result<()> {
    let mut problem = None;
    fsck::check_tag(hash, data, &mut |f| {
        if matches!(f.id.default_severity(), Severity::Fatal | Severity::Error) {
            problem.get_or_insert_with(|| f.to_string());
        }
        Control::Continue
    });
    match problem {
        Some(p) => Err(Error::fatal(p)),
        None => Ok(()),
    }
}

/// The message of an annotated tag `existing` replaced by a new one (its
/// text without signature), to start editing with.
pub fn old_message(repo: &Repo, existing: &ObjectId) -> Option<Vec<u8>> {
    match repo.read_object(existing)? {
        Object::Tag(t) => Some(t.message_and_signature().0.to_vec()),
        _ => None,
    }
}

/// The reflog message of creating or updating a tag of `target` (a `kind`
/// object): `tag: tagging <abbrev> (<subject>, <date>)` for a commit.
pub fn reflog_message(repo: &Repo, target: &ObjectId, kind: ObjectKind, abbrev: usize) -> String {
    let what = match kind {
        ObjectKind::Commit => match repo.read_object(target) {
            Some(Object::Commit(c)) => {
                let subject = String::from_utf8_lossy(cmsg::first_line(c.message())).into_owned();
                let date = c
                    .committer()
                    .and_then(|s| s.time())
                    .and_then(|t| short_date(t.seconds))
                    .unwrap_or_default();
                msg::reflog_commit(&subject, &date)
            }
            _ => String::new(),
        },
        ObjectKind::Tree => msg::REFLOG_TREE.to_owned(),
        ObjectKind::Blob => msg::REFLOG_BLOB.to_owned(),
        ObjectKind::Tag => msg::REFLOG_TAG.to_owned(),
    };
    msg::reflog_tagging(&repo.abbrev(target, abbrev), &what)
}

/// `YYYY-MM-DD` of `secs` in UTC.
fn short_date(secs: i64) -> Option<String> {
    let mode = rgit_date::parse_date_mode("short", false).ok()?;
    rgit_date::show_date(
        secs.max(0) as u64,
        0,
        &mode,
        &rgit_date::DateContext::utc(0),
    )
    .ok()
}

/// What the tag `refname` holds now, if it exists (also through a
/// symbolic reference).
pub fn existing(store: &FilesStore, refname: &str) -> Option<ObjectId> {
    match store.read_raw(refname) {
        Ok(Some(_)) => store.resolve_oid(refname).ok().flatten(),
        _ => None,
    }
}

/// Points tag `refname` at `new` (`existing`: what it held), with the
/// reflog `message`; `create_reflog` creates its reflog whatever
/// `core.logAllRefUpdates` says.
///
/// # Errors
/// The reference transaction failed.
pub fn update(
    store: &FilesStore,
    hooks: &mut dyn RefHooks,
    refname: &str,
    new: ObjectId,
    existing: Option<ObjectId>,
    message: &str,
    create_reflog: bool,
) -> std::result::Result<(), TransactionError> {
    let update = match existing {
        Some(old) => RefUpdate::update(refname, new, Some(old)),
        None => RefUpdate::create(refname, new),
    }
    .message(message)
    .create_reflog(create_reflog);
    let mut tx = Transaction::new(store);
    tx.push(update)?;
    tx.commit(hooks)
}

/// The tags of `names` (short) that exist: `(name, what it holds)`, and
/// the names that do not.
pub fn find<'n>(
    store: &FilesStore,
    names: &'n [String],
) -> (Vec<(&'n str, ObjectId)>, Vec<&'n str>) {
    let mut found = Vec::new();
    let mut missing = Vec::new();
    for name in names {
        match store.read_raw(&format!("{PREFIX}{name}")) {
            Ok(Some(Target::Object(oid))) => found.push((name.as_str(), oid)),
            _ => missing.push(name.as_str()),
        }
    }
    (found, missing)
}

/// Why [`delete`] deleted nothing.
#[derive(Debug)]
#[non_exhaustive]
pub enum DeleteError {
    /// A name was refused before anything was locked.
    Name(TransactionError),
    /// The transaction failed.
    Failed(TransactionError),
}

/// `git tag -d`: deletes the tags `found` (from [`find`]) in one
/// transaction, with their reflogs.
///
/// # Errors
/// [`DeleteError`]; nothing was deleted.
pub fn delete(
    store: &FilesStore,
    hooks: &mut dyn RefHooks,
    hash: HashKind,
    found: &[(&str, ObjectId)],
) -> std::result::Result<(), DeleteError> {
    let mut tx = Transaction::new(store);
    // As in git, no old value is expected: the hooks see the null id.
    for (name, _) in found {
        let refname = format!("{PREFIX}{name}");
        tx.push(RefUpdate::delete(refname.as_str(), hash, None).no_deref(true))
            .map_err(DeleteError::Name)?;
    }
    tx.commit(hooks).map_err(DeleteError::Failed)
}
