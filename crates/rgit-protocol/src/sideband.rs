// SPDX-License-Identifier: MIT
//! Sideband multiplexing (`side-band`, `side-band-64k`,
//! `Documentation/gitprotocol-pack.adoc`, "Packfile Data").
//!
//! Each packet starts with a channel byte: 1 = data, 2 = progress (printed
//! on stderr), 3 = fatal error.
//!
//! Progress output, as observed from git 2.56.0:
//! - channel 2 data is cut into lines at every `\n` and `\r`; a piece
//!   without terminator is kept until the next channel 2 packet, so lines
//!   split over packets are reassembled;
//! - every line is written as `remote: <line><terminator>`;
//! - when stderr is a terminal and `TERM` is set and not `dumb`, each line
//!   is preceded by `ESC [ K` (erase to end of line);
//! - otherwise a non-empty, terminated line gets eight spaces before its
//!   terminator, to cover the rest of a longer line it overwrites;
//! - an unterminated piece left at the end of the stream, or before a
//!   channel 3 message, is written with `\n` (and without the spaces);
//! - channel 3 is written as `remote: <msg>\n` (`msg` verbatim, so a
//!   message ending in LF gives an empty line) and ends the stream with an
//!   error;
//! - an empty packet is `protocol error: missing sideband designator`, an
//!   unknown channel `protocol error: bad band #<n>`, end of input
//!   `unexpected disconnect while reading sideband packet` (git prefixes
//!   these with the program name, e.g. `fetch-pack: `).
//!
//! With [`Progress::remote_colors`] (`color.remote`), a line that starts with
//! `error`, `warning`, `hint` or `success` (in any case, after spaces, as
//! a whole word) gets that word coloured.

use std::ffi::OsStr;
use std::io::{self, IsTerminal, Read, Write};

use crate::error::{Error, Result};
use crate::messages::{ANSI_CLEAR_LINE, REMOTE_PREFIX, SPACES_SUFFIX};
use crate::pktline::{Packet, Reader, Writer};
use rgit_progress::callback::Progress as RemoteProgress;

/// The escape sequences for the keywords of remote messages
/// (`color.remote.<slot>`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteColors {
    /// `color.remote.error`.
    pub error: Vec<u8>,
    /// `color.remote.warning`.
    pub warning: Vec<u8>,
    /// `color.remote.hint`.
    pub hint: Vec<u8>,
    /// `color.remote.success`.
    pub success: Vec<u8>,
}

impl Default for RemoteColors {
    /// git's defaults: bold red, bold yellow, yellow, bold green.
    fn default() -> Self {
        RemoteColors {
            error: b"\x1b[1;31m".to_vec(),
            warning: b"\x1b[1;33m".to_vec(),
            hint: b"\x1b[33m".to_vec(),
            success: b"\x1b[1;32m".to_vec(),
        }
    }
}

/// `sideband.allowControlCharacters`: ANSI colour sequences.
pub const ALLOW_COLOR: u8 = 1;
/// Sequences that move the cursor.
pub const ALLOW_CURSOR: u8 = 2;
/// Sequences that erase characters.
pub const ALLOW_ERASE: u8 = 4;
/// Every control character.
pub const ALLOW_ALL: u8 = 8;

/// `text` with the control characters that are not allowed made visible.
fn mask_controls(text: &[u8], allowed: u8) -> std::borrow::Cow<'_, [u8]> {
    let is_ctl = |b: u8| (b < 0x20 && b != b'\t') || b == 0x7f;
    if allowed & ALLOW_ALL != 0 || !text.iter().any(|&b| is_ctl(b)) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = Vec::with_capacity(text.len() + 8);
    let mut i = 0;
    while i < text.len() {
        let b = text[i];
        if b == 0x1b && text.get(i + 1) == Some(&b'[') {
            // A CSI sequence: parameters, then the final byte.
            let mut j = i + 2;
            while j < text.len() && matches!(text[j], b'0'..=b'9' | b';') {
                j += 1;
            }
            if let Some(&last) = text.get(j) {
                let kind = match last {
                    b'm' => ALLOW_COLOR,
                    b'K' | b'J' => ALLOW_ERASE,
                    b'A'..=b'H' => ALLOW_CURSOR,
                    _ => 0,
                };
                if kind != 0 && allowed & kind != 0 {
                    out.extend_from_slice(&text[i..=j]);
                    i = j + 1;
                    continue;
                }
            }
        }
        if is_ctl(b) {
            out.push(b'^');
            out.push(if b == 0x7f { b'?' } else { b + 0x40 });
        } else {
            out.push(b);
        }
        i += 1;
    }
    std::borrow::Cow::Owned(out)
}

/// `text` with a leading keyword coloured, if there is one.
fn colorize(text: &[u8], colors: &RemoteColors) -> Option<Vec<u8>> {
    let start = text.iter().position(|b| !b.is_ascii_whitespace())?;
    let rest = &text[start..];
    for (word, color) in [
        (&b"error"[..], &colors.error),
        (b"warning", &colors.warning),
        (b"hint", &colors.hint),
        (b"success", &colors.success),
    ] {
        let Some(head) = rest.get(..word.len()) else {
            continue;
        };
        if !head.eq_ignore_ascii_case(word)
            || rest.get(word.len()).is_some_and(u8::is_ascii_alphanumeric)
        {
            continue;
        }
        let mut out = Vec::with_capacity(text.len() + 16);
        out.extend_from_slice(&text[..start]);
        out.extend_from_slice(color);
        out.extend_from_slice(head);
        out.extend_from_slice(b"\x1b[m");
        out.extend_from_slice(&rest[word.len()..]);
        return Some(out);
    }
    None
}

/// Channel number of pack data.
pub const BAND_DATA: u8 = 1;
/// Channel number of progress messages.
pub const BAND_PROGRESS: u8 = 2;
/// Channel number of fatal errors.
pub const BAND_ERROR: u8 = 3;

/// How progress lines are decorated.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProgressStyle {
    /// `ESC [ K` before each line (terminal).
    Ansi,
    /// Eight spaces after each non-empty terminated line.
    Spaces,
}

impl ProgressStyle {
    /// Style for the given terminal state and `TERM` value.
    pub fn for_terminal(is_terminal: bool, term: Option<&OsStr>) -> ProgressStyle {
        match term {
            Some(t) if is_terminal && t != "dumb" => ProgressStyle::Ansi,
            _ => ProgressStyle::Spaces,
        }
    }

    /// Style for this process's stderr and `TERM`.
    pub fn detect() -> ProgressStyle {
        ProgressStyle::for_terminal(
            io::stderr().is_terminal(),
            std::env::var_os("TERM").as_deref(),
        )
    }
}

/// Writes remote progress (channel 2) and errors (channel 3) the way git
/// shows them.
///
/// This is the command line's rendering of the remote's messages; the
/// protocol code itself only hands them to a
/// [`callback::Progress`](rgit_progress::callback::Progress), which this
/// type implements for any `W`.
#[derive(Debug)]
pub struct Progress<W> {
    out: W,
    style: ProgressStyle,
    pending: Vec<u8>,
    colors: Option<RemoteColors>,
    allowed: u8,
}

impl Progress<io::Stderr> {
    /// Progress on stderr with the detected style (for the command line:
    /// it looks at the process's standard error and `TERM`).
    pub fn stderr() -> Progress<io::Stderr> {
        Progress::new(io::stderr(), ProgressStyle::detect())
    }
}

impl<W: Write> Progress<W> {
    /// Progress written to `out`.
    pub fn new(out: W, style: ProgressStyle) -> Progress<W> {
        Progress {
            out,
            style,
            pending: Vec::new(),
            colors: None,
            allowed: ALLOW_COLOR,
        }
    }

    /// Colour the keywords of remote messages with `colors`
    /// (`color.remote`); `None`, the default, leaves them alone.
    ///
    /// ```
    /// use rgit_protocol::sideband::{Progress, ProgressStyle, RemoteColors};
    /// let mut p = Progress::new(Vec::new(), ProgressStyle::Spaces)
    ///     .remote_colors(Some(RemoteColors::default()));
    /// p.feed(b"error: no\n").unwrap();
    /// assert!(p.into_inner().starts_with(b"remote: \x1b[1;31merror\x1b[m"));
    /// ```
    #[must_use]
    pub fn remote_colors(mut self, colors: Option<RemoteColors>) -> Progress<W> {
        self.colors = colors;
        self
    }

    /// Which control characters of remote messages are written as they
    /// are (`sideband.allowControlCharacters`, a set of `ALLOW_*`; the
    /// default is [`ALLOW_COLOR`]). The others are shown in caret
    /// notation (`^G`, `^[`).
    ///
    /// ```
    /// use rgit_protocol::sideband::{ALLOW_COLOR, Progress, ProgressStyle};
    /// let mut p = Progress::new(Vec::new(), ProgressStyle::Spaces).allowed_controls(ALLOW_COLOR);
    /// p.feed(b"bell\x07\n").unwrap();
    /// assert!(p.into_inner().starts_with(b"remote: bell^G"));
    /// ```
    #[must_use]
    pub fn allowed_controls(mut self, allowed: u8) -> Progress<W> {
        self.allowed = allowed;
        self
    }

    /// The output.
    pub fn into_inner(self) -> W {
        self.out
    }

    /// The output.
    pub fn get_mut(&mut self) -> &mut W {
        &mut self.out
    }

    fn line(&self, out: &mut Vec<u8>, text: &[u8], term: Option<u8>) {
        if self.style == ProgressStyle::Ansi {
            out.extend_from_slice(ANSI_CLEAR_LINE);
        }
        out.extend_from_slice(REMOTE_PREFIX);
        let text = &*mask_controls(text, self.allowed);
        let colored = self.colors.as_ref().and_then(|c| colorize(text, c));
        out.extend_from_slice(colored.as_deref().unwrap_or(text));
        if self.style == ProgressStyle::Spaces && term.is_some() && !text.is_empty() {
            out.extend_from_slice(SPACES_SUFFIX);
        }
        out.push(term.unwrap_or(b'\n'));
    }

    /// Feed the payload of one channel 2 packet (without the channel byte).
    pub fn feed(&mut self, data: &[u8]) -> io::Result<()> {
        self.pending.extend_from_slice(data);
        let mut out = Vec::new();
        let mut start = 0;
        while let Some(i) = self.pending[start..]
            .iter()
            .position(|&b| b == b'\n' || b == b'\r')
        {
            let end = start + i;
            self.line(&mut out, &self.pending[start..end], Some(self.pending[end]));
            start = end + 1;
        }
        self.pending.drain(..start);
        self.write(&out)
    }

    /// Write an unterminated piece left from earlier packets, if any.
    pub fn finish(&mut self) -> io::Result<()> {
        if self.pending.is_empty() {
            return Ok(());
        }
        let mut out = Vec::new();
        self.line(&mut out, &self.pending, None);
        self.pending.clear();
        self.write(&out)
    }

    /// Write a channel 3 message.
    pub fn remote_error(&mut self, msg: &[u8]) -> io::Result<()> {
        self.finish()?;
        // The server's text, like that of channel 2: what moves the
        // cursor or names the window is shown, not done.
        let mut out = REMOTE_PREFIX.to_vec();
        for (i, line) in msg.split(|&b| b == b'\n').enumerate() {
            if i > 0 {
                out.push(b'\n');
            }
            out.extend_from_slice(&mask_controls(line, self.allowed));
        }
        out.push(b'\n');
        self.write(&out)
    }

    fn write(&mut self, buf: &[u8]) -> io::Result<()> {
        if buf.is_empty() {
            return Ok(());
        }
        self.out.write_all(buf)?;
        self.out.flush()
    }
}

/// The remote's messages as git shows them: [`Progress::feed`],
/// [`Progress::finish`] and [`Progress::remote_error`]. A failed write is
/// dropped (a callback has no way to fail the operation).
impl<W: Write + Send> rgit_progress::callback::Progress for Progress<W> {
    fn remote_message(&mut self, text: &[u8]) {
        let _ = self.feed(text);
    }

    fn remote_end(&mut self) {
        let _ = Progress::finish(self);
    }

    fn remote_error(&mut self, text: &[u8]) {
        let _ = Progress::remote_error(self, text);
    }
}

/// What one sideband packet carried.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Band<'a> {
    /// Channel 1.
    Data(&'a [u8]),
    /// Channel 2.
    Progress(&'a [u8]),
    /// Channel 3.
    Error(&'a [u8]),
}

/// Split a sideband packet payload into channel and data.
pub fn demux(payload: &[u8]) -> Result<Band<'_>> {
    match payload.split_first() {
        None => Err(Error::MissingBand),
        Some((&BAND_DATA, rest)) => Ok(Band::Data(rest)),
        Some((&BAND_PROGRESS, rest)) => Ok(Band::Progress(rest)),
        Some((&BAND_ERROR, rest)) => Ok(Band::Error(rest)),
        Some((&b, _)) => Err(Error::BadBand(b)),
    }
}

/// Reads channel 1 data from a sideband stream, handing the remote's
/// messages to a [`callback::Progress`](rgit_progress::callback::Progress)
/// (for the command line: a [`Progress`]). The stream ends at a flush packet (or any other special
/// packet). Implements [`Read`]; protocol errors surface as
/// [`io::Error`]s wrapping [`Error`] (see [`SidebandReader::take_error`]).
#[derive(Debug)]
pub struct SidebandReader<R, P> {
    reader: Reader<R>,
    progress: P,
    buf: Vec<u8>,
    pos: usize,
    done: bool,
    error: Option<Error>,
}

impl<R: Read, P: RemoteProgress> SidebandReader<R, P> {
    /// Demultiplex the packets of `reader`. The reader's trace name becomes
    /// `sideband` (as in git), LF chomping and `ERR` detection are turned
    /// off.
    pub fn new(mut reader: Reader<R>, progress: P) -> SidebandReader<R, P> {
        reader.chomp_newline(false).err_packets(false);
        reader.tracer_mut().set_name("sideband");
        SidebandReader {
            reader,
            progress,
            buf: Vec::new(),
            pos: 0,
            done: false,
            error: None,
        }
    }

    /// The next piece of channel 1 data; `None` at the end of the stream.
    pub fn next_data(&mut self) -> Result<Option<&[u8]>> {
        loop {
            if self.done {
                return Ok(None);
            }
            let packet = match self.reader.read_or_eof() {
                Ok(Some(p)) => p,
                Ok(None) | Err(Error::HungUp) => {
                    self.done = true;
                    self.progress.remote_end();
                    return Err(Error::SidebandDisconnect);
                }
                Err(e) => {
                    self.done = true;
                    return Err(e);
                }
            };
            let Packet::Data(payload) = packet else {
                self.done = true;
                self.progress.remote_end();
                return Ok(None);
            };
            match demux(payload) {
                Ok(Band::Data(d)) => {
                    if d.is_empty() {
                        continue;
                    }
                    self.buf.clear();
                    self.buf.extend_from_slice(d);
                    return Ok(Some(&self.buf));
                }
                Ok(Band::Progress(p)) => self.progress.remote_message(p),
                Ok(Band::Error(m)) => {
                    self.done = true;
                    let msg = m.to_vec();
                    self.progress.remote_end();
                    self.progress.remote_error(&msg);
                    let text = String::from_utf8_lossy(&msg);
                    let text = text.strip_suffix('\n').unwrap_or(&text);
                    return Err(Error::SidebandFatal(text.to_owned()));
                }
                Err(e) => {
                    self.done = true;
                    self.progress.remote_end();
                    return Err(e);
                }
            }
        }
    }

    /// The protocol error behind the last `io::Error` returned by
    /// [`Read::read`], if any.
    pub fn take_error(&mut self) -> Option<Error> {
        self.error.take()
    }

    /// The packet reader and the progress callback.
    pub fn into_parts(self) -> (Reader<R>, P) {
        (self.reader, self.progress)
    }
}

impl<R: Read, P: RemoteProgress> Read for SidebandReader<R, P> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.pos >= self.buf.len() {
            self.pos = 0;
            self.buf.clear();
            match self.next_data() {
                Ok(Some(_)) => {}
                Ok(None) => return Ok(0),
                Err(Error::Io(e)) => return Err(e),
                Err(e) => {
                    let io = io::Error::other(e.to_string());
                    self.error = Some(e);
                    return Err(io);
                }
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Sideband variant negotiated with the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SidebandMode {
    /// `side-band`: pkt-lines of at most 1000 bytes.
    Small,
    /// `side-band-64k`: pkt-lines of at most 65520 bytes.
    Large,
}

impl SidebandMode {
    /// Data bytes per packet, excluding length and channel byte.
    pub fn max_data(self) -> usize {
        match self {
            SidebandMode::Small => 1000 - 4 - 1,
            SidebandMode::Large => crate::pktline::MAX_DATA_LEN - 1,
        }
    }
}

/// Send `data` on `band`, split into as many packets as needed. Empty data
/// sends nothing.
pub fn send<W: Write>(
    writer: &mut Writer<W>,
    mode: SidebandMode,
    band: u8,
    data: &[u8],
) -> Result<()> {
    let mut pkt = Vec::with_capacity(mode.max_data().min(data.len()) + 1);
    for chunk in data.chunks(mode.max_data()) {
        pkt.clear();
        pkt.push(band);
        pkt.extend_from_slice(chunk);
        writer.write_data(&pkt)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::pktline::encode;

    fn progress(style: ProgressStyle, packets: &[&[u8]]) -> Vec<u8> {
        let mut p = Progress::new(Vec::new(), style);
        for d in packets {
            p.feed(d).unwrap();
        }
        p.finish().unwrap();
        p.into_inner()
    }

    #[test]
    fn style_detection() {
        let cases = [
            (true, Some("xterm"), ProgressStyle::Ansi),
            (false, Some("xterm"), ProgressStyle::Spaces),
            (true, Some("dumb"), ProgressStyle::Spaces),
            (true, None, ProgressStyle::Spaces),
        ];
        for (tty, term, want) in cases {
            let got = ProgressStyle::for_terminal(tty, term.map(OsStr::new));
            assert_eq!(got, want, "tty {tty}, TERM {term:?}");
        }
    }

    // Expected bytes observed from git 2.56.0 (non-terminal stderr).
    #[test]
    fn spaces_style() {
        let out = progress(
            ProgressStyle::Spaces,
            &[
                b"Foo.\n", b"Hel", b"lo\n", b"a\rb\n", b"\n", b"x\r\n", b"\r", b"tail",
            ],
        );
        assert_eq!(
            out,
            b"remote: Foo.        \nremote: Hello        \n\
              remote: a        \rremote: b        \nremote: \n\
              remote: x        \rremote: \nremote: \rremote: tail\n"
        );
    }

    // Expected bytes observed from git 2.56.0 on a pty with TERM=xterm.
    #[test]
    fn ansi_style() {
        let out = progress(ProgressStyle::Ansi, &[b"a\rb\n\n", b"tail"]);
        assert_eq!(
            out,
            b"\x1b[Kremote: a\r\x1b[Kremote: b\n\x1b[Kremote: \n\x1b[Kremote: tail\n"
        );
    }

    #[test]
    fn multiple_lines_in_one_packet() {
        let out = progress(ProgressStyle::Spaces, &[b"one\ntwo\nthr", b"ee\n"]);
        assert_eq!(
            out,
            b"remote: one        \nremote: two        \nremote: three        \n"
        );
    }

    fn stream(packets: &[&[u8]]) -> Vec<u8> {
        let mut s = Vec::new();
        for p in packets {
            if p.is_empty() {
                s.extend_from_slice(b"0000");
            } else {
                s.extend(encode(p).unwrap());
            }
        }
        s
    }

    fn run(input: &[u8]) -> (Vec<u8>, Vec<u8>, Option<Error>) {
        let reader = Reader::new(input, "test");
        let mut sb = SidebandReader::new(reader, Progress::new(Vec::new(), ProgressStyle::Spaces));
        let mut data = Vec::new();
        let err = loop {
            match sb.next_data() {
                Ok(Some(d)) => data.extend_from_slice(d),
                Ok(None) => break None,
                Err(e) => break Some(e),
            }
        };
        let (_, p) = sb.into_parts();
        (data, p.into_inner(), err)
    }

    #[test]
    fn demultiplex() {
        let input = stream(&[
            b"\x02Foo.\n",
            b"\x01PACK",
            b"\x02Hel",
            b"\x01data",
            b"\x02lo",
            b"",
        ]);
        let (data, err, e) = run(&input);
        assert_eq!(data, b"PACKdata");
        assert_eq!(err, b"remote: Foo.        \nremote: Hello\n");
        assert!(e.is_none());
    }

    #[test]
    fn channel_three() {
        // Observed: "remote: part\nremote: boom\n" and "remote: boom\n\n".
        let (_, err, e) = run(&stream(&[b"\x02part", b"\x03boom"]));
        assert_eq!(err, b"remote: part\nremote: boom\n");
        assert_eq!(e.unwrap().to_string(), "remote error: boom");
        let (_, err, _) = run(&stream(&[b"\x02progress\n", b"\x03boom\n"]));
        assert_eq!(err, b"remote: progress        \nremote: boom\n\n");
    }

    #[test]
    fn protocol_errors() {
        let (_, _, e) = run(b"0004");
        assert_eq!(
            e.unwrap().to_string(),
            "protocol error: missing sideband designator"
        );
        let (_, _, e) = run(&stream(&[b"\x05huh\n"]));
        assert_eq!(e.unwrap().to_string(), "protocol error: bad band #5");
        for input in [&b"1234"[..], b"0010\x02ab", b"00", b""] {
            let (_, _, e) = run(input);
            assert_eq!(
                e.unwrap().to_string(),
                "unexpected disconnect while reading sideband packet",
                "{input:?}"
            );
        }
    }

    #[test]
    fn read_impl() {
        let input = stream(&[b"\x01abc", b"\x02x\n", b"\x01def", b""]);
        let reader = Reader::new(&input[..], "test");
        let mut sb = SidebandReader::new(reader, Progress::new(Vec::new(), ProgressStyle::Spaces));
        let mut data = Vec::new();
        sb.read_to_end(&mut data).unwrap();
        assert_eq!(data, b"abcdef");
        let input = stream(&[b"\x03no"]);
        let mut sb = SidebandReader::new(
            Reader::new(&input[..], "test"),
            Progress::new(Vec::new(), ProgressStyle::Spaces),
        );
        assert!(sb.read_to_end(&mut Vec::new()).is_err());
        assert!(matches!(sb.take_error(), Some(Error::SidebandFatal(_))));
    }

    #[test]
    fn send_splits() {
        let mut w = Writer::new(Vec::new(), "test");
        let data = vec![7u8; 2000];
        send(&mut w, SidebandMode::Small, BAND_DATA, &data).unwrap();
        send(&mut w, SidebandMode::Large, BAND_PROGRESS, b"hi\n").unwrap();
        let bytes = w.into_inner();
        let mut r = Reader::new(&bytes[..], "test");
        r.chomp_newline(false);
        let mut lens = Vec::new();
        while let Some(p) = r.read_or_eof().unwrap() {
            lens.push(p.data().unwrap().len());
        }
        assert_eq!(lens, vec![996, 996, 11, 4]);
    }

    #[test]
    fn masking() {
        let m = |t: &[u8], a| mask_controls(t, a).into_owned();
        let t = b"e: \x1b[31mred\x1b[m\x1b[Gx\x1b[K\x07\x1b?25l";
        assert_eq!(m(t, ALLOW_COLOR), b"e: \x1b[31mred\x1b[m^[[Gx^[[K^G^[?25l");
        assert_eq!(m(t, 0), b"e: ^[[31mred^[[m^[[Gx^[[K^G^[?25l");
        assert_eq!(m(t, ALLOW_ALL), t);
        assert_eq!(
            m(t, ALLOW_COLOR | ALLOW_CURSOR | ALLOW_ERASE),
            b"e: \x1b[31mred\x1b[m\x1b[Gx\x1b[K^G^[?25l"
        );
    }

    #[test]
    fn keywords() {
        let c = RemoteColors::default();
        assert_eq!(
            colorize(b"  ERROR: x", &c).unwrap(),
            b"  \x1b[1;31mERROR\x1b[m: x".to_vec()
        );
        assert_eq!(
            colorize(b"SUCCESS", &c).unwrap(),
            b"\x1b[1;32mSUCCESS\x1b[m".to_vec()
        );
        assert!(colorize(b"hinting: no", &c).is_none());
        assert!(colorize(b"prefixerror: no", &c).is_none());
        assert!(colorize(b"Err", &c).is_none());
        assert!(colorize(b"    ", &c).is_none());
    }

    // A channel 3 message is the server's text like channel 2: control
    // characters are shown, not sent to the terminal (bytes as git 2.56
    // prints them).
    #[test]
    fn remote_error_masks_controls() {
        let mut p = Progress::new(Vec::new(), ProgressStyle::Spaces);
        p.remote_error(b"\x1b[31mRED\x1b[0m \x1b]0;TITLE\x07 \x1b[2J\x08 cr\rOVER\n")
            .unwrap();
        assert_eq!(
            p.into_inner(),
            b"remote: \x1b[31mRED\x1b[0m ^[]0;TITLE^G ^[[2J^H cr^MOVER\n\n"
        );
        let mut p = Progress::new(Vec::new(), ProgressStyle::Spaces);
        p.remote_error(b"plain\ttext").unwrap();
        assert_eq!(p.into_inner(), b"remote: plain\ttext\n");
    }
}
