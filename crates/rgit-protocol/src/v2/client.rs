// SPDX-License-Identifier: MIT
//! The client side of protocol v2 (`Documentation/gitprotocol-v2.adoc`):
//! capability advertisement, `ls-refs` and `fetch`.
//!
//! [`Client`] works on a [`Duplex`] connection, the same request/response
//! contract as `rgit_transport::Connection`: the advertisement is readable
//! first; the client writes one complete request and calls
//! [`Duplex::end_request`], then reads the response. On a stateful
//! connection (`file://`, `ssh://`, `git://`) everything goes to one
//! long-running `upload-pack`; on a stateless one (smart HTTP) every
//! request is answered separately. [`Pipe`] makes a connection from two
//! streams. The client behaves the same in both modes, because every v2
//! command is self-contained; the differences are:
//!
//! - stateless: a `# service=git-upload-pack` header before the
//!   advertisement is skipped, response-end packets (`0002`) in front of a
//!   response are skipped, and [`Client::close`] sends nothing;
//! - stateful: [`Client::close`] sends a flush packet to end the session.
//!
//! What is sent, as observed from git 2.56.0:
//!
//! - every request starts with `command=<name>`, then `agent=<ours>` if the
//!   server advertised `agent`, `object-format=<the server's>` if it
//!   advertised `object-format`, one `server-option=<opt>` per server
//!   option if it advertised `server-option`, and a delimiter packet;
//! - `ls-refs` arguments: `peel`, `symrefs`, `unborn` (only if the server
//!   advertised `ls-refs=unborn`), `ref-prefix <p>`...;
//! - `fetch` arguments: `thin-pack`, `no-progress`, `include-tag`,
//!   `ofs-delta`, `shallow <oid>`..., `deepen <n>`, `deepen-relative`,
//!   `deepen-since <t>`, `deepen-not <rev>`..., `filter <spec>` (only if
//!   the server advertised `fetch=... filter`), `want <oid>`...,
//!   `have <oid>`..., `done`;
//! - negotiation: the first request carries up to 16 new `have` lines, each
//!   further request twice as many up to 16384, then a tenth more each
//!   time. Every request repeats the wants and, first among the haves, all
//!   commits the server has ACKed so far. `done` is added when no new
//!   `have` is left, or when at least one ACK was received and 256 or more
//!   new haves went out since the last ACK of a commit not known to be
//!   common before;
//! - the response to a request without `done` starts with
//!   `acknowledgments` (`NAK`, `ACK <oid>`..., `ready`); after `ready` the
//!   `shallow-info`, `wanted-refs` and `packfile` sections follow in the
//!   same response. The response to `done` starts with those sections
//!   directly. The `packfile` section is a side-band-64k stream.

use std::io::{self, Read, Write};

use rgit_hash::{HashKind, ObjectId};
use rgit_trace::trace2;

use crate::agent;
use crate::capabilities::{Capabilities, ProtocolVersion};
use crate::error::{Error, Result};
use crate::pktline::{Packet, Reader, Writer};
use crate::sideband::{Band, demux};
use rgit_progress::callback::Progress as RemoteProgress;

use super::negotiate::{INITIAL_HAVES, MAX_IN_VAIN, Negotiator, next_have_count};

/// The first line of a smart HTTP advertisement in front of the protocol
/// data.
const SERVICE_HEADER: &[u8] = b"# service=git-upload-pack";

/// A connection to `upload-pack` as the client uses it.
///
/// `rgit_transport::Connection` has the same shape; a transport connection
/// is used through a small wrapper that forwards these calls.
pub trait Duplex: Read + Write {
    /// Whether every request is answered independently (smart HTTP).
    fn is_stateless(&self) -> bool;

    /// The request written so far is complete: stateful connections flush,
    /// stateless ones send it and make its response readable.
    fn end_request(&mut self) -> io::Result<()> {
        self.flush()
    }
}

/// A [`Duplex`] made of a read and a write stream, e.g. the stdout and
/// stdin of an `upload-pack` child process. A request ends with a flush of
/// the write stream.
#[derive(Debug)]
pub struct Pipe<R, W> {
    read: R,
    write: W,
    stateless: bool,
}

impl<R, W> Pipe<R, W> {
    /// Join `read` and `write`.
    pub fn new(read: R, write: W, stateless: bool) -> Pipe<R, W> {
        Pipe {
            read,
            write,
            stateless,
        }
    }

    /// The two streams.
    pub fn into_parts(self) -> (R, W) {
        (self.read, self.write)
    }
}

impl<R: Read, W> Read for Pipe<R, W> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.read.read(buf)
    }
}

impl<R, W: Write> Write for Pipe<R, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.write.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.write.flush()
    }
}

impl<R: Read, W: Write> Duplex for Pipe<R, W> {
    fn is_stateless(&self) -> bool {
        self.stateless
    }
}

/// Arguments of `ls-refs`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LsRefsArgs {
    /// `peel`: report the peeled object of annotated tags.
    pub peel: bool,
    /// `symrefs`: report the target of symbolic refs.
    pub symrefs: bool,
    /// `unborn`: report `HEAD` even if it points to an unborn branch. Only
    /// sent if the server advertises `ls-refs=unborn`.
    pub unborn: bool,
    /// `ref-prefix <prefix>` lines. The server may send other refs too.
    pub ref_prefixes: Vec<String>,
    /// `server-option=<option>` lines (sent only if the server advertises
    /// `server-option`).
    pub server_options: Vec<String>,
}

impl LsRefsArgs {
    /// `peel`, `symrefs` and `unborn`: what `git ls-remote`, `fetch` and
    /// `clone` ask for.
    pub fn standard() -> LsRefsArgs {
        LsRefsArgs {
            peel: true,
            symrefs: true,
            unborn: true,
            ..LsRefsArgs::default()
        }
    }
}

/// One ref of an `ls-refs` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteRef {
    /// The full ref name (`HEAD`, `refs/heads/main`).
    pub name: Vec<u8>,
    /// The object the ref points to; `None` for an unborn `HEAD`.
    pub oid: Option<ObjectId>,
    /// `symref-target:<ref>`.
    pub symref_target: Option<Vec<u8>>,
    /// `peeled:<oid>`.
    pub peeled: Option<ObjectId>,
}

/// One object of an `object-info` response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    /// The object id as the server sent it.
    pub id: String,
    /// `(attribute, value)` pairs in the order of the response; `None`
    /// when the server does not know the object.
    pub values: Option<Vec<(String, String)>>,
}

/// Arguments of `fetch`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchArgs {
    /// `want <oid>` lines, sent in this order (duplicates included).
    pub wants: Vec<ObjectId>,
    /// `want-ref <ref>` lines (servers advertising `ref-in-want`).
    pub want_refs: Vec<String>,
    /// `thin-pack`.
    pub thin_pack: bool,
    /// `no-progress`.
    pub no_progress: bool,
    /// `include-tag`.
    pub include_tag: bool,
    /// `ofs-delta`.
    pub ofs_delta: bool,
    /// `shallow <oid>`: the client's current shallow commits.
    pub shallow: Vec<ObjectId>,
    /// `deepen <depth>`.
    pub deepen: Option<u32>,
    /// `deepen-relative`.
    pub deepen_relative: bool,
    /// `deepen-since <timestamp>`.
    pub deepen_since: Option<i64>,
    /// `deepen-not <rev>` lines.
    pub deepen_not: Vec<String>,
    /// `filter <filter-spec>`; dropped if the server does not advertise the
    /// `filter` feature (see [`Client::supports_filter`]).
    pub filter: Option<String>,
    /// `server-option=<option>` lines (sent only if the server advertises
    /// `server-option`).
    pub server_options: Vec<String>,
    /// The local repository's hash algorithm; if set, it must match the
    /// server's.
    pub local_format: Option<HashKind>,
    /// `sideband-all` (sent only if the server advertises
    /// `fetch=... sideband-all`): every packet of the response is
    /// multiplexed like the pack data, so that progress can arrive during
    /// negotiation.
    pub sideband_all: bool,
    /// `packfile-uris <protocols>` (comma-separated, sent only if the
    /// server advertises `fetch=... packfile-uris`): the server may send
    /// parts of the pack as URIs in a `packfile-uris` section
    /// ([`FetchOutcome::packfile_uris`]).
    pub packfile_uris: Option<String>,
}

impl FetchArgs {
    pub(crate) fn wants_shallow(&self) -> bool {
        !self.shallow.is_empty()
            || self.deepen.is_some()
            || self.deepen_relative
            || self.deepen_since.is_some()
            || !self.deepen_not.is_empty()
    }
}

/// The `shallow-info` section.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ShallowInfo {
    /// `shallow <oid>`: commits whose parents are not sent.
    pub shallow: Vec<ObjectId>,
    /// `unshallow <oid>`: formerly shallow commits whose parents are sent.
    pub unshallow: Vec<ObjectId>,
}

/// What a `fetch` returned besides the pack.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FetchOutcome {
    /// Commits the server ACKed, in the order of their first ACK.
    pub common: Vec<ObjectId>,
    /// The `shallow-info` section, if there was one.
    pub shallow_info: Option<ShallowInfo>,
    /// The `wanted-refs` section: `(oid, refname)`.
    pub wanted_refs: Vec<(ObjectId, Vec<u8>)>,
    /// Number of requests sent.
    pub rounds: usize,
    /// Whether a `packfile` section was received.
    pub packfile: bool,
    /// The `packfile-uris` section: `(pack hash, URI)` of each pack the
    /// client has to download and index in addition to the inline pack.
    pub packfile_uris: Vec<(String, String)>,
}

/// An owned packet, so that the reader can be used again while one is being
/// looked at.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Pkt {
    Flush,
    Delim,
    End,
    Data(Vec<u8>),
}

impl Pkt {
    fn from_packet(p: Packet<'_>) -> Pkt {
        match p {
            Packet::Flush => Pkt::Flush,
            Packet::Delim => Pkt::Delim,
            Packet::ResponseEnd => Pkt::End,
            Packet::Data(d) => Pkt::Data(d.to_vec()),
        }
    }

    fn describe(&self) -> String {
        match self {
            Pkt::Flush => "0000".into(),
            Pkt::Delim => "0001".into(),
            Pkt::End => "0002".into(),
            Pkt::Data(d) => String::from_utf8_lossy(d).into_owned(),
        }
    }
}

/// A protocol v2 client.
#[derive(Debug)]
pub struct Client<C> {
    reader: Reader<C>,
    /// The request being built; sent by `end_request`.
    request: Writer<Vec<u8>>,
    stateless: bool,
    caps: Capabilities,
    format: HashKind,
    agent: String,
    advertise_sid: bool,
    /// The current `fetch` response is multiplexed (`sideband-all`).
    sideband_all: bool,
    /// Progress (sideband 2) met while reading a multiplexed response, not
    /// yet shown.
    pending: Vec<Vec<u8>>,
    /// An error message (sideband 3) met there, not yet shown.
    pending_error: Option<Vec<u8>>,
    /// The `promisor-remote=<names>` line for the next request.
    promisor_reply: Option<String>,
}

impl<C: Duplex> Client<C> {
    /// Read the capability advertisement from `conn`. `name` is the program
    /// name used in packet traces (`fetch`, `clone`, `ls-remote`). A server
    /// that answers with protocol v0 or v1 is an [`Error::NotV2`].
    pub fn connect(conn: C, name: &'static str) -> Result<Self> {
        let stateless = conn.is_stateless();
        let mut reader = Reader::new(conn, name);
        if stateless && matches!(reader.peek()?, Some(Packet::Data(d)) if d == SERVICE_HEADER) {
            reader.read()?;
            match reader.read()? {
                Packet::Flush => {}
                other => return Err(other.unexpected()),
            }
        }
        if reader.peek()?.is_none() {
            return Err(Error::NoAdvertisement);
        }
        let caps = match ProtocolVersion::read(&mut reader)? {
            ProtocolVersion::V2 => Capabilities::read_v2(&mut reader)?,
            ProtocolVersion::V1 => return Err(Error::NotV2(1)),
            ProtocolVersion::V0 => return Err(Error::NotV2(0)),
        };
        Client::with_capabilities(reader, caps)
    }

    /// A client for a connection whose advertisement was already read
    /// through `reader` (its trace name is used for requests too).
    pub fn with_capabilities(reader: Reader<C>, caps: Capabilities) -> Result<Self> {
        let stateless = reader.get_ref().is_stateless();
        let name = reader.tracer().name().to_owned();
        let format = match caps.object_format() {
            None => HashKind::Sha1,
            Some(name) => HashKind::from_name(name)
                .ok_or_else(|| Error::UnknownObjectFormat(name.to_owned()))?,
        };
        Ok(Client {
            reader,
            request: Writer::new(Vec::new(), name),
            stateless,
            caps,
            format,
            agent: agent::agent().to_owned(),
            advertise_sid: false,
            sideband_all: false,
            pending: Vec::new(),
            pending_error: None,
            promisor_reply: None,
        })
    }

    /// Name the advertised promisor remotes the client accepts (encoded
    /// and `;`-separated) in the next request (`promisor-remote`).
    pub fn set_promisor_reply(&mut self, names: Option<String>) {
        self.promisor_reply = names;
    }

    /// The server's capabilities.
    pub fn capabilities(&self) -> &Capabilities {
        &self.caps
    }

    /// The server's hash algorithm (SHA-1 if it advertises none).
    pub fn object_format(&self) -> HashKind {
        self.format
    }

    /// Whether the connection is stateless.
    pub fn is_stateless(&self) -> bool {
        self.stateless
    }

    /// The agent string sent to servers that advertise `agent` (default:
    /// [`agent::agent`]).
    pub fn set_agent(&mut self, agent: impl Into<String>) {
        self.agent = agent.into();
    }

    /// `transfer.advertiseSID`: send this process's session id when the
    /// server advertises `session-id` (off by default).
    pub fn set_advertise_sid(&mut self, on: bool) {
        self.advertise_sid = on;
    }

    /// Whether the server accepts `filter` in `fetch`.
    pub fn supports_filter(&self) -> bool {
        self.caps.has_feature("fetch", "filter")
    }

    /// Whether the server accepts `sideband-all` in `fetch`.
    pub fn supports_sideband_all(&self) -> bool {
        self.caps.has_feature("fetch", "sideband-all")
    }

    /// Whether the server accepts `packfile-uris` in `fetch`.
    pub fn supports_packfile_uris(&self) -> bool {
        self.caps.has_feature("fetch", "packfile-uris")
    }

    /// Whether the server accepts shallow and deepen arguments in `fetch`.
    pub fn supports_shallow(&self) -> bool {
        self.caps.has_feature("fetch", "shallow")
    }

    /// The packet reader over the connection.
    pub fn reader_mut(&mut self) -> &mut Reader<C> {
        &mut self.reader
    }

    /// The connection.
    pub fn into_inner(self) -> C {
        self.reader.into_inner()
    }

    /// End the session: a flush packet on a stateful connection, nothing on
    /// a stateless one. git sends it after `ls-refs` when it does not fetch;
    /// after a `fetch` that received a pack it just closes the connection.
    pub fn close(&mut self) -> Result<()> {
        if !self.stateless {
            self.end_request()?;
        }
        Ok(())
    }

    fn line(&mut self, line: &str) -> Result<()> {
        if line.contains('\n') {
            return Err(Error::BadRequestLine(line.to_owned()));
        }
        self.request.write_line(line)
    }

    /// `command=`, the capability list and the delimiter.
    fn begin(&mut self, command: &'static str, server_options: &[String]) -> Result<()> {
        if !self.caps.contains(command) {
            return Err(Error::CommandNotSupported(command));
        }
        self.line(&format!("command={command}"))?;
        if self.caps.contains("agent") {
            let agent = format!("agent={}", self.agent);
            self.line(&agent)?;
        }
        if let Some(sid) = crate::session_id::capability(&self.caps, self.advertise_sid) {
            self.line(&sid)?;
        }
        if self.caps.contains("object-format") {
            let format = format!("object-format={}", self.format.name());
            self.line(&format)?;
        }
        if let Some(names) = self.promisor_reply.take() {
            self.line(&format!("promisor-remote={names}"))?;
        }
        if self.caps.contains("server-option") {
            for o in server_options {
                self.line(&format!("server-option={o}"))?;
            }
        }
        self.request.delim_pkt()
    }

    /// Finish the request with a flush packet and send it.
    fn end_request(&mut self) -> Result<()> {
        self.request.flush_pkt()?;
        let bytes = std::mem::take(self.request.get_mut());
        let conn = self.reader.get_mut();
        conn.write_all(&bytes)?;
        conn.end_request()?;
        Ok(())
    }

    fn next(&mut self) -> Result<Pkt> {
        loop {
            let pkt = Pkt::from_packet(self.reader.read()?);
            if !self.sideband_all {
                return Ok(pkt);
            }
            // sideband-all: data packets carry a band byte; progress is
            // kept for later, an error ends the response.
            let Pkt::Data(d) = pkt else {
                return Ok(pkt);
            };
            match demux(&d)? {
                Band::Data(line) => {
                    let line = line.strip_suffix(b"\n").unwrap_or(line);
                    return Ok(Pkt::Data(line.to_vec()));
                }
                Band::Progress(p) => self.pending.push(p.to_vec()),
                Band::Error(m) => {
                    self.pending_error = Some(m.to_vec());
                    let text = String::from_utf8_lossy(m);
                    let text = text.strip_suffix('\n').unwrap_or(&text);
                    return Err(Error::SidebandFatal(text.to_owned()));
                }
            }
        }
    }

    /// Show the progress and error messages met in a multiplexed
    /// response.
    fn drain<P: RemoteProgress + ?Sized>(&mut self, progress: &mut P) -> Result<()> {
        for p in std::mem::take(&mut self.pending) {
            progress.remote_message(&p);
        }
        if let Some(m) = self.pending_error.take() {
            progress.remote_end();
            progress.remote_error(&m);
        }
        Ok(())
    }

    /// The first packet of a response; response-end packets left over from
    /// an earlier response are skipped.
    fn first(&mut self) -> Result<Pkt> {
        loop {
            match self.next()? {
                Pkt::End => continue,
                p => return Ok(p),
            }
        }
    }

    fn oid(&self, hex: &[u8]) -> Option<ObjectId> {
        ObjectId::from_hex(self.format, hex).ok()
    }

    /// Run `ls-refs`.
    pub fn ls_refs(&mut self, args: &LsRefsArgs) -> Result<Vec<RemoteRef>> {
        self.begin("ls-refs", &args.server_options)?;
        if args.peel {
            self.line("peel")?;
        }
        if args.symrefs {
            self.line("symrefs")?;
        }
        if args.unborn && self.caps.has_feature("ls-refs", "unborn") {
            self.line("unborn")?;
        }
        for p in &args.ref_prefixes {
            self.line(&format!("ref-prefix {p}"))?;
        }
        self.end_request()?;

        let mut refs = Vec::new();
        let mut pkt = self.first()?;
        loop {
            match pkt {
                Pkt::Flush => return Ok(refs),
                Pkt::Data(line) => refs.push(self.parse_ref(&line)?),
                other => return Err(Error::Unexpected(other.describe())),
            }
            pkt = self.next()?;
        }
    }

    /// Whether the server advertises the `bundle-uri` command.
    pub fn supports_bundle_uri(&self) -> bool {
        self.caps.contains("bundle-uri")
    }

    /// Whether the server offers the `object-info` command.
    pub fn supports_object_info(&self) -> bool {
        self.caps.contains("object-info")
    }

    /// Run `object-info` (`gitprotocol-v2.adoc`) asking for the attributes
    /// `attrs` (`size`, `type`) of `ids`. The answer has one entry per
    /// object line: the id as sent and its values by attribute name;
    /// `None` for an object the server does not know.
    pub fn object_info(&mut self, attrs: &[&str], ids: &[ObjectId]) -> Result<Vec<ObjectInfo>> {
        self.begin("object-info", &[])?;
        for a in attrs {
            self.line(a)?;
        }
        for id in ids {
            self.line(&format!("oid {id}"))?;
        }
        self.end_request()?;
        let mut echoed: Vec<String> = Vec::new();
        let mut out = Vec::new();
        let mut pkt = self.first()?;
        loop {
            match pkt {
                Pkt::Flush => return Ok(out),
                Pkt::Data(line) => {
                    let line = line.strip_suffix(b"\n").unwrap_or(&line);
                    let text = String::from_utf8_lossy(line).into_owned();
                    if out.is_empty() && attrs.contains(&text.as_str()) {
                        echoed.push(text);
                    } else {
                        let (id, rest) = match text.split_once(' ') {
                            Some((id, rest)) => (id.to_owned(), Some(rest)),
                            None => (text.clone(), None),
                        };
                        // `<oid> SP` alone: an object the server lacks.
                        let values = match rest {
                            Some("") => None,
                            Some(rest) => Some(
                                echoed
                                    .iter()
                                    .cloned()
                                    .zip(rest.split(' ').map(str::to_owned))
                                    .collect(),
                            ),
                            None => Some(Vec::new()),
                        };
                        out.push(ObjectInfo { id, values });
                    }
                }
                other => return Err(Error::Unexpected(other.describe())),
            }
            pkt = self.next()?;
        }
    }

    /// Run `bundle-uri` (`gitprotocol-v2.adoc`): the `key=value` lines of
    /// the server's bundle list, as sent.
    pub fn bundle_uri(&mut self) -> Result<Vec<String>> {
        self.begin("bundle-uri", &[])?;
        self.end_request()?;
        let mut lines = Vec::new();
        let mut pkt = self.first()?;
        loop {
            match pkt {
                Pkt::Flush => return Ok(lines),
                Pkt::Data(line) => {
                    let line = line.strip_suffix(b"\n").unwrap_or(&line);
                    lines.push(String::from_utf8_lossy(line).into_owned());
                }
                other => return Err(Error::Unexpected(other.describe())),
            }
            pkt = self.next()?;
        }
    }

    fn parse_ref(&self, line: &[u8]) -> Result<RemoteRef> {
        let bad = || Error::InvalidLsRefs(String::from_utf8_lossy(line).into_owned());
        let mut fields = line.split(|&b| b == b' ');
        let first = fields.next().ok_or_else(bad)?;
        let oid = if first == b"unborn" {
            None
        } else {
            Some(self.oid(first).ok_or_else(bad)?)
        };
        let name = fields.next().filter(|n| !n.is_empty()).ok_or_else(bad)?;
        let mut r = RemoteRef {
            name: name.to_vec(),
            oid,
            symref_target: None,
            peeled: None,
        };
        for attr in fields {
            if let Some(target) = attr.strip_prefix(b"symref-target:") {
                r.symref_target = Some(target.to_vec());
            } else if let Some(hex) = attr.strip_prefix(b"peeled:") {
                r.peeled = Some(self.oid(hex).ok_or_else(bad)?);
            }
            // Unknown attributes are ignored.
        }
        Ok(r)
    }

    /// Run `fetch`: negotiate with `negotiator` and hand the pack data to
    /// `on_pack` in the order received. Remote progress and errors go to
    /// `progress`.
    ///
    /// With no wants nothing is sent. Sideband errors
    /// ([`Error::SidebandDisconnect`] and friends) are prefixed with the
    /// program name by git (`fetch-pack: `); that is up to the caller.
    pub fn fetch<P, F>(
        &mut self,
        args: &FetchArgs,
        negotiator: &mut dyn Negotiator,
        progress: &mut P,
        mut on_pack: F,
    ) -> Result<FetchOutcome>
    where
        P: RemoteProgress + ?Sized,
        F: FnMut(&[u8]) -> io::Result<()>,
    {
        self.sideband_all = args.sideband_all && self.supports_sideband_all();
        // Multiplexed lines keep their LF until the band byte is off.
        self.reader.chomp_newline(!self.sideband_all);
        let result = self.fetch_inner(args, negotiator, progress, &mut on_pack);
        let drained = self.drain(progress);
        self.sideband_all = false;
        self.reader.chomp_newline(true);
        let outcome = result?;
        drained?;
        Ok(outcome)
    }

    fn fetch_inner<P, F>(
        &mut self,
        args: &FetchArgs,
        negotiator: &mut dyn Negotiator,
        progress: &mut P,
        on_pack: &mut F,
    ) -> Result<FetchOutcome>
    where
        P: RemoteProgress + ?Sized,
        F: FnMut(&[u8]) -> io::Result<()>,
    {
        let mut outcome = FetchOutcome::default();
        if let Some(local) = args.local_format {
            if local != self.format {
                return Err(Error::MismatchedAlgorithms {
                    client: local.name(),
                    server: self.format.name(),
                });
            }
        }
        if args.wants.is_empty() && args.want_refs.is_empty() {
            return Ok(outcome);
        }
        if args.wants_shallow() && !self.supports_shallow() {
            return Err(Error::ShallowNotSupported);
        }

        let mut count = INITIAL_HAVES;
        let mut in_vain = 0usize;
        let mut seen_ack = false;
        let mut region = Some(trace2::region("fetch-pack", "negotiation_v2", true));
        let mut end_negotiation = |rounds: usize| {
            if let Some(guard) = region.take() {
                trace2::data_int("negotiation_v2", "total_rounds", rounds as i64, true);
                drop(guard);
            }
        };
        let mut initial = negotiator.initial_haves();
        loop {
            self.write_fetch_args(args)?;
            for id in &outcome.common {
                self.request.write_line(&format!("have {id}"))?;
            }
            for id in std::mem::take(&mut initial) {
                self.request.write_line(&format!("have {id}"))?;
            }
            let mut added = 0;
            while added < count {
                let Some(id) = negotiator.next_have() else {
                    break;
                };
                self.request.write_line(&format!("have {id}"))?;
                added += 1;
            }
            in_vain += added;
            let done = added == 0 || (seen_ack && in_vain >= MAX_IN_VAIN);
            if done {
                self.request.write_line("done")?;
            }
            self.end_request()?;
            outcome.rounds += 1;

            if done {
                end_negotiation(outcome.rounds);
                let first = self.first()?;
                self.read_sections(first, &mut outcome, progress, on_pack)?;
                return Ok(outcome);
            }

            match self.first()? {
                Pkt::Data(d) if d == b"acknowledgments" => {}
                other => {
                    return Err(Error::ExpectedSection("acknowledgments", other.describe()));
                }
            }
            let mut ready = false;
            loop {
                match self.next()? {
                    Pkt::Flush if !ready => break,
                    Pkt::Delim if !ready => return Err(Error::NoSectionsWithoutReady),
                    Pkt::Delim => {
                        end_negotiation(outcome.rounds);
                        let first = self.next()?;
                        self.read_sections(first, &mut outcome, progress, on_pack)?;
                        return Ok(outcome);
                    }
                    Pkt::Data(d) if !ready && d == b"NAK" => {}
                    Pkt::Data(d) if !ready && d == b"ready" => ready = true,
                    Pkt::Data(d) if !ready && d.starts_with(b"ACK ") => {
                        let Some(id) = self.oid(&d[4..]) else {
                            return Err(Error::UnexpectedAckLine(
                                String::from_utf8_lossy(&d).into_owned(),
                            ));
                        };
                        seen_ack = true;
                        if negotiator.ack(&id) {
                            in_vain = 0;
                        }
                        if !outcome.common.contains(&id) {
                            outcome.common.push(id);
                        }
                    }
                    Pkt::Data(d) => {
                        return Err(Error::UnexpectedAckLine(
                            String::from_utf8_lossy(&d).into_owned(),
                        ));
                    }
                    _ if ready => return Err(Error::PackAfterReady),
                    other => return Err(Error::Unexpected(other.describe())),
                }
            }
            count = next_have_count(count);
        }
    }

    /// Whether the server accepts `wait-for-done` in `fetch`.
    pub fn supports_wait_for_done(&self) -> bool {
        self.caps.has_feature("fetch", "wait-for-done")
    }

    /// `fetch --negotiate-only`: rounds of `fetch` requests with
    /// `wait-for-done`, no wants and no `done`, until the negotiator has
    /// no more `have`s (or too many went unacknowledged). Returns the
    /// commits the server acknowledged, in the order of their first ACK.
    /// Check [`Client::supports_wait_for_done`] first.
    pub fn negotiate_only(
        &mut self,
        server_options: &[String],
        negotiator: &mut dyn Negotiator,
    ) -> Result<FetchOutcome> {
        let mut outcome = FetchOutcome::default();
        let mut count = INITIAL_HAVES;
        let mut in_vain = 0usize;
        let mut seen_ack = false;
        let region = trace2::region("fetch-pack", "negotiate_using_fetch", true);
        loop {
            self.begin("fetch", server_options)?;
            self.line("wait-for-done")?;
            for id in &outcome.common {
                self.request.write_line(&format!("have {id}"))?;
            }
            let mut added = 0;
            let mut exhausted = false;
            while added < count {
                let Some(id) = negotiator.next_have() else {
                    exhausted = true;
                    break;
                };
                self.request.write_line(&format!("have {id}"))?;
                added += 1;
            }
            in_vain += added;
            self.end_request()?;
            outcome.rounds += 1;
            match self.first()? {
                Pkt::Data(d) if d == b"acknowledgments" => {}
                other => {
                    return Err(Error::ExpectedSection("acknowledgments", other.describe()));
                }
            }
            loop {
                match self.next()? {
                    Pkt::Flush => break,
                    Pkt::Data(d) if d == b"NAK" || d == b"ready" => {}
                    Pkt::Data(d) if d.starts_with(b"ACK ") => {
                        let Some(id) = self.oid(&d[4..]) else {
                            return Err(Error::UnexpectedAckLine(
                                String::from_utf8_lossy(&d).into_owned(),
                            ));
                        };
                        seen_ack = true;
                        if negotiator.ack(&id) {
                            in_vain = 0;
                        }
                        if !outcome.common.contains(&id) {
                            outcome.common.push(id);
                        }
                    }
                    Pkt::Data(d) => {
                        return Err(Error::UnexpectedAckLine(
                            String::from_utf8_lossy(&d).into_owned(),
                        ));
                    }
                    other => return Err(Error::Unexpected(other.describe())),
                }
            }
            if exhausted || (seen_ack && in_vain >= MAX_IN_VAIN) {
                break;
            }
            count = next_have_count(count);
        }
        trace2::data_int(
            "negotiate_using_fetch",
            "total_rounds",
            outcome.rounds as i64,
            true,
        );
        drop(region);
        Ok(outcome)
    }

    fn write_fetch_args(&mut self, args: &FetchArgs) -> Result<()> {
        self.begin("fetch", &args.server_options)?;
        for (on, name) in [
            (args.thin_pack, "thin-pack"),
            (args.no_progress, "no-progress"),
            (args.include_tag, "include-tag"),
            (args.ofs_delta, "ofs-delta"),
            (self.sideband_all, "sideband-all"),
        ] {
            if on {
                self.line(name)?;
            }
        }
        for id in &args.shallow {
            self.line(&format!("shallow {id}"))?;
        }
        if let Some(depth) = args.deepen {
            self.line(&format!("deepen {depth}"))?;
        }
        if args.deepen_relative {
            self.line("deepen-relative")?;
        }
        if let Some(since) = args.deepen_since {
            self.line(&format!("deepen-since {since}"))?;
        }
        for rev in &args.deepen_not {
            self.line(&format!("deepen-not {rev}"))?;
        }
        if let Some(filter) = &args.filter {
            if self.supports_filter() {
                self.line(&format!("filter {filter}"))?;
            }
        }
        if let Some(protocols) = &args.packfile_uris {
            if self.supports_packfile_uris() {
                self.line(&format!("packfile-uris {protocols}"))?;
            }
        }
        for id in &args.wants {
            self.line(&format!("want {id}"))?;
        }
        for name in &args.want_refs {
            self.line(&format!("want-ref {name}"))?;
        }
        Ok(())
    }

    /// The sections after `acknowledgments` (or of a response to `done`),
    /// starting with the header packet `first`.
    fn read_sections<P: RemoteProgress + ?Sized, F: FnMut(&[u8]) -> io::Result<()>>(
        &mut self,
        first: Pkt,
        outcome: &mut FetchOutcome,
        progress: &mut P,
        on_pack: &mut F,
    ) -> Result<()> {
        // Sections must come in this order; each may appear once.
        const ORDER: [&[u8]; 4] = [
            b"shallow-info",
            b"wanted-refs",
            b"packfile-uris",
            b"packfile",
        ];
        let mut stage = 0;
        let mut header = first;
        loop {
            let pos = match &header {
                Pkt::Data(d) => ORDER.iter().position(|s| s == d),
                _ => None,
            };
            let pos = match pos {
                Some(p) if p >= stage => p,
                _ => return Err(Error::ExpectedSection("packfile", header.describe())),
            };
            stage = pos + 1;
            let end = match pos {
                0 => {
                    let mut info = ShallowInfo::default();
                    let end = self.read_lines(|this, line| {
                        let (list, hex) = if let Some(h) = line.strip_prefix(b"shallow ") {
                            (&mut info.shallow, h)
                        } else if let Some(h) = line.strip_prefix(b"unshallow ") {
                            (&mut info.unshallow, h)
                        } else {
                            return Err(Error::BadShallowLine(
                                String::from_utf8_lossy(line).into_owned(),
                            ));
                        };
                        let id = this.oid(hex).ok_or_else(|| {
                            Error::BadShallowLine(String::from_utf8_lossy(line).into_owned())
                        })?;
                        list.push(id);
                        Ok(())
                    })?;
                    outcome.shallow_info = Some(info);
                    end
                }
                1 => {
                    let mut refs = Vec::new();
                    let end = self.read_lines(|this, line| {
                        let bad =
                            || Error::BadWantedRef(String::from_utf8_lossy(line).into_owned());
                        let sp = line.iter().position(|&b| b == b' ').ok_or_else(bad)?;
                        let id = this.oid(&line[..sp]).ok_or_else(bad)?;
                        refs.push((id, line[sp + 1..].to_vec()));
                        Ok(())
                    })?;
                    outcome.wanted_refs = refs;
                    end
                }
                2 => {
                    // The URIs' paths may be secret (signed CDN links):
                    // traced as `<redacted>`.
                    self.reader.tracer_mut().set_redact_uris(true);
                    let mut uris = Vec::new();
                    let end = self.read_lines(|this, line| {
                        let bad =
                            || Error::BadPackfileUri(String::from_utf8_lossy(line).into_owned());
                        let sp = line.iter().position(|&b| b == b' ').ok_or_else(bad)?;
                        let hash = &line[..sp];
                        if hash.len() != this.format.hex_len()
                            || !hash.iter().all(u8::is_ascii_hexdigit)
                        {
                            return Err(bad());
                        }
                        uris.push((
                            String::from_utf8_lossy(hash).into_owned(),
                            String::from_utf8_lossy(&line[sp + 1..]).into_owned(),
                        ));
                        Ok(())
                    });
                    self.reader.tracer_mut().set_redact_uris(false);
                    outcome.packfile_uris = uris;
                    end?
                }
                _ => {
                    self.drain(progress)?;
                    self.read_packfile(progress, on_pack)?;
                    outcome.packfile = true;
                    return Ok(());
                }
            };
            match end {
                Pkt::Delim => header = self.next()?,
                other => return Err(Error::ExpectedSection("packfile", other.describe())),
            }
        }
    }

    /// Data lines up to the next special packet, which is returned.
    fn read_lines(&mut self, mut each: impl FnMut(&Self, &[u8]) -> Result<()>) -> Result<Pkt> {
        loop {
            match self.next()? {
                Pkt::Data(line) => each(self, &line)?,
                other => return Ok(other),
            }
        }
    }

    /// The side-band-64k stream of the `packfile` section, up to its flush
    /// packet.
    fn read_packfile<P: RemoteProgress + ?Sized, F: FnMut(&[u8]) -> io::Result<()>>(
        &mut self,
        progress: &mut P,
        on_pack: &mut F,
    ) -> Result<()> {
        let name = self.reader.tracer_mut().name().to_owned();
        self.reader.tracer_mut().set_name("sideband");
        self.reader.chomp_newline(false).err_packets(false);
        let result = read_sideband(&mut self.reader, progress, on_pack);
        self.reader.tracer_mut().set_name(name);
        self.reader.chomp_newline(true).err_packets(true);
        result
    }
}

pub(crate) fn read_sideband<
    R: Read,
    P: RemoteProgress + ?Sized,
    F: FnMut(&[u8]) -> io::Result<()>,
>(
    reader: &mut Reader<R>,
    progress: &mut P,
    on_pack: &mut F,
) -> Result<()> {
    loop {
        let packet = match reader.read_or_eof() {
            Ok(Some(p)) => p,
            Ok(None) | Err(Error::HungUp) => {
                progress.remote_end();
                return Err(Error::SidebandDisconnect);
            }
            Err(e) => return Err(e),
        };
        let Packet::Data(payload) = packet else {
            progress.remote_end();
            return Ok(());
        };
        match demux(payload) {
            Ok(Band::Data(d)) => {
                if !d.is_empty() {
                    on_pack(d)?;
                }
            }
            Ok(Band::Progress(p)) => progress.remote_message(p),
            Ok(Band::Error(m)) => {
                let msg = m.to_vec();
                progress.remote_end();
                progress.remote_error(&msg);
                let text = String::from_utf8_lossy(&msg);
                let text = text.strip_suffix('\n').unwrap_or(&text);
                return Err(Error::SidebandFatal(text.to_owned()));
            }
            Err(e) => {
                progress.remote_end();
                return Err(e);
            }
        }
    }
}
