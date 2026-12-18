// SPDX-License-Identifier: MIT
//! The reference format language shared by `for-each-ref`, `tag --list`
//! and `branch --list` (Documentation/git-for-each-ref.adoc,
//! for-each-ref-options.adoc, ref-reachability-filters.adoc,
//! config/versionsort.adoc).
//!
//! - [`format`](mod@format): parsing `--format` strings and sort keys into atoms;
//! - [`eval`]: the value of an atom for one reference and expanding a
//!   format (`%(if)`, `%(align)`, quoting, colours);
//! - [`filter`]: the name patterns and the reachability filters
//!   (`--points-at`, `--[no-]merged`, `--[no-]contains`);
//! - here: sort keys and version order ([`RefFormat`], [`SortKey`]) and
//!   [`RefObjects`], what the engine reads objects through.
//!
//! Nothing here prints: diagnostics go to the [`Sink`] of the
//! evaluator, errors are [`crate::Error`]s. Revisions, `%(describe)` and
//! `%(signature)` come from the caller ([`RefHooks`]).
//!
//! ```
//! use rgit_porcelain::ref_filter::{RefFormat, parse_sort_keys};
//!
//! let f = RefFormat::parse("%(refname:short) %(objectname:short)").unwrap();
//! assert_eq!(f.atoms().count(), 2);
//! let keys = parse_sort_keys(&["refname".to_owned(), "-version:refname".to_owned()]).unwrap();
//! assert!(keys[0].reverse && keys[0].version);
//! ```

pub mod eval;
pub mod filter;
pub mod format;
pub mod messages;

use std::cmp::Ordering;

use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_object::ObjectKind;
use rgit_progress::callback::Sink;

use messages as msg;

pub use eval::{Env, ItemCache, Quote, RefHooks, RefItem, RepoParts, Value};
pub use filter::{Filters, Listed, Reach, Select, Selection, Which, matches_any, points_at_any};
pub use format::{Atom, FormatError, Kind, Piece};

/// What the engine reads objects through: the object database of the
/// command line or of a [`crate::Repo`]. Methods are called per listed
/// reference, so implementations are generic parameters, not trait
/// objects.
pub trait RefObjects {
    /// The hash algorithm.
    fn hash(&self) -> HashKind;
    /// Type and content of an object; `None` when it is missing or
    /// cannot be read.
    fn read(&self, id: &ObjectId) -> Option<(ObjectKind, Vec<u8>)>;
    /// The type of an object.
    fn kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        self.read(id).map(|(k, _)| k)
    }
    /// [`RefObjects::read`] for an object that lies far from the ones read
    /// before it, such as what an annotated tag points to: a store may
    /// read it more cheaply than one it reads in sequence.
    fn read_scattered(&self, id: &ObjectId) -> Option<(ObjectKind, Vec<u8>)> {
        self.read(id)
    }
    /// [`RefObjects::kind`] for such an object.
    fn kind_scattered(&self, id: &ObjectId) -> Option<ObjectKind> {
        self.kind(id)
    }
    /// Follows annotated tags until a non-tag object; `None` if an object
    /// on the way is missing.
    fn peel(&self, id: &ObjectId) -> Option<ObjectId> {
        let mut cur = *id;
        for _ in 0..64 {
            let (kind, data) = self.read(&cur)?;
            if kind != ObjectKind::Tag {
                return Some(cur);
            }
            cur = rgit_object::Tag::parse(self.hash(), &data)
                .ok()?
                .object()
                .ok()?;
        }
        None
    }
    /// Bytes the stored copy of `id` takes on disk (`%(objectsize:disk)`).
    fn disk_size(&self, id: &ObjectId) -> u64;
    /// The delta base of the stored copy of `id`, the null id when it is
    /// not a delta (`%(deltabase)`).
    fn delta_base(&self, id: &ObjectId) -> ObjectId;
    /// About how many objects there are (the default abbreviation).
    fn approximate_count(&self) -> usize;
    /// The shortest unique abbreviation of `id` with at least `min`
    /// (at least 4) digits.
    fn abbrev(&self, id: &ObjectId, min: usize) -> String;
    /// The parents of commit `id` when a commit-graph has it (reading it
    /// spares inflating the commit); `None`: read the commit.
    fn commit_parents(&self, id: &ObjectId) -> Option<Vec<ObjectId>> {
        let _ = id;
        None
    }
    /// The number of commits in the commit-graph (positions are below it).
    fn graph_len(&self) -> u32 {
        0
    }
    /// The position of commit `id` in the commit-graph.
    fn graph_position(&self, id: &ObjectId) -> Option<u32> {
        let _ = id;
        None
    }
    /// The generation number of the commit at `pos` of the commit-graph.
    fn graph_generation_at(&self, pos: u32) -> Option<u64> {
        let _ = pos;
        None
    }
    /// Appends the parent positions of the commit at `pos` to `out`;
    /// `false` when they cannot be read.
    fn graph_parents_at(&self, pos: u32, out: &mut Vec<u32>) -> bool {
        let _ = (pos, out);
        false
    }
    /// The generation number of commit `id` when a commit-graph has it.
    fn commit_generation(&self, id: &ObjectId) -> Option<u64> {
        let _ = id;
        None
    }
}

/// The object database of a repository handle, with its replace refs.
impl RefObjects for crate::Repo {
    fn hash(&self) -> HashKind {
        self.hash
    }

    fn read(&self, id: &ObjectId) -> Option<(ObjectKind, Vec<u8>)> {
        self.odb.read(id).ok().flatten().map(|o| (o.kind, o.data))
    }

    fn kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        self.object_kind(id)
    }

    fn disk_size(&self, id: &ObjectId) -> u64 {
        crate::Repo::disk_size(self, id)
    }

    fn delta_base(&self, id: &ObjectId) -> ObjectId {
        crate::Repo::delta_base(self, id)
    }

    fn approximate_count(&self) -> usize {
        self.approximate_object_count()
    }

    fn abbrev(&self, id: &ObjectId, min: usize) -> String {
        crate::Repo::abbrev(self, id, min.max(4))
    }
}

/// A parsed `--format`.
#[derive(Clone, Debug)]
pub struct RefFormat {
    /// Literal text and atoms, in order.
    pub pieces: Vec<Piece>,
    /// The last `%(color:...)` is not `reset`: colour output ends with a
    /// reset.
    pub reset_at_eol: bool,
}

impl RefFormat {
    /// Parses a format string.
    ///
    /// # Errors
    /// [`FormatError::Malformed`] for an unterminated `%(` (a usage error
    /// of `for-each-ref`), other variants for atoms that are unknown or
    /// have bad arguments.
    pub fn parse(fmt: &str) -> Result<RefFormat, FormatError> {
        RefFormat::parse_with(fmt, false)
    }

    /// [`RefFormat::parse`] for output that goes to a terminal or not
    /// (`stdout_is_tty`; it decides the date formats `auto:<mode>`).
    ///
    /// # Errors
    /// See [`RefFormat::parse`].
    pub fn parse_with(fmt: &str, stdout_is_tty: bool) -> Result<RefFormat, FormatError> {
        let pieces = format::parse_format(fmt, stdout_is_tty)?;
        let mut reset_at_eol = false;
        for p in &pieces {
            if let Piece::Atom(Atom {
                kind: Kind::Color(_),
                ..
            }) = p
            {
                reset_at_eol = !fmt_color_is_reset(p);
            }
        }
        Ok(RefFormat {
            pieces,
            reset_at_eol,
        })
    }

    /// The atoms of the format.
    pub fn atoms(&self) -> impl Iterator<Item = &Atom> {
        self.pieces.iter().filter_map(|p| match p {
            Piece::Atom(a) => Some(a),
            Piece::Lit(_) => None,
        })
    }

    /// Whether the format uses `%(rest)`, which listing commands reject.
    pub fn has_rest(&self) -> bool {
        self.atoms().any(|a| a.kind == Kind::Rest)
    }

    /// Whether the format uses `%(raw)` (not quotable for most languages).
    pub fn has_raw(&self) -> bool {
        self.atoms()
            .any(|a| matches!(a.kind, Kind::Raw { size: false }))
    }
}

fn fmt_color_is_reset(p: &Piece) -> bool {
    matches!(p, Piece::Atom(Atom { kind: Kind::Color(seq), .. }) if seq == crate::pretty::RESET)
}

/// One `--sort` key.
#[derive(Clone, Debug)]
pub struct SortKey {
    /// The atom whose values are compared.
    pub atom: Atom,
    /// `-`: descending.
    pub reverse: bool,
    /// `version:` / `v:`.
    pub version: bool,
}

impl SortKey {
    /// `[-][version:|v:]<atom>`.
    ///
    /// # Errors
    /// The atom does not parse.
    pub fn parse(spec: &str) -> Result<SortKey, FormatError> {
        SortKey::parse_with(spec, false)
    }

    /// [`SortKey::parse`]; `stdout_is_tty` decides the date formats
    /// `auto:<mode>`.
    ///
    /// # Errors
    /// The atom does not parse.
    pub fn parse_with(spec: &str, stdout_is_tty: bool) -> Result<SortKey, FormatError> {
        let (reverse, rest) = match spec.strip_prefix('-') {
            Some(r) => (true, r),
            None => (false, spec),
        };
        let (version, name) = match rest
            .strip_prefix("version:")
            .or_else(|| rest.strip_prefix("v:"))
        {
            Some(n) => (true, n),
            None => (false, rest),
        };
        let atom = format::parse_atom(name, stdout_is_tty)?;
        Ok(SortKey {
            atom,
            reverse,
            version,
        })
    }
}

/// `--sort` options in command-line order: the primary key (the last
/// option) comes first in the result.
///
/// # Errors
/// A key does not parse.
pub fn parse_sort_keys(specs: &[String]) -> Result<Vec<SortKey>, FormatError> {
    parse_sort_keys_with(specs, false)
}

/// [`parse_sort_keys`]; `stdout_is_tty` decides the date formats
/// `auto:<mode>`.
///
/// # Errors
/// A key does not parse.
pub fn parse_sort_keys_with(
    specs: &[String],
    stdout_is_tty: bool,
) -> Result<Vec<SortKey>, FormatError> {
    specs
        .iter()
        .rev()
        .map(|s| SortKey::parse_with(s, stdout_is_tty))
        .collect()
}

/// Sorts `items` by `keys` (ties: by refname); `values[i]` are the key
/// values of `items[i]`.
pub fn sort_items<T>(
    items: Vec<(Vec<Value>, T)>,
    keys: &[SortKey],
    icase: bool,
    suffixes: &[Vec<u8>],
    name: impl Fn(&T) -> &str,
) -> Vec<T> {
    let mut items = items;
    items.sort_by(|(va, a), (vb, b)| {
        for (k, key) in keys.iter().enumerate() {
            let o = if key.version {
                versioncmp(&va[k].bytes, &vb[k].bytes, suffixes)
            } else {
                va[k].compare(&vb[k], icase)
            };
            let o = if key.reverse { o.reverse() } else { o };
            if o != Ordering::Equal {
                return o;
            }
        }
        let (na, nb) = (name(a), name(b));
        if icase {
            na.to_ascii_lowercase()
                .cmp(&nb.to_ascii_lowercase())
                .then_with(|| na.cmp(nb))
        } else {
            na.as_bytes().cmp(nb.as_bytes())
        }
    });
    items.into_iter().map(|(_, t)| t).collect()
}

/// Whether references listed in name order (as the store lists them)
/// are already in the order of `keys`, so that a listing can format each
/// reference as it is read: no keys or only an ascending `refname`, case
/// counts, and no atom of `atoms` needs the whole list (`%(is-base)`).
pub fn in_store_order<'f>(
    keys: &[SortKey],
    ignore_case: bool,
    atoms: impl IntoIterator<Item = &'f Atom>,
) -> bool {
    let by_name = keys.iter().all(|k| {
        !k.reverse
            && !k.version
            && !k.atom.deref
            && k.atom.kind == Kind::Refname(format::NameMod::Full)
    });
    by_name
        && !ignore_case
        && !atoms
            .into_iter()
            .any(|a| matches!(a.kind, Kind::IsBase(_) | Kind::AheadBehind(_)))
}

impl<O: RefObjects + ?Sized> Env<'_, O> {
    /// Sorts `items` by `keys` (ties: by name; `ignore_case`: names and
    /// texts compare ignoring ASCII case), with the cache of what each
    /// reference's atoms read, for formatting it afterwards. `suffixes`:
    /// [`version_suffixes`] when a key is a `version:` key.
    ///
    /// # Errors
    /// A key's value cannot be computed (a missing object, ...).
    pub fn sort(
        &self,
        items: Vec<RefItem>,
        keys: &[SortKey],
        ignore_case: bool,
        suffixes: &[Vec<u8>],
    ) -> crate::Result<Vec<(RefItem, ItemCache)>> {
        let mut keyed = Vec::with_capacity(items.len());
        for it in items {
            let cache = ItemCache::default();
            let mut vals = Vec::with_capacity(keys.len());
            for k in keys {
                vals.push(self.value(&k.atom, &it, &cache)?);
            }
            keyed.push((vals, (it, cache)));
        }
        Ok(sort_items(keyed, keys, ignore_case, suffixes, |(it, _)| {
            it.name.as_str()
        }))
    }
}

/// `versionsort.suffix`, else `versionsort.prereleaseSuffix`, in
/// configuration order. Entries without a value are reported to `sink`.
pub fn version_suffixes(config: &ConfigSet, sink: &Sink) -> Vec<Vec<u8>> {
    let get = |key: &str| {
        let mut out = Vec::new();
        for e in config.entries().iter().filter(|e| e.name == key) {
            match &e.value {
                Some(v) => out.push(v.to_vec()),
                None => sink.error(&msg::missing_value(key)),
            }
        }
        out
    };
    let suffix = get("versionsort.suffix");
    let pre = get("versionsort.prereleasesuffix");
    if suffix.is_empty() { pre } else { suffix }
}

/// The configured suffix that covers position `off` of `s`: the one
/// starting earliest, the longest of those. Returns its index.
fn suffix_at(s: &[u8], off: usize, suffixes: &[Vec<u8>]) -> Option<usize> {
    let mut best: Option<(usize, usize, usize)> = None;
    for (i, suf) in suffixes.iter().enumerate() {
        let lo = off.saturating_sub(suf.len());
        let start = (lo..=off.min(s.len())).find(|&p| s[p..].starts_with(suf));
        if let Some(p) = start {
            let better = match best {
                None => true,
                Some((bp, bl, _)) => p < bp || (p == bp && suf.len() > bl),
            };
            if better {
                best = Some((p, suf.len(), i));
            }
        }
    }
    best.map(|(_, _, i)| i)
}

/// Version order (`version:refname`): digit runs compare as numbers,
/// configured suffixes order the releases with the same base.
pub fn versioncmp(a: &[u8], b: &[u8], suffixes: &[Vec<u8>]) -> Ordering {
    let off = a.iter().zip(b).take_while(|(x, y)| x == y).count();
    if off == a.len() && off == b.len() {
        return Ordering::Equal;
    }
    if !suffixes.is_empty() {
        match (suffix_at(a, off, suffixes), suffix_at(b, off, suffixes)) {
            (Some(x), Some(y)) if x != y => return x.cmp(&y),
            (Some(_), None) => return Ordering::Less,
            (None, Some(_)) => return Ordering::Greater,
            _ => {}
        }
    }
    natural_cmp(a, b, off)
}

/// Digit runs compare by value; a run with leading zeros counts as a
/// fraction (`000 < 00 < 01 < 010 < 09 < 0 < 1 < 9 < 10`). `off` is the
/// first differing position.
fn natural_cmp(a: &[u8], b: &[u8], off: usize) -> Ordering {
    let digit = |s: &[u8], i: usize| s.get(i).is_some_and(u8::is_ascii_digit);
    let mut start = off;
    while start > 0 && a[start - 1].is_ascii_digit() {
        start -= 1;
    }
    let (da, db) = (digit(a, off), digit(b, off));
    let in_run = start < off;
    if !in_run && !(da && db) {
        return a.get(off).cmp(&b.get(off));
    }
    if in_run && !da && !db {
        return a.get(off).cmp(&b.get(off));
    }
    let run = |s: &[u8]| {
        let mut e = start;
        while digit(s, e) {
            e += 1;
        }
        e
    };
    let (ea, eb) = (run(a), run(b));
    let (ra, rb) = (&a[start..ea], &b[start..eb]);
    // A run of several digits starting with 0 is a fraction; fractions
    // sort before whole numbers.
    let fraction = |r: &[u8]| r.len() > 1 && r[0] == b'0';
    let order = match (fraction(ra), fraction(rb)) {
        (true, false) => Ordering::Less,
        (false, true) => Ordering::Greater,
        (true, true) => {
            let zeros = |r: &[u8]| r.iter().take_while(|&&c| c == b'0').count();
            let (za, zb) = (zeros(ra), zeros(rb));
            // More leading zeros: smaller.
            zb.cmp(&za).then_with(|| ra[za..].cmp(&rb[zb..]))
        }
        (false, false) => ra.len().cmp(&rb.len()).then_with(|| ra.cmp(rb)),
    };
    order.then_with(|| a[ea..].cmp(&b[eb..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn version_order() {
        let mut v = vec!["foo1.10", "foo1.3", "foo1.6"];
        v.sort_by(|a, b| versioncmp(a.as_bytes(), b.as_bytes(), &[]));
        assert_eq!(v, ["foo1.3", "foo1.6", "foo1.10"]);
    }

    #[test]
    fn color_reset_at_eol() {
        assert!(RefFormat::parse("%(color:red)x").unwrap().reset_at_eol);
        assert!(
            !RefFormat::parse("%(color:red)x%(color:reset)")
                .unwrap()
                .reset_at_eol
        );
        assert!(!RefFormat::parse("x").unwrap().reset_at_eol);
    }

    #[test]
    fn sort_key_prefixes() {
        let k = SortKey::parse("-version:refname").unwrap();
        assert!(k.reverse && k.version);
        assert!(SortKey::parse("bogus").is_err());
    }
}
