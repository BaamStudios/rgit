// SPDX-License-Identifier: MIT
//! Shift_JIS and ISO-2022-JP as `iconv` converts them: WHATWG data from
//! `encoding_rs`, with the differences recorded in [`crate::jis_tables`]
//! (no NEC and IBM extension characters, the classic JIS X 0208 forms of
//! a few characters, the yen sign and overline for `0x5C` and `0x7E` of
//! Shift_JIS).

use crate::jis_tables::{
    ISO_DEC_BAD_PAIR, ISO_ENC_REJECT, SJIS_DEC_BAD_PAIR, SJIS_DEC_BAD_SINGLE, SJIS_ENC_REJECT,
};

/// `(iconv's character, the WHATWG character with the same code)`.
const CLASSIC: [(char, char); 5] = [
    ('\u{A2}', '\u{FFE0}'),
    ('\u{A3}', '\u{FFE1}'),
    ('\u{AC}', '\u{FFE2}'),
    ('\u{2016}', '\u{2225}'),
    ('\u{301C}', '\u{FF5E}'),
];

/// The characters WHATWG has at the codes of the classic ones, decoded as
/// `iconv` does; `\` and `~` of Shift_JIS become the yen sign and overline.
fn classic_from_whatwg(c: char, sjis: bool) -> char {
    for (classic, whatwg) in CLASSIC {
        if c == whatwg {
            return classic;
        }
    }
    match c {
        '\u{FF0D}' => '\u{2212}',
        '\\' if sjis => '\u{A5}',
        '~' if sjis => '\u{203E}',
        c => c,
    }
}

fn in_ranges(table: &[(u32, u32)], v: u32) -> bool {
    table.iter().any(|&(a, b)| (a..=b).contains(&v))
}

/// The characters of `s` as WHATWG has them at the codes `iconv` uses, or
/// `None` when `iconv` cannot encode one.
fn to_whatwg(s: &str, reject: &[(u32, u32)]) -> Option<String> {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if in_ranges(reject, u32::from(c)) {
            return None;
        }
        let mapped = CLASSIC.iter().find(|(classic, _)| *classic == c);
        out.push(mapped.map_or(c, |&(_, w)| w));
    }
    Some(out)
}

fn finish(enc: &'static encoding_rs::Encoding, s: &str) -> Option<Vec<u8>> {
    let (out, _, had_errors) = enc.output_encoding().encode(s);
    (!had_errors && enc.output_encoding() == enc).then(|| out.into_owned())
}

fn map_chars(text: &str, sjis: bool) -> Vec<u8> {
    text.chars()
        .map(|c| classic_from_whatwg(c, sjis))
        .collect::<String>()
        .into_bytes()
}

/// Shift_JIS text to UTF-8 like `iconv`.
pub(crate) fn sjis_to_utf8(data: &[u8]) -> Option<Vec<u8>> {
    let mut i = 0;
    while i < data.len() {
        let b = data[i];
        match b {
            0x81..=0x9F | 0xE0..=0xFC => {
                let t = *data.get(i + 1)?;
                if SJIS_DEC_BAD_PAIR
                    .iter()
                    .any(|&(l, a, z)| l == b && (a..=z).contains(&t))
                {
                    return None;
                }
                i += 2;
            }
            b => {
                if in_ranges(SJIS_DEC_BAD_SINGLE, u32::from(b)) {
                    return None;
                }
                i += 1;
            }
        }
    }
    let (s, had_errors) = encoding_rs::SHIFT_JIS.decode_without_bom_handling(data);
    (!had_errors).then(|| map_chars(&s, true))
}

/// UTF-8 text to Shift_JIS like `iconv`.
pub(crate) fn sjis_from_utf8(data: &[u8]) -> Option<Vec<u8>> {
    let s = std::str::from_utf8(data).ok()?;
    finish(encoding_rs::SHIFT_JIS, &to_whatwg(s, SJIS_ENC_REJECT)?)
}

/// ISO-2022-JP text to UTF-8 like `iconv`.
pub(crate) fn iso2022jp_to_utf8(data: &[u8]) -> Option<Vec<u8>> {
    let mut jis0208 = false;
    let mut i = 0;
    while i < data.len() {
        if data[i] == 0x1B {
            match data.get(i + 1..i + 3)? {
                b"$@" | b"$B" => jis0208 = true,
                b"(B" | b"(J" => jis0208 = false,
                _ => return None,
            }
            i += 3;
        } else if jis0208 && (0x21..=0x7E).contains(&data[i]) {
            let a = data[i];
            let t = *data.get(i + 1)?;
            if ISO_DEC_BAD_PAIR
                .iter()
                .any(|&(l, lo, hi)| l == a && (lo..=hi).contains(&t))
            {
                return None;
            }
            i += 2;
        } else {
            i += 1;
        }
    }
    let (s, had_errors) = encoding_rs::ISO_2022_JP.decode_without_bom_handling(data);
    (!had_errors).then(|| map_chars(&s, false))
}

#[derive(PartialEq, Clone, Copy)]
enum Mode {
    Ascii,
    Roman,
    Jis0208,
}

/// UTF-8 text to ISO-2022-JP like `iconv`: `ESC ( J` for the yen sign
/// and the overline (`iconv` goes back to ASCII at the controls, the
/// space, `\`, `~` and DEL), JIS X 0208 otherwise.
pub(crate) fn iso2022jp_from_utf8(data: &[u8]) -> Option<Vec<u8>> {
    let s = to_whatwg(std::str::from_utf8(data).ok()?, ISO_ENC_REJECT)?;
    let mut out = Vec::with_capacity(s.len() + 8);
    let mut mode = Mode::Ascii;
    let switch = |out: &mut Vec<u8>, mode: &mut Mode, to: Mode| {
        if *mode != to {
            out.extend_from_slice(match to {
                Mode::Ascii => b"\x1b(B",
                Mode::Roman => b"\x1b(J",
                Mode::Jis0208 => b"\x1b$B",
            });
            *mode = to;
        }
    };
    for c in s.chars() {
        match c {
            '\u{A5}' | '\u{203E}' => {
                switch(&mut out, &mut mode, Mode::Roman);
                out.push(if c == '\u{A5}' { 0x5C } else { 0x7E });
            }
            c if c.is_ascii() => {
                let b = c as u8;
                let ascii_only = b <= 0x20 || matches!(b, 0x5C | 0x7E | 0x7F);
                if mode != Mode::Roman || ascii_only {
                    switch(&mut out, &mut mode, Mode::Ascii);
                }
                out.push(b);
            }
            c => {
                let mut buf = [0u8; 4];
                let one = finish(encoding_rs::ISO_2022_JP, c.encode_utf8(&mut buf))?;
                let [0x1B, b'$', b'B', a, b, 0x1B, b'(', b'B'] = one[..] else {
                    return None;
                };
                switch(&mut out, &mut mode, Mode::Jis0208);
                out.extend_from_slice(&[a, b]);
            }
        }
    }
    switch(&mut out, &mut mode, Mode::Ascii);
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn enc_sjis(s: &str) -> Option<Vec<u8>> {
        sjis_from_utf8(s.as_bytes())
    }

    fn enc_iso(s: &str) -> Option<Vec<u8>> {
        iso2022jp_from_utf8(s.as_bytes())
    }

    #[test]
    fn shift_jis_classic_characters() {
        assert_eq!(enc_sjis("\u{A2}"), Some(vec![0x81, 0x91]));
        assert_eq!(enc_sjis("\u{A3}"), Some(vec![0x81, 0x92]));
        assert_eq!(enc_sjis("\u{AC}"), Some(vec![0x81, 0xCA]));
        assert_eq!(enc_sjis("\u{2016}"), Some(vec![0x81, 0x61]));
        assert_eq!(enc_sjis("\u{301C}"), Some(vec![0x81, 0x60]));
        assert_eq!(enc_sjis("\u{FFE0}"), Some(vec![0x81, 0x91]));
        // The Windows forms and the NEC/IBM extensions are not encodable.
        assert_eq!(enc_sjis("\u{FF5E}"), None);
        assert_eq!(enc_sjis("\u{2225}"), None);
        assert_eq!(enc_sjis("\u{2460}"), None);
        assert_eq!(enc_sjis("\u{FA11}"), None);
        assert_eq!(enc_sjis("\u{80}"), None);
        assert_eq!(sjis_to_utf8(&[0x81, 0x60]).unwrap(), "\u{301C}".as_bytes());
        assert_eq!(sjis_to_utf8(&[0x81, 0x91]).unwrap(), "\u{A2}".as_bytes());
        assert_eq!(
            sjis_to_utf8(&[0x5C, 0x7E]).unwrap(),
            "\u{A5}\u{203E}".as_bytes()
        );
        assert_eq!(sjis_to_utf8(&[0x87, 0x40]), None);
        assert_eq!(sjis_to_utf8(&[0xED, 0x40]), None);
        assert_eq!(sjis_to_utf8(&[0xFA, 0x40]), None);
        assert_eq!(sjis_to_utf8(&[0x80]), None);
    }

    #[test]
    fn iso_2022_jp_modes() {
        assert_eq!(enc_iso("\u{A2}").unwrap(), b"\x1b$B!q\x1b(B");
        assert_eq!(enc_iso("a\u{A5}P b").unwrap(), b"a\x1b(J\\P\x1b(B b");
        assert_eq!(enc_iso("\u{A5}\n").unwrap(), b"\x1b(J\\\x1b(B\n");
        assert_eq!(enc_iso("\u{3042}\n").unwrap(), b"\x1b$B$\"\x1b(B\n");
        assert_eq!(enc_iso("\u{FF71}"), None);
        assert_eq!(enc_iso("\u{2460}"), None);
        assert_eq!(
            iso2022jp_to_utf8(b"\x1b$B!A\x1b(B").unwrap(),
            "\u{301C}".as_bytes()
        );
        assert_eq!(iso2022jp_to_utf8(b"\x1b$B-b\x1b(B"), None);
    }
}
