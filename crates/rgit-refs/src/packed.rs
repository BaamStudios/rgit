// SPDX-License-Identifier: MIT
//! The `packed-refs` file.
//!
//! Format (as written by the reference `git`):
//!
//! ```text
//! # pack-refs with: peeled fully-peeled sorted
//! <oid> SP <refname> LF
//! ^<peeled-oid> LF          (optional, after a reference to a tag)
//! ```
//!
//! The header line is optional and lists *traits*:
//!
//! * `peeled`: every reference below `refs/tags/` that points to a tag has
//!   a `^` line, so a tag reference without one does not peel.
//! * `fully-peeled`: the same for every reference, not only tags.
//! * `sorted`: the entries are sorted by name. Without it the reader sorts.

use rgit_hash::{HashKind, ObjectId};

use crate::target::Peeled;

/// Header git writes when it rewrites `packed-refs`.
pub const HEADER: &str = crate::messages::PACKED_REFS_HEADER;

/// One entry of `packed-refs`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackedRef {
    /// Full reference name.
    pub name: String,
    /// The object the reference points to.
    pub oid: ObjectId,
    /// Peeled value from a `^` line, if any.
    pub peeled: Option<ObjectId>,
}

/// Traits named in the header line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traits {
    /// `peeled`
    pub peeled: bool,
    /// `fully-peeled`
    pub fully_peeled: bool,
    /// `sorted`
    pub sorted: bool,
}

/// Error while parsing `packed-refs`. The store adds the file name when it
/// reports it ([`crate::messages::packed_error`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PackedError {
    /// A line that is neither a reference nor a peeled line.
    #[error("unexpected line: {0}")]
    UnexpectedLine(String),
    /// The last line has no terminating newline.
    #[error("unterminated line: {0}")]
    UnterminatedLine(String),
}

/// A parsed `packed-refs` file, entries sorted by name.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PackedRefs {
    traits: Traits,
    refs: Vec<PackedRef>,
}

impl PackedRefs {
    /// Parses the bytes of a `packed-refs` file.
    pub fn parse(data: &[u8], kind: HashKind) -> Result<Self, PackedError> {
        let mut traits = Traits::default();
        // One entry per line at most (peeled lines count too): no growth.
        let mut refs: Vec<PackedRef> =
            Vec::with_capacity(data.iter().filter(|&&b| b == b'\n').count());
        let mut rest = data;
        let mut first = true;
        while !rest.is_empty() {
            let Some(nl) = rest.iter().position(|&b| b == b'\n') else {
                return Err(PackedError::UnterminatedLine(lossy(rest)));
            };
            let line = &rest[..nl];
            rest = &rest[nl + 1..];
            if first {
                first = false;
                if let Some(t) = line.strip_prefix(b"# pack-refs with:") {
                    for word in t.split(|&b| b == b' ').filter(|w| !w.is_empty()) {
                        match word {
                            b"peeled" => traits.peeled = true,
                            b"fully-peeled" => traits.fully_peeled = true,
                            b"sorted" => traits.sorted = true,
                            _ => {}
                        }
                    }
                    continue;
                }
            }
            if let Some(hex) = line.strip_prefix(b"^") {
                let peeled = ObjectId::from_hex(kind, hex)
                    .map_err(|_| PackedError::UnexpectedLine(lossy(line)))?;
                match refs.last_mut() {
                    Some(last) if last.peeled.is_none() => last.peeled = Some(peeled),
                    _ => return Err(PackedError::UnexpectedLine(lossy(line))),
                }
                continue;
            }
            let hex_len = kind.hex_len();
            let ok = line.len() > hex_len + 1 && line[hex_len] == b' ';
            let parsed = ok
                .then(|| {
                    let oid = ObjectId::from_hex(kind, &line[..hex_len]).ok()?;
                    let name = rgit_bstr::from_bytes(&line[hex_len + 1..]);
                    Some((oid, name.into_owned()))
                })
                .flatten();
            let Some((oid, name)) = parsed else {
                return Err(PackedError::UnexpectedLine(lossy(line)));
            };
            refs.push(PackedRef {
                name,
                oid,
                peeled: None,
            });
        }
        let is_sorted = traits.sorted
            || refs
                .windows(2)
                .all(|w| rgit_bstr::cmp(&w[0].name, &w[1].name).is_le());
        if !is_sorted {
            refs.sort_by(|a, b| rgit_bstr::cmp(&a.name, &b.name));
        }
        // Duplicate names are kept: the reference git lists every one.
        Ok(Self { traits, refs })
    }

    /// Builds a file from entries (sorted here).
    pub fn from_refs(mut refs: Vec<PackedRef>) -> Self {
        refs.sort_by(|a, b| rgit_bstr::cmp(&a.name, &b.name));
        refs.dedup_by(|later, earlier| later.name == earlier.name);
        Self {
            traits: Traits {
                peeled: true,
                fully_peeled: true,
                sorted: true,
            },
            refs,
        }
    }

    /// Header traits as read.
    pub fn traits(&self) -> Traits {
        self.traits
    }

    /// All entries, sorted by name.
    pub fn refs(&self) -> &[PackedRef] {
        &self.refs
    }

    /// Whether there are no entries.
    pub fn is_empty(&self) -> bool {
        self.refs.is_empty()
    }

    fn position(&self, name: &str) -> Result<usize, usize> {
        self.refs
            .binary_search_by(|r| rgit_bstr::cmp(&r.name, name))
    }

    /// Looks up one reference.
    pub fn find(&self, name: &str) -> Option<&PackedRef> {
        self.position(name).ok().map(|i| &self.refs[i])
    }

    /// Entries whose name starts with `prefix`.
    pub fn with_prefix<'a>(&'a self, prefix: &'a str) -> impl Iterator<Item = &'a PackedRef> + 'a {
        let start = self.position(prefix).unwrap_or_else(|i| i);
        let raw = rgit_bstr::to_bytes(prefix);
        self.refs[start..]
            .iter()
            .take_while(move |r| rgit_bstr::to_bytes(&r.name).starts_with(&raw))
    }

    /// What is known about the peeled value of `entry` given the traits.
    pub fn peeled(&self, entry: &PackedRef) -> Peeled {
        match entry.peeled {
            Some(p) => Peeled::Tag(p),
            None if self.traits.fully_peeled => Peeled::NotTag,
            None if self.traits.peeled && entry.name.starts_with("refs/tags/") => Peeled::NotTag,
            None => Peeled::Unknown,
        }
    }

    /// Removes `name`; returns whether it was present.
    pub fn remove(&mut self, name: &str) -> bool {
        match self.position(name) {
            Ok(i) => {
                self.refs.remove(i);
                true
            }
            Err(_) => false,
        }
    }

    /// Inserts or replaces an entry.
    pub fn upsert(&mut self, entry: PackedRef) {
        match self.position(&entry.name) {
            Ok(i) => self.refs[i] = entry,
            Err(i) => self.refs.insert(i, entry),
        }
    }

    /// Serializes as git writes the file: the full header, then every entry
    /// with its peeled line if one is known.
    pub fn serialize(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(HEADER.len() + self.refs.len() * 64);
        out.extend_from_slice(HEADER.as_bytes());
        for r in &self.refs {
            out.extend_from_slice(r.oid.to_hex().as_bytes());
            out.push(b' ');
            out.extend_from_slice(&rgit_bstr::to_bytes(&r.name));
            out.push(b'\n');
            if let Some(p) = r.peeled {
                out.push(b'^');
                out.extend_from_slice(p.to_hex().as_bytes());
                out.push(b'\n');
            }
        }
        out
    }
}

/// A `packed-refs` file as read, for looking up single names without
/// building all entries (#952): `rev-parse HEAD` checks five names
/// against a file of a thousand. Holds only files that
/// [`PackedRefs::parse`] accepts and keeps in file order; lookups give
/// the entry [`PackedRefs::find`] gives.
#[derive(Debug)]
pub struct PackedIndex {
    data: Vec<u8>,
    kind: HashKind,
    /// Start of each reference line (not header or `^` lines).
    lines: Vec<u32>,
}

/// Which bytes are hexadecimal digits.
const HEX: [bool; 256] = {
    let mut table = [false; 256];
    let mut i = 0;
    while i < 256 {
        table[i] = (i as u8).is_ascii_hexdigit();
        i += 1;
    }
    table
};

impl PackedIndex {
    /// Indexes `data`; `None` when [`PackedRefs::parse`] would reject the
    /// file or reorder its entries (then only it gives the answer).
    pub fn new(data: Vec<u8>, kind: HashKind) -> Option<Self> {
        let hex_len = kind.hex_len();
        // Branch-free over the digits, a table instead of three range
        // tests (a file of thousands of references is read per process).
        let is_hex =
            |h: &[u8]| h.len() == hex_len && h.iter().fold(true, |a, &b| a & HEX[b as usize]);
        let mut lines: Vec<u32> = Vec::with_capacity(data.len() / 64);
        let mut sorted = false;
        // Whether the last line was a reference without a `^` line yet.
        let mut peelable = false;
        let mut pos = 0usize;
        while pos < data.len() {
            let nl = pos + memchr::memchr(b'\n', &data[pos..])?;
            let line = &data[pos..nl];
            if pos == 0 {
                if let Some(t) = line.strip_prefix(b"# pack-refs with:") {
                    sorted = t.split(|&b| b == b' ').any(|w| w == b"sorted");
                    pos = nl + 1;
                    continue;
                }
            }
            if let Some(hex) = line.strip_prefix(b"^") {
                if !(is_hex(hex) && peelable) {
                    return None;
                }
                peelable = false;
            } else {
                if !(line.len() > hex_len + 1 && line[hex_len] == b' ' && is_hex(&line[..hex_len]))
                {
                    return None;
                }
                lines.push(u32::try_from(pos).ok()?);
                peelable = true;
            }
            pos = nl + 1;
        }
        let index = Self { data, kind, lines };
        let in_order = sorted
            || index
                .lines
                .windows(2)
                .all(|w| rgit_bstr::cmp(&index.name_at(w[0]), &index.name_at(w[1])).is_le());
        in_order.then_some(index)
    }

    /// The name of the reference on the line starting at `start`.
    fn name_at(&self, start: u32) -> std::borrow::Cow<'_, str> {
        let line = &self.data[start as usize + self.kind.hex_len() + 1..];
        let end = line.iter().position(|&b| b == b'\n').unwrap_or(line.len());
        rgit_bstr::from_bytes(&line[..end])
    }

    /// Whether some reference name starts with `prefix`.
    pub fn has_prefix(&self, prefix: &str) -> bool {
        let i = self
            .lines
            .partition_point(|&l| rgit_bstr::cmp(&self.name_at(l), prefix).is_lt());
        self.lines
            .get(i)
            .is_some_and(|&l| self.name_at(l).starts_with(prefix))
    }

    /// The object of the reference `name`, as [`PackedRefs::find`] has it.
    pub fn find(&self, name: &str) -> Option<ObjectId> {
        let i = self
            .lines
            .binary_search_by(|&l| rgit_bstr::cmp(&self.name_at(l), name))
            .ok()?;
        let start = self.lines[i] as usize;
        ObjectId::from_hex(self.kind, &self.data[start..start + self.kind.hex_len()]).ok()
    }
}

fn lossy(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "b2e6e911d0750ef5d57039fc461069c4a5277897";
    const T: &str = "8b21c372ce20790e9d010c31775b2617e31c4bd1";

    #[test]
    fn parse_and_write_back() {
        let text = format!(
            "{HEADER}{A} refs/heads/master\n{A} refs/tags/lw\n{T} refs/tags/v1\n^{A}\n{A} refs/x/y\n"
        );
        let p = PackedRefs::parse(text.as_bytes(), HashKind::Sha1).unwrap();
        assert!(p.traits().fully_peeled && p.traits().sorted && p.traits().peeled);
        assert_eq!(p.refs().len(), 4);
        let v1 = p.find("refs/tags/v1").unwrap();
        assert_eq!(v1.peeled.unwrap().to_hex(), A);
        assert_eq!(p.peeled(p.find("refs/tags/lw").unwrap()), Peeled::NotTag);
        assert_eq!(p.serialize(), text.as_bytes());
        assert_eq!(p.with_prefix("refs/tags/").count(), 2);
    }

    #[test]
    fn index_finds_as_parse() {
        let file = format!(
            "# pack-refs with: peeled fully-peeled sorted \n{A} refs/heads/a\n{T} refs/tags/t\n^{A}\n{A} refs/tags/u\n"
        );
        let parsed = PackedRefs::parse(file.as_bytes(), HashKind::Sha1).unwrap();
        let index = PackedIndex::new(file.into_bytes(), HashKind::Sha1).unwrap();
        assert!(index.has_prefix("refs/tags/"));
        assert!(index.has_prefix("refs/heads/a"));
        assert!(!index.has_prefix("refs/replace/"));
        assert!(!index.has_prefix("refs/tags/v"));
        for name in [
            "refs/heads/a",
            "refs/tags/t",
            "refs/tags/u",
            "refs/heads/b",
            "refs",
            "",
        ] {
            assert_eq!(index.find(name), parsed.find(name).map(|r| r.oid), "{name}");
        }
        // Unsorted without the trait, or broken: left to `parse`.
        let unsorted = format!("{A} refs/heads/b\n{A} refs/heads/a\n");
        assert!(PackedIndex::new(unsorted.into_bytes(), HashKind::Sha1).is_none());
        let in_order = format!("{A} refs/heads/a\n{A} refs/heads/b\n");
        assert!(PackedIndex::new(in_order.into_bytes(), HashKind::Sha1).is_some());
        for broken in [
            format!("{A} refs/heads/a"),
            format!("{A} refs/heads/a\ngarbage\n"),
            format!("^{A}\n"),
            format!("{A} refs/heads/a\n^{A}\n^{A}\n"),
            format!("{A}refs/heads/a\n"),
            "# pack-refs with: sorted\n# again\n".to_string(),
        ] {
            assert!(
                PackedRefs::parse(broken.as_bytes(), HashKind::Sha1).is_err(),
                "{broken}"
            );
            assert!(PackedIndex::new(broken.into_bytes(), HashKind::Sha1).is_none());
        }
    }

    #[test]
    fn unsorted_without_header() {
        let text = format!("{A} refs/heads/b\n{A} refs/heads/a\n");
        let p = PackedRefs::parse(text.as_bytes(), HashKind::Sha1).unwrap();
        assert_eq!(p.refs()[0].name, "refs/heads/a");
        assert_eq!(p.peeled(&p.refs()[0]), Peeled::Unknown);
    }

    #[test]
    fn errors() {
        assert!(PackedRefs::parse(b"garbage\n", HashKind::Sha1).is_err());
        assert!(PackedRefs::parse(format!("{A} refs/x").as_bytes(), HashKind::Sha1).is_err());
        assert!(PackedRefs::parse(format!("^{A}\n").as_bytes(), HashKind::Sha1).is_err());
    }
}
