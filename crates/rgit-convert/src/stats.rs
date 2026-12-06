// SPDX-License-Identifier: MIT

//! Counting line endings and telling text from binary content.
//!
//! The rules were determined with `git ls-files --eol` on files made for
//! the purpose:
//!
//! - A NUL byte or a carriage return that is not followed by a line feed
//!   ("lone CR") makes the content binary.
//! - Otherwise it is binary when it has more than one non-printable byte
//!   per 128 printable ones (`printable / 128 < non-printable`).
//!   Non-printable are the control bytes below 0x20 except backspace, tab,
//!   form feed and escape, and DEL (0x7f). Line feeds and carriage returns
//!   count as neither. Bytes from 0x80 up are printable.
//! - A single Ctrl-Z (0x1a) as the very last byte (the DOS end-of-file
//!   mark) is not counted at all; anywhere else it is non-printable.

/// What content contains.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Stats {
    /// NUL bytes.
    pub nul: usize,
    /// Carriage returns not followed by a line feed.
    pub lone_cr: usize,
    /// Line feeds not preceded by a carriage return.
    pub lone_lf: usize,
    /// CR LF pairs.
    pub crlf: usize,
    /// Printable bytes.
    pub printable: usize,
    /// Non-printable bytes.
    pub nonprintable: usize,
}

impl Stats {
    /// Counts `data`.
    #[must_use]
    pub fn new(data: &[u8]) -> Stats {
        let end = if data.last() == Some(&0x1a) {
            data.len() - 1
        } else {
            data.len()
        };
        // A byte histogram first: without carriage returns every count
        // follows from it, and building it is much faster than looking at
        // each byte in turn.
        let mut hist = [[0u64; 256]; 4];
        let body = &data[..end];
        let (quads, rest) = body.as_chunks::<4>();
        for q in quads {
            hist[0][usize::from(q[0])] += 1;
            hist[1][usize::from(q[1])] += 1;
            hist[2][usize::from(q[2])] += 1;
            hist[3][usize::from(q[3])] += 1;
        }
        for &b in rest {
            hist[0][usize::from(b)] += 1;
        }
        let count = |b: u8| -> usize {
            let n: u64 = hist.iter().map(|h| h[usize::from(b)]).sum();
            usize::try_from(n).unwrap_or(usize::MAX)
        };
        if count(b'\r') > 0 {
            return Stats::scan(data, end);
        }
        let mut s = Stats {
            lone_lf: count(b'\n'),
            nul: count(0),
            ..Stats::default()
        };
        for b in 0..=255u8 {
            let n = count(b);
            if n == 0 {
                continue;
            }
            match b {
                b'\n' | b'\r' => {}
                0 | 0x7f => s.nonprintable += n,
                0x08 | b'\t' | 0x0c | 0x1b => s.printable += n,
                c if c < 0x20 => s.nonprintable += n,
                _ => s.printable += n,
            }
        }
        s
    }

    /// [`Stats::new`] byte by byte, for content with carriage returns;
    /// `end` leaves out a final Ctrl-Z.
    fn scan(data: &[u8], end: usize) -> Stats {
        let mut s = Stats::default();
        let mut i = 0;
        while i < end {
            match data[i] {
                b'\r' => {
                    if data.get(i + 1) == Some(&b'\n') && i + 1 < end {
                        s.crlf += 1;
                        i += 2;
                        continue;
                    }
                    s.lone_cr += 1;
                }
                b'\n' => s.lone_lf += 1,
                0 => {
                    s.nul += 1;
                    s.nonprintable += 1;
                }
                0x08 | b'\t' | 0x0c | 0x1b => s.printable += 1,
                0x7f => s.nonprintable += 1,
                c if c < 0x20 => s.nonprintable += 1,
                _ => s.printable += 1,
            }
            i += 1;
        }
        s
    }

    /// Whether the content counts as binary (see the module documentation).
    #[must_use]
    pub fn is_binary(&self) -> bool {
        self.nul > 0 || self.lone_cr > 0 || (self.printable >> 7) < self.nonprintable
    }

    /// Whether the content is text with at least one CR LF.
    #[must_use]
    pub fn is_text_with_crlf(&self) -> bool {
        self.crlf > 0 && !self.is_binary()
    }

    /// The description `git ls-files --eol` shows: `-text`, `lf`, `crlf`,
    /// `mixed` or `none`.
    #[must_use]
    pub fn describe(&self) -> &'static str {
        if self.is_binary() {
            "-text"
        } else {
            match (self.lone_lf > 0, self.crlf > 0) {
                (true, true) => "mixed",
                (true, false) => "lf",
                (false, true) => "crlf",
                (false, false) => "none",
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_matches_scan() {
        let mut seed = 0x1234_5678_u32;
        let mut next = || {
            seed ^= seed << 13;
            seed ^= seed >> 17;
            seed ^= seed << 5;
            seed
        };
        for len in 0..300 {
            for alphabet in [
                &b"ab\n"[..],
                b"a\n\0\x01\x7f\t",
                b"x\n\x1a\x1b\x08\x0c",
                b"\r\n a",
            ] {
                let d: Vec<u8> = (0..len)
                    .map(|_| alphabet[next() as usize % alphabet.len()])
                    .collect();
                let end = if d.last() == Some(&0x1a) {
                    d.len() - 1
                } else {
                    d.len()
                };
                assert_eq!(Stats::new(&d), Stats::scan(&d, end), "{d:?}");
            }
        }
    }

    #[test]
    fn counts() {
        let s = Stats::new(b"a\r\nb\nc\rd\0");
        assert_eq!((s.crlf, s.lone_lf, s.lone_cr, s.nul), (1, 1, 1, 1));
        assert!(s.is_binary());
    }

    #[test]
    fn describe() {
        assert_eq!(Stats::new(b"").describe(), "none");
        assert_eq!(Stats::new(b"a\nb\n").describe(), "lf");
        assert_eq!(Stats::new(b"a\r\nb\r\n").describe(), "crlf");
        assert_eq!(Stats::new(b"a\r\nb\n").describe(), "mixed");
        assert_eq!(Stats::new(b"a\rb\n").describe(), "-text");
        assert_eq!(Stats::new(b"a\r").describe(), "-text");
    }

    #[test]
    fn threshold() {
        let mut d = vec![b'A'; 127];
        d.push(1);
        assert!(Stats::new(&d).is_binary());
        d.insert(0, b'A');
        assert!(!Stats::new(&d).is_binary());
    }

    #[test]
    fn eof_mark() {
        let mut d = vec![b'A'; 127];
        d.push(0x1a);
        assert!(!Stats::new(&d).is_binary());
        d.insert(0, 0x1a);
        assert!(Stats::new(&d).is_binary());
        assert_eq!(Stats::new(b"a\r\nb\x1a").describe(), "crlf");
    }
}
