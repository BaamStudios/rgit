// SPDX-License-Identifier: MIT

//! The `working-tree-encoding` attribute (gitattributes(5)): the work
//! tree file is in the named encoding, the blob in UTF-8.
//!
//! UTF-16 and UTF-32 are handled here; other encodings go through
//! `encoding_rs` (WHATWG encodings), except ISO-8859-1, which is mapped
//! byte for byte. Names are matched case-insensitively.
//!
//! Byte order marks (behaviour of the `git` binary):
//!
//! - `UTF-16` / `UTF-32` require a BOM in the work tree file; checkout
//!   writes a little-endian BOM and little-endian content (what glibc's
//!   iconv writes; on Windows and macOS libiconv writes big-endian).
//! - `UTF-16BE`, `UTF-16LE`, `UTF-32BE`, `UTF-32LE` forbid one.
//! - `UTF-16LE-BOM` etc. are the endian forms with a BOM written on
//!   checkout.

use crate::messages;

/// What `UTF-16` and `UTF-32` write on checkout: glibc's iconv writes a
/// little-endian BOM and content, the libiconv of Git for Windows and the
/// system iconv of macOS a big-endian one (observed with the `git` binary
/// on all three).
const DEFAULT_ENDIAN: Endian = if cfg!(any(windows, target_os = "macos")) {
    Endian::Big
} else {
    Endian::Little
};

/// Byte order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Endian {
    Little,
    Big,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Kind {
    Utf8,
    /// UTF-16 (`width` 2) or UTF-32 (`width` 4). `endian` `None`: a BOM is
    /// required (and written in `DEFAULT_ENDIAN`); `bom` writes one with the
    /// given endianness.
    Unicode {
        width: usize,
        endian: Option<Endian>,
        bom: bool,
    },
    Latin1,
    /// Shift_JIS and ISO-2022-JP as `iconv` has them.
    Sjis,
    Iso2022Jp,
    Other(&'static encoding_rs::Encoding),
    Unknown,
}

/// A `working-tree-encoding` value.
#[derive(Debug, Clone)]
pub struct Encoding {
    name: String,
    kind: Kind,
    diff: Option<&'static crate::iconv_tables::Diff>,
}

/// Why content could not be converted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Error {
    /// A `hint: ` line printed before the message, if any (without the
    /// prefix).
    pub hint: Option<String>,
    /// The message (without `fatal: ` / `error: `).
    pub message: String,
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

fn kind(name: &str) -> Kind {
    let upper = name.to_ascii_uppercase();
    let unicode = |width, endian, bom| Kind::Unicode { width, endian, bom };
    let (base, bom) = match upper.strip_suffix("-BOM") {
        Some(b) => (b, true),
        None => (upper.as_str(), false),
    };
    let width_endian = match base {
        "UTF-16" | "UTF16" => Some((2, None)),
        "UTF-16LE" | "UTF16LE" => Some((2, Some(Endian::Little))),
        "UTF-16BE" | "UTF16BE" => Some((2, Some(Endian::Big))),
        "UTF-32" | "UTF32" => Some((4, None)),
        "UTF-32LE" | "UTF32LE" => Some((4, Some(Endian::Little))),
        "UTF-32BE" | "UTF32BE" => Some((4, Some(Endian::Big))),
        _ => None,
    };
    if let Some((w, e)) = width_endian {
        if bom && e.is_none() {
            return Kind::Unknown;
        }
        return unicode(w, e, bom);
    }
    if bom {
        return Kind::Unknown;
    }
    match upper.as_str() {
        "UTF-8" | "UTF8" => Kind::Utf8,
        // iconv spellings WHATWG does not list.
        "EUCJP" | "EUC_JP" | "UJIS" => Kind::Other(encoding_rs::EUC_JP),
        "SHIFT-JIS" | "SHIFT_JIS" | "SJIS" | "MS_KANJI" | "CSSHIFTJIS" => Kind::Sjis,
        "ISO-2022-JP" | "ISO2022JP" | "ISO-2022JP" | "CSISO2022JP" => Kind::Iso2022Jp,
        "SJIS-OPEN" | "CP932" => Kind::Other(encoding_rs::SHIFT_JIS),
        "ISO-8859-1" | "ISO8859-1" | "ISO_8859-1" | "LATIN1" | "L1" | "ISO-IR-100" | "CP819"
        | "IBM819" => Kind::Latin1,
        _ => encoding_rs::Encoding::for_label(upper.as_bytes()).map_or(Kind::Unknown, Kind::Other),
    }
}

const BOM16_BE: &[u8] = b"\xfe\xff";
const BOM16_LE: &[u8] = b"\xff\xfe";
const BOM32_BE: &[u8] = b"\x00\x00\xfe\xff";
const BOM32_LE: &[u8] = b"\xff\xfe\x00\x00";

impl Encoding {
    /// The encoding named `name` (an unknown name fails on use).
    #[must_use]
    pub fn new(name: &str) -> Encoding {
        let kind = kind(name);
        let diff = match kind {
            Kind::Other(_) => crate::iconv::diff_for(&name.to_ascii_uppercase()),
            _ => None,
        };
        Encoding {
            name: name.to_string(),
            kind,
            diff,
        }
    }

    /// The name as given.
    #[must_use]
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Whether the name is UTF-8 (no conversion).
    #[must_use]
    pub fn is_utf8(&self) -> bool {
        matches!(self.kind, Kind::Utf8)
    }

    /// Whether `name` is in the `core.checkRoundtripEncoding` list.
    #[must_use]
    pub fn in_list(&self, list: &[String]) -> bool {
        list.iter().any(|n| n.eq_ignore_ascii_case(&self.name))
    }

    fn fail_in(&self, path: &str) -> Error {
        Error {
            hint: None,
            message: messages::failed_to_encode(path, &self.name, "UTF-8"),
        }
    }

    /// The UTF-8 form of the work tree content `data` of `path`. With
    /// `roundtrip`, the result is encoded again and must give `data` back.
    ///
    /// # Errors
    /// BOM rules, content that is not valid in the encoding, an unknown
    /// encoding, a failed round trip.
    pub fn decode(&self, path: &str, data: &[u8], roundtrip: bool) -> Result<Vec<u8>, Error> {
        if let Kind::Unicode { width, endian, bom } = self.kind {
            self.check_bom(path, data, width, endian, bom)?;
        }
        if self.is_utf8() {
            return Ok(data.to_vec());
        }
        let out = self.to_utf8(data).ok_or_else(|| self.fail_in(path))?;
        if roundtrip {
            let back = self.encode_raw(&out);
            if back.as_deref() != Some(data) {
                return Err(Error {
                    hint: None,
                    message: messages::roundtrip_failed(path, &self.name),
                });
            }
        }
        Ok(out)
    }

    /// `data`, text in this encoding, converted to UTF-8; `None` for an
    /// unknown encoding or content that is not valid in it. A byte order
    /// mark of UTF-16 / UTF-32 is dropped.
    #[must_use]
    pub fn to_utf8(&self, data: &[u8]) -> Option<Vec<u8>> {
        Some(match self.kind {
            Kind::Utf8 => {
                std::str::from_utf8(data).ok()?;
                data.to_vec()
            }
            Kind::Unknown => return None,
            Kind::Latin1 => {
                let s: String = data.iter().map(|&b| char::from(b)).collect();
                s.into_bytes()
            }
            Kind::Sjis => crate::jis::sjis_to_utf8(data)?,
            Kind::Iso2022Jp => crate::jis::iso2022jp_to_utf8(data)?,
            Kind::Other(enc) if enc == encoding_rs::EUC_JP => decode_euc_jp(data)?,
            Kind::Other(enc) if self.diff.is_some() => {
                crate::iconv::decode(enc, self.diff?, data)?.into_bytes()
            }
            Kind::Other(enc) => {
                let (s, had_errors) = enc.decode_without_bom_handling(data);
                if had_errors {
                    return None;
                }
                s.into_owned().into_bytes()
            }
            Kind::Unicode { width, endian, .. } => {
                let (body, e) = match endian {
                    Some(e) => (data, e),
                    None => strip_bom(data, width).unwrap_or((data, Endian::Little)),
                };
                let (body, e) = if endian.is_some() {
                    // An explicit endianness with BOM (`-BOM` names) may
                    // have one: drop it.
                    strip_bom(body, width)
                        .filter(|(_, be)| *be == e)
                        .unwrap_or((body, e))
                } else {
                    (body, e)
                };
                decode_unicode(body, width, e)?
            }
        })
    }

    /// The UTF-8 text `data` in this encoding; `None` when it is not valid
    /// UTF-8 or cannot be expressed in the encoding.
    #[must_use]
    pub fn from_utf8(&self, data: &[u8]) -> Option<Vec<u8>> {
        self.encode_raw(data)
    }

    fn check_bom(
        &self,
        path: &str,
        data: &[u8],
        width: usize,
        endian: Option<Endian>,
        bom: bool,
    ) -> Result<(), Error> {
        let has_bom = strip_bom(data, width).is_some();
        let bits = if width == 2 { "16" } else { "32" };
        if endian.is_some() && !bom && has_bom {
            return Err(Error {
                hint: Some(messages::bom_prohibited_hint(path, bits)),
                message: messages::bom_prohibited(path, &self.name),
            });
        }
        if endian.is_none() && !has_bom {
            return Err(Error {
                hint: Some(messages::bom_required_hint(path, bits)),
                message: messages::bom_required(path, &self.name),
            });
        }
        Ok(())
    }

    /// The work tree form of the UTF-8 blob `data` of `path`.
    ///
    /// # Errors
    /// `data` is not valid UTF-8 or cannot be expressed in the encoding.
    pub fn encode(&self, path: &str, data: &[u8]) -> Result<Vec<u8>, Error> {
        self.encode_raw(data).ok_or_else(|| Error {
            hint: None,
            message: messages::failed_to_encode(path, "UTF-8", &self.name),
        })
    }

    fn encode_raw(&self, data: &[u8]) -> Option<Vec<u8>> {
        match self.kind {
            Kind::Utf8 => Some(data.to_vec()),
            Kind::Unknown => None,
            Kind::Latin1 => {
                let s = std::str::from_utf8(data).ok()?;
                s.chars().map(|c| u8::try_from(u32::from(c)).ok()).collect()
            }
            Kind::Sjis => crate::jis::sjis_from_utf8(data),
            Kind::Iso2022Jp => crate::jis::iso2022jp_from_utf8(data),
            Kind::Other(enc) if self.diff.is_some() => {
                crate::iconv::encode(enc, self.diff?, std::str::from_utf8(data).ok()?)
            }
            Kind::Other(enc) => {
                let s = std::str::from_utf8(data).ok()?;
                let (out, _, had_errors) = enc.output_encoding().encode(s);
                if enc.output_encoding() != enc {
                    return None;
                }
                if enc == encoding_rs::EUC_JP {
                    return encode_euc_jp(s);
                }
                (!had_errors).then(|| out.into_owned())
            }
            Kind::Unicode { width, endian, bom } => {
                let s = std::str::from_utf8(data).ok()?;
                let e = endian.unwrap_or(DEFAULT_ENDIAN);
                let mut out = Vec::with_capacity(data.len() * width + 4);
                if endian.is_none() || bom {
                    out.extend_from_slice(match (width, e) {
                        (2, Endian::Little) => BOM16_LE,
                        (2, Endian::Big) => BOM16_BE,
                        (_, Endian::Little) => BOM32_LE,
                        (_, Endian::Big) => BOM32_BE,
                    });
                }
                encode_unicode(s, width, e, &mut out);
                Some(out)
            }
        }
    }
}

/// The JIS X 0208 code points iconv reads as the classic characters where
/// encoding_rs has their full-width forms.
const EUC_JP_CLASSIC: [([u8; 2], char); 6] = [
    ([0xA1, 0xC1], '\u{301C}'),
    ([0xA1, 0xC2], '\u{2016}'),
    ([0xA1, 0xDD], '\u{2212}'),
    ([0xA1, 0xF1], '\u{A2}'),
    ([0xA1, 0xF2], '\u{A3}'),
    ([0xA2, 0xCC], '\u{AC}'),
];

/// EUC-JP text to UTF-8 like iconv: the classic characters above, and
/// no NEC or IBM extension rows (lead bytes `A9`-`AF`, `F5`-`FE`).
fn decode_euc_jp(data: &[u8]) -> Option<Vec<u8>> {
    let mut out = String::with_capacity(data.len() * 3 / 2);
    let mut i = 0;
    while i < data.len() {
        let len = match data[i] {
            // The C1 controls stand for themselves (as in iconv).
            b @ (0x80..=0x8D | 0x90..=0x9F) => {
                out.push(char::from(b));
                i += 1;
                continue;
            }
            0x8E => 2,
            0x8F => 3,
            0xA9..=0xAF | 0xF5..=0xFE => return None,
            0xA1..=0xFE => 2,
            _ => 1,
        };
        let seq = data.get(i..i + len)?;
        match EUC_JP_CLASSIC.iter().find(|(b, _)| b[..] == *seq) {
            Some((_, c)) => out.push(*c),
            None => {
                let s =
                    encoding_rs::EUC_JP.decode_without_bom_handling_and_without_replacement(seq)?;
                out.push_str(&s);
            }
        }
        i += len;
    }
    Some(out.into_bytes())
}

/// EUC-JP like iconv: JIS X 0208 where encoding_rs has it, else the
/// three-byte JIS X 0212 form (`0x8F` and two bytes; `é` is `8F AB B1`).
/// encoding_rs also writes the NEC and IBM extension rows (lead bytes
/// `A9`-`AF`, `F5`-`FE`), which iconv's EUC-JP does not have.
fn encode_euc_jp(s: &str) -> Option<Vec<u8>> {
    let mut out = Vec::with_capacity(s.len() * 2);
    let mut buf = [0u8; 4];
    for c in s.chars() {
        // iconv's JIS X 0208 has the classic code points for these, where
        // encoding_rs has their full-width forms.
        if let Some((bytes, _)) = EUC_JP_CLASSIC.iter().find(|(_, x)| *x == c) {
            out.extend_from_slice(bytes);
            continue;
        }
        if matches!(c, '\u{80}'..='\u{8D}' | '\u{90}'..='\u{9F}') {
            out.push(c as u8);
            continue;
        }
        let (bytes, _, had_errors) = encoding_rs::EUC_JP.encode(c.encode_utf8(&mut buf));
        // The full-width forms encoding_rs puts on those code points are
        // not JIS X 0208 for iconv (U+FF5E is JIS X 0212 there).
        let full_width = matches!(
            c,
            '\u{FF5E}' | '\u{2225}' | '\u{FFE0}' | '\u{FFE1}' | '\u{FFE2}' | '\u{FF0D}'
        );
        let extension =
            full_width || bytes.len() == 2 && matches!(bytes[0], 0xA9..=0xAF | 0xF5..=0xFE);
        if had_errors || extension {
            out.extend_from_slice(jis_x_0212().get(&c)?);
        } else {
            out.extend_from_slice(&bytes);
        }
    }
    Some(out)
}

/// The JIS X 0212 characters of EUC-JP, built once from encoding_rs's
/// decoder (which reads the `0x8F` sequences; its encoder does not write
/// them).
fn jis_x_0212() -> &'static std::collections::HashMap<char, [u8; 3]> {
    static MAP: std::sync::OnceLock<std::collections::HashMap<char, [u8; 3]>> =
        std::sync::OnceLock::new();
    MAP.get_or_init(|| {
        let mut map = std::collections::HashMap::new();
        for b1 in 0xA1..=0xFEu8 {
            for b2 in 0xA1..=0xFEu8 {
                let seq = [0x8F, b1, b2];
                let Some(text) =
                    encoding_rs::EUC_JP.decode_without_bom_handling_and_without_replacement(&seq)
                else {
                    continue;
                };
                let mut chars = text.chars();
                if let (Some(c), None) = (chars.next(), chars.next()) {
                    map.entry(c).or_insert(seq);
                }
            }
        }
        map
    })
}

/// `data`, text in encoding `from`, converted to encoding `to` (like
/// iconv); `None` when either encoding is unknown or the text cannot be
/// converted.
#[must_use]
pub fn transcode(data: &[u8], from: &str, to: &str) -> Option<Vec<u8>> {
    let utf8 = Encoding::new(from).to_utf8(data)?;
    let to = Encoding::new(to);
    let mut out = to.from_utf8(&utf8)?;
    // git does not flush the shift state: the text ends where the last
    // character does, without the switch back to ASCII.
    if to.kind == Kind::Iso2022Jp && out.ends_with(b"\x1b(B") {
        out.truncate(out.len() - 3);
    }
    Some(out)
}

/// Whether `a` and `b` name the same encoding (`utf8` and `UTF-8`).
#[must_use]
pub fn same_encoding(a: &str, b: &str) -> bool {
    if a.eq_ignore_ascii_case(b) {
        return true;
    }
    match (kind(a), kind(b)) {
        (Kind::Utf8, Kind::Utf8) | (Kind::Latin1, Kind::Latin1) => true,
        (Kind::Other(x), Kind::Other(y)) => x == y,
        _ => false,
    }
}

/// The content after a byte order mark of the given width, and the byte
/// order it announces.
fn strip_bom(data: &[u8], width: usize) -> Option<(&[u8], Endian)> {
    let (be, le) = if width == 2 {
        (BOM16_BE, BOM16_LE)
    } else {
        (BOM32_BE, BOM32_LE)
    };
    if let Some(rest) = data.strip_prefix(be) {
        return Some((rest, Endian::Big));
    }
    data.strip_prefix(le).map(|rest| (rest, Endian::Little))
}

fn decode_unicode(data: &[u8], width: usize, e: Endian) -> Option<Vec<u8>> {
    if data.len() % width != 0 {
        return None;
    }
    let mut s = String::with_capacity(data.len());
    if width == 2 {
        let units = data.as_chunks::<2>().0.iter().map(|&c| match e {
            Endian::Little => u16::from_le_bytes(c),
            Endian::Big => u16::from_be_bytes(c),
        });
        for c in char::decode_utf16(units) {
            s.push(c.ok()?);
        }
    } else {
        for &b in data.as_chunks::<4>().0 {
            let v = match e {
                Endian::Little => u32::from_le_bytes(b),
                Endian::Big => u32::from_be_bytes(b),
            };
            s.push(char::from_u32(v)?);
        }
    }
    Some(s.into_bytes())
}

fn encode_unicode(s: &str, width: usize, e: Endian, out: &mut Vec<u8>) {
    if width == 2 {
        for u in s.encode_utf16() {
            out.extend_from_slice(&match e {
                Endian::Little => u.to_le_bytes(),
                Endian::Big => u.to_be_bytes(),
            });
        }
    } else {
        for c in s.chars() {
            let v = u32::from(c);
            out.extend_from_slice(&match e {
                Endian::Little => v.to_le_bytes(),
                Endian::Big => v.to_be_bytes(),
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16() {
        let e = Encoding::new("utf-16");
        assert_eq!(e.decode("p", b"\xff\xfea\0b\0", false).unwrap(), b"ab");
        assert_eq!(e.decode("p", b"\xfe\xff\0a\0b", false).unwrap(), b"ab");
        let err = e.decode("p", b"\0a\0b", false).unwrap_err();
        assert!(err.hint.is_some());
        let default: &[u8] = if cfg!(any(windows, target_os = "macos")) {
            b"\xfe\xff\0a\0b"
        } else {
            b"\xff\xfea\0b\0"
        };
        assert_eq!(e.encode("p", b"ab").unwrap(), default);
        let be = Encoding::new("UTF-16BE");
        assert_eq!(be.encode("p", b"ab").unwrap(), b"\0a\0b");
        assert!(be.decode("p", b"\xfe\xff\0a", false).is_err());
        let lebom = Encoding::new("UTF-16LE-BOM");
        assert_eq!(lebom.encode("p", b"a").unwrap(), b"\xff\xfea\0");
        assert_eq!(lebom.decode("p", b"\xff\xfea\0", false).unwrap(), b"a");
    }

    #[test]
    fn utf32() {
        let e = Encoding::new("UTF-32");
        let default: &[u8] = if cfg!(any(windows, target_os = "macos")) {
            b"\0\0\xfe\xff\0\0\x04\x22"
        } else {
            b"\xff\xfe\0\0\x22\x04\0\0"
        };
        assert_eq!(e.encode("p", "\u{422}".as_bytes()).unwrap(), default);
        assert_eq!(e.decode("p", b"\0\0\xfe\xff\0\0\0a", false).unwrap(), b"a");
    }

    #[test]
    fn others() {
        let l = Encoding::new("latin1");
        assert_eq!(l.decode("p", b"a\xe4", true).unwrap(), "a\u{e4}".as_bytes());
        assert_eq!(l.encode("p", "a\u{e4}".as_bytes()).unwrap(), b"a\xe4");
        assert!(Encoding::new("garbage").decode("p", b"x", false).is_err());
        let sj = Encoding::new("SHIFT-JIS");
        let data = sj.encode("p", "\u{3042}".as_bytes()).unwrap();
        assert_eq!(sj.decode("p", &data, true).unwrap(), "\u{3042}".as_bytes());
        assert!(Encoding::new("UTF-16LE").encode("p", b"\xff").is_err());
        // JIS X 0212 characters, as iconv writes them.
        let ej = Encoding::new("EUC-JP");
        let data = ej.encode("p", "caf\u{e9} \u{3042}".as_bytes()).unwrap();
        assert_eq!(data, b"caf\x8f\xab\xb1 \xa4\xa2");
        assert_eq!(
            ej.decode("p", &data, true).unwrap(),
            "caf\u{e9} \u{3042}".as_bytes()
        );
        assert!(ej.encode("p", "\u{20ac}".as_bytes()).is_err());
        // iconv's classic JIS X 0208 characters, no NEC/IBM rows.
        assert_eq!(
            ej.to_utf8(b"\xa1\xc1\xa1\xf1").unwrap(),
            "\u{301c}\u{a2}".as_bytes()
        );
        assert_eq!(
            ej.from_utf8("\u{301c}\u{ac}".as_bytes()).unwrap(),
            b"\xa1\xc1\xa2\xcc"
        );
        assert_eq!(
            ej.from_utf8("\u{ff5e}".as_bytes()).unwrap(),
            b"\x8f\xa2\xb7"
        );
        assert!(ej.from_utf8("\u{ffe0}".as_bytes()).is_none());
        assert!(ej.to_utf8(b"\xad\xa1").is_none());
        // The last JIS X 0212 rows and the C1 controls (as iconv does).
        assert_eq!(
            ej.from_utf8("\u{4e02}".as_bytes()).unwrap(),
            b"\x8f\xb0\xa1"
        );
        assert_eq!(
            ej.from_utf8("\u{80}\u{9f}".as_bytes()).unwrap(),
            b"\x80\x9f"
        );
        assert!(ej.from_utf8("\u{8e}".as_bytes()).is_none());
        assert_eq!(ej.to_utf8(b"\x80\x9f").unwrap(), "\u{80}\u{9f}".as_bytes());
    }
}
