// SPDX-License-Identifier: MIT
//! Reader of GNU gettext message catalogs (`.mo` files), written from the
//! file format description in the GNU gettext manual ("The Format of GNU MO
//! Files"):
//!
//! - a 28-byte header of 32-bit words in the byte order of the file, told
//!   by the magic number `0x950412de`: magic, file format revision, number
//!   of strings `N`, offset of the table of original strings, offset of the
//!   table of translations, size and offset of a hash table (unused here);
//! - each table has `N` entries of two words, the length (without the
//!   terminating NUL) and the offset of the string;
//! - the original strings are sorted, so a message is found by binary
//!   search;
//! - an original string with a plural form is `singular NUL plural`, its
//!   translation holds the plural forms separated by NUL;
//! - the translation of the empty string is the header entry with the
//!   `Content-Type` (charset) and `Plural-Forms` fields.

use super::plural::Plural;

/// The magic number in the byte order of the file.
const MAGIC: u32 = 0x9504_12de;

/// A loaded catalog.
#[derive(Debug)]
pub struct Catalog {
    data: Vec<u8>,
    big_endian: bool,
    count: usize,
    originals: usize,
    translations: usize,
    sorted: bool,
    /// The charset of the translations (`Content-Type: ...; charset=`).
    pub charset: String,
    /// The `Plural-Forms` expression, `n != 1` when the header has none.
    pub plural: Plural,
}

impl Catalog {
    /// Parses the bytes of a `.mo` file; `None` when they are not one.
    #[must_use]
    pub fn parse(data: Vec<u8>) -> Option<Catalog> {
        let magic = data.get(..4)?;
        let big_endian = if u32::from_le_bytes(magic.try_into().ok()?) == MAGIC {
            false
        } else if u32::from_be_bytes(magic.try_into().ok()?) == MAGIC {
            true
        } else {
            return None;
        };
        let mut cat = Catalog {
            data,
            big_endian,
            count: 0,
            originals: 0,
            translations: 0,
            sorted: true,
            charset: String::new(),
            plural: Plural::default(),
        };
        // Only the major revision 0 is defined; minor revisions add
        // features (system-dependent strings) this reader ignores.
        if cat.word(4)? >> 16 != 0 {
            return None;
        }
        cat.count = cat.word(8)? as usize;
        cat.originals = cat.word(12)? as usize;
        cat.translations = cat.word(16)? as usize;
        for i in 0..cat.count {
            cat.original(i)?;
            cat.translation(i)?;
        }
        cat.sorted = (1..cat.count).all(|i| {
            let (a, b) = (cat.original(i - 1), cat.original(i));
            matches!((a, b), (Some(a), Some(b)) if key(a) <= key(b))
        });
        if let Some(header) = cat.lookup(b"") {
            let header = String::from_utf8_lossy(header).into_owned();
            for line in header.lines() {
                let Some((name, value)) = line.split_once(':') else {
                    continue;
                };
                if name.eq_ignore_ascii_case("Content-Type") {
                    if let Some(cs) = value.split(';').find_map(|p| {
                        p.trim()
                            .strip_prefix("charset=")
                            .map(|c| c.trim().to_owned())
                    }) {
                        cat.charset = cs;
                    }
                } else if name.eq_ignore_ascii_case("Plural-Forms") {
                    cat.plural = Plural::from_header(value).unwrap_or_default();
                }
            }
        }
        if cat.charset.is_empty() || cat.charset.eq_ignore_ascii_case("CHARSET") {
            cat.charset = "ASCII".to_owned();
        }
        Some(cat)
    }

    /// The 32-bit word at byte offset `at`.
    fn word(&self, at: usize) -> Option<u32> {
        let b: [u8; 4] = self.data.get(at..at.checked_add(4)?)?.try_into().ok()?;
        Some(if self.big_endian {
            u32::from_be_bytes(b)
        } else {
            u32::from_le_bytes(b)
        })
    }

    /// The string of entry `i` of the table at `table`.
    fn string(&self, table: usize, i: usize) -> Option<&[u8]> {
        let entry = table.checked_add(i.checked_mul(8)?)?;
        let len = self.word(entry)? as usize;
        let off = self.word(entry + 4)? as usize;
        self.data.get(off..off.checked_add(len)?)
    }

    fn original(&self, i: usize) -> Option<&[u8]> {
        self.string(self.originals, i)
    }

    fn translation(&self, i: usize) -> Option<&[u8]> {
        self.string(self.translations, i)
    }

    /// The translation of `msgid` (all plural forms, separated by NUL),
    /// `None` when the catalog has none.
    #[must_use]
    pub fn lookup(&self, msgid: &[u8]) -> Option<&[u8]> {
        let index = if self.sorted {
            let (mut lo, mut hi) = (0, self.count);
            loop {
                if lo >= hi {
                    return None;
                }
                let mid = lo + (hi - lo) / 2;
                match key(self.original(mid)?).cmp(msgid) {
                    std::cmp::Ordering::Equal => break mid,
                    std::cmp::Ordering::Less => lo = mid + 1,
                    std::cmp::Ordering::Greater => hi = mid,
                }
            }
        } else {
            (0..self.count).find(|&i| self.original(i).map(key) == Some(msgid))?
        };
        self.translation(index)
    }
}

/// The part of an original string a lookup compares: the singular of a
/// plural entry.
fn key(original: &[u8]) -> &[u8] {
    original.split(|&b| b == 0).next().unwrap_or(original)
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A `.mo` file with the given (sorted) entries, little-endian unless
    /// `big_endian`.
    pub(crate) fn build(entries: &[(&[u8], &[u8])], big_endian: bool) -> Vec<u8> {
        let n = entries.len();
        let put = |v: &mut Vec<u8>, w: usize| {
            let w = u32::try_from(w).unwrap();
            v.extend_from_slice(&if big_endian {
                w.to_be_bytes()
            } else {
                w.to_le_bytes()
            });
        };
        let mut out = Vec::new();
        let orig = 28;
        let trans = orig + 8 * n;
        let mut strings = trans + 8 * n;
        for w in [MAGIC as usize, 0, n, orig, trans, 0, 0] {
            put(&mut out, w);
        }
        let mut blob = Vec::new();
        for side in 0..2 {
            for (o, t) in entries {
                let s = if side == 0 { o } else { t };
                put(&mut out, s.len());
                put(&mut out, strings);
                blob.extend_from_slice(s);
                blob.push(0);
                strings += s.len() + 1;
            }
        }
        out.extend_from_slice(&blob);
        out
    }

    #[test]
    fn lookup_both_byte_orders() {
        for be in [false, true] {
            let mo = build(
                &[
                    (
                        b"",
                        b"Content-Type: text/plain; charset=UTF-8\nPlural-Forms: nplurals=2; plural=(n != 1);\n",
                    ),
                    (b"a", b"A"),
                    (b"file\0files", b"Datei\0Dateien"),
                    (b"z", b"Z"),
                ],
                be,
            );
            let cat = Catalog::parse(mo).unwrap();
            assert_eq!(cat.charset, "UTF-8");
            assert_eq!(cat.lookup(b"a"), Some(&b"A"[..]));
            assert_eq!(cat.lookup(b"z"), Some(&b"Z"[..]));
            assert_eq!(cat.lookup(b"file"), Some(&b"Datei\0Dateien"[..]));
            assert_eq!(cat.lookup(b"b"), None);
        }
    }

    #[test]
    fn rejects_garbage() {
        assert!(Catalog::parse(b"not a catalog at all".to_vec()).is_none());
        let mut mo = build(&[(b"a", b"A")], false);
        mo.truncate(40);
        assert!(Catalog::parse(mo).is_none());
    }

    #[test]
    fn unsorted_tables_still_found() {
        let cat = Catalog::parse(build(&[(b"b", b"B"), (b"a", b"A")], false)).unwrap();
        assert_eq!(cat.lookup(b"a"), Some(&b"A"[..]));
        assert_eq!(cat.charset, "ASCII");
    }
}
