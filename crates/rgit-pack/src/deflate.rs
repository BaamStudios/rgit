// SPDX-License-Identifier: MIT

//! Deflating the way git feeds zlib. The compressed bytes depend on how
//! the input is handed over (in one piece with the end asked for at once,
//! or in pieces and the end asked for last), so objects that should come
//! out byte for byte as git writes them are fed in git's pattern.

use std::io::{self, Write};

use flate2::{Compress, Compression, FlushCompress, Status};

/// A zlib stream written to `W` through an output buffer of fixed size.
///
/// With `carry` the buffer is written out only when it is full or the
/// stream has ended, and what the caller put in front of the stream (the
/// entry header of a pack) is part of the first buffer; without it, what
/// a call produced is written out at once.
pub struct Deflater {
    z: Compress,
    out: Vec<u8>,
    filled: usize,
    carry: bool,
}

impl Deflater {
    /// A stream at `level` whose output is drained through a buffer of
    /// `buffer` bytes, written out after each call.
    pub fn new(level: Compression, buffer: usize) -> Deflater {
        Deflater {
            z: Compress::new(level, true),
            out: vec![0; buffer.max(16)],
            filled: 0,
            carry: false,
        }
    }

    /// A stream whose buffer of `buffer` bytes starts with `head` and is
    /// written out when full (as git writes a streamed pack entry).
    pub fn carrying(level: Compression, buffer: usize, head: &[u8]) -> Deflater {
        let mut out = vec![0; buffer.max(head.len() + 16)];
        out[..head.len()].copy_from_slice(head);
        Deflater {
            z: Compress::new(level, true),
            out,
            filled: head.len(),
            carry: true,
        }
    }

    fn run<W: Write + ?Sized>(
        &mut self,
        mut input: &[u8],
        flush: FlushCompress,
        w: &mut W,
    ) -> io::Result<()> {
        loop {
            let (before_in, before_out) = (self.z.total_in(), self.z.total_out());
            let status = self
                .z
                .compress(input, &mut self.out[self.filled..], flush)
                .map_err(io::Error::other)?;
            let used = (self.z.total_in() - before_in) as usize;
            let made = (self.z.total_out() - before_out) as usize;
            input = &input[used..];
            self.filled += made;
            let ended = status == Status::StreamEnd;
            let full = self.filled == self.out.len();
            if !self.carry || full || ended {
                w.write_all(&self.out[..self.filled])?;
                self.filled = 0;
            }
            if ended {
                return Ok(());
            }
            if flush == FlushCompress::None {
                // Done once the input is taken (and, when what a call
                // produces is written at once, the buffer was not filled).
                if input.is_empty() && (self.carry || !full) {
                    return Ok(());
                }
            }
            if used == 0 && made == 0 {
                return Err(io::Error::other("deflate made no progress"));
            }
        }
    }

    /// Give `input` to the stream without a flush.
    pub fn feed<W: Write + ?Sized>(&mut self, input: &[u8], w: &mut W) -> io::Result<()> {
        self.run(input, FlushCompress::None, w)
    }

    /// Give the last `input` (may be empty) and end the stream.
    pub fn finish<W: Write + ?Sized>(&mut self, input: &[u8], w: &mut W) -> io::Result<()> {
        self.run(input, FlushCompress::Finish, w)
    }
}

/// Deflate `data` onto `out` in one call, as git does for an object it
/// holds in memory: all the input at once, the end asked for at the first
/// call, room for the longest output zlib can give.
pub fn deflate_once(data: &[u8], level: Compression, out: &mut Vec<u8>) -> io::Result<()> {
    let bound = data.len() + (data.len() >> 12) + (data.len() >> 14) + (data.len() >> 25) + 13;
    out.reserve(bound);
    let mut z = Compress::new(level, true);
    loop {
        let done = z.total_in() as usize;
        match z
            .compress_vec(&data[done..], out, FlushCompress::Finish)
            .map_err(io::Error::other)?
        {
            Status::StreamEnd => return Ok(()),
            _ => out.reserve(bound.max(4096)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::ZlibDecoder;
    use std::io::Read;

    fn data(n: usize) -> Vec<u8> {
        (0..n).map(|i| ((i * 7 + i / 13) % 251) as u8).collect()
    }

    #[test]
    fn patterns_round_trip() {
        for n in [0usize, 1, 100, 5000, 70_000, 300_000] {
            let d = data(n);
            let mut whole = Vec::new();
            deflate_once(&d, Compression::default(), &mut whole).unwrap();
            let mut piecewise = Vec::new();
            let mut z = Deflater::new(Compression::default(), 4096);
            z.feed(b"blob header\0", &mut piecewise).unwrap();
            for c in d.chunks(8192) {
                z.feed(c, &mut piecewise).unwrap();
            }
            z.finish(&[], &mut piecewise).unwrap();
            let mut one = Vec::new();
            let mut z = Deflater::new(Compression::default(), 4096);
            z.feed(b"blob header\0", &mut one).unwrap();
            z.finish(&d, &mut one).unwrap();
            let mut expect = b"blob header\0".to_vec();
            expect.extend_from_slice(&d);
            for out in [&piecewise, &one] {
                let mut back = Vec::new();
                ZlibDecoder::new(&out[..]).read_to_end(&mut back).unwrap();
                assert_eq!(back, expect, "{n}");
            }
            let mut back = Vec::new();
            ZlibDecoder::new(&whole[..]).read_to_end(&mut back).unwrap();
            assert_eq!(back, d);
        }
    }
}
