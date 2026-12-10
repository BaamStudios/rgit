// SPDX-License-Identifier: MIT
//! The contents of a file pair and its patch (Documentation/
//! diff-generate-patch.adoc): what `git diff` writes for a pair without
//! colours, word diff, textconv, external programs or submodule logs.
//! The line diff and the per-file patch are `rgit_diff`'s
//! ([`rgit_diff::write_file_patch_extra`]), the same the command line
//! writes.

use std::path::Path;

use rgit_diff::{PatchExtra, PatchFile, PatchOptions, Stats, diff_text, is_binary, quote_path};
use rgit_hash::{HashKind, ObjectId};

use super::DiffError;
use super::collect::{GITLINK_MODE, Pair, Side, TREE_MODE, type_bits};
use super::messages as msg;

/// Where the contents of a pair come from.
pub trait BlobSource {
    /// The hash of the repository.
    fn hash(&self) -> HashKind;

    /// The content of blob `id`; `None` when it is missing.
    ///
    /// # Errors
    /// The object cannot be read.
    fn blob(&self, id: &ObjectId) -> Result<Option<Vec<u8>>, DiffError>;

    /// Work tree content of `path` in its blob form (line endings,
    /// `ident`, encodings, clean filters).
    ///
    /// # Errors
    /// A conversion that fails.
    fn to_git(&self, path: &[u8], data: Vec<u8>) -> Result<Vec<u8>, DiffError>;

    /// The commit checked out in the submodule at `dir`.
    fn submodule_head(&self, dir: &Path) -> Option<ObjectId> {
        crate::submodule::submodule_head(dir, self.hash())
    }
}

/// The contents of one side of a pair.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Contents {
    /// The mode of the side.
    pub mode: u32,
    /// The object id of the contents (work tree files hashed).
    pub oid: ObjectId,
    /// The contents (for a symbolic link its target, for a submodule a
    /// `Subproject commit <id>` line).
    pub data: Vec<u8>,
    /// The output of the path's textconv filter, when one ran: patches
    /// show it instead of `data`.
    pub conv: Option<Vec<u8>>,
    /// What the path's `diff` attribute says: binary (`Some(true)`, `-diff`,
    /// `diff.<driver>.binary`) or text (`Some(false)`); `None`: the
    /// contents decide.
    pub binary: Option<bool>,
    /// The side is above `core.bigFileThreshold`: it counts as binary
    /// whatever the attributes say, and `data` may be empty (not read).
    pub big: bool,
}

impl Contents {
    /// Contents without textconv output or `diff` attribute.
    pub fn new(mode: u32, oid: ObjectId, data: Vec<u8>) -> Contents {
        Contents {
            mode,
            oid,
            data,
            conv: None,
            binary: None,
            big: false,
        }
    }

    /// A side above `core.bigFileThreshold` ([`big_side`]): binary, its
    /// contents not read.
    #[must_use]
    pub fn big(mode: u32, oid: ObjectId) -> Contents {
        Contents {
            mode,
            oid,
            data: Vec::new(),
            conv: None,
            binary: Some(true),
            big: true,
        }
    }

    /// The contents patches show: the textconv output, else the data.
    pub fn shown(&self) -> &[u8] {
        self.conv.as_deref().unwrap_or(&self.data)
    }

    /// Whether the side is binary for the diffstat: by the `diff`
    /// attribute, else by its data (textconv does not count).
    pub fn is_binary(&self) -> bool {
        self.binary.unwrap_or_else(|| is_binary(&self.data))
    }
}

/// A mode that has contents of its own (not a tree, not a submodule).
pub fn is_file_mode(mode: u32) -> bool {
    mode != TREE_MODE && type_bits(mode) != GITLINK_MODE
}

/// The bytes of the work tree file of `side`: a symbolic link's target,
/// else the file (without symlink support the work tree holds a plain
/// file that carries the target).
///
/// # Errors
/// The file cannot be read.
pub fn read_work_file(side: &Side) -> Result<Vec<u8>, DiffError> {
    let path = side.file.as_ref().expect("a work tree side");
    let res = if type_bits(side.mode) == 0o120000 {
        rgit_fs::read_link_bytes(path).or_else(|e| std::fs::read(path).map_err(|_| e))
    } else {
        std::fs::read(path)
    };
    res.map_err(|_| DiffError::Error(msg::read_failed(&path.to_string_lossy()), 1))
}

/// The contents of `side` at `path`: work tree files in their blob form
/// and hashed, submodules as their `Subproject commit` line.
///
/// # Errors
/// A missing blob or an unreadable work tree file.
pub fn load<S: BlobSource + ?Sized>(
    src: &S,
    side: &Side,
    path: &[u8],
) -> Result<Contents, DiffError> {
    let subproject = |oid: &ObjectId| format!("Subproject commit {}\n", oid.to_hex()).into_bytes();
    if let (Some(dir), GITLINK_MODE) = (&side.file, type_bits(side.mode)) {
        let oid = match src.submodule_head(dir) {
            Some(oid) => oid,
            None if crate::submodule::submodule_of_other_hash(dir, src.hash()) => {
                return Err(DiffError::Fatal(format!(
                    "cannot add a submodule of a different hash algorithm: cannot hash {}",
                    String::from_utf8_lossy(path)
                )));
            }
            None => side.oid,
        };
        return Ok(Contents::new(side.mode, oid, subproject(&oid)));
    }
    if side.file.is_some() {
        let mut data = read_work_file(side)?;
        if is_file_mode(side.mode) {
            data = src.to_git(path, data)?;
        }
        let oid = rgit_hash::hash_object(src.hash(), "blob", &data)
            .map_err(|e| DiffError::Fatal(e.to_string()))?;
        return Ok(Contents::new(side.mode, oid, data));
    }
    let data = if is_file_mode(side.mode) {
        match src.blob(&side.oid)? {
            Some(d) => d,
            None => {
                return Err(DiffError::Fatal(msg::unable_to_read_blob(
                    &side.oid.to_hex(),
                )));
            }
        }
    } else if type_bits(side.mode) == GITLINK_MODE {
        subproject(&side.oid)
    } else {
        Vec::new()
    };
    Ok(Contents::new(side.mode, side.oid, data))
}

/// Whether two sides have the same contents (by id; sides without an id
/// by their data).
pub fn same_contents(o: &Contents, n: &Contents) -> bool {
    if o.oid.is_null() || n.oid.is_null() {
        o.data == n.data
    } else {
        o.oid == n.oid
    }
}

/// Whether a pair has a visible content or mode difference.
pub fn differs(p: &Pair, o: Option<&Contents>, n: Option<&Contents>) -> bool {
    if p.unmerged || p.is_rename() || p.dirty_submodule != 0 {
        return true;
    }
    !matches!((o, n), (Some(o), Some(n)) if same_contents(o, n) && o.mode == n.mode)
}

/// Whether `git diff` leaves a loaded pair out: the work tree file has
/// the contents of the index after all (only its stat data changed), or
/// all its differences are ignored (`-w`, `-I`; `check`).
pub fn dropped(
    p: &Pair,
    o: Option<&Contents>,
    n: Option<&Contents>,
    opts: &rgit_diff::DiffOptions,
    check: bool,
) -> bool {
    let same = matches!((o, n), (Some(o), Some(n)) if o.mode == n.mode && same_contents(o, n));
    if same && !p.is_rename() && p.dirty_submodule == 0 {
        return true;
    }
    check
        && !p.is_rename()
        && matches!((o, n), (Some(o), Some(n)) if o.mode == n.mode
            && is_file_mode(o.mode)
            && !is_binary(&o.data)
            && !is_binary(&n.data)
            && diff_text(&o.data, &n.data, opts).hunks.is_empty())
}

/// How [`write_pair`] writes.
#[derive(Debug, Clone, Default)]
pub struct PairOptions {
    /// The line diff and the names.
    pub patch: PatchOptions,
    /// `-D`: leave out the old contents of deletions.
    pub irreversible_delete: bool,
    /// `diff.suppressBlankEmpty`: empty context lines without the space.
    pub suppress_blank_empty: bool,
}

/// A patch with its empty context lines (`" \n"` in a hunk) written as
/// empty lines (`diff.suppressBlankEmpty`).
pub fn suppress_blank_empty(patch: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(patch.len());
    let mut in_hunk = false;
    for line in patch.split_inclusive(|&b| b == b'\n') {
        if line.starts_with(b"@@") {
            in_hunk = true;
        } else if line.starts_with(b"diff ") {
            in_hunk = false;
        }
        if in_hunk && line == b" \n" {
            out.push(b'\n');
        } else {
            out.extend_from_slice(line);
        }
    }
    out
}

/// Inserted and deleted lines of a pair (0 for binary pairs), and whether
/// it is binary.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PairStats {
    /// Lines added.
    pub insertions: usize,
    /// Lines removed.
    pub deletions: usize,
    /// The pair is binary (no line counts).
    pub binary: bool,
}

/// Whether a pair is binary in a patch: `--text` makes nothing binary,
/// nor is a side after textconv; else the `diff` attribute or the
/// contents decide ([`Contents::is_binary`]).
pub fn pair_binary(o: Option<&Contents>, n: Option<&Contents>, text: bool) -> bool {
    !text
        && o.into_iter()
            .chain(n)
            .any(|c| c.conv.is_none() && c.is_binary())
}

/// Whether textconv output makes both sides the same: the pair shows no
/// patch and counts as unchanged.
pub fn textconv_equal(p: &Pair, o: Option<&Contents>, n: Option<&Contents>) -> bool {
    match (o, n) {
        (Some(o), Some(n)) => {
            (o.conv.is_some() || n.conv.is_some())
                && o.mode == n.mode
                && !p.is_rename()
                && o.shown() == n.shown()
        }
        _ => false,
    }
}

/// The line counts of a pair as `--numstat` shows them.
pub fn pair_stats(
    p: &Pair,
    o: Option<&Contents>,
    n: Option<&Contents>,
    opts: &PatchOptions,
) -> PairStats {
    let od = o.map_or(&[][..], |c| &c.data[..]);
    let nd = n.map_or(&[][..], |c| &c.data[..]);
    if o.into_iter().chain(n).any(Contents::is_binary) {
        return PairStats {
            binary: true,
            ..PairStats::default()
        };
    }
    let same = matches!((o, n), (Some(o), Some(n)) if same_contents(o, n));
    let (insertions, deletions) = if p.is_rewrite() {
        (
            rgit_diff::split_lines(nd).len(),
            rgit_diff::split_lines(od).len(),
        )
    } else if same {
        (0, 0)
    } else {
        let d = diff_text(od, nd, &opts.diff);
        (d.stats.insertions, d.stats.deletions)
    };
    PairStats {
        insertions,
        deletions,
        binary: false,
    }
}

/// Appends the patch of one pair to `out` as `git diff` writes it: the
/// `* Unmerged path` line, a type change as a deletion and an addition,
/// a dirty submodule's `-dirty`. `abbrev` writes the ids of the `index`
/// line. Pairs without a visible difference write nothing.
pub fn write_pair(
    out: &mut Vec<u8>,
    p: &Pair,
    o: Option<&Contents>,
    n: Option<&Contents>,
    opts: &PairOptions,
    abbrev: &dyn Fn(&ObjectId) -> String,
) {
    if p.unmerged {
        out.extend_from_slice(msg::UNMERGED_PATH.as_bytes());
        quote_path(out, &p.path, opts.patch.quote_path);
        out.push(b'\n');
        return;
    }
    if !differs(p, o, n) {
        return;
    }
    let is_file = |s: &Option<Side>| s.as_ref().is_none_or(|s| s.mode != TREE_MODE);
    if !is_file(&p.old) || !is_file(&p.new) {
        return;
    }
    let dirty;
    let n = match n {
        Some(c) if p.dirty_submodule != 0 => {
            let mut d = c.data.clone();
            if d.last() == Some(&b'\n') {
                d.pop();
            }
            d.extend_from_slice(b"-dirty\n");
            dirty = Contents::new(c.mode, c.oid, d);
            Some(&dirty)
        }
        n => n,
    };
    if textconv_equal(p, o, n) {
        return;
    }
    let of = o.map(|c| PatchFile {
        path: &p.old_path,
        mode: c.mode,
        oid: c.oid,
        data: c.shown(),
    });
    let nf = n.map(|c| PatchFile {
        path: &p.path,
        mode: c.mode,
        oid: c.oid,
        data: c.shown(),
    });
    let extra = PatchExtra {
        rename: p.renamed.map(|c| (c == b'C', p.percent())),
        rewrite: p.is_rewrite().then(|| p.percent()),
        irreversible_delete: opts.irreversible_delete,
        same_id_differs: p.dirty_submodule != 0,
        binary: Some(pair_binary(o, n, opts.patch.text)),
    };
    let mut emit = |old: Option<&PatchFile<'_>>, new: Option<&PatchFile<'_>>| -> Stats {
        if !opts.suppress_blank_empty {
            return rgit_diff::write_file_patch_extra(out, old, new, &opts.patch, abbrev, &extra);
        }
        let mut plain = Vec::new();
        let stats =
            rgit_diff::write_file_patch_extra(&mut plain, old, new, &opts.patch, abbrev, &extra);
        out.extend_from_slice(&suppress_blank_empty(&plain));
        stats
    };
    if p.status() == b'T' {
        emit(of.as_ref(), None);
        emit(None, nf.as_ref());
    } else {
        emit(of.as_ref(), nf.as_ref());
    }
}

/// A side above `core.bigFileThreshold` (git treats such files as binary
/// and does not read them for a patch): its id and size. A work tree file
/// is hashed as a stream unless `converts` says its content would be
/// converted; a blob is judged by its header. `None` for smaller files,
/// symbolic links and submodules.
pub fn big_side(
    odb: &rgit_odb::ObjectDatabase,
    hash: HashKind,
    side: &Side,
    converts: impl FnOnce() -> bool,
) -> Option<(ObjectId, u64)> {
    if !is_file_mode(side.mode)
        || type_bits(side.mode) == 0o120000
        || type_bits(side.mode) == GITLINK_MODE
    {
        return None;
    }
    match &side.file {
        Some(file) => {
            let meta = std::fs::metadata(file).ok()?;
            if !crate::large::streams_file(odb, &meta) || converts() {
                return None;
            }
            let mut f = std::fs::File::open(file).ok()?;
            let oid =
                crate::large::hash_stream(hash, rgit_object::ObjectKind::Blob, meta.len(), &mut f)
                    .ok()?;
            Some((oid, meta.len()))
        }
        None => {
            let h = odb.header(&side.oid).ok()??;
            if h.kind != rgit_object::ObjectKind::Blob || !odb.is_big(h.size) {
                return None;
            }
            Some((side.oid, h.size))
        }
    }
}
