// SPDX-License-Identifier: MIT
//! The todo list of `--rebase-merges` (#731; Documentation/git-rebase.adoc,
//! "REBASING MERGES", `rebase.rebaseMerges`, `rebase.maxLabelLength`),
//! shared by the command line and the library.
//!
//! The commits are split into first-parent chains, oldest commit first:
//! a commit continues the chain of its first parent unless an older
//! commit already did (then the parent gets a `branch-point` label and
//! the commit starts a chain of its own). Each chain is written as
//! `reset <base>`, its `pick`s and `merge`s and a closing `label`; the
//! chain ending at `HEAD` comes last. The second and further parents of
//! a merge are named by labels derived from a local branch pointing at
//! them or from the merge's subject. Commits whose base lies outside the
//! rebased range keep it unless `rebase-cousins` is asked for.
//!
//! The order of the chains, the label names and the comments were taken
//! from the behaviour of the `git` binary on many random branch shapes.

use std::collections::{HashMap, HashSet};

use rgit_hash::ObjectId;

use super::todo::{Cmd, Item, Line, Todo};

/// A commit of the range.
#[derive(Debug, Clone)]
pub struct Node {
    /// Its parents.
    pub parents: Vec<ObjectId>,
    /// Its description (`rebase.instructionFormat` or the subject).
    pub subject: String,
}

/// The commits of the range and what names them.
#[derive(Debug)]
pub struct Graph {
    /// The commits of `^restrict head` as `rev-list --topo-order` lists
    /// them.
    pub commits: Vec<ObjectId>,
    /// Each commit of `commits`.
    pub nodes: HashMap<ObjectId, Node>,
    /// Commits left out (already upstream, or empty without
    /// `--keep-empty`); merges among them are still replayed.
    pub dropped: HashSet<ObjectId>,
    /// The merge bases of `restrict` and `head` (they become `onto`).
    pub bases: HashSet<ObjectId>,
    /// Local branches by the commit they point to ([`branch_names`]).
    pub branches: HashMap<ObjectId, String>,
    /// The tip.
    pub head: ObjectId,
    /// Whether the range is restricted (not `--root`): `onto` is then a
    /// label in use.
    pub restricted: bool,
    /// `--rebase-merges=rebase-cousins`.
    pub cousins: bool,
    /// `--root --onto`: root commits go onto the new base.
    pub root_onto: bool,
    /// `rebase.maxLabelLength`.
    pub max_label: usize,
    /// The length of a full hexadecimal object name.
    pub hex_len: usize,
}

/// What [`todo_list`] needs from the repository.
pub trait Names {
    /// How it fails.
    type Error;
    /// The abbreviated name of `id`.
    fn abbrev(&mut self, id: &ObjectId) -> String;
    /// The description of a commit outside the range (a parent the
    /// chain keeps).
    fn describe(&mut self, id: &ObjectId) -> String;
    /// The rest of the `pick` line of `id` (`<abbrev> # <subject>`),
    /// `None` when it cannot be read.
    ///
    /// # Errors
    /// As the implementation decides.
    fn pick_line(&mut self, id: &ObjectId) -> Result<Option<String>, Self::Error>;
}

/// The default of `rebase.maxLabelLength` (observed).
pub const MAX_LABEL_LENGTH: usize = 234;

/// Label names in use.
struct Labels {
    used: HashSet<String>,
    max: usize,
    hex_len: usize,
}

impl Labels {
    /// A label for `wanted` (sanitized, truncated and made unique).
    fn make(&mut self, wanted: &str, fallback: impl FnOnce() -> String) -> String {
        let mut name = truncate(&sanitize(wanted), self.max);
        if name.is_empty() {
            name = fallback();
        }
        let taken = |used: &HashSet<String>, n: &str| {
            used.contains(&n.to_ascii_lowercase())
                || (n.len() == self.hex_len && n.bytes().all(|b| b.is_ascii_hexdigit()))
        };
        let mut unique = name.clone();
        let mut k = 2;
        while taken(&self.used, &unique) {
            unique = format!("{name}-{k}");
            k += 1;
        }
        self.used.insert(unique.to_ascii_lowercase());
        unique
    }
}

/// Characters other than ASCII letters and digits become `-` (one for a
/// run of them, none at the start); other bytes are kept.
fn sanitize(s: &str) -> String {
    let mut out = String::new();
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() || !ch.is_ascii() {
            out.push(ch);
        } else if !out.is_empty() && !out.ends_with('-') {
            out.push('-');
        }
    }
    out
}

/// Cuts `name` to `max` (`rebase.maxLabelLength`): ASCII characters
/// must end before the last byte, others may use it (observed).
fn truncate(name: &str, max: usize) -> String {
    let mut out = String::new();
    for ch in name.chars() {
        let n = ch.len_utf8();
        let fits = if ch.is_ascii() {
            out.len() + n < max
        } else {
            out.len() + n <= max
        };
        if !fits {
            break;
        }
        out.push(ch);
    }
    out
}

/// The name a merge's subject gives to the branch it merged: the first
/// quoted name after `Merge `, the source of a pull request, or the
/// whole subject.
fn name_from_subject(subject: &str) -> &str {
    if let Some(rest) = subject.strip_prefix("Merge ") {
        if let Some(q) = rest.find('\'')
            && let Some(len) = rest[q + 1..].find('\'')
        {
            return &rest[q + 1..q + 1 + len];
        }
        if rest.starts_with("pull request ")
            && let Some(at) = rest.find(" from ")
        {
            return &rest[at + " from ".len()..];
        }
    }
    subject
}

/// The short names of local branches (`refs/heads/...`, as listed) by
/// the commit they point to; of several on one commit the last in name
/// order wins.
pub fn branch_names(mut heads: Vec<(String, ObjectId)>) -> HashMap<ObjectId, String> {
    heads.sort();
    let mut branches = HashMap::new();
    for (name, id) in heads {
        let short = name.strip_prefix("refs/heads/").unwrap_or(&name).to_owned();
        branches.insert(id, short);
    }
    branches
}

/// The todo list of `--rebase-merges` for `g`.
///
/// # Errors
/// The errors of `names`.
pub fn todo_list<N: Names>(names: &mut N, g: &Graph) -> Result<Todo, N::Error> {
    let commits = &g.commits;
    let nodes = &g.nodes;
    let dropped = &g.dropped;
    let bases = &g.bases;
    let branches = &g.branches;
    let mut labels = Labels {
        // git does not keep `onto` free with `--root` (observed).
        used: g
            .restricted
            .then(|| "onto".to_owned())
            .into_iter()
            .collect(),
        max: g.max_label,
        hex_len: g.hex_len,
    };

    // The tips: the merged branches, oldest merge first, and `HEAD`; each
    // merged branch is labelled by the first merge.
    let mut label_of: HashMap<ObjectId, String> = HashMap::new();
    let mut tips: Vec<Vec<ObjectId>> = Vec::new();
    for c in commits {
        let node = &nodes[c];
        let mut group = Vec::new();
        for mp in node.parents.iter().skip(1) {
            if nodes.contains_key(mp) && !label_of.contains_key(mp) {
                let wanted = match branches.get(mp) {
                    Some(b) => b.clone(),
                    None => name_from_subject(&node.subject).to_owned(),
                };
                let l = labels.make(&wanted, || format!("rev-{}", names.abbrev(mp)));
                label_of.insert(*mp, l);
                group.push(*mp);
            }
        }
        if !group.is_empty() {
            tips.push(group);
        }
    }
    if nodes.contains_key(&g.head) {
        tips.push(vec![g.head]);
    }
    // Then the branch points: a second commit on top of the same parent.
    let mut has_child: HashSet<ObjectId> = HashSet::new();
    for c in commits {
        if let Some(fp) = nodes[c].parents.first()
            && nodes.contains_key(fp)
            && !has_child.insert(*fp)
            && !label_of.contains_key(fp)
        {
            let l = labels.make("branch-point", String::new);
            label_of.insert(*fp, l);
        }
    }

    // The chains: from each tip along the first parents, the oldest
    // merged branch first.
    let mut assigned: HashSet<ObjectId> = HashSet::new();
    let mut chains: Vec<Vec<ObjectId>> = Vec::new();
    for tip in tips.iter().flatten() {
        if assigned.contains(tip) {
            continue;
        }
        let mut ch = Vec::new();
        let mut x = Some(*tip);
        while let Some(c) = x {
            if !nodes.contains_key(&c) || assigned.contains(&c) {
                break;
            }
            assigned.insert(c);
            ch.push(c);
            x = nodes[&c].parents.first().copied();
        }
        if let Some(fp) = x
            && nodes.contains_key(&fp)
            && !label_of.contains_key(&fp)
        {
            let l = labels.make("branch-point", String::new);
            label_of.insert(fp, l);
        }
        ch.reverse();
        chains.push(ch);
    }

    let mut lines = vec![Line::Cmd(Item::new(Cmd::Label, "onto"))];
    if !chains.is_empty() {
        lines.push(Line::Comment(String::new()));
    }
    let describe = |id: &ObjectId| format!("# {}", nodes[id].subject);
    for ch in &chains {
        let tip = *ch.last().expect("not empty");
        let is_head = tip == g.head;
        if !is_head {
            let l = label_of.get(&tip).cloned().unwrap_or_default();
            lines.push(Line::Comment(format!("# Branch {l}")));
        }
        // Where the chain starts.
        let root = ch[0];
        let base = match nodes[&root].parents.first() {
            // A label named `onto` (`--root`) gets no description (observed).
            Some(fp) if nodes.contains_key(fp) && label_of[fp] == "onto" => "onto".to_owned(),
            Some(fp) if nodes.contains_key(fp) => {
                format!("{} {}", label_of[fp], describe(fp))
            }
            Some(fp) if g.cousins || bases.contains(fp) => "onto".to_owned(),
            Some(fp) => {
                let subject = names.describe(fp);
                format!("{} # {subject}", names.abbrev(fp))
            }
            None if g.cousins || g.root_onto => "onto".to_owned(),
            None => "[new root]".to_owned(),
        };
        lines.push(Line::Cmd(Item::new(Cmd::Reset, base)));
        for c in ch {
            let node = &nodes[c];
            if node.parents.len() > 1 {
                let merged: Vec<String> = node.parents[1..]
                    .iter()
                    .map(|mp| match label_of.get(mp) {
                        Some(l) => l.clone(),
                        None if g.cousins || bases.contains(mp) => "onto".to_owned(),
                        None => names.abbrev(mp),
                    })
                    .collect();
                lines.push(Line::Cmd(Item {
                    cmd: Cmd::Merge,
                    flag: Some('C'),
                    commit: Some(*c),
                    arg: format!("{} {}", merged.join(" "), describe(c)),
                }));
            } else if !dropped.contains(c) {
                let Some(line) = names.pick_line(c)? else {
                    continue;
                };
                lines.push(Line::Cmd(Item::pick(*c, line)));
            }
            if *c != tip
                && let Some(l) = label_of.get(c)
            {
                lines.push(Line::Cmd(Item::new(Cmd::Label, l.clone())));
            }
        }
        if !is_head {
            let l = label_of.get(&tip).cloned().unwrap_or_default();
            lines.push(Line::Cmd(Item::new(Cmd::Label, l)));
            lines.push(Line::Comment(String::new()));
        }
    }
    Ok(Todo { lines })
}
