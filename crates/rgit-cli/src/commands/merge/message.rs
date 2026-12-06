// SPDX-License-Identifier: MIT
//! The messages `merge` writes: the default merge commit message
//! (git-fmt-merge-msg(1): "Merge branch 'x' into y", the tag message, the
//! `--log` shortlog) and the `--squash` message (`SQUASH_MSG`).
//!
//! How a head is named was derived from the documentation and checked
//! against the `git` binary: a name that is a local branch, a tag or a
//! remote-tracking branch is called so with the name as given; `<branch>~<n>`
//! and `<branch>^` name the branch ("(early part)" unless they are its
//! tip); everything else is a "commit" with the name as given.

use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_porcelain::merge::message as core;

use crate::history::pretty;
use crate::messages::merge as msg;
use crate::repository::Repo;

/// How the merge message calls a head.
pub(crate) use rgit_porcelain::merge::HeadKind as Kind;

/// A commit to merge, with the name it was given.
pub(crate) use rgit_porcelain::merge::message::Head;

pub(crate) use rgit_porcelain::merge::message::{mergetags, name_head, signed_tag};

/// The full ref name `name` stands for, if any.
pub(super) fn dwim(repo: &Repo, name: &str) -> Option<String> {
    rgit_porcelain::merge::dwim_candidates(name).find(|c| repo.refs.resolve(c).is_some())
}

/// Commits reachable from `tip` but not from `exclude`, newest first.
pub(crate) fn new_commits(repo: &Repo, tip: &ObjectId, exclude: Option<&ObjectId>) -> Vec<ObjectId> {
    core::new_commits(repo, std::slice::from_ref(tip), exclude)
}

/// The name and address of the current author and committer.
fn current_idents(repo: &Repo) -> [Option<core::Ident>; 2] {
    use rgit_ident::ident::{IdentConfig, Resolver, Role, Strictness};
    let env = rgit_config::SystemEnv::default();
    let Ok(cfg) = IdentConfig::from_config(&repo.config) else {
        return [None, None];
    };
    let r = Resolver::new(&cfg, &env);
    [Role::Author, Role::Committer].map(|role| {
        r.name_email(role, Strictness::Lenient)
            .ok()
            .map(|(n, e)| (n.to_vec(), e.to_vec()))
    })
}

/// The default message of merging `head` into `into` (`HEAD` when
/// detached), with the tag message and a shortlog of at most `log`
/// commits.
pub(crate) fn default_message(
    repo: &Repo,
    heads: &[Head],
    into: &str,
    ours: Option<&ObjectId>,
    log: usize,
) -> Vec<u8> {
    // Branch names that are not UTF-8 go into the message as their bytes.
    let mut out = rgit_bstr::to_bytes(&core::title(&repo.config, heads, into)).into_owned();
    out.push(b'\n');
    out.extend_from_slice(&tag_part(repo, heads));
    out.extend_from_slice(&log_part(repo, heads, ours, log));
    out
}

/// The messages of the annotated tags among `heads` (see
/// [`core::tag_part`]), signatures checked with the configured programs.
pub(crate) fn tag_part(repo: &Repo, heads: &[Head]) -> Vec<u8> {
    let comment = crate::comment::comment(&repo.config)
        .map(|c| c.or_hash())
        .unwrap_or_else(|_| b"#".to_vec());
    core::tag_part(heads, &comment, |raw| {
        let settings = crate::signing::Settings::from_config(&repo.config).ok()?;
        let (payload, signature) = crate::signing::verify::tag_signature(raw)?;
        Some(crate::signing::verify::check(&settings, &payload, &signature).output)
    })
}

/// The shortlog to append to a message (with its leading empty line).
pub(crate) fn log_part(repo: &Repo, heads: &[Head], ours: Option<&ObjectId>, log: usize) -> Vec<u8> {
    if log == 0 {
        return Vec::new();
    }
    let me = current_idents(repo);
    let comment = crate::commands::commit::comment_string(repo, b"").unwrap_or_else(|_| "#".to_owned());
    core::log_part(repo, heads, ours, log, &me, &comment)
}

fn read_commit(repo: &Repo, id: &ObjectId) -> Option<rgit_object::Commit> {
    match repo.read_object(id)? {
        rgit_object::Object::Commit(c) => Some(c),
        _ => None,
    }
}

/// `SQUASH_MSG`: "Squashed commit of the following:" and the commits
/// merged in `log --pretty=medium` form.
pub(super) fn squash_message(repo: &Repo, theirs: &[ObjectId], ours: Option<&ObjectId>) -> Vec<u8> {
    let mut out = msg::SQUASHED_HEADER.as_bytes().to_vec();
    out.extend_from_slice(b"\n\n");
    let style = pretty::Style {
        pretty: pretty::Pretty::Medium,
        mailmap: None,
        date_mode: rgit_date::DateMode::default(),
        date_ctx: rgit_date::DateContext::from_env(),
        commit_color: None,
        zero: false,
        tab_width: None,
        highlight: None,
    };
    let mut first = true;
    // Like `log --no-merges`.
    for id in core::new_commits(repo, theirs, ours) {
        let Some(commit) = read_commit(repo, &id) else {
            continue;
        };
        if commit.parents().map_or(0, |p| p.len()) > 1 {
            continue;
        }
        let merge_parents: Vec<String> = Vec::new();
        let id = &id;
        let raw = match repo.odb().read(id) {
            Ok(Some(r)) if r.kind == ObjectKind::Commit => r.data,
            _ => Vec::new(),
        };
        let name = id.to_hex();
        let entry = pretty::Entry {
            name: &name,
            shown_parents: &[],
            merge_parents: &merge_parents,
            commit: &commit,
            raw: &raw,
            decoration: &[],
            signature: &[],
            reflog: None,
            as_mail: false,
            full_id: name.clone(),
            notes: &[],
        };
        pretty::write_entry(&mut out, &style, &entry, first);
        first = false;
    }
    out
}

/// The comment block listing the conflicted paths (appended to
/// `MERGE_MSG`).
pub(super) fn conflicts_block(comment: &str, paths: &[Vec<u8>], quote: bool) -> Vec<u8> {
    rgit_porcelain::merge::conflicts_block(comment, paths.iter().map(Vec::as_slice), quote)
}
