// SPDX-License-Identifier: MIT
//! Object filters and missing objects in `rev-list --objects`
//! (`--filter`, `--filter-print-omitted`, `--filter-provided-objects`,
//! `--missing`, `--exclude-promisor-objects`; Documentation/
//! rev-list-options.adoc, Documentation/technical/partial-clone.adoc).
//!
//! [`Tracker`] holds what to do with a missing object and collects the
//! missing objects that are passed over; the commit walk and the tree
//! lister ([`Trees`]) share it.

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::io::Write as _;
use std::rc::Rc;

use rgit_hash::ObjectId;
use rgit_object::{ObjectKind, TreeIter};
use rgit_pack::write::{FilterState, SparsePatterns};
use rgit_revwalk::revision::ObjectLookup;
use rgit_revwalk::walk::objects::{ItemKind, TreeEntries, TreeItem, TreeSource};

use super::Repo;
use super::options::{Missing, Options};
use crate::Die;
use crate::messages::rev_list as msg;

/// What happens to missing objects, and those passed over so far.
pub struct Tracker {
    action: Missing,
    /// The promisor objects (`--missing=allow-promisor`,
    /// `--exclude-promisor-objects`).
    promisor: Option<HashSet<ObjectId>>,
    /// The objects in promisor packs, where `--exclude-promisor-objects`
    /// stops (objects they only refer to are listed when present).
    in_promisor_packs: Option<HashSet<ObjectId>>,
    exclude_promisor: bool,
    /// Missing objects passed over, in the order found: id, type, path.
    found: Vec<(ObjectId, &'static str, Option<Vec<u8>>)>,
    seen: HashSet<ObjectId>,
    /// Commits the walk passes over (missing or promisor commits).
    hidden: HashSet<ObjectId>,
}

/// The tracker as the walk and the lister share it.
pub type Shared = Rc<RefCell<Tracker>>;

impl Tracker {
    /// The tracker for the options of a `rev-list` run.
    pub fn new(repo: &Repo<'_>, opts: &Options) -> Shared {
        let action = opts.missing.unwrap_or(Missing::Error);
        let promisor = (opts.exclude_promisor || action == Missing::AllowPromisor)
            .then(|| repo.objects.promisor_objects());
        Rc::new(RefCell::new(Tracker {
            action,
            promisor,
            in_promisor_packs: opts
                .exclude_promisor
                .then(|| repo.objects.promisor_pack_objects()),
            exclude_promisor: opts.exclude_promisor,
            found: Vec::new(),
            seen: HashSet::new(),
            hidden: HashSet::new(),
        }))
    }

    /// Whether `id` is a promisor object to leave out
    /// (`--exclude-promisor-objects`).
    pub fn excludes(&self, id: &ObjectId) -> bool {
        self.in_promisor_packs
            .as_ref()
            .is_some_and(|p| p.contains(id))
    }

    /// The promisor objects to leave out, if any.
    pub fn excluded_objects(&self) -> Vec<ObjectId> {
        self.in_promisor_packs
            .as_ref()
            .map(|p| p.iter().copied().collect())
            .unwrap_or_default()
    }

    /// A missing object: `Ok(())` when it is passed over (and noted), the
    /// error to die with otherwise.
    pub fn missing(
        &mut self,
        id: &ObjectId,
        kind: &'static str,
        path: Option<&[u8]>,
    ) -> Result<(), Die> {
        self.missing_listed(id, kind, path, true)
    }

    /// [`Tracker::missing`] for an object named as a start of the walk: it
    /// is noted without its type.
    pub fn missing_tip(&mut self, id: &ObjectId, kind: &'static str) -> Result<(), Die> {
        self.missing(id, kind, None)?;
        if let Some(last) = self.found.last_mut().filter(|l| l.0 == *id) {
            last.1 = "";
        }
        Ok(())
    }

    /// [`Tracker::missing`] for an object the walk does not list (a tree
    /// the filter left out): it can still be fatal, but is not noted.
    pub fn missing_listed(
        &mut self,
        id: &ObjectId,
        kind: &'static str,
        path: Option<&[u8]>,
        listed: bool,
    ) -> Result<(), Die> {
        if !listed && self.action != Missing::Error {
            return Ok(());
        }
        let promised = || self.promisor.as_ref().is_some_and(|p| p.contains(id));
        match self.action {
            Missing::Error if self.exclude_promisor && promised() => {}
            Missing::Error if kind == "tree" => {
                return Err(Die::Fatal(msg::bad_tree_object(&id.to_hex())));
            }
            Missing::Error => {
                return Err(Die::Fatal(msg::missing_object(kind, &id.to_hex())));
            }
            Missing::AllowPromisor if !promised() => {
                return Err(Die::Fatal(msg::unexpected_missing_object(
                    kind,
                    &id.to_hex(),
                )));
            }
            _ => {}
        }
        if listed && self.seen.insert(*id) {
            self.found.push((*id, kind, path.map(<[u8]>::to_vec)));
        }
        Ok(())
    }

    /// Whether this is `--missing=allow-promisor`.
    pub fn is_allow_promisor(&self) -> bool {
        self.action == Missing::AllowPromisor
    }

    /// A commit the walk passes over.
    pub fn hide(&mut self, id: &ObjectId) {
        self.hidden.insert(*id);
    }

    /// Whether the walk passed over commit `id`.
    pub fn is_hidden(&self, id: &ObjectId) -> bool {
        self.hidden.contains(id)
    }

    /// Whether a missing commit is passed over rather than fatal.
    pub fn tolerates_commits(&self, id: &ObjectId) -> bool {
        match self.action {
            Missing::Error => {
                self.exclude_promisor && self.promisor.as_ref().is_some_and(|p| p.contains(id))
            }
            Missing::AllowPromisor => self.promisor.as_ref().is_some_and(|p| p.contains(id)),
            _ => true,
        }
    }

    /// The lines for `--missing=print` / `print-info` (`?` dropped with
    /// `--missing-only`). With `-z` (`nul`) every field ends in NUL and is
    /// unquoted: `<id> NUL missing=yes NUL [path=<p> NUL] [type=<t> NUL]`.
    pub fn report(&self, only: bool, nul: bool) -> Vec<u8> {
        let mut out = Vec::new();
        if !matches!(self.action, Missing::Print | Missing::PrintInfo) {
            return out;
        }
        // `--missing=print[-info]` lists a hash set in git's iteration order
        // (the ids go in last found first).
        let ordered: Vec<&(ObjectId, &'static str, Option<Vec<u8>>)> =
            if matches!(self.action, Missing::Print | Missing::PrintInfo) {
                let mut set = rgit_pack::write::OmitSet::with_bits(16);
                let mut by_id = HashMap::new();
                for f in self.found.iter().rev() {
                    set.insert(f.0);
                    by_id.entry(f.0).or_insert(f);
                }
                set.iter().map(|id| by_id[id]).collect()
            } else {
                self.found.iter().collect()
            };
        for (id, kind, path) in ordered {
            if nul {
                out.extend_from_slice(id.to_hex().as_bytes());
                out.extend_from_slice(b"\0missing=yes\0");
                if self.action == Missing::PrintInfo {
                    if let Some(p) = path.as_deref().filter(|p| !p.is_empty()) {
                        out.extend_from_slice(b"path=");
                        out.extend_from_slice(p);
                        out.push(0);
                    }
                    // A start of the walk (a tip, a tag target) comes
                    // without a type.
                    if !kind.is_empty() {
                        out.extend_from_slice(b"type=");
                        out.extend_from_slice(kind.as_bytes());
                        out.push(0);
                    }
                }
                continue;
            }
            if !only {
                out.push(b'?');
            }
            out.extend_from_slice(id.to_hex().as_bytes());
            if self.action == Missing::PrintInfo {
                if let Some(p) = path.as_deref().filter(|p| !p.is_empty()) {
                    out.extend_from_slice(b" path=");
                    quote_info(&mut out, p);
                }
                if !kind.is_empty() {
                    out.extend_from_slice(b" type=");
                    out.extend_from_slice(kind.as_bytes());
                }
            }
            out.push(b'\n');
        }
        out
    }
}

/// A path in `print-info`: quoted in C style when it has a space or a
/// byte that needs escaping.
fn quote_info(out: &mut Vec<u8>, path: &[u8]) {
    if path.contains(&b' ') && !path.iter().any(|&c| c < 0x20 || c == b'"' || c == b'\\') {
        out.push(b'"');
        out.extend_from_slice(path);
        out.push(b'"');
    } else {
        crate::quote::write_quoted(out, path, true);
    }
}

/// Trees and blobs for `--objects`, with missing objects handled by the
/// tracker.
pub struct Trees<'r, 'a> {
    pub repo: &'r Repo<'a>,
    pub missing: Shared,
    /// The tree being read is not listed (the filter left it out).
    pub unlisted: bool,
    /// The tree being read is a start of the walk.
    pub tip: bool,
}

impl Trees<'_, '_> {
    fn bad(id: &ObjectId) -> Die {
        Die::Fatal(msg::bad_object(&id.to_hex()))
    }

    fn entries(&self, id: &ObjectId, data: Vec<u8>) -> Result<Vec<TreeItem>, Die> {
        let mut out = TreeEntries::default();
        self.parse_into(id, data, &mut out)?;
        Ok((0..out.len())
            .map(|i| {
                let (kind, name, id) = out.get(i);
                TreeItem {
                    kind,
                    name: name.to_vec(),
                    id,
                }
            })
            .collect())
    }

    /// The entries of tree `id` with the content `data`, which `out`
    /// keeps when the tree is written git's way (no copy).
    fn parse_into(&self, id: &ObjectId, data: Vec<u8>, out: &mut TreeEntries) -> Result<(), Die> {
        let hash = self.repo.objects.hash_kind();
        let data = match out.set_canonical(hash, data) {
            Ok(()) => return Ok(()),
            Err(data) => data,
        };
        out.clear();
        for entry in TreeIter::new(hash, &data) {
            let entry = entry.map_err(|_| Self::bad(id))?;
            let kind = match entry.mode_bits & 0o170000 {
                0o040000 => ItemKind::Tree,
                0o160000 => ItemKind::Gitlink,
                _ => ItemKind::Blob,
            };
            out.push(kind, entry.name, entry.oid);
        }
        Ok(())
    }
}

impl TreeSource for Trees<'_, '_> {
    type Error = Die;

    fn tree(&mut self, id: &ObjectId) -> Result<Vec<TreeItem>, Die> {
        match self.repo.objects.read(id).ok().flatten() {
            Some((ObjectKind::Tree, data)) => self.entries(id, data),
            _ => Err(Self::bad(id)),
        }
    }

    fn tree_or_missing(
        &mut self,
        id: &ObjectId,
        path: &[u8],
    ) -> Result<Option<Vec<TreeItem>>, Die> {
        let mut out = TreeEntries::default();
        if !self.tree_entries(id, path, &mut out)? {
            return Ok(None);
        }
        Ok(Some(
            (0..out.len())
                .map(|i| {
                    let (kind, name, id) = out.get(i);
                    TreeItem {
                        kind,
                        name: name.to_vec(),
                        id,
                    }
                })
                .collect(),
        ))
    }

    fn tree_entries(
        &mut self,
        id: &ObjectId,
        path: &[u8],
        out: &mut TreeEntries,
    ) -> Result<bool, Die> {
        match self.repo.objects.read(id) {
            Ok(Some((ObjectKind::Tree, data))) => self.parse_into(id, data, out).map(|()| true),
            Ok(None) => {
                // A missing start of the walk is let go by
                // `--missing=allow-promisor`.
                let mut m = self.missing.borrow_mut();
                if self.tip && m.is_allow_promisor() {
                    return Ok(false);
                }
                m.missing_listed(id, "tree", Some(path), !self.unlisted)?;
                Ok(false)
            }
            Ok(Some(_)) => {
                crate::argv::errln(&format!("error: {}", msg::object_not_a_tree(&id.to_hex())));
                Err(Die::Fatal(msg::bad_tree_object(&id.to_hex())))
            }
            _ => Err(Die::Fatal(msg::bad_tree_object(&id.to_hex()))),
        }
    }

    fn set_unlisted(&mut self, unlisted: bool) {
        self.unlisted = unlisted;
    }

    fn set_tip(&mut self, tip: bool) {
        self.tip = tip;
    }

    fn peek_blob(&mut self, id: &ObjectId) -> Option<Option<u64>> {
        // A blob whose copy here cannot be read is there all the same
        // (git lists it without reading it).
        match self.repo.objects.size_here(id) {
            Some(size) => Some(Some(size)),
            None => self.repo.objects.contains(id).then_some(None),
        }
    }

    fn has_blob(&mut self, id: &ObjectId) -> bool {
        self.repo.objects.contains(id)
    }

    fn blob(
        &mut self,
        id: &ObjectId,
        path: &[u8],
        listed: bool,
    ) -> Result<Option<Option<u64>>, Die> {
        if !listed {
            return Ok(Some(None));
        }
        match self.repo.objects.size(id) {
            Some(size) => Ok(Some(Some(size))),
            None => {
                self.missing.borrow_mut().missing(id, "blob", Some(path))?;
                Ok(None)
            }
        }
    }

    fn unexpected_kind(
        &mut self,
        id: &ObjectId,
        named: ItemKind,
        wanted: ItemKind,
        entry: Option<(&ObjectId, &[u8])>,
    ) -> Option<Die> {
        let kind_name = |k: ItemKind| match k {
            ItemKind::Tree => "tree",
            _ => "blob",
        };
        let hex = id.to_hex();
        crate::argv::errln(&format!(
            "error: {}",
            msg::object_is_not(&hex, kind_name(named), kind_name(wanted))
        ));
        Some(Die::Fatal(match entry {
            Some((tree, name)) => msg::entry_not_of_mode(
                &String::from_utf8_lossy(name),
                &tree.to_hex(),
                kind_name(wanted),
            ),
            None => msg::bad_tree_object(&hex),
        }))
    }
}

/// `--verify-objects`: whether object `id` hashes to its id (`None`: it
/// is missing). A copy that cannot be read at all is fatal, like any read
/// of it; one whose content ends early counts as a mismatch.
pub fn verify(repo: &Repo<'_>, id: &ObjectId) -> Result<Option<bool>, Die> {
    use rgit_odb::Error;
    let odb = repo.objects.odb();
    match odb.read_unreplaced(id) {
        Ok(Some(raw)) => {
            let actual = rgit_hash::hash_object(odb.hash_kind(), raw.kind.name(), &raw.data)
                .map_err(|e| Die::Fatal(e.to_string()))?;
            Ok(Some(actual == *id))
        }
        Ok(None) => Ok(None),
        Err(Error::HashMismatch { .. } | Error::Truncated { .. } | Error::SizeMismatch { .. }) => {
            Ok(Some(false))
        }
        Err(e) => {
            // git tries the object twice, reporting each attempt.
            let mut err = std::io::stderr().lock();
            for _ in 0..2 {
                for line in e.git_lines() {
                    let _ = writeln!(err, "error: {line}");
                }
            }
            let path = odb.loose().path_of(id);
            Err(Die::Fatal(if path.is_file() {
                msg::loose_object_corrupt(&id.to_hex(), &path.display().to_string())
            } else {
                msg::bad_object(&id.to_hex())
            }))
        }
    }
}

/// `--verify-objects` for an object the lister lists: a blob that does
/// not hash to its id is reported and still listed (trees are read for
/// the walk anyway and not checked, as observed). The first fatal error
/// is kept in `failed`; nothing is checked after it.
pub fn verify_listed(repo: &Repo<'_>, id: &ObjectId, failed: &RefCell<Option<Die>>) {
    if failed.borrow().is_some() {
        return;
    }
    match repo.objects.odb().header_unreplaced(id) {
        Ok(Some(h)) if h.kind != ObjectKind::Blob => return,
        Ok(None) => return,
        _ => {}
    }
    match verify(repo, id) {
        Ok(Some(false)) => report_mismatch(id),
        Ok(_) => {}
        Err(e) => *failed.borrow_mut() = Some(e),
    }
}

/// `error: hash mismatch <id>` of `--verify-objects`.
pub fn report_mismatch(id: &ObjectId) {
    let _ = writeln!(
        std::io::stderr().lock(),
        "error: {}",
        msg::hash_mismatch(&id.to_hex())
    );
}

/// Pattern blobs larger than this (100 MiB) are ignored.
const MAX_SPARSE_BLOB: usize = 100 * 1024 * 1024;

/// Sparse-checkout patterns read from a blob (`--filter=sparse:oid=`).
pub struct Patterns(rgit_worktree::ignore::PatternList);

impl Patterns {
    /// The patterns of `sparse:oid=<spec>`: `id` is what `spec` resolves
    /// to, `read` reads an object.
    pub fn load(
        spec: &str,
        id: Option<ObjectId>,
        read: impl FnOnce(&ObjectId) -> Option<(ObjectKind, Vec<u8>)>,
    ) -> Result<Patterns, Die> {
        let id = id.ok_or_else(|| Die::Fatal(msg::unable_to_access_sparse_blob(spec)))?;
        match read(&id) {
            Some((ObjectKind::Blob, data)) if data.len() > MAX_SPARSE_BLOB => {
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "warning: {}",
                    msg::ignoring_large_pattern_blob(&id.to_hex())
                );
                Err(Die::Fatal(msg::unable_to_parse_sparse_data(&id.to_hex())))
            }
            Some((ObjectKind::Blob, data)) => Ok(Patterns(
                rgit_worktree::ignore::PatternList::from_bytes(&data, None, Vec::new()),
            )),
            _ => Err(Die::Fatal(msg::unable_to_parse_sparse_data(&id.to_hex()))),
        }
    }
}

impl SparsePatterns for Patterns {
    fn decide(&self, path: &[u8], is_dir: bool) -> Option<bool> {
        // A pattern anchored at the top does not match the empty path
        // (a blob given on the command line has none), as observed.
        self.0
            .last_match(path, is_dir, false)
            .filter(|p| !(path.is_empty() && p.text().starts_with(b"/")))
            .map(|p| !p.is_negative())
    }
}

/// The object filter of `--filter` (several combine), or `None`.
pub fn object_filter(repo: &Repo<'_>, opts: &Options) -> Result<Option<FilterState<'static>>, Die> {
    let Some((filter, _)) = crate::promisor::parse_filters(&opts.filters)? else {
        return Ok(None);
    };
    let mut sparse = |spec: &str| -> Result<Box<dyn SparsePatterns + 'static>, Die> {
        let id = repo.resolver.resolve(spec).ok();
        let p = Patterns::load(spec, id, |id| repo.objects.read(id).ok().flatten())?;
        Ok(Box::new(p))
    };
    FilterState::new(&filter, opts.filter_print_omitted, &mut sparse).map(Some)
}

/// Print the `~<id>` lines of `--filter-print-omitted` and the missing
/// objects of `--missing=print`, also under `--quiet`.
pub fn print_tail(omitted: &[ObjectId], tracker: &Tracker, missing_only: bool, nul: bool) {
    let mut out = Vec::new();
    if !missing_only {
        for id in omitted {
            out.push(b'~');
            out.extend_from_slice(id.to_hex().as_bytes());
            out.push(b'\n');
        }
    }
    out.extend_from_slice(&tracker.report(missing_only, nul));
    let mut stdout = rgit_fs::stdio::stdout().lock();
    let _ = stdout.write_all(&out);
    let _ = stdout.flush();
}
