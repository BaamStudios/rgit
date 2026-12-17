// SPDX-License-Identifier: MIT
//! A host-supplied way to reach an SSH location.
//!
//! A program that embeds rgit may not want the library to start `ssh`: it
//! has its own SSH client, a tunnel, or (in tests) an in-memory pipe to a
//! server in the same process. It gives the transport a [`Connector`]
//! ([`ConnectOptions::connector`](crate::ConnectOptions::connector)); for
//! `ssh://` URLs and scp-like locations (`host:path`, `user@host:path`) the
//! transport then asks the connector for the byte stream of the service
//! instead of running a child process. Everything above the stream (the
//! pkt-line protocol, v0/v1/v2) is the same as over `ssh`.
//!
//! The connector sees what `ssh` would be given: the host, user and port,
//! the service program with the repository path (the remote command is
//! `<program> '<path>'`), and the value of `GIT_PROTOCOL` the client would
//! have sent.
//!
//! ```
//! use rgit_transport::connector::{ConnectRequest, Connector, Streams};
//!
//! struct Refuse;
//! impl Connector for Refuse {
//!     fn connect(&self, request: &ConnectRequest) -> std::io::Result<Streams> {
//!         Err(std::io::Error::other(format!("no route to {}", request.host)))
//!     }
//! }
//! ```

use std::io::{self, Read, Write};
use std::net::SocketAddr;
use std::sync::Arc;

use bstr::ByteSlice;
use rgit_protocol::ProtocolVersion;

use crate::{Connection, Error, Result, Service, WriteHalf, messages};

/// What a [`Connector`] is asked to connect to.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ConnectRequest {
    /// The host name or address, without the user and the brackets of an
    /// IPv6 address.
    pub host: String,
    /// The user of `user@host`, if the location names one.
    pub user: Option<String>,
    /// The port of the location, if it names one.
    pub port: Option<u16>,
    /// The repository path as the service program receives it.
    pub path: String,
    /// The service to run.
    pub service: Service,
    /// The program of the remote command: the service name
    /// (`git-upload-pack`), or what `--upload-pack` /
    /// `remote.<name>.uploadpack` (`receivepack`) says instead.
    pub program: String,
    /// The protocol version the client asks for: 0, 1 or 2.
    pub protocol_version: u8,
    /// The value `ssh` would have sent as `GIT_PROTOCOL` (`version=2`,
    /// further parameters joined with `:`); `None` for plain protocol v0.
    pub git_protocol: Option<String>,
}

impl ConnectRequest {
    /// The command line `ssh` would run on the remote side:
    /// `<program> '<path>'`.
    pub fn remote_command(&self) -> String {
        crate::ssh::remote_command(&self.program, self.path.as_bytes()).to_string()
    }
}

/// The two halves of a connection a [`Connector`] opened.
///
/// Dropping the writer ends the service's input (end of file); dropping
/// the reader tells it nobody listens any more. The transport does both
/// when it is done or has to give up.
pub struct Streams {
    /// What the service writes.
    pub reader: Box<dyn Read + Send>,
    /// What the service reads.
    pub writer: Box<dyn Write + Send>,
}

impl Streams {
    /// Both halves of a connection.
    pub fn new(reader: impl Read + Send + 'static, writer: impl Write + Send + 'static) -> Streams {
        Streams {
            reader: Box::new(reader),
            writer: Box::new(writer),
        }
    }
}

impl std::fmt::Debug for Streams {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Streams").finish_non_exhaustive()
    }
}

/// Opens the byte stream to a service of an SSH location.
///
/// The call blocks until the stream is usable. An error is reported as
/// [`Error::Connect`](crate::Error::Connect). A closure
/// `Fn(&ConnectRequest) -> io::Result<Streams>` is a connector.
pub trait Connector: Send + Sync {
    /// Open a connection to the service `request` describes.
    fn connect(&self, request: &ConnectRequest) -> io::Result<Streams>;
}

impl<F> Connector for F
where
    F: Fn(&ConnectRequest) -> io::Result<Streams> + Send + Sync,
{
    fn connect(&self, request: &ConnectRequest) -> io::Result<Streams> {
        self(request)
    }
}

impl std::fmt::Debug for dyn Connector + '_ {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("dyn Connector")
    }
}

/// A host-supplied name resolver for HTTP(S) connections.
///
/// Every TCP connection the HTTP transport opens (the repository, every
/// redirect target, the proxy) first asks the resolver for the addresses
/// of `host` and `port` and connects to those only, so a caller that
/// validated an address can pin it. TLS stays on top: the server name and
/// the certificate are checked against the host of the URL. An error is
/// reported as a host that could not be resolved.
#[derive(Clone)]
pub struct Resolver(Arc<ResolveFn>);

type ResolveFn = dyn Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync;

impl Resolver {
    /// A resolver from a closure `Fn(host, port) -> addresses`.
    pub fn new(
        f: impl Fn(&str, u16) -> io::Result<Vec<SocketAddr>> + Send + Sync + 'static,
    ) -> Resolver {
        Resolver(Arc::new(f))
    }

    /// The addresses to connect to for `host` and `port`.
    pub fn resolve(&self, host: &str, port: u16) -> io::Result<Vec<SocketAddr>> {
        (self.0)(host, port)
    }
}

impl std::fmt::Debug for Resolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Resolver")
    }
}

/// The write half of a connector connection; dropping it is end of file.
struct Output(Option<Box<dyn Write + Send>>);

impl Write for Output {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &mut self.0 {
            Some(w) => w.write(buf),
            None => Err(io::ErrorKind::BrokenPipe.into()),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &mut self.0 {
            Some(w) => w.flush(),
            None => Ok(()),
        }
    }
}

impl WriteHalf for Output {
    fn close_write(&mut self) {
        self.0 = None;
    }
}

/// A [`Connection`] over the streams of a [`Connector`].
pub(crate) struct ConnectorConnection {
    reader: Box<dyn Read + Send>,
    writer: Output,
}

impl Read for ConnectorConnection {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Write for ConnectorConnection {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.writer.write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.writer.flush()
    }
}

impl Connection for ConnectorConnection {
    fn is_stateless(&self) -> bool {
        false
    }

    fn end_request(&mut self) -> Result<()> {
        self.writer.flush()?;
        Ok(())
    }

    fn split(&mut self) -> (&mut (dyn Read + Send), &mut dyn WriteHalf) {
        (&mut *self.reader, &mut self.writer)
    }

    fn close(self: Box<Self>) -> Result<()> {
        // The service sees end of file; nothing else is known about how it
        // ended.
        let ConnectorConnection { reader, writer } = *self;
        drop(writer);
        drop(reader);
        Ok(())
    }
}

/// Ask `connector` for the connection `target` and `options` describe.
pub(crate) fn connect(
    connector: &Arc<dyn Connector>,
    target: &crate::SshTarget,
    options: &crate::ConnectOptions,
) -> Result<Box<dyn Connection>> {
    let (user, host) = match target.host.rfind_byte(b'@') {
        Some(i) => (
            Some(target.host[..i].to_str_lossy().into_owned()),
            target.host[i + 1..].to_str_lossy().into_owned(),
        ),
        None => (None, target.host.to_str_lossy().into_owned()),
    };
    let port = match &target.port {
        Some(p) => Some(
            p.to_str_lossy()
                .trim()
                .parse::<u16>()
                .map_err(|_| Error::Refused(messages::bad_port(&p.to_str_lossy())))?,
        ),
        None => None,
    };
    let request = ConnectRequest {
        host,
        user,
        port,
        path: target.path.to_str_lossy().into_owned(),
        service: options.service,
        program: options.program().to_owned(),
        protocol_version: match options.protocol_version {
            ProtocolVersion::V0 => 0,
            ProtocolVersion::V1 => 1,
            ProtocolVersion::V2 => 2,
        },
        git_protocol: options.git_protocol(),
    };
    let streams = connector
        .connect(&request)
        .map_err(|source| Error::Connect {
            message: messages::connector_failed(&request.host, &source.to_string()),
            source,
        })?;
    Ok(Box::new(ConnectorConnection {
        reader: streams.reader,
        writer: Output(Some(streams.writer)),
    }))
}

/// Ask `connector` to serve the local repository at `path` (a path or a
/// `file://` URL) for `options`: the request has an empty host.
pub(crate) fn connect_local(
    connector: &Arc<dyn Connector>,
    path: &bstr::BStr,
    options: &crate::ConnectOptions,
) -> Result<Box<dyn Connection>> {
    let request = ConnectRequest {
        host: String::new(),
        user: None,
        port: None,
        path: path.to_str_lossy().into_owned(),
        service: options.service,
        program: options.program().to_owned(),
        protocol_version: match options.protocol_version {
            ProtocolVersion::V0 => 0,
            ProtocolVersion::V1 => 1,
            ProtocolVersion::V2 => 2,
        },
        git_protocol: options.git_protocol(),
    };
    let streams = connector
        .connect(&request)
        .map_err(|source| Error::Connect {
            message: messages::connector_failed(&request.path, &source.to_string()),
            source,
        })?;
    Ok(Box::new(ConnectorConnection {
        reader: streams.reader,
        writer: Output(Some(streams.writer)),
    }))
}
