// SPDX-License-Identifier: MIT
//! The todo list of `--rebase-merges`: the command line collects the
//! commits (`rev-list`, patch ids, `rebase.instructionFormat`) and
//! [`rgit_porcelain::sequencer::merges`] builds the list.

use std::collections::{HashMap, HashSet};

use rgit_hash::ObjectId;
use rgit_object::Object;
use rgit_porcelain::sequencer::merges::{self as shared, Graph, MAX_LABEL_LENGTH, Node};

use super::todo::Todo;
use super::{Repo, lossy, merge_bases, walk};
use crate::prelude::*;

/// What the list is made of.
pub(crate) struct Params {
    /// The commits not to rebase start here (`^restrict`).
    pub restrict: Option<ObjectId>,
    /// Commits already upstream are dropped.
    pub upstream: Option<ObjectId>,
    pub head: ObjectId,
    pub reapply: bool,
    pub keep_empty: bool,
    pub quiet: bool,
    /// `--rebase-merges=rebase-cousins`.
    pub cousins: bool,
    /// `--root --onto`: root commits go onto the new base.
    pub root_onto: bool,
}

/// The repository's names for [`shared::todo_list`].
struct Names<'r> {
    repo: &'r Repo,
    formatted: &'r HashMap<ObjectId, String>,
    abbrev_len: usize,
}

impl shared::Names for Names<'_> {
    type Error = Die;

    fn abbrev(&mut self, id: &ObjectId) -> String {
        self.repo.abbrev(id, self.abbrev_len)
    }

    fn describe(&mut self, id: &ObjectId) -> String {
        match self.repo.read_object(id) {
            _ if self.formatted.contains_key(id) => self.formatted[id].clone(),
            Some(Object::Commit(c)) => lossy(&rgit_commit::message::subject(c.message())),
            _ => String::new(),
        }
    }

    fn pick_line(&mut self, id: &ObjectId) -> Result<Option<String>, Die> {
        let Some(Object::Commit(commit)) = self.repo.read_object(id) else {
            return Ok(None);
        };
        super::pick_description(self.repo, &commit).map(Some)
    }
}

/// The todo list of `--rebase-merges`.
pub(crate) fn todo_list(ctx: &Context, repo: &Repo, p: &Params) -> Result<Todo, Die> {
    let mut args = vec!["--topo-order".to_owned()];
    if let Some(r) = p.restrict {
        args.push(format!("^{}", r.to_hex()));
    }
    args.push(p.head.to_hex());
    let commits = walk(ctx, &args)?;
    let skipped = if p.reapply {
        HashSet::new()
    } else {
        super::upstream_equivalents(ctx, repo, &commits, p.upstream, p.head)?
    };
    let mut nodes: HashMap<ObjectId, Node> = HashMap::new();
    let mut dropped: HashSet<ObjectId> = HashSet::new();
    let mut warned = false;
    for c in &commits {
        let Some(Object::Commit(commit)) = repo.read_object(c) else {
            return Err(Die::Fatal(crate::messages::sequencer::could_not_parse(
                &c.to_hex(),
            )));
        };
        let parents = commit.parents().unwrap_or_default();
        if skipped.contains(c) {
            super::warn_skipped(repo, c, p.quiet);
            warned = true;
            dropped.insert(*c);
        } else if parents.len() <= 1 && !p.keep_empty && super::is_empty_commit(repo, &commit) {
            dropped.insert(*c);
        }
        let subject = lossy(&rgit_commit::message::subject(commit.message()));
        nodes.insert(*c, Node { parents, subject });
    }
    if warned {
        super::advise_skipped(ctx, repo)?;
    }
    // `rebase.instructionFormat` describes the commits (and names labels).
    let mut ids: Vec<ObjectId> = commits.clone();
    for c in &commits {
        for parent in &nodes[c].parents {
            if !nodes.contains_key(parent) && !ids.contains(parent) {
                ids.push(*parent);
            }
        }
    }
    let formatted = super::formatted_onelines(ctx, repo, &ids)?.unwrap_or_default();
    for (id, node) in nodes.iter_mut() {
        if let Some(line) = formatted.get(id) {
            node.subject = line.clone();
        }
    }
    let bases: HashSet<ObjectId> = match p.restrict {
        Some(r) => merge_bases(repo, &r, &p.head)?.into_iter().collect(),
        None => HashSet::new(),
    };

    let branches = shared::branch_names(repo.refs.list("refs/heads/"));
    let max_label = repo
        .config
        .int("rebase.maxlabellength")
        .ok()
        .flatten()
        .and_then(|v| usize::try_from(v).ok())
        .unwrap_or(MAX_LABEL_LENGTH);
    let graph = Graph {
        commits,
        nodes,
        dropped,
        bases,
        branches,
        head: p.head,
        restricted: p.restrict.is_some(),
        cousins: p.cousins,
        root_onto: p.root_onto,
        max_label,
        hex_len: repo.hash.hex_len(),
    };
    shared::todo_list(
        &mut Names {
            repo,
            formatted: &formatted,
            abbrev_len: repo.default_abbrev(),
        },
        &graph,
    )
}
