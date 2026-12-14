// SPDX-License-Identifier: MIT
//! Packing references (`git pack-refs`, Documentation/git-pack-refs.adoc)
//! for the files backend: `--all`, `--[no-]prune`, `--include`,
//! `--exclude` and `--auto` (see [`needs_packing`]). In a reftable
//! repository the stack of tables is compacted instead, with `--auto` as
//! far as the geometric heuristic asks for.

use std::path::Path;

use rgit_hash::ObjectId;
use rgit_pathspec::wildmatch::{WildmatchFlags, wildmatch};
use rgit_refs::files::FilesStore;

/// What [`pack_refs`] packs.
#[derive(Debug, Clone, Copy)]
pub struct PackRefsOptions<'a> {
    /// Pack every reference, not only tags (`--all`).
    pub all: bool,
    /// Remove the loose files of packed references (`--prune`, the
    /// default).
    pub prune: bool,
    /// Pack only when [`needs_packing`] says so (`--auto`).
    pub auto: bool,
    /// Patterns of references to pack besides (or, without `all`,
    /// instead of) the tags (`--include`).
    pub includes: &'a [String],
    /// Patterns of references never to pack (`--exclude`).
    pub excludes: &'a [String],
}

impl Default for PackRefsOptions<'_> {
    fn default() -> Self {
        PackRefsOptions {
            all: false,
            prune: true,
            auto: false,
            includes: &[],
            excludes: &[],
        }
    }
}

/// Why [`pack_refs`] failed.
#[derive(Debug)]
pub enum PackRefsError {
    /// The tables of a reftable repository could not be compacted (git
    /// reports `unable to compact stack: <reason>` as an error and exits
    /// with 255).
    Compact(String),
    /// `packed-refs` could not be written; the text is git's fatal
    /// message.
    Pack {
        /// The text.
        message: String,
        /// The lock files whose permission bits could not be fixed
        /// (`core.sharedRepository`).
        notes: Vec<std::path::PathBuf>,
    },
}

/// Pack the references of `store` (the common directory is
/// `common_dir`). `peel` gives the peeled object of an annotated tag,
/// `None` for other objects and for a tag whose target is not of the type
/// it claims.
///
/// # Errors
/// See [`PackRefsError`].
pub fn pack_refs(
    store: &FilesStore,
    common_dir: &Path,
    options: &PackRefsOptions<'_>,
    peel: &dyn Fn(&ObjectId) -> Option<ObjectId>,
) -> Result<(), PackRefsError> {
    if store.is_reftable() {
        // Nothing is loose in a reftable repository: the tables of the
        // stack are merged instead.
        return store
            .compact(options.auto)
            .map_err(|e| PackRefsError::Compact(e.to_string()));
    }
    if options.auto && !needs_packing(common_dir) {
        return Ok(());
    }
    let matches = |pats: &[String], name: &str| {
        pats.iter()
            .any(|p| wildmatch(p.as_bytes(), name.as_bytes(), WildmatchFlags::NONE))
    };
    let filter = |name: &str| -> bool {
        if matches(options.excludes, name) {
            return false;
        }
        // `--include` replaces the default of packing the tags.
        options.all
            || matches(options.includes, name)
            || (options.includes.is_empty() && name.starts_with("refs/tags/"))
    };
    store
        .pack_refs(&filter, options.prune, peel)
        .map_err(|e| PackRefsError::Pack {
            message: e.to_string(),
            notes: rgit_fs::permission_failures(&e),
        })
}

/// `--auto` for the files backend: pack only when there are at least 16
/// loose references, and more the bigger `packed-refs` is (five more per
/// doubling of its size beyond 6400 bytes, as the reference git does).
/// `common` is the (absolute) common directory.
pub fn needs_packing(common: &Path) -> bool {
    fn count(dir: &Path) -> usize {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return 0;
        };
        entries
            .flatten()
            .map(|e| match e.file_type() {
                Ok(t) if t.is_dir() => count(&e.path()),
                Ok(_) => usize::from(!e.file_name().to_string_lossy().ends_with(".lock")),
                Err(_) => 0,
            })
            .sum()
    }
    // Per-worktree references are never packed and do not count.
    let refs = common.join("refs");
    let loose: usize = std::fs::read_dir(&refs)
        .map(|entries| {
            entries
                .flatten()
                .filter(|e| {
                    !matches!(
                        e.file_name().to_str(),
                        Some("bisect" | "worktree" | "rewritten")
                    )
                })
                .map(|e| match e.file_type() {
                    Ok(t) if t.is_dir() => count(&e.path()),
                    Ok(_) => 1,
                    Err(_) => 0,
                })
                .sum()
        })
        .unwrap_or(0);
    let size = std::fs::metadata(common.join("packed-refs")).map_or(0, |m| m.len());
    let hundreds = size / 100;
    let limit = if hundreds == 0 {
        0
    } else {
        5 * u64::from(hundreds.ilog2())
    };
    loose as u64 >= limit.max(16)
}

/// The peeled object of the annotated tag `id` in `odb` (following tags
/// of tags), `None` for other objects and for a tag whose target is not
/// of the type it claims. Replace refs are not followed.
pub fn peel_tag(odb: &rgit_odb::ObjectDatabase, id: &ObjectId) -> Option<ObjectId> {
    use rgit_object::ObjectKind;
    let kind = |id: &ObjectId| odb.header_unreplaced(id).ok().flatten().map(|h| h.kind);
    if kind(id) != Some(ObjectKind::Tag) {
        return None;
    }
    let mut cur = *id;
    for _ in 0..64 {
        let raw = odb.read_unreplaced(&cur).ok()??;
        if raw.kind != ObjectKind::Tag {
            return Some(cur);
        }
        let tag = rgit_object::Tag::parse(odb.hash_kind(), &raw.data).ok()?;
        let next = tag.object().ok()?;
        if kind(&next)? != tag.target_kind().ok()? {
            return None;
        }
        cur = next;
    }
    None
}
