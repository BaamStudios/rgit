// SPDX-License-Identifier: MIT
//! Encodings of `encoding_rs` with the character sets of the system
//! `iconv` (see [`crate::iconv_tables`] for where they differ).

use crate::iconv_tables::{self as t, Diff};

/// The differences of the `iconv` encoding called `name` (upper case).
pub(crate) fn diff_for(name: &str) -> Option<&'static Diff> {
    Some(match name {
        "BIG5" | "BIG-5" | "BIG5-ETEN" => &t::BIG5,
        "GBK" => &t::GBK,
        "GB2312" | "EUC-CN" | "EUCCN" => &t::GB2312,
        "EUC-KR" | "EUCKR" => &t::EUC_KR,
        "CP932" => &t::CP932,
        "CP1250" | "WINDOWS-1250" => &t::CP1250,
        "CP1251" | "WINDOWS-1251" => &t::CP1251,
        "CP1252" | "WINDOWS-1252" => &t::CP1252,
        "CP1253" | "WINDOWS-1253" => &t::CP1253,
        "CP1254" | "WINDOWS-1254" => &t::CP1254,
        "CP1255" | "WINDOWS-1255" => &t::CP1255,
        "CP1257" | "WINDOWS-1257" => &t::CP1257,
        "CP1258" | "WINDOWS-1258" => &t::CP1258,
        "KOI8-U" => &t::KOI8_U,
        _ => return None,
    })
}

fn in_ranges(table: &[(u32, u32)], v: u32) -> bool {
    let i = table.partition_point(|&(_, hi)| hi < v);
    table.get(i).is_some_and(|&(lo, _)| lo <= v)
}

fn flush(enc: &'static encoding_rs::Encoding, run: &mut String, out: &mut Vec<u8>) -> Option<()> {
    if run.is_empty() {
        return Some(());
    }
    let (bytes, _, errors) = enc.encode(run);
    if errors {
        return None;
    }
    out.extend_from_slice(&bytes);
    run.clear();
    Some(())
}

/// UTF-8 text `s` in `enc` as `iconv` writes it; `None` when `iconv`
/// cannot.
pub(crate) fn encode(enc: &'static encoding_rs::Encoding, diff: &Diff, s: &str) -> Option<Vec<u8>> {
    if enc.output_encoding() != enc {
        return None;
    }
    let mut out = Vec::with_capacity(s.len() * 2);
    let mut run = String::new();
    for c in s.chars() {
        let cp = u32::from(c);
        if cp >= 0x80 {
            if in_ranges(diff.enc_reject, cp) {
                return None;
            }
            if let Ok(i) = diff.enc_map.binary_search_by_key(&cp, |&(k, _)| k) {
                flush(enc, &mut run, &mut out)?;
                out.extend_from_slice(diff.enc_map[i].1);
                continue;
            }
        }
        run.push(c);
    }
    flush(enc, &mut run, &mut out)?;
    Some(out)
}

fn lead(enc: &'static encoding_rs::Encoding, b: u8) -> bool {
    if enc == encoding_rs::SHIFT_JIS {
        matches!(b, 0x81..=0x9F | 0xE0..=0xFC)
    } else {
        matches!(b, 0x81..=0xFE)
    }
}

/// Text in `enc` as UTF-8 the way `iconv` reads it; `None` when `iconv`
/// cannot.
pub(crate) fn decode(
    enc: &'static encoding_rs::Encoding,
    diff: &Diff,
    data: &[u8],
) -> Option<String> {
    let single = enc.is_single_byte();
    let mut out = String::with_capacity(data.len() * 2);
    let mut start = 0;
    let mut i = 0;
    let piece = |from: usize, to: usize, out: &mut String| -> Option<()> {
        let (s, errors) = enc.decode_without_bom_handling(&data[from..to]);
        if errors {
            return None;
        }
        out.push_str(&s);
        Some(())
    };
    while i < data.len() {
        let b = data[i];
        if b < 0x80 {
            i += 1;
            continue;
        }
        let (len, code) = if single {
            (1, u32::from(b))
        } else if lead(enc, b) {
            let t = *data.get(i + 1)?;
            // `iconv`'s GBK has no four-byte sequences.
            if (0x30..=0x39).contains(&t) && enc == encoding_rs::GBK {
                return None;
            }
            (2, u32::from(b) << 8 | u32::from(t))
        } else {
            (1, u32::from(b))
        };
        if in_ranges(diff.dec_reject, code) {
            return None;
        }
        if let Ok(k) = diff.dec_map.binary_search_by_key(&code, |&(k, _)| k) {
            piece(start, i, &mut out)?;
            out.push(char::from_u32(diff.dec_map[k].1)?);
            start = i + len;
        }
        i += len;
    }
    piece(start, data.len(), &mut out)?;
    Some(out)
}
