// SPDX-License-Identifier: MIT

//! The first bytes of a zlib stream without setting up zlib (#956).
//!
//! Written from RFC 1950 (zlib format) and RFC 1951 (DEFLATE). The sizes
//! at the start of a delta take a handful of bytes, but zlib builds its
//! full decoding tables for a dynamic block before it gives out the first
//! byte; for `cat-file --batch-check` over all objects that setup is most
//! of the time spent. Here the Huffman codes are decoded canonically, bit
//! by bit, which costs nothing to set up and is fast enough for a few
//! symbols.
//!
//! The same holds on a larger scale for the start of a commit (its
//! headers and subject, some hundred bytes): zlib's tables for a dynamic
//! block cost more to build than those bytes cost to decode. From
//! [`TABLE_MIN`] bytes on the literal/length code goes through a small
//! lookup table of its own (512 entries, cheap to fill).
//!
//! The decoder is deliberately strict: whatever it does not plainly
//! understand (a preset dictionary, a code zlib rejects or might reject,
//! the end of the stream before `limit` bytes, input running out) gives
//! `None`, and the caller inflates with zlib, which then reports the
//! problem in its own words. A stream it accepts produces the bytes zlib
//! produces.

/// Longest code in bits (RFC 1951 3.2.7).
const MAX_BITS: usize = 15;

/// A canonical Huffman code: the number of codes of each length and the
/// symbols ordered by code.
struct Huffman<const N: usize> {
    counts: [u16; MAX_BITS + 1],
    symbols: [u16; N],
}

/// How complete a code is.
#[derive(PartialEq, Eq)]
enum Fill {
    /// Every bit sequence decodes.
    Complete,
    /// Some do not (zlib accepts that only for a single one-bit code).
    Incomplete,
}

impl<const N: usize> Huffman<N> {
    /// The code for the code `lengths` (0: unused symbol); `None` when it
    /// is over-subscribed or empty.
    const fn build(lengths: &[u8]) -> Option<(Huffman<N>, Fill)> {
        let mut h = Huffman {
            counts: [0; MAX_BITS + 1],
            symbols: [0; N],
        };
        // Unused symbols come in long runs (a text uses a part of the
        // bytes): those are skipped eight at a time. The other lengths
        // are counted without a branch on them, zeros included.
        let mut i = 0;
        while i < lengths.len() {
            if no_codes(lengths, i) {
                i += 8;
                continue;
            }
            let end = if i + 8 < lengths.len() {
                i + 8
            } else {
                lengths.len()
            };
            while i < end {
                h.counts[lengths[i] as usize] += 1;
                i += 1;
            }
        }
        h.counts[0] = 0;
        let mut left: i32 = 1;
        let mut len = 1;
        while len <= MAX_BITS {
            left = (left << 1) - h.counts[len] as i32;
            if left < 0 {
                return None;
            }
            len += 1;
        }
        let mut offs = [0u16; MAX_BITS + 1];
        let mut len = 1;
        while len < MAX_BITS {
            offs[len + 1] = offs[len] + h.counts[len];
            len += 1;
        }
        let used = offs[MAX_BITS] + h.counts[MAX_BITS];
        if used == 0 {
            return None;
        }
        // The unused symbols that are not skipped go behind the used
        // ones, where no code leads: no branch on the length here either.
        offs[0] = used;
        let mut sym = 0;
        while sym < lengths.len() {
            if no_codes(lengths, sym) {
                sym += 8;
                continue;
            }
            let end = if sym + 8 < lengths.len() {
                sym + 8
            } else {
                lengths.len()
            };
            while sym < end {
                let l = lengths[sym] as usize;
                h.symbols[offs[l] as usize] = sym as u16;
                offs[l] += 1;
                sym += 1;
            }
        }
        let fill = if left == 0 {
            Fill::Complete
        } else {
            Fill::Incomplete
        };
        Some((h, fill))
    }
}

/// Whether the eight symbols from `at` on all have no code (length 0);
/// `false` when fewer are left.
const fn no_codes(lengths: &[u8], at: usize) -> bool {
    at + 8 <= lengths.len()
        && (lengths[at]
            | lengths[at + 1]
            | lengths[at + 2]
            | lengths[at + 3]
            | lengths[at + 4]
            | lengths[at + 5]
            | lengths[at + 6]
            | lengths[at + 7])
            == 0
}

/// The input, read least significant bit first.
struct Bits<'a> {
    data: &'a [u8],
    pos: usize,
    buf: u64,
    count: u32,
}

impl Bits<'_> {
    /// Have at least `n` (at most 56) bits in the buffer.
    #[inline]
    fn need(&mut self, n: u32) -> Option<()> {
        if self.count >= n {
            return Some(());
        }
        if let Some(chunk) = self.data.get(self.pos..self.pos + 8) {
            // Whole bytes only, so that the byte boundary is kept.
            let word = u64::from_le_bytes(chunk.try_into().expect("8 bytes"));
            self.buf |= word << self.count;
            let take = (63 - self.count) / 8;
            self.pos += take as usize;
            self.count += take * 8;
            return Some(());
        }
        while self.count < n {
            let b = *self.data.get(self.pos)?;
            self.pos += 1;
            self.buf |= u64::from(b) << self.count;
            self.count += 8;
        }
        Some(())
    }

    /// Have as many bits in the buffer as fit (at least 56, while eight
    /// bytes of input are left; then all there are). Without a branch on
    /// the number of bits, which no predictor guesses.
    #[inline]
    fn refill(&mut self) {
        if let Some(chunk) = self.data.get(self.pos..self.pos + 8) {
            let word = u64::from_le_bytes(chunk.try_into().expect("8 bytes"));
            // Bits above `count` that are in the buffer already are the
            // same ones.
            self.buf |= word << self.count;
            let take = (63 - self.count) / 8;
            self.pos += take as usize;
            self.count += take * 8;
        } else {
            let _ = self.need(56);
        }
    }

    #[inline]
    fn bits(&mut self, n: u32) -> Option<u32> {
        self.need(n)?;
        let v = (self.buf & ((1u64 << n) - 1)) as u32;
        self.buf >>= n;
        self.count -= n;
        Some(v)
    }

    /// One symbol of `h`: the code's bits come most significant first.
    #[inline]
    fn decode<const N: usize>(&mut self, h: &Huffman<N>) -> Option<u16> {
        // Near the end of the input fewer than 15 bits may be left,
        // though the code is shorter.
        let _ = self.need(MAX_BITS as u32);
        let avail = self.count.min(MAX_BITS as u32) as usize;
        let mut code: i32 = 0;
        let mut first: i32 = 0;
        let mut index: i32 = 0;
        for len in 1..=avail {
            code |= ((self.buf >> (len - 1)) & 1) as i32;
            let count = i32::from(h.counts[len]);
            if code - first < count {
                self.buf >>= len;
                self.count -= len as u32;
                return Some(h.symbols[(index + code - first) as usize]);
            }
            index += count;
            first = (first + count) << 1;
            code <<= 1;
        }
        None
    }

    /// One symbol of the literal/length code `h` through its lookup
    /// `table` ([`lit_table`]); codes longer than the table's index and
    /// the last bits of the input go bit by bit.
    #[inline]
    fn decode_lit(&mut self, table: &LitTable, h: &Huffman<288>) -> Option<u16> {
        let _ = self.need(MAX_BITS as u32);
        let e = table[(self.buf & (LIT_TABLE_LEN as u64 - 1)) as usize];
        let len = u32::from(e & 15);
        if len == 0 || len > self.count {
            return self.decode(h);
        }
        self.buf >>= len;
        self.count -= len;
        Some(e >> 4)
    }

    /// The next symbol if it is a literal that `table` knows and the
    /// buffer holds; nothing is read otherwise. Several of these follow
    /// one [`Bits::refill`]: reading new input for every symbol makes
    /// each one wait for the one before for longer.
    #[inline]
    fn literal(&mut self, table: &LitTable) -> Option<u8> {
        let e = table[(self.buf & (LIT_TABLE_LEN as u64 - 1)) as usize];
        let len = u32::from(e & 15);
        if len == 0 || len > self.count || e >> 12 != 0 {
            return None;
        }
        self.buf >>= len;
        self.count -= len;
        Some((e >> 4) as u8)
    }

    /// One symbol of the code length code through its lookup table.
    #[inline]
    fn decode_cl(&mut self, table: &[u8; 128]) -> Option<u8> {
        self.refill();
        let e = table[(self.buf & 127) as usize];
        let len = u32::from(e & 7);
        if len == 0 || len > self.count {
            return None;
        }
        self.buf >>= len;
        self.count -= len;
        Some(e >> 3)
    }
}

/// The code length code as a table indexed by the next seven input bits:
/// symbol << 3 | code length (0: no code starts that way).
fn cl_table(h: &Huffman<19>) -> [u8; 128] {
    let mut table = [0u8; 128];
    let mut code = 0u32;
    let mut index = 0usize;
    for len in 1..=7u32 {
        for _ in 0..h.counts[len as usize] {
            let sym = h.symbols[index] as u8;
            index += 1;
            let rev = code.reverse_bits() >> (32 - len);
            let mut i = rev as usize;
            while i < 128 {
                table[i] = sym << 3 | len as u8;
                i += 1 << len;
            }
            code += 1;
        }
        code <<= 1;
    }
    table
}

/// Bits of input that index a [`LitTable`].
const LIT_TABLE_BITS: u32 = 9;
const LIT_TABLE_LEN: usize = 1 << LIT_TABLE_BITS;

/// A literal/length code as a table indexed by the next
/// [`LIT_TABLE_BITS`] input bits: symbol << 4 | code length (0: the code
/// that starts that way is longer).
type LitTable = [u16; LIT_TABLE_LEN];

/// Output sizes from which the literal/length code is decoded through a
/// [`LitTable`]: below, filling the table costs more than it saves.
const TABLE_MIN: usize = 96;

/// Literals decoded from the bits of one refill, before a symbol of any
/// kind: 3 * 9 bits, which leaves the 15 a code may take of the 56.
const LITERAL_RUN: usize = 3;

fn lit_table(h: &Huffman<288>) -> LitTable {
    let mut table = [0u16; LIT_TABLE_LEN];
    let mut code = 0u32;
    let mut index = 0usize;
    for len in 1..=LIT_TABLE_BITS {
        for _ in 0..h.counts[len as usize] {
            let entry = h.symbols[index] << 4 | len as u16;
            index += 1;
            let rev = code.reverse_bits() >> (32 - len);
            let mut i = rev as usize;
            while i < LIT_TABLE_LEN {
                table[i] = entry;
                i += 1 << len;
            }
            code += 1;
        }
        code <<= 1;
    }
    table
}

const LENGTH_BASE: [u16; 29] = [
    3, 4, 5, 6, 7, 8, 9, 10, 11, 13, 15, 17, 19, 23, 27, 31, 35, 43, 51, 59, 67, 83, 99, 115, 131,
    163, 195, 227, 258,
];
const LENGTH_EXTRA: [u8; 29] = [
    0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 1, 1, 2, 2, 2, 2, 3, 3, 3, 3, 4, 4, 4, 4, 5, 5, 5, 5, 0,
];
const DIST_BASE: [u16; 30] = [
    1, 2, 3, 4, 5, 7, 9, 13, 17, 25, 33, 49, 65, 97, 129, 193, 257, 385, 513, 769, 1025, 1537,
    2049, 3073, 4097, 6145, 8193, 12289, 16385, 24577,
];
const DIST_EXTRA: [u8; 30] = [
    0, 0, 0, 0, 1, 1, 2, 2, 3, 3, 4, 4, 5, 5, 6, 6, 7, 7, 8, 8, 9, 9, 10, 10, 11, 11, 12, 12, 13,
    13,
];

/// The order in which the lengths of the code length code are stored.
const CL_ORDER: [usize; 19] = [
    16, 17, 18, 0, 8, 7, 9, 6, 10, 5, 11, 4, 12, 3, 13, 2, 14, 1, 15,
];

const fn fixed_lengths() -> [u8; 288] {
    let mut l = [0u8; 288];
    let mut i = 0;
    while i < 288 {
        l[i] = if i < 144 {
            8
        } else if i < 256 {
            9
        } else if i < 280 {
            7
        } else {
            8
        };
        i += 1;
    }
    l
}

const FIXED_LIT: Huffman<288> = match Huffman::build(&fixed_lengths()) {
    Some((h, _)) => h,
    None => panic!("fixed literal code"),
};
const FIXED_DIST: Huffman<30> = match Huffman::build(&[5u8; 30]) {
    Some((h, _)) => h,
    None => panic!("fixed distance code"),
};

/// Inflate exactly `out.len()` bytes from the start of the zlib stream
/// `input` into `out`. `None` when that is not plainly possible (see the
/// module documentation); zlib is then to be asked.
pub(crate) fn inflate_head(input: &[u8], out: &mut [u8]) -> Option<()> {
    let (&cmf, &flg) = (input.first()?, input.get(1)?);
    if (u16::from(cmf) << 8 | u16::from(flg)) % 31 != 0
        || cmf & 0x0f != 8
        || (cmf >> 4) > 7
        || flg & 0x20 != 0
    {
        return None;
    }
    let mut bits = Bits {
        data: &input[2..],
        pos: 0,
        buf: 0,
        count: 0,
    };
    let limit = out.len();
    let mut n = 0usize;
    while n < limit {
        let last = bits.bits(1)? == 1;
        match bits.bits(2)? {
            0 => {
                // Stored: to the byte boundary, LEN, NLEN, the bytes.
                let drop = bits.count % 8;
                bits.bits(drop)?;
                let len = bits.bits(16)?;
                let nlen = bits.bits(16)?;
                if len != !nlen & 0xffff {
                    return None;
                }
                for _ in 0..len {
                    if n == limit {
                        return Some(());
                    }
                    out[n] = bits.bits(8)? as u8;
                    n += 1;
                }
            }
            1 => {
                let table = (limit >= TABLE_MIN).then(|| lit_table(&FIXED_LIT));
                n = codes(&mut bits, &FIXED_LIT, table.as_ref(), &FIXED_DIST, out, n)?;
            }
            2 => {
                let (lit, dist) = dynamic_codes(&mut bits)?;
                let table = (limit >= TABLE_MIN).then(|| lit_table(&lit));
                n = codes(&mut bits, &lit, table.as_ref(), &dist, out, n)?;
            }
            _ => return None,
        }
        if last && n < limit {
            // The stream ends early: zlib checks the trailer.
            return None;
        }
    }
    Some(())
}

/// The literal/length and distance codes of a dynamic block.
fn dynamic_codes(bits: &mut Bits<'_>) -> Option<(Huffman<288>, Huffman<30>)> {
    let nlen = bits.bits(5)? as usize + 257;
    let ndist = bits.bits(5)? as usize + 1;
    let ncode = bits.bits(4)? as usize + 4;
    if nlen > 286 || ndist > 30 {
        return None;
    }
    let mut cl = [0u8; 19];
    for &i in &CL_ORDER[..ncode] {
        cl[i] = bits.bits(3)? as u8;
    }
    let (clh, fill) = Huffman::<19>::build(&cl)?;
    if fill != Fill::Complete {
        return None;
    }
    let table = cl_table(&clh);
    let mut lengths = [0u8; 286 + 30];
    let total = nlen + ndist;
    let mut i = 0;
    while i < total {
        let sym = bits.decode_cl(&table)?;
        let (value, repeat) = match sym {
            0..=15 => {
                lengths[i] = sym;
                i += 1;
                continue;
            }
            16 => {
                if i == 0 {
                    return None;
                }
                (lengths[i - 1], 3 + bits.bits(2)? as usize)
            }
            17 => (0, 3 + bits.bits(3)? as usize),
            _ => (0, 11 + bits.bits(7)? as usize),
        };
        if i + repeat > total {
            return None;
        }
        lengths[i..i + repeat].fill(value);
        i += repeat;
    }
    if lengths[256] == 0 {
        return None;
    }
    let (lit, fill) = Huffman::<288>::build(&lengths[..nlen])?;
    if fill != Fill::Complete {
        return None;
    }
    let (dist, fill) = Huffman::<30>::build(&lengths[nlen..total])?;
    if fill != Fill::Complete {
        return None;
    }
    Some((lit, dist))
}

/// Decode one block's symbols into `out` from position `n` until the end
/// of the block or until `out` is full; returns the new position. `table`
/// is the [`lit_table`] of `lit`, when the block is decoded through one.
fn codes(
    bits: &mut Bits<'_>,
    lit: &Huffman<288>,
    table: Option<&LitTable>,
    dist: &Huffman<30>,
    out: &mut [u8],
    mut n: usize,
) -> Option<usize> {
    while n < out.len() {
        let sym = match table {
            Some(table) => {
                // A refill gives bits for three literals (of at most
                // `LIT_TABLE_BITS` each) and a symbol of any kind.
                bits.refill();
                for _ in 0..LITERAL_RUN {
                    if n + 1 >= out.len() {
                        break;
                    }
                    let Some(byte) = bits.literal(table) else {
                        break;
                    };
                    out[n] = byte;
                    n += 1;
                }
                bits.decode_lit(table, lit)?
            }
            None => bits.decode(lit)?,
        } as usize;
        if sym < 256 {
            out[n] = sym as u8;
            n += 1;
            continue;
        }
        if sym == 256 {
            return Some(n);
        }
        let s = sym - 257;
        if s >= LENGTH_BASE.len() {
            return None;
        }
        let len = usize::from(LENGTH_BASE[s]) + bits.bits(u32::from(LENGTH_EXTRA[s]))? as usize;
        let d = bits.decode(dist)? as usize;
        if d >= DIST_BASE.len() {
            return None;
        }
        let distance = usize::from(DIST_BASE[d]) + bits.bits(u32::from(DIST_EXTRA[d]))? as usize;
        if distance > n {
            return None;
        }
        for _ in 0..len {
            if n == out.len() {
                break;
            }
            out[n] = out[n - distance];
            n += 1;
        }
    }
    Some(n)
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::{Compression, write::ZlibEncoder};
    use std::io::Write;

    fn zlib(data: &[u8], level: u32) -> Vec<u8> {
        let mut e = ZlibEncoder::new(Vec::new(), Compression::new(level));
        e.write_all(data).unwrap();
        e.finish().unwrap()
    }

    fn check(data: &[u8]) {
        for level in [0, 1, 6, 9] {
            let z = zlib(data, level);
            for limit in [
                1,
                2,
                5,
                20,
                TABLE_MIN - 1,
                TABLE_MIN,
                300,
                1000,
                data.len().saturating_sub(1),
                data.len(),
            ] {
                if limit == 0 || limit > data.len() {
                    continue;
                }
                let mut out = vec![0u8; limit];
                if inflate_head(&z, &mut out).is_some() {
                    assert_eq!(out, &data[..limit], "level {level} limit {limit}");
                }
            }
            // More than the stream holds: zlib checks the trailer, so no
            // answer.
            let mut out = vec![0u8; data.len() + 1];
            assert!(inflate_head(&z, &mut out).is_none());
        }
    }

    #[test]
    fn matches_the_data() {
        let mut text = Vec::new();
        for i in 0..2000u32 {
            text.extend_from_slice(
                format!("line {i} of some text {}\n", i * 7919 % 101).as_bytes(),
            );
        }
        check(&text);
        check(b"abcabcabcabcabcabcabcabcabcabcabcabcabcabcabc");
        let noise: Vec<u8> = (0..5000u32)
            .map(|i| (i.wrapping_mul(2_654_435_761) >> 13) as u8)
            .collect();
        check(&noise);
        // A delta header: two varints, then copy/insert instructions.
        let mut delta = vec![0x90, 0x4e, 0xa1, 0x4e, 0x91, 0x00, 0x10];
        delta.extend_from_slice(&text[..300]);
        check(&delta);
    }

    /// Texts like commits (hex ids, names, prose), each in every length:
    /// through the table and bit by bit the same bytes come out.
    #[test]
    fn table_and_bits_decode_the_same() {
        let mut state = 0x2545_f491_4f6c_dd1du64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        for round in 0..40 {
            let mut text = format!("tree {:040x}\n", u128::from(next()) * u128::from(next()));
            for _ in 0..round % 3 {
                text.push_str(&format!("parent {:040x}\n", u128::from(next()) << 60));
            }
            text.push_str("author A U Thor <author@example.com> 1700000000 +0100\n");
            text.push_str("committer C O Mitter <committer@example.com> 1700000001 +0100\n\n");
            for word in 0..round * 9 {
                let w = next();
                text.push_str(
                    ["fix ", "the ", "walk: ", "\n\n", "Signed-off-by: "][w as usize % 5],
                );
                if word % 7 == 0 {
                    text.push_str(&format!("{w:x}\n"));
                }
            }
            let data = text.as_bytes();
            for level in [1, 6, 9] {
                let z = zlib(data, level);
                for limit in (1..=data.len()).step_by(7).chain([data.len()]) {
                    let mut out = vec![0u8; limit];
                    let done = inflate_head(&z, &mut out);
                    assert!(done.is_some(), "round {round} level {level} limit {limit}");
                    assert_eq!(
                        out,
                        &data[..limit],
                        "round {round} level {level} limit {limit}"
                    );
                }
            }
        }
    }

    /// The symbols come out by code length, then by value, as from
    /// looking at each one on its own, whatever runs of unused ones are
    /// skipped.
    #[test]
    fn build_orders_the_used_symbols() {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        let mut next = move || {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state
        };
        let (mut built_some, mut refused) = (0, 0);
        for round in 0..3000 {
            let n = 1 + (next() % 288) as usize;
            let mut lengths = vec![0u8; n];
            // From nearly no symbol used to nearly all.
            let density = next() % 9;
            for l in &mut lengths {
                let r = next();
                if r % 8 >= density {
                    continue;
                }
                *l = if (r >> 8) % 40 == 0 {
                    2 + ((r >> 16) % 7) as u8
                } else {
                    9 + ((r >> 16) % 7) as u8
                };
            }
            let mut counts = [0u16; MAX_BITS + 1];
            for &l in &lengths {
                counts[l as usize] += 1;
            }
            counts[0] = 0;
            let mut left = 1i32;
            for &count in &counts[1..] {
                left = (left << 1) - i32::from(count);
                if left < 0 {
                    break;
                }
            }
            let mut used: Vec<(u8, u16)> = lengths
                .iter()
                .enumerate()
                .filter(|&(_, &l)| l != 0)
                .map(|(sym, &l)| (l, sym as u16))
                .collect();
            used.sort_unstable();
            let built = Huffman::<288>::build(&lengths);
            if left < 0 || used.is_empty() {
                assert!(built.is_none(), "round {round}");
                refused += 1;
                continue;
            }
            let (h, fill) = built.expect("a code");
            built_some += 1;
            assert_eq!(h.counts, counts, "round {round}");
            let symbols: Vec<u16> = used.iter().map(|&(_, sym)| sym).collect();
            assert_eq!(&h.symbols[..symbols.len()], &symbols[..], "round {round}");
            assert_eq!(fill == Fill::Complete, left == 0, "round {round}");
        }
        assert!(built_some > 500 && refused > 100, "{built_some} {refused}");
    }

    #[test]
    fn decodes_dynamic_blocks_without_falling_back() {
        let mut text = Vec::new();
        for i in 0..500u32 {
            text.extend_from_slice(format!("entry {i}: {}\n", i * 31 % 17).as_bytes());
        }
        let z = zlib(&text, 6);
        // BTYPE of the first block (bits 1-2 after the zlib header).
        assert_eq!((z[2] >> 1) & 3, 2, "expected a dynamic block");
        let mut out = [0u8; 20];
        assert!(inflate_head(&z, &mut out).is_some());
        assert_eq!(&out, &text[..20]);
    }

    #[test]
    fn refuses_what_it_does_not_understand() {
        let mut out = [0u8; 4];
        // Bad header check.
        assert!(inflate_head(&[0x78, 0x00, 0, 0], &mut out).is_none());
        // Preset dictionary.
        assert!(inflate_head(&[0x78, 0xbb, 0, 0, 0, 0, 0, 0], &mut out).is_none());
        // Truncated input.
        let z = zlib(b"hello world, hello world", 6);
        assert!(inflate_head(&z[..4], &mut out).is_none());
        // Reserved block type 3.
        assert!(inflate_head(&[0x78, 0x9c, 0x07, 0, 0, 0], &mut out).is_none());
        // Every truncation of a valid stream either matches or refuses.
        let data = b"some data that compresses some data that compresses";
        let z = zlib(data, 9);
        for cut in 0..z.len() {
            let mut out = [0u8; 10];
            if inflate_head(&z[..cut], &mut out).is_some() {
                assert_eq!(&out, &data[..10]);
            }
        }
    }
}
