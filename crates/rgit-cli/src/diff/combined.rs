// SPDX-License-Identifier: MIT
//! Combined diffs of a merge (Documentation/diff-generate-patch.adoc
//! "Combined diff format", diff-format.adoc "diff format for merges"):
//! the result compared with every parent at once, `-c` (`--combined`) and
//! `--cc` (dense), as patches and in the raw format. The patch of one
//! file is written by [`rgit_porcelain::diff::combined::write_file`],
//! shared with the library.
//!
//! Only paths that differ from every parent are shown. A patch has one
//! column per parent: `+` for a result line that parent does not have,
//! `-` for a parent line the result lost (equal lost lines of several
//! parents share a row). Rows that differ from some parent form changes;
//! `--cc` keeps only the changes that are not simply one parent's version
//! taken over, and the hunks show three lines of context around the
//! changes kept (lines of other changes do not count as context). These
//! rules, the hunk header and the funcname quirk (the line found loses
//! its last character) were derived from the documentation and the `git`
//! binary.

use std::collections::HashMap;

use rgit_diff::{DiffOptions, is_binary};
use rgit_hash::ObjectId;

use crate::repository::Repo;

pub use rgit_porcelain::diff::combined::{File, Side, status};

/// The paths of `tree` that differ from every one of `parents` (trees),
/// in path order, from the pairs of each parent's diff after the
/// diffcore transformations of `out` (rename detection): a renamed path
/// is compared with its source in that parent. A path whose content and
/// mode a parent already has (also after an exact rename) is not shown.
/// The comparison is recursive; `show_trees` (`-t`) adds the
/// directories that differ.
pub fn collect(
    repo: &Repo,
    out: &super::output::Output<'_>,
    pathspec: &rgit_pathspec::Pathspec,
    parents: &[ObjectId],
    tree: &ObjectId,
    show_trees: bool,
) -> Result<Vec<File>, crate::Die> {
    type Entry = (Option<Side>, Option<Side>, Vec<u8>, u8);
    let mut maps: Vec<HashMap<Vec<u8>, Entry>> = Vec::new();
    // A pickaxe keeps the paths it matches against any parent (the
    // paths themselves come from the diffs without it, t4064).
    let pickaxe = out.has_pickaxe();
    let mut picked: std::collections::HashSet<Vec<u8>> = std::collections::HashSet::new();
    for p in parents {
        let mut w = super::collect::TreeDiff {
            repo,
            pathspec,
            recursive: true,
            show_trees,
            max_depth: None,
            pairs: Vec::new(),
        };
        w.walk(Some(p), Some(tree), b"")?;
        let all = std::mem::take(&mut w.pairs);
        if pickaxe {
            for pr in out.diffcore(all.clone())? {
                picked.insert(if pr.new.is_some() {
                    pr.path.clone()
                } else {
                    pr.old_path.clone()
                });
            }
        }
        let pairs = out.diffcore_with(all, false)?;
        let mut m = HashMap::new();
        for pr in pairs {
            let side = |s: &Option<super::collect::Side>| {
                s.as_ref().map(|s| Side {
                    mode: s.mode,
                    oid: s.oid,
                })
            };
            let (old, new) = (side(&pr.old), side(&pr.new));
            if old == new {
                continue;
            }
            let key = if new.is_some() {
                pr.path.clone()
            } else {
                pr.old_path.clone()
            };
            let status = match pr.renamed {
                Some(c) => c,
                None => status(old, new) as u8,
            };
            m.insert(key, (old, new, pr.old_path.clone(), status));
        }
        maps.push(m);
    }
    let Some((first, rest)) = maps.split_first() else {
        return Ok(Vec::new());
    };
    let mut keys: Vec<&Vec<u8>> = first
        .keys()
        .filter(|k| rest.iter().all(|m| m.contains_key(*k)))
        .filter(|k| !pickaxe || picked.contains(*k))
        .collect();
    keys.sort();
    // `-O<orderfile>` / `diff.orderFile`.
    if !out.order.is_empty() {
        keys.sort_by_cached_key(|k| super::order::rank(&out.order, k));
    }
    Ok(keys
        .into_iter()
        .map(|k| {
            let entries: Vec<&Entry> = maps.iter().map(|m| &m[k]).collect();
            File {
                path: k.clone(),
                parents: entries.iter().map(|e| e.0).collect(),
                result: entries[0].1,
                parent_paths: entries.iter().map(|e| e.2.clone()).collect(),
                statuses: entries.iter().map(|e| e.3).collect(),
                result_data: None,
            }
        })
        .collect())
}

pub use rgit_porcelain::diff::combined::UnmergedAs;

/// Work tree diffs (`diff`, `diff-files`) with unmerged paths: replaces
/// the pairs `collect::files` made for them according to `how`, and
/// returns the paths shown as combined diffs
/// ([`rgit_porcelain::diff::combined::worktree`]).
pub fn worktree(
    repo: &Repo,
    out: &super::output::Output<'_>,
    unmerged: &[super::collect::Unmerged],
    pairs: Vec<super::collect::Pair>,
    how: UnmergedAs,
) -> Result<(Vec<File>, Vec<super::collect::Pair>), crate::Die> {
    rgit_porcelain::diff::combined::worktree(unmerged, pairs, how, repo.hash, &mut |f, path| {
        out.contents(f, path)
    })
}

/// Writes the combined diffs of a work tree diff in the first of the
/// formats that has one (raw, patch, names); statistics have none.
pub fn worktree_output(
    repo: &Repo,
    out: &super::output::Output<'_>,
    files: &[File],
    dense: bool,
    out_bytes: &mut Vec<u8>,
) {
    if files.is_empty() {
        return;
    }
    let mut bytes = Vec::new();
    let bytes = &mut bytes;
    let f = out.formats;
    let style = PathStyle {
        quote: out.quote_high,
        nul: out.nul,
        all_paths: false,
    };
    if f.raw {
        let len = out.abbrev_len(out.raw_abbrev);
        let abbrev = (len != 0).then_some(len);
        raw(repo, files, abbrev, style, bytes);
    } else if f.name_only || f.name_status {
        names(files, f.name_status, style, bytes);
    } else if f.patch {
        let opts = PatchOptions {
            dense,
            all_paths: false,
            abbrev: match out.abbrev_len(out.index_abbrev) {
                0 => ObjectId::null(repo.hash).to_hex().len(),
                n => n,
            },
            quote: style.quote,
            diff: &out.patch.diff,
            output: Some(out),
        };
        patch(repo, files, &opts, bytes);
    }
    // `--line-prefix`.
    for line in bytes.split_inclusive(|&c| c == b'\n') {
        out_bytes.extend_from_slice(out.line_prefix.as_deref().unwrap_or_default());
        out_bytes.extend_from_slice(line);
    }
}

/// How [`raw`] and [`names`] write paths.
#[derive(Debug, Clone, Copy, Default)]
pub struct PathStyle {
    /// Quote unusual paths (`core.quotePath` for bytes >= 0x80).
    pub quote: bool,
    /// `-z`: NUL after fields and paths, no quoting.
    pub nul: bool,
    /// `--combined-all-paths`: the path in every parent before the
    /// result's.
    pub all_paths: bool,
}

impl PathStyle {
    fn write_paths(&self, f: &File, out: &mut Vec<u8>) {
        let write = |path: &[u8], out: &mut Vec<u8>| {
            if self.nul {
                out.extend_from_slice(path);
                out.push(0);
            } else {
                rgit_diff::quote_path(out, path, self.quote);
            }
        };
        if self.all_paths {
            for p in &f.parent_paths {
                write(p, out);
                if !self.nul {
                    out.push(b'\t');
                }
            }
        }
        write(&f.path, out);
        if !self.nul {
            out.push(b'\n');
        }
    }
}

/// `--name-only` and `--name-status` of combined diffs.
pub fn names(files: &[File], status: bool, style: PathStyle, out: &mut Vec<u8>) {
    for f in files {
        if status {
            out.extend_from_slice(&f.statuses);
            out.push(if style.nul { 0 } else { b'\t' });
        }
        style.write_paths(f, out);
    }
}

/// The raw lines: `::<modes> <ids> <statuses>\t<path>`.
pub fn raw(
    repo: &Repo,
    files: &[File],
    abbrev: Option<usize>,
    style: PathStyle,
    out: &mut Vec<u8>,
) {
    let null = ObjectId::null(repo.hash);
    let id = |s: Option<Side>| {
        let oid = s.map_or(null, |s| s.oid);
        match abbrev {
            Some(n) => super::output::raw_ellipsis(repo.abbrev(&oid, n), repo.hash),
            None => oid.to_hex(),
        }
    };
    for f in files {
        for _ in &f.parents {
            out.push(b':');
        }
        let mut modes: Vec<String> = f
            .parents
            .iter()
            .map(|s| format!("{:06o}", s.map_or(0, |s| s.mode)))
            .collect();
        modes.push(format!("{:06o}", f.result.map_or(0, |s| s.mode)));
        out.extend_from_slice(modes.join(" ").as_bytes());
        for s in &f.parents {
            out.push(b' ');
            out.extend_from_slice(id(*s).as_bytes());
        }
        out.push(b' ');
        out.extend_from_slice(id(f.result).as_bytes());
        out.push(b' ');
        out.extend_from_slice(&f.statuses);
        out.push(if style.nul { 0 } else { b'\t' });
        style.write_paths(f, out);
    }
}

fn read(repo: &Repo, s: Option<Side>) -> Vec<u8> {
    if let Some(s) = s.filter(|s| s.mode == super::collect::GITLINK_MODE) {
        return format!("Subproject commit {}\n", s.oid.to_hex()).into_bytes();
    }
    s.and_then(|s| repo.odb().read(&s.oid).ok().flatten())
        .map(|o| o.data)
        .unwrap_or_default()
}

/// What the combined patch shows.
pub struct PatchOptions<'a> {
    pub dense: bool,
    /// `--combined-all-paths`: a `---` line for every parent.
    pub all_paths: bool,
    pub abbrev: usize,
    pub quote: bool,
    pub diff: &'a DiffOptions,
    /// The diff attributes (binary, textconv) of the paths, if any.
    pub output: Option<&'a super::output::Output<'a>>,
}

/// Appends the combined patch of `files`.
pub fn patch(repo: &Repo, files: &[File], opts: &PatchOptions<'_>, out: &mut Vec<u8>) {
    for f in files {
        file_patch(repo, f, opts, out);
    }
}

fn file_patch(repo: &Repo, f: &File, opts: &PatchOptions<'_>, out: &mut Vec<u8>) {
    let mut result = match &f.result_data {
        Some(d) => d.clone(),
        None => read(repo, f.result),
    };
    let mut parents: Vec<Vec<u8>> = f.parents.iter().map(|s| read(repo, *s)).collect();
    let mut binary = is_binary(&result) || parents.iter().any(|p| is_binary(p));
    if let Some(o) = opts.output {
        // The path's diff attribute decides; textconv output is text.
        let mut forced = None;
        for data in std::iter::once(&mut result).chain(parents.iter_mut()) {
            if let Ok((d, b)) = o.combined_view(&f.path, std::mem::take(data)) {
                *data = d;
                forced = forced.or(b);
            }
        }
        if let Some(b) = forced {
            binary = b;
        }
    }
    let null = ObjectId::null(repo.hash);
    let abbrev = |s: Option<Side>| repo.abbrev(&s.map_or(null, |s| s.oid), opts.abbrev);
    let copts = rgit_porcelain::diff::combined::CombinedOptions {
        dense: opts.dense,
        all_paths: opts.all_paths,
        quote: opts.quote,
        diff: opts.diff,
        prefixes: opts.output.map_or((&b"a/"[..], &b"b/"[..]), |o| {
            (&o.patch.src_prefix[..], &o.patch.dst_prefix[..])
        }),
    };
    match opts.output.and_then(|o| o.colors.as_ref()) {
        Some(c) => {
            let mut plain = Vec::new();
            rgit_porcelain::diff::combined::write_file(
                &mut plain, f, &result, &parents, binary, &copts, &abbrev,
            );
            rgit_porcelain::diff::color::combined(out, c, &plain);
        }
        None => rgit_porcelain::diff::combined::write_file(
            out, f, &result, &parents, binary, &copts, &abbrev,
        ),
    }
}
