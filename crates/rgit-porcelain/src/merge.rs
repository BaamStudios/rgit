// SPDX-License-Identifier: MIT
//! What `merge`, `cherry-pick`, `revert`, `rebase` and the library share
//! around the merge engine of `rgit-merge` (#731): the engine options from
//! the configuration and from `-X`, the index after a merge, and the
//! default merge message (git-fmt-merge-msg(1)).

pub mod drivers;
pub mod message;
pub mod resolve;
pub mod session;
pub mod strategy;

use rgit_config::ConfigSet;
use rgit_config::Entry as ConfigEntry;
use rgit_diff::Algorithm;
use rgit_diff::merge::{ConflictStyle, Favor};
use rgit_hash::ObjectId;
use rgit_index::{AddError, AddOptions, Entry, Index, Mode, PathOptions, Stage};
use rgit_merge::{DirectoryRenames, MergeResult, Options, Subtree};
use rgit_pathspec::wildmatch::{WildmatchFlags, wildmatch};

/// Why a `-X` option was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StrategyOptionError {
    /// git does not know it.
    Unknown,
    /// rgit does not implement it yet (none at the moment).
    Unsupported,
}

/// Applies one strategy option (`-X<option>` of `merge`, `cherry-pick`,
/// `revert`, `rebase`, `merge-tree`) to the engine options.
///
/// # Errors
/// [`StrategyOptionError::Unknown`] for an option git does not know.
pub fn apply_strategy_option(opts: &mut Options, x: &str) -> Result<(), StrategyOptionError> {
    let unknown = || StrategyOptionError::Unknown;
    let (name, value) = match x.split_once('=') {
        Some((n, v)) => (n, Some(v)),
        None => (x, None),
    };
    match (name, value) {
        ("ours", None) => opts.favor = Favor::Ours,
        ("theirs", None) => opts.favor = Favor::Theirs,
        ("no-renames", None) => opts.renames = false,
        ("find-renames", None) => {
            opts.renames = true;
            opts.rename_score = rgit_diff::diffcore::DEFAULT_RENAME_SCORE;
        }
        ("find-renames" | "rename-threshold", Some(v)) => {
            if !valid_similarity(v) {
                return Err(unknown());
            }
            opts.renames = true;
            if let (Some(score), "") = rgit_diff::diffcore::parse_score(v) {
                opts.rename_score = score;
            }
        }
        ("diff-algorithm", Some(v)) => match Algorithm::parse(v) {
            Some((algorithm, minimal)) => {
                opts.algorithm = algorithm;
                opts.minimal = minimal;
            }
            None => return Err(unknown()),
        },
        ("patience", None) => (opts.algorithm, opts.minimal) = (Algorithm::Patience, false),
        ("histogram", None) => (opts.algorithm, opts.minimal) = (Algorithm::Histogram, false),
        ("ignore-space-change", None) => opts.whitespace.change = true,
        ("ignore-all-space", None) => opts.whitespace.all = true,
        ("ignore-space-at-eol", None) => opts.whitespace.at_eol = true,
        ("ignore-cr-at-eol", None) => opts.whitespace.cr_at_eol = true,
        ("renormalize", None) => opts.renormalize = true,
        ("no-renormalize", None) => opts.renormalize = false,
        ("subtree", None) => opts.subtree = Subtree::Guess,
        ("subtree", Some(p)) => opts.subtree = Subtree::Path(p.as_bytes().to_vec()),
        _ => return Err(unknown()),
    }
    Ok(())
}

/// A similarity score as `find-renames=<n>` takes it: digits, optionally
/// with a fraction or a percent sign.
fn valid_similarity(v: &str) -> bool {
    let digits = v.strip_suffix('%').unwrap_or(v);
    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit() || b == b'.')
}

/// `merge.renames` (else `diff.renames`), `merge.renameLimit` (else
/// `diff.renameLimit`) and `merge.directoryRenames`.
pub fn apply_rename_config(config: &ConfigSet, opts: &mut Options) {
    let renames = |key: &str| {
        let e = config.get(key)?;
        match e.string().ok().map(|v| v.to_ascii_lowercase()) {
            Some(v) if v == b"copies" || v == b"copy" => Some(true),
            _ => e.bool().ok(),
        }
    };
    if let Some(on) = renames("merge.renames").or_else(|| renames("diff.renames")) {
        opts.renames = on;
    }
    let limit = |key: &str| config.int(key).ok().flatten();
    if let Some(n) = limit("merge.renamelimit").or_else(|| limit("diff.renamelimit")) {
        opts.rename_limit = usize::try_from(n).unwrap_or(0);
    }
    if let Some(e) = config.get("merge.directoryrenames") {
        let conflict = e
            .string()
            .is_ok_and(|v| v.eq_ignore_ascii_case(b"conflict"));
        opts.directory_renames = if conflict {
            DirectoryRenames::Conflict
        } else {
            match e.bool() {
                Ok(true) => DirectoryRenames::True,
                Ok(false) => DirectoryRenames::False,
                Err(_) => opts.directory_renames,
            }
        };
    }
}

/// `merge.renormalize`.
pub fn renormalize_config(config: &ConfigSet) -> bool {
    config
        .bool("merge.renormalize")
        .ok()
        .flatten()
        .unwrap_or(false)
}

/// Why `merge.conflictStyle` cannot be used.
#[derive(Debug)]
pub enum ConflictStyleError<'a> {
    /// The entry has no string value (`message` says why).
    Value {
        /// The entry.
        entry: &'a ConfigEntry,
        /// What the configuration reader says.
        message: String,
    },
    /// The value names no conflict style.
    Unknown {
        /// The entry.
        entry: &'a ConfigEntry,
        /// The value.
        value: String,
    },
}

/// `merge.conflictStyle` (`merge` when unset).
///
/// # Errors
/// When the value is not a string or names no style.
pub fn conflict_style(config: &ConfigSet) -> Result<ConflictStyle, ConflictStyleError<'_>> {
    let mut style = ConflictStyle::Merge;
    for entry in config.get_all("merge.conflictstyle") {
        let value = match entry.string() {
            Ok(v) => v.to_string(),
            Err(err) => {
                return Err(ConflictStyleError::Value {
                    entry,
                    message: err.to_string(),
                });
            }
        };
        style = match ConflictStyle::from_name(&value) {
            Some(s) => s,
            None => return Err(ConflictStyleError::Unknown { entry, value }),
        };
    }
    Ok(style)
}

/// Replaces the result's conflicted paths in `index` by their stages 1
/// to 3 (`paths` are the path checks of the index, `core.protectNTFS`
/// and friends).
///
/// # Errors
/// When the index refuses an entry.
pub fn add_conflicts(
    index: &mut Index,
    result: &MergeResult,
    paths: PathOptions,
) -> Result<(), AddError> {
    let add = AddOptions {
        paths,
        ok_to_replace: false,
        skip_df_check: true,
        skip_path_check: true,
    };
    for c in &result.conflicts {
        index.remove_path(&c.path);
        index.invalidate_path(&c.path);
        for (i, v) in c.stages.iter().enumerate() {
            if let Some(v) = v {
                let stage = Stage::new(i as u8 + 1).expect("stages 1 to 3");
                index.add(Entry::new(c.path.clone(), stage, Mode(v.mode), v.oid), add)?;
            }
        }
    }
    Ok(())
}

/// Whether `index` holds exactly the tree `tree`: no conflicts, no
/// intent-to-add entries, the same paths, modes and objects.
///
/// # Errors
/// When the tree cannot be read.
pub fn index_matches_tree(
    odb: &dyn rgit_unpack::Objects,
    index: &Index,
    tree: &ObjectId,
) -> Result<bool, rgit_unpack::Error> {
    // The cache tree knows: the index holds the tree it names (a file
    // that was only added with `-N` or a conflict invalidates it).
    if let Some(root) = index.cache_tree().map(|c| &c.root)
        && root.id() == Some(tree)
        && root
            .entry_count()
            .is_some_and(|n| n as usize == index.entries().len())
        && index
            .entries()
            .iter()
            .all(|e| e.stage() == Stage::MERGED && !e.flags.intent_to_add)
    {
        return Ok(true);
    }
    // Sparse directory entries match when the tree has theirs there.
    let sdirs: std::collections::HashSet<&[u8]> = index
        .entries()
        .iter()
        .filter(|e| e.mode.is_dir())
        .map(Entry::path)
        .collect();
    let entries = rgit_unpack::tree_entries_skipping(odb, tree, &|d| sdirs.contains(d))?;
    let files = index.entries().iter().filter(|e| !e.mode.is_dir());
    if index.entries().len() - sdirs.len() != entries.len() {
        return Ok(false);
    }
    // The trees on the way to the sparse directories are read once.
    let mut cache: std::collections::HashMap<ObjectId, Vec<(Vec<u8>, ObjectId)>> =
        std::collections::HashMap::new();
    let mut lookup = |dir: &[u8]| -> Option<ObjectId> {
        let mut cur = *tree;
        for name in dir.split(|&b| b == b'/') {
            let items = match cache.entry(cur) {
                std::collections::hash_map::Entry::Occupied(e) => e.into_mut(),
                std::collections::hash_map::Entry::Vacant(v) => {
                    let raw = match odb.read_raw(&cur) {
                        Ok(Some(raw)) if raw.kind == rgit_object::ObjectKind::Tree => raw,
                        _ => return None,
                    };
                    v.insert(
                        rgit_object::TreeIter::new(odb.hash_kind(), &raw.data)
                            .filter_map(Result::ok)
                            .map(|e| (e.name.to_vec(), e.oid))
                            .collect(),
                    )
                }
            };
            cur = items.iter().find(|(n, _)| n == name)?.1;
        }
        Some(cur)
    };
    let dirs_match = index.entries().iter().filter(|e| e.mode.is_dir()).all(|e| {
        let dir = e.path().strip_suffix(b"/").unwrap_or(e.path());
        e.stage() == Stage::MERGED && lookup(dir) == Some(e.id)
    });
    Ok(dirs_match
        && files.zip(entries.iter()).all(|(e, t)| {
            e.stage() == Stage::MERGED
                && !e.flags.intent_to_add
                && e.path() == t.path()
                && e.mode == t.mode
                && e.id == t.id
        }))
}

/// The comment block listing the conflicted paths, appended to
/// `MERGE_MSG` ("# Conflicts:" and one `#\t<path>` line each; paths are
/// quoted as `core.quotePath` says).
pub fn conflicts_block<'p>(
    comment: &str,
    paths: impl IntoIterator<Item = &'p [u8]>,
    quote: bool,
) -> Vec<u8> {
    let mut out = Vec::new();
    out.push(b'\n');
    out.extend_from_slice(comment.as_bytes());
    out.push(b' ');
    out.extend_from_slice(crate::messages::merge::CONFLICTS.as_bytes());
    out.push(b'\n');
    for p in paths {
        out.extend_from_slice(comment.as_bytes());
        out.push(b'\t');
        rgit_diff::quote_path(&mut out, p, quote);
        out.push(b'\n');
    }
    out
}

/// How the merge message calls a head.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HeadKind {
    /// A local branch.
    Branch,
    /// `<branch>~<n>` or `<branch>^` that is not the branch's tip.
    EarlyPart,
    /// A tag.
    Tag,
    /// A remote-tracking branch.
    Remote,
    /// Anything else.
    Commit,
    /// A head from `FETCH_HEAD`; the name is its description
    /// ("branch 'x' of \<url\>").
    Fetch,
}

/// The groups of the title line, in this order within one source.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Slot {
    /// A `FETCH_HEAD` line naming only a URL (its `HEAD`).
    Head,
    /// Local or fetched branches.
    Branch,
    /// Remote-tracking branches.
    Remote,
    /// Tags.
    Tag,
    /// Commits.
    Commit,
}

/// Where a head comes from (`.` for this repository, empty for a commit
/// named locally, which is shown without a source) and how the title line
/// calls it (the name keeps its quotes).
#[derive(Debug, Clone)]
pub struct Origin {
    /// The source.
    pub src: String,
    /// The group.
    pub slot: Slot,
    /// The name as shown.
    pub name: String,
}

/// Splits a `FETCH_HEAD` description ("branch 'x' of \<url\>", "tag 't' of
/// \<url\>", "remote-tracking branch 'r' of \<url\>", "'\<name\>' of \<url\>" or
/// just "\<url\>").
pub fn fetch_origin(desc: &str) -> Origin {
    let typed = [
        ("branch ", Slot::Branch),
        ("remote-tracking branch ", Slot::Remote),
        ("tag ", Slot::Tag),
    ];
    for (prefix, slot) in typed {
        if let Some(rest) = desc.strip_prefix(prefix) {
            let (name, src) = rest.split_once(" of ").unwrap_or((rest, "."));
            return Origin {
                src: src.to_owned(),
                slot,
                name: name.to_owned(),
            };
        }
    }
    match desc.split_once(" of ") {
        Some((name, src)) => Origin {
            src: src.to_owned(),
            slot: Slot::Commit,
            name: name.to_owned(),
        },
        None => Origin {
            src: desc.to_owned(),
            slot: Slot::Head,
            name: "HEAD".to_owned(),
        },
    }
}

/// Where the head `name` of `kind` comes from.
pub fn origin(kind: &HeadKind, name: &str) -> Origin {
    use crate::messages::merge as msg;
    let quoted = format!("'{name}'");
    let (src, slot, name) = match kind {
        HeadKind::Fetch => return fetch_origin(name),
        HeadKind::Branch => (".", Slot::Branch, quoted),
        HeadKind::EarlyPart => (".", Slot::Branch, format!("{quoted} {}", msg::EARLY_PART)),
        HeadKind::Remote => (".", Slot::Remote, quoted),
        HeadKind::Tag => (".", Slot::Tag, quoted),
        HeadKind::Commit => ("", Slot::Commit, quoted),
    };
    Origin {
        src: src.to_owned(),
        slot,
        name,
    }
}

/// Whether `merge.suppressDest` leaves " into \<name\>" out (default:
/// `main` and `master`).
pub fn suppressed(config: &ConfigSet, into: &str) -> bool {
    let mut globs: Option<Vec<Vec<u8>>> = None;
    for e in config.get_all("merge.suppressdest") {
        let list = globs.get_or_insert_with(Vec::new);
        match e.value.as_ref().map(|v| v.to_vec()) {
            Some(v) if !v.is_empty() => list.push(v),
            _ => list.clear(),
        }
    }
    let globs = globs.unwrap_or_else(|| vec![b"main".to_vec(), b"master".to_vec()]);
    globs
        .iter()
        .any(|g| wildmatch(g, into.as_bytes(), WildmatchFlags::NONE))
}

/// The title line of a merge message (git-fmt-merge-msg(1)): per source in
/// the order of appearance "HEAD, branches 'a' and 'b', remote-tracking
/// branch 'r', tag 't', commit 'c' of \<url\>", sources separated by "; ",
/// then " into \<into\>" unless `merge.suppressDest` matches.
pub fn title<'h>(
    config: &ConfigSet,
    heads: impl IntoIterator<Item = (&'h HeadKind, &'h str)>,
    into: &str,
) -> String {
    use crate::messages::merge as msg;
    let mut sources: Vec<(String, Vec<Origin>)> = Vec::new();
    for o in heads.into_iter().map(|(k, n)| origin(k, n)) {
        match sources.iter_mut().find(|(s, _)| *s == o.src) {
            Some((_, list)) => list.push(o),
            None => sources.push((o.src.clone(), vec![o])),
        }
    }
    let mut t = String::from("Merge ");
    for (i, (src, list)) in sources.iter().enumerate() {
        if i > 0 {
            t.push_str("; ");
        }
        let mut parts = Vec::new();
        for slot in [
            Slot::Head,
            Slot::Branch,
            Slot::Remote,
            Slot::Tag,
            Slot::Commit,
        ] {
            let names: Vec<&str> = list
                .iter()
                .filter(|o| o.slot == slot)
                .map(|o| o.name.as_str())
                .collect();
            if names.is_empty() {
                continue;
            }
            let (one, many) = match slot {
                Slot::Head => {
                    parts.push("HEAD".to_owned());
                    continue;
                }
                Slot::Branch => (msg::KIND_BRANCH, msg::KIND_BRANCHES),
                Slot::Remote => (msg::KIND_REMOTE, msg::KIND_REMOTES),
                Slot::Tag => (msg::KIND_TAG, msg::KIND_TAGS),
                Slot::Commit => (msg::KIND_COMMIT, msg::KIND_COMMITS),
            };
            let mut p = String::from(if names.len() > 1 { many } else { one });
            p.push(' ');
            for (j, n) in names.iter().enumerate() {
                if j > 0 {
                    p.push_str(if j + 1 == names.len() { " and " } else { ", " });
                }
                p.push_str(n);
            }
            parts.push(p);
        }
        // Only the HEAD of a URL: the URL alone.
        if parts.len() == 1 && list.iter().all(|o| o.slot == Slot::Head) {
            t.push_str(src);
            continue;
        }
        t.push_str(&parts.join(", "));
        if !src.is_empty() && src != "." {
            t.push_str(" of ");
            t.push_str(src);
        }
    }
    if !suppressed(config, into) {
        t.push_str(" into ");
        t.push_str(into);
    }
    t
}

/// The full reference names a merge argument may stand for, in the order
/// they are tried (a pseudo-ref or `refs/...` as given, then
/// `refs/<name>`, `refs/tags/`, `refs/heads/`, `refs/remotes/` and
/// `refs/remotes/<name>/HEAD`).
pub fn dwim_candidates(name: &str) -> impl Iterator<Item = String> + '_ {
    let pseudo = name.starts_with("refs/")
        || (!name.is_empty()
            && name
                .bytes()
                .all(|c| c.is_ascii_uppercase() || c == b'_' || c == b'-')
            && name.ends_with("HEAD"));
    [
        pseudo.then(|| name.to_string()),
        Some(format!("refs/{name}")),
        Some(format!("refs/tags/{name}")),
        Some(format!("refs/heads/{name}")),
        Some(format!("refs/remotes/{name}")),
        Some(format!("refs/remotes/{name}/HEAD")),
    ]
    .into_iter()
    .flatten()
}

/// `name` without a trailing `~<n>` or `^...^`.
pub fn strip_ancestry(name: &str) -> Option<&str> {
    if let Some(p) = name.rfind('~') {
        let digits = &name[p + 1..];
        if p > 0 && !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()) {
            return Some(&name[..p]);
        }
    }
    let base = name.trim_end_matches('^');
    (base.len() < name.len() && !base.is_empty()).then_some(base)
}

/// How the merge message names the argument `arg` that resolved to
/// `commit`: the kind and the name (`<branch>~<n>` and `<branch>^` name
/// the branch, "(early part)" unless they are its tip). `annotated_tag`
/// tells whether `arg` named an annotated tag; `resolve` reads a full
/// reference name.
pub fn name_head(
    arg: &str,
    commit: &ObjectId,
    annotated_tag: bool,
    resolve: impl Fn(&str) -> Option<ObjectId>,
) -> (HeadKind, String) {
    if let Some(full) = dwim_candidates(arg).find(|c| resolve(c).is_some()) {
        let kind = if full.starts_with("refs/heads/") {
            HeadKind::Branch
        } else if full.starts_with("refs/tags/") {
            HeadKind::Tag
        } else if full.starts_with("refs/remotes/") {
            HeadKind::Remote
        } else {
            HeadKind::Commit
        };
        return (kind, arg.to_owned());
    }
    if annotated_tag {
        // An annotated tag named otherwise (by its id): a tag.
        return (HeadKind::Tag, arg.to_owned());
    }
    if let Some(base) = strip_ancestry(arg) {
        if let Some(full) = dwim_candidates(base)
            .find(|c| resolve(c).is_some())
            .filter(|f| f.starts_with("refs/heads/"))
        {
            let kind = if resolve(&full) == Some(*commit) {
                HeadKind::Branch
            } else {
                HeadKind::EarlyPart
            };
            return (kind, base.to_owned());
        }
    }
    (HeadKind::Commit, arg.to_owned())
}

/// Refreshes the stat data of entries whose files changed only in their
/// stat data (shared with switch).
pub use crate::switch::refresh_stat;
