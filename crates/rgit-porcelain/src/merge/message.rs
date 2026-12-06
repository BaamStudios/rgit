// SPDX-License-Identifier: MIT
//! The default merge message beyond its title line
//! (git-fmt-merge-msg(1)): how a head is named, the messages of the
//! annotated tags merged, and the shortlog of `merge.log` / `--log`.
//! Shared by `merge`, `fmt-merge-msg` and the library (#731).
//!
//! How a head is named was derived from the documentation and checked
//! against the `git` binary: a name that is a local branch, a tag or a
//! remote-tracking branch is called so with the name as given;
//! `<branch>~<n>` and `<branch>^` name the branch ("(early part)" unless
//! they are its tip); everything else is a "commit" with the name as
//! given.

use rgit_config::ConfigSet;
use rgit_hash::ObjectId;
use rgit_object::{Commit, Object, ObjectKind};
use rgit_revwalk::walk::{CommitInfo, CommitSource, Walk, WalkOptions};

use super::{HeadKind, Slot, fetch_origin};
use crate::Repo;
use crate::messages::merge as msg;

/// `--log` without a number (and `merge.log=true`).
pub const DEFAULT_LOG: usize = 20;

/// A commit to merge, with the name it was given.
#[derive(Debug, Clone)]
pub struct Head {
    /// The argument as given (the conflict label, the reflog).
    pub arg: String,
    /// The name in the message.
    pub name: String,
    /// How the message calls it.
    pub kind: HeadKind,
    /// The commit.
    pub commit: ObjectId,
    /// The message of an annotated tag that was named.
    pub tag_message: Option<Vec<u8>>,
    /// The raw object of a signed annotated tag that was named (it goes
    /// into the `mergetag` header of the merge commit).
    pub signed_tag: Option<Vec<u8>>,
    /// An annotated tag that is not in its natural place: `refs/tags/`
    /// under its own name holds another object (git-merge(1): such a tag
    /// is merged with `--no-ff` by default).
    pub misplaced_tag: bool,
}

/// The raw tag `object` when it is a signed tag of `commit` (checked
/// against the `git` binary: only signed tags give a `mergetag` header).
pub fn signed_tag(repo: &Repo, object: ObjectId, commit: ObjectId) -> Option<Vec<u8>> {
    if object == commit {
        return None;
    }
    let raw = repo.odb().read(&object).ok()??;
    if raw.kind != ObjectKind::Tag {
        return None;
    }
    rgit_object::split_signature(&raw.data).1?;
    Some(raw.data)
}

/// The `mergetag` headers for the merged `parents` (all but the first),
/// in parent order.
pub fn mergetags(heads: &[Head], parents: &[ObjectId]) -> Vec<rgit_object::Header> {
    parents
        .iter()
        .skip(1)
        .filter_map(|p| heads.iter().find(|h| h.commit == *p))
        .filter_map(|h| h.signed_tag.as_ref())
        .map(|raw| {
            let value = raw.strip_suffix(b"\n").unwrap_or(raw);
            rgit_object::Header::new("mergetag", value)
        })
        .collect()
}

/// Names the head `arg` (resolved to `commit`; `object` is what the name
/// resolved to before peeling).
pub fn name_head(repo: &Repo, arg: &str, object: ObjectId, commit: ObjectId) -> Head {
    let (tag_message, misplaced_tag) = match repo.read_object(&object) {
        Some(Object::Tag(t)) if object != commit => {
            let natural = t.name().is_some_and(|n| {
                let full = format!("refs/tags/{}", String::from_utf8_lossy(n));
                repo.refs.resolve(&full) == Some(object)
            });
            (Some(t.message().to_vec()), !natural)
        }
        _ => (None, false),
    };
    let (kind, name) = super::name_head(arg, &commit, tag_message.is_some(), |r| {
        repo.refs.resolve(r)
    });
    Head {
        arg: arg.to_string(),
        name,
        kind,
        commit,
        tag_message,
        signed_tag: signed_tag(repo, object, commit),
        misplaced_tag,
    }
}

/// The title line of merging `heads` into `into` (see [`super::title`]).
pub fn title(config: &ConfigSet, heads: &[Head], into: &str) -> String {
    super::title(
        config,
        heads.iter().map(|h| (&h.kind, h.name.as_str())),
        into,
    )
}

/// The number of shortlog entries `merge.log` asks for (`keys` in order:
/// `merge.log` for `merge`, then `merge.summary` for `fmt-merge-msg`): a
/// number, or a boolean (true means [`DEFAULT_LOG`]); 0 when unset.
pub fn log_limit(config: &ConfigSet, keys: &[&str]) -> usize {
    for key in keys {
        let Some(e) = config.get(key) else {
            continue;
        };
        return match e.value.as_ref() {
            None => DEFAULT_LOG,
            Some(v) => match String::from_utf8_lossy(v).trim().parse::<i64>() {
                Ok(n) => usize::try_from(n).unwrap_or(0),
                Err(_) => match rgit_config::value::parse_bool(Some(v)) {
                    Some(true) => DEFAULT_LOG,
                    _ => 0,
                },
            },
        };
    }
    0
}

/// The heading of a fetched head in the `--log` part: "<name>" from this
/// repository, "'<name>' of <url>" from another, "tag '<name>'" with the
/// source for tags, only the source for anything else.
fn fetch_log_heading(desc: &str) -> String {
    let o = fetch_origin(desc);
    let local = o.src == ".";
    match o.slot {
        Slot::Branch | Slot::Remote if local => o.name.trim_matches('\'').to_owned(),
        Slot::Branch | Slot::Remote => format!("{} of {}", o.name, o.src),
        Slot::Tag if local => format!("{} {}", msg::KIND_TAG, o.name),
        Slot::Tag => format!("{} {} of {}", msg::KIND_TAG, o.name, o.src),
        Slot::Head | Slot::Commit => o.src,
    }
}

/// A walk source over the repository's commits.
struct Commits<'a>(&'a Repo);

impl CommitSource for Commits<'_> {
    type Error = ();
    fn load(&mut self, id: &ObjectId) -> Result<CommitInfo, ()> {
        match self.0.read_object(id) {
            Some(Object::Commit(c)) => Ok(CommitInfo {
                parents: c.parents().map_err(|_| ())?,
                time: c
                    .committer()
                    .and_then(|s| s.time())
                    .map_or(0, |t| t.seconds),
            }),
            _ => Err(()),
        }
    }
}

/// Commits reachable from `tips` but not from `exclude`, newest first.
pub fn new_commits(repo: &Repo, tips: &[ObjectId], exclude: Option<&ObjectId>) -> Vec<ObjectId> {
    let mut walk = Walk::new(Commits(repo), WalkOptions::default());
    for tip in tips {
        if walk.push(tip, false).is_err() {
            return Vec::new();
        }
    }
    if let Some(x) = exclude {
        if walk.push(x, true).is_err() {
            return Vec::new();
        }
    }
    walk.collect_all().unwrap_or_default()
}

fn read_commit(repo: &Repo, id: &ObjectId) -> Option<Commit> {
    match repo.read_object(id)? {
        Object::Commit(c) => Some(c),
        _ => None,
    }
}

/// A name and address.
pub type Ident = (Vec<u8>, Vec<u8>);

/// The subject of a commit message as `%s` shows it: the first paragraph
/// (lines without trailing white space) joined by spaces.
pub fn subject(message: &[u8]) -> Vec<u8> {
    let trim = |l: &[u8]| -> usize {
        l.iter()
            .rposition(|b| !b.is_ascii_whitespace())
            .map_or(0, |i| i + 1)
    };
    let mut out = Vec::new();
    let mut started = false;
    for line in message.split(|&b| b == b'\n') {
        let line = &line[..trim(line)];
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

/// The credit lines before a shortlog (observed with the `git` binary):
/// "By <author>" when somebody else wrote some of the commits (with
/// counts for two authors, "and others" for more; most commits first,
/// then the newest), and "Via <committer>" when somebody else committed
/// the newest one. `me` are the current author and committer.
fn credits(commits: &[Commit], me: &[Option<Ident>; 2], comment: &str) -> Vec<u8> {
    let mut authors: Vec<(Ident, usize)> = Vec::new();
    for c in commits {
        let Some(a) = c.author() else { continue };
        let key = (a.name.to_vec(), a.email.to_vec());
        match authors.iter_mut().find(|(k, _)| *k == key) {
            Some((_, n)) => *n += 1,
            None => authors.push((key, 1)),
        }
    }
    let mut out = Vec::new();
    let all_mine = authors.iter().all(|(k, _)| Some(k) == me[0].as_ref());
    if !authors.is_empty() && !all_mine {
        authors.sort_by_key(|a| std::cmp::Reverse(a.1));
        let name = |i: usize| String::from_utf8_lossy(&authors[i].0.0).into_owned();
        let line = match authors.len() {
            1 => msg::credit_by_one(&name(0)),
            2 => msg::credit_by_two(&name(0), authors[0].1, &name(1), authors[1].1),
            _ => msg::credit_by_many(&name(0), authors[0].1),
        };
        out.extend_from_slice(format!("{comment} {line}\n").as_bytes());
    }
    if let Some(c) = commits.first().and_then(|c| c.committer()) {
        let key = (c.name.to_vec(), c.email.to_vec());
        if Some(&key) != me[1].as_ref() {
            let line = msg::credit_via(&String::from_utf8_lossy(&key.0));
            out.extend_from_slice(format!("{comment} {line}\n").as_bytes());
        }
    }
    out
}

/// How `head` is named in its shortlog and before its tag message
/// ("tag 'x' of <url>", "branch 'x'").
fn heading(head: &Head) -> String {
    match head.kind {
        HeadKind::Branch | HeadKind::Remote => head.name.clone(),
        HeadKind::Fetch => fetch_log_heading(&head.name),
        HeadKind::EarlyPart => format!("'{}' {}", head.name, msg::EARLY_PART),
        HeadKind::Tag => format!("{} '{}'", msg::KIND_TAG, head.name),
        HeadKind::Commit => format!("{} '{}'", msg::KIND_COMMIT, head.name),
    }
}

/// The shortlog of one head: the credit lines, "* side:" and up to
/// `limit` subjects of the commits merged (merges left out).
fn shortlog(
    repo: &Repo,
    head: &Head,
    ours: Option<&ObjectId>,
    limit: usize,
    me: &[Option<Ident>; 2],
    comment: &str,
) -> Vec<u8> {
    let commits: Vec<Commit> = new_commits(repo, std::slice::from_ref(&head.commit), ours)
        .iter()
        .filter_map(|id| read_commit(repo, id))
        .filter(|c| c.parents().map_or(0, |p| p.len()) < 2)
        .collect();
    let subjects: Vec<Vec<u8>> = commits.iter().map(|c| subject(c.message())).collect();
    // A head without new commits still gets its (empty) heading.
    let mut out = if subjects.is_empty() {
        Vec::new()
    } else {
        credits(&commits, me, comment)
    };
    out.extend_from_slice(b"* ");
    out.extend_from_slice(&rgit_bstr::to_bytes(&heading(head)));
    out.push(b':');
    if subjects.len() > limit {
        out.extend_from_slice(msg::commits_count(subjects.len()).as_bytes());
    }
    out.push(b'\n');
    for s in subjects.iter().take(limit) {
        out.extend_from_slice(b"  ");
        out.extend_from_slice(s);
        out.push(b'\n');
    }
    if subjects.len() > limit {
        out.extend_from_slice(b"  ...\n");
    }
    out
}

/// The messages of the annotated tags among `heads`, cleaned up, each
/// after an empty line, with a signature and what `verify` says about it
/// (the output of checking the raw tag; `None` adds nothing) as comments.
/// Several are each introduced by a comment line naming the tag (checked
/// against the `git` binary).
pub fn tag_part(
    heads: &[Head],
    comment: &[u8],
    mut verify: impl FnMut(&[u8]) -> Option<Vec<u8>>,
) -> Vec<u8> {
    let tagged: Vec<&Head> = heads.iter().filter(|h| h.tag_message.is_some()).collect();
    let several = tagged.len() > 1;
    let mut out = Vec::new();
    if several {
        out.push(b'\n');
    }
    for head in tagged {
        let Some(t) = &head.tag_message else { continue };
        let (text, sig) = rgit_object::split_signature(t);
        let body = rgit_commit::message::stripspace(text, None);
        if several {
            out.push(b'\n');
            out.extend_from_slice(comment);
            out.extend_from_slice(&rgit_bstr::to_bytes(&format!(" {}\n", heading(head))));
            out.extend_from_slice(&body);
        } else if !body.is_empty() {
            out.push(b'\n');
            out.extend_from_slice(&body);
        }
        // The signature and what checking it says, as comments
        // (observed with the `git` binary).
        if let (Some(sig), Some(raw)) = (sig, &head.signed_tag) {
            let mut shown = sig.to_vec();
            if !shown.ends_with(b"\n") {
                shown.push(b'\n');
            }
            if let Some(checked) = verify(raw) {
                shown.extend_from_slice(&checked);
            }
            out.push(b'\n');
            for line in shown.split_inclusive(|&b| b == b'\n') {
                out.extend_from_slice(comment);
                if line != b"\n" {
                    out.push(b' ');
                }
                out.extend_from_slice(line);
            }
        }
    }
    out
}

/// The shortlog to append to a message (with its leading empty line):
/// at most `log` subjects per head of the commits not in `ours`; `me`
/// are the current author and committer (credits name the others).
pub fn log_part(
    repo: &Repo,
    heads: &[Head],
    ours: Option<&ObjectId>,
    log: usize,
    me: &[Option<Ident>; 2],
    comment: &str,
) -> Vec<u8> {
    let mut out = Vec::new();
    if log == 0 {
        return out;
    }
    for head in heads {
        let s = shortlog(repo, head, ours, log, me, comment);
        if !s.is_empty() {
            out.push(b'\n');
            out.extend_from_slice(&s);
        }
    }
    out
}
