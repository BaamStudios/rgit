// SPDX-License-Identifier: MIT
//! A session with a remote `upload-pack`: connect, list the refs, and
//! fetch with the pack stored through index-pack.
//!
//! The client asks for the protocol version of `protocol.version`
//! (default 2, or `GIT_TEST_PROTOCOL_VERSION` when the configuration does
//! not say). The server decides: a v2 server answers with its capability
//! advertisement and is asked with `ls-refs` and `fetch`; a v0/v1 server
//! (or one that ignores the request) sends its ref advertisement, which is
//! the ref list, and a fetch negotiates on the same connection. A v0/v1
//! service ends after sending a pack, so a second fetch on a stateful
//! connection connects again.

use std::collections::HashSet;
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, mpsc};

use bstr::ByteSlice;
use rgit_config::{ConfigSet, Environment};
use rgit_fs::TempFile;
use rgit_hash::{HashKind, ObjectId};
use rgit_object::fsck::{MsgId, Severity};
use rgit_pack::index_pack::{self as ip, IndexVersion, Input, ObjectDb, Options};
use rgit_progress::callback::{Cancel, Level, Progress as RemoteProgress, Sink};
use rgit_protocol::trace::{Direction as TraceDirection, Traced, Tracer};
use rgit_protocol::v0::{self, Advertisement};
use rgit_protocol::v2::{
    Client, ConsecutiveNegotiator, FetchArgs, FetchOutcome, LsRefsArgs, Negotiator, RemoteRef,
    ShallowInfo, SkippingNegotiator,
};
use rgit_protocol::{Capabilities, Packet, ProtocolVersion, Reader};
use rgit_transport::credential::CredentialSource;
use rgit_transport::helper::{Helper, HelperContext, Target};
use rgit_transport::{ConnectOptions, Connection, IpVersion, Service, Settings, Transport};

use crate::repo::LocalRepo;
use crate::{Error, Result, graph, messages};

/// How to reach the remote.
pub struct ConnectSettings<'a> {
    /// The environment (`GIT_SSH*`, `GIT_ALLOW_PROTOCOL`, proxies).
    pub env: &'a dyn Environment,
    /// The configuration (`http.*`, `core.sshCommand`, `protocol.*`).
    pub config: &'a ConfigSet,
    /// Extra environment for child processes (the global options'
    /// exports).
    pub base_env: Vec<(OsString, OsString)>,
    /// `--upload-pack` / `remote.<name>.uploadpack`.
    pub upload_pack: Option<String>,
    /// `-4` / `-6`.
    pub ip: IpVersion,
    /// `-v`: report connection steps (see [`ConnectOptions::verbose`]).
    pub verbose: bool,
    /// Where the messages of the remote side go: connection steps, a
    /// program that cannot be started, helper and HTTP diagnostics,
    /// warnings about the request ([`Sink::discard`] drops them). The
    /// command line prints them on standard error.
    pub sink: Sink,
    /// Stops a running fetch at the next packet or pack
    /// ([`Error::Cancelled`]); `None`: cannot be cancelled.
    pub cancel: Option<Cancel>,
    /// Where an HTTP connection gets a password: the configured helpers
    /// only (the default), git's prompts as well (the command line), or
    /// a callback.
    pub credentials: CredentialSource,
    /// Opens `ssh://` and scp-like locations instead of running `ssh`
    /// (a library host's own SSH; the command line has none).
    pub connector: Option<std::sync::Arc<dyn rgit_transport::connector::Connector>>,
    /// Serves local paths and `file://` URLs in this process (see
    /// [`ConnectOptions::local_connector`]); `None`: runs
    /// `git-upload-pack`.
    pub local_connector: Option<std::sync::Arc<dyn rgit_transport::connector::Connector>>,
    /// Resolves the host of every HTTP(S) connection (also redirects,
    /// proxies, bundle and pack downloads).
    pub resolver: Option<rgit_transport::connector::Resolver>,
}

/// The protocol name `protocol.<name>.allow` uses for `url`.
pub fn protocol_name(url: &str) -> String {
    if let Some(name) = rgit_transport::helper::protocol_name(url) {
        return name;
    }
    let exists = |p: &str| Path::new(p).exists();
    match rgit_transport::url::parse_remote(url, &exists) {
        Ok(rgit_transport::Remote::Local { .. }) => "file".into(),
        Ok(rgit_transport::Remote::Ssh(_)) => "ssh".into(),
        Ok(rgit_transport::Remote::Other { scheme }) => scheme,
        Err(_) => "file".into(),
    }
}

fn parse_version(value: &[u8]) -> Option<ProtocolVersion> {
    match value.trim_ascii() {
        b"0" => Some(ProtocolVersion::V0),
        b"1" => Some(ProtocolVersion::V1),
        b"2" => Some(ProtocolVersion::V2),
        _ => None,
    }
}

/// The protocol version to ask for: `protocol.version`, else
/// `GIT_TEST_PROTOCOL_VERSION`, else 2.
pub fn protocol_version(config: &ConfigSet, env: &dyn Environment) -> Result<ProtocolVersion> {
    if let Some(value) = config
        .get("protocol.version")
        .and_then(|e| e.value.as_deref())
    {
        return parse_version(value).ok_or_else(|| {
            Error::fatal(messages::unknown_protocol_version(
                &String::from_utf8_lossy(value),
            ))
        });
    }
    match env.var("GIT_TEST_PROTOCOL_VERSION") {
        Some(v) if !v.is_empty() => {
            let v = v.to_string_lossy();
            parse_version(v.as_bytes())
                .ok_or_else(|| Error::fatal(messages::unknown_test_protocol_version(&v)))
        }
        _ => Ok(ProtocolVersion::V2),
    }
}

/// The protocol spoken on a session.
enum Proto {
    /// Protocol v2.
    V2(Client<Box<dyn Connection>>),
    /// Protocol v0/v1: the advertisement, and the connection if it can
    /// still be used (a stateful one is used up by a fetch).
    V0 {
        adv: Advertisement,
        client: Option<v0::Client<Box<dyn Connection>>>,
    },
    /// A remote helper without `connect` (`list`, `fetch`, `import`).
    Helper(HelperSession),
    /// A dumb HTTP server: refs from `info/refs`, objects walked file by
    /// file ([`crate::dumb`]).
    Dumb {
        remote: Box<crate::dumb::DumbRemote>,
        refs: Vec<RemoteRef>,
        caps: Capabilities,
    },
    /// A bundle file: its refs are the remote's refs, its pack is stored
    /// once (`unbundled`).
    Bundle {
        path: PathBuf,
        header: rgit_bundle::Header,
        caps: Capabilities,
        unbundled: bool,
    },
}

/// A session with a remote helper driven command by command.
struct HelperSession {
    helper: Helper,
    refs: Vec<RemoteRef>,
    format: HashKind,
    /// Nothing is advertised (no pack protocol).
    caps: Capabilities,
    /// `GIT_TRANSPORT_HELPER_DEBUG` is set: `fast-import` prints its
    /// statistics.
    debug: bool,
}

/// An open connection to `upload-pack`.
pub struct Session {
    proto: Proto,
    url: String,
    transport: Option<Box<dyn Transport>>,
    options: ConnectOptions,
    program: &'static str,
    shallow_info: Option<ShallowInfo>,
    /// For downloading the packs of a `packfile-uris` section.
    config: ConfigSet,
    base_env: Vec<(OsString, OsString)>,
    ip: IpVersion,
    /// `fetch.uriProtocols`, as sent in `packfile-uris`.
    uri_protocols: Option<String>,
    /// Ask for `sideband-all` (unless `GIT_TEST_SIDEBAND_ALL` is false).
    sideband_all: bool,
    /// From [`ConnectSettings::cancel`].
    cancel: Option<Cancel>,
    /// From [`ConnectSettings::credentials`], for `packfile-uris`.
    credentials: CredentialSource,
    resolver: Option<rgit_transport::connector::Resolver>,
}

/// `fetch.uriProtocols`: the protocols for `packfile-uris`. git keeps
/// only `http` and `https` of the comma-separated list (exact names,
/// duplicates kept; the last value of the variable counts); `None` if none
/// is left.
pub fn uri_protocols(config: &ConfigSet) -> Option<String> {
    let value = config.string("fetch.uriprotocols").ok().flatten()?;
    let value = value.to_str_lossy();
    let kept: Vec<&str> = value
        .split(',')
        .filter(|p| matches!(*p, "http" | "https"))
        .collect();
    (!kept.is_empty()).then(|| kept.join(","))
}

/// `GIT_TEST_SIDEBAND_ALL`: git asks for `sideband-all` whenever the
/// server offers it, unless the variable is false.
fn want_sideband_all(env: &dyn Environment) -> bool {
    match env.var("GIT_TEST_SIDEBAND_ALL") {
        None => true,
        Some(v) => rgit_config::value::parse_bool(Some(v.as_encoded_bytes())).unwrap_or(true),
    }
}

/// Open a connection and read up to the version line of the response.
fn open(
    transport: &mut dyn Transport,
    options: &ConnectOptions,
    program: &'static str,
) -> Result<(Reader<Box<dyn Connection>>, ProtocolVersion)> {
    let read_any = Arc::new(AtomicBool::new(false));
    let conn: Box<dyn Connection> = Box::new(Watched {
        inner: transport.connect(options)?,
        read_any: read_any.clone(),
    });
    let mut reader = Reader::new(conn, program);
    let hung_up = |read_any: &AtomicBool, e: rgit_protocol::Error| match e {
        // Nothing at all came back: the service failed to start (its own
        // message is already on stderr).
        rgit_protocol::Error::HungUp if !read_any.load(Ordering::Relaxed) => {
            Error::fatal(messages::COULD_NOT_READ_REMOTE)
        }
        e => e.into(),
    };
    let stateless = reader.get_ref().is_stateless();
    // HTTP responses report cut-off packets (observed: t5702).
    reader.partial_errors(stateless.then(|| options.sink.clone()));
    // Over HTTP git's remote helper reads the advertisement (traced as
    // `git`); see `after_advertisement` for what follows.
    if stateless {
        reader.tracer_mut().set_name("git");
    }
    let first = reader.peek().map_err(|e| hung_up(&read_any, e))?;
    if stateless && matches!(first, Some(Packet::Data(d)) if d.starts_with(b"# service=")) {
        reader.read()?;
        match reader.read()? {
            Packet::Flush => {}
            other => return Err(other.unexpected().into()),
        }
    }
    let first = reader.peek().map_err(|e| hung_up(&read_any, e))?;
    if first.is_none() {
        return Err(Error::fatal(messages::COULD_NOT_READ_REMOTE));
    }
    // git's remote helper checks the version line before it reads it: a
    // v2 answer over HTTP traces `git< version 2` twice.
    if stateless
        && matches!(first, Some(Packet::Data(d)) if d.strip_suffix(b"\n").unwrap_or(d) == b"version 2")
    {
        reader
            .tracer_mut()
            .packet(TraceDirection::Read, Traced::Data(b"version 2\n"));
    }
    let version = ProtocolVersion::read(&mut reader)?;
    Ok((reader, version))
}

/// Over HTTP git's remote helper hands the v2 capability advertisement on
/// to the fetching process, which traces it again under its own name
/// (`fetch< version 2`, observed in t5702).
fn retrace_v2_capabilities(stateless: bool, program: &'static str, caps: &Capabilities) {
    if !stateless {
        return;
    }
    let mut tracer = Tracer::new(program);
    tracer.packet(TraceDirection::Read, Traced::Data(b"version 2\n"));
    for c in caps.iter() {
        let line = format!("{}\n", c.to_wire());
        tracer.packet(TraceDirection::Read, Traced::Data(line.as_bytes()));
    }
    tracer.packet(TraceDirection::Read, Traced::Flush);
}

/// The trace name after the advertisement: over HTTP, git's v0/v1
/// negotiation runs in a `fetch-pack` process.
fn after_advertisement(reader: &mut Reader<Box<dyn Connection>>, program: &'static str, v0: bool) {
    let stateless = reader.get_ref().is_stateless();
    let name = if stateless && v0 {
        "fetch-pack"
    } else {
        program
    };
    reader.tracer_mut().set_name(name);
}

/// Connect again for another v0/v1 fetch.
fn reconnect(
    transport: &mut dyn Transport,
    options: &ConnectOptions,
    program: &'static str,
) -> Result<(Advertisement, v0::Client<Box<dyn Connection>>)> {
    let (mut reader, version) = open(transport, options, program)?;
    if version == ProtocolVersion::V2 {
        return Err(rgit_protocol::Error::Unexpected("version 2".into()).into());
    }
    let adv = v0::read_advertisement(&mut reader, version)?;
    after_advertisement(&mut reader, program, true);
    let mut client = v0::Client::new(reader, &adv);
    client.set_advertise_sid(options.advertise_sid);
    Ok((adv, client))
}

impl Session {
    /// Connect to `url` and read the server's advertisement. `program`
    /// names the client in packet traces (`fetch`, `clone`).
    pub fn connect(
        url: &str,
        settings: &ConnectSettings<'_>,
        program: &'static str,
    ) -> Result<Session> {
        Session::connect_with(url, settings, program, &HelperContext::default())
    }

    /// [`Session::connect`] for the remote `ctx` describes: its name,
    /// `remote.<name>.vcs` and the local repository matter for remote
    /// helpers ([`rgit_transport::helper`]).
    pub fn connect_with(
        url: &str,
        settings: &ConnectSettings<'_>,
        program: &'static str,
        ctx: &HelperContext,
    ) -> Result<Session> {
        // A bundle file is read directly, unless `remote.<name>.vcs` asks
        // for a helper.
        if ctx.vcs.is_none()
            && let Some(path) = crate::bundle::bundle_path(url)
        {
            return Session::open_bundle(url, path, settings, program);
        }
        let ctx = &HelperContext {
            sink: settings.sink.clone(),
            ..ctx.clone()
        }
        .with_env(settings.env);
        let protocol = ctx.vcs.clone().unwrap_or_else(|| protocol_name(url));
        rgit_remote::check_allowed(protocol.as_bytes(), settings.config, settings.env)
            .map_err(|e| Error::fatal(e.to_string()))?;
        let version = protocol_version(settings.config, settings.env)?;
        let tsettings = Settings {
            env: settings.env,
            config: settings.config,
            ip: settings.ip,
            base_env: settings.base_env.clone(),
            sink: settings.sink.clone(),
            credentials: settings.credentials.clone(),
            resolver: settings.resolver.clone(),
        };
        let mut transport = match rgit_http::target_for(url, &tsettings, ctx)? {
            Some(Target::Transport(t)) => t,
            Some(Target::Helper(helper)) => {
                let mut helper = *helper;
                if helper.capabilities().import && helper.capabilities().refspecs.is_empty() {
                    settings.sink.warning(messages::HELPER_NEEDS_REFSPEC);
                }
                helper.standard_options(false, if settings.verbose { 2 } else { 1 })?;
                // Protocol v2 goes through `stateless-connect` when the
                // helper offers it.
                if version != ProtocolVersion::V2 || !helper.capabilities().stateless_connect {
                    return Session::with_helper(url, helper, settings, program);
                }
                match helper.stateless_connect(Service::UploadPack, ctx)? {
                    Ok(t) => t,
                    Err(helper) => return Session::with_helper(url, helper, settings, program),
                }
            }
            None => {
                let scheme = url.split("://").next().unwrap_or(url);
                return Err(Error::fatal(messages::no_remote_helper(scheme)));
            }
        };
        let mut options = ConnectOptions::new(Service::UploadPack);
        options.program = settings.upload_pack.clone();
        options.protocol_version = version;
        options.trace_name = Some(program.to_owned());
        options.verbose = settings.verbose;
        options.sink = settings.sink.clone();
        options.connector = settings.connector.clone();
        options.local_connector = settings.local_connector.clone();
        options.advertise_sid = settings
            .config
            .bool("transfer.advertiseSID")
            .ok()
            .flatten()
            .unwrap_or(false);
        // A clone over HTTP traces the advertisement as `git` (the remote
        // helper reads it, observed in t5702), the rest as `clone`.
        let http = url.starts_with("http://") || url.starts_with("https://");
        let label = if http && program == "clone" {
            "git"
        } else {
            program
        };
        let (mut reader, answered) = match open(transport.as_mut(), &options, label) {
            Ok(r) => r,
            Err(e) => {
                if let Some(Ok(dumb)) = transport
                    .take_dumb()
                    .map(|d| d.downcast::<rgit_http::DumbHttp>())
                {
                    return Session::with_dumb(url, *dumb, settings, program);
                }
                return Err(e);
            }
        };
        rgit_protocol::session_id::note_version(answered);
        let proto = match answered {
            ProtocolVersion::V2 => {
                let caps = Capabilities::read_v2(&mut reader)?;
                rgit_protocol::session_id::note_server(&caps);
                retrace_v2_capabilities(reader.get_ref().is_stateless(), program, &caps);
                after_advertisement(&mut reader, program, false);
                let mut client = Client::with_capabilities(reader, caps)?;
                client.set_advertise_sid(options.advertise_sid);
                Proto::V2(client)
            }
            v => {
                let adv = v0::read_advertisement(&mut reader, v)?;
                rgit_protocol::session_id::note_server(&adv.caps);
                after_advertisement(&mut reader, program, true);
                let mut client = v0::Client::new(reader, &adv);
                client.set_advertise_sid(options.advertise_sid);
                Proto::V0 {
                    adv,
                    client: Some(client),
                }
            }
        };
        Ok(Session {
            proto,
            url: url.to_owned(),
            transport: Some(transport),
            options,
            program,
            shallow_info: None,
            config: settings.config.clone(),
            base_env: settings.base_env.clone(),
            ip: settings.ip,
            uri_protocols: uri_protocols(settings.config),
            sideband_all: want_sideband_all(settings.env),
            cancel: settings.cancel.clone(),
            credentials: settings.credentials.clone(),
            resolver: settings.resolver.clone(),
        })
    }

    /// A session reading the bundle file at `path`.
    fn open_bundle(
        url: &str,
        path: PathBuf,
        settings: &ConnectSettings<'_>,
        program: &'static str,
    ) -> Result<Session> {
        let header = match crate::bundle::open(&path) {
            Ok(b) => b.header,
            Err(crate::bundle::OpenError::CannotOpen(e)) => return Err(e.into()),
            Err(crate::bundle::OpenError::Header(e)) => {
                return Err(match e {
                    rgit_bundle::HeaderError::NotABundle => {
                        Error::fatal(rgit_bundle::messages::not_a_bundle(url))
                    }
                    rgit_bundle::HeaderError::Error(m) | rgit_bundle::HeaderError::Fatal(m) => {
                        Error::fatal(m)
                    }
                    rgit_bundle::HeaderError::Io(e) => e.into(),
                });
            }
        };
        let mut caps = Capabilities::new();
        // Any object may be asked for; what is missing afterwards fails
        // the connectivity check.
        caps.push("allow-reachable-sha1-in-want", None);
        caps.push("object-format", Some(header.hash.name().to_owned()));
        Ok(Session {
            proto: Proto::Bundle {
                path,
                header,
                caps,
                unbundled: false,
            },
            url: url.to_owned(),
            transport: None,
            options: ConnectOptions {
                sink: settings.sink.clone(),
                ..ConnectOptions::new(Service::UploadPack)
            },
            program,
            shallow_info: None,
            // A bundle has no `packfile-uris` section.
            config: ConfigSet::default(),
            base_env: Vec::new(),
            ip: IpVersion::Any,
            uri_protocols: None,
            sideband_all: false,
            cancel: settings.cancel.clone(),
            credentials: settings.credentials.clone(),
            resolver: settings.resolver.clone(),
        })
    }

    /// [`Error::Cancelled`] once the [`ConnectSettings::cancel`] token is
    /// cancelled.
    fn check_cancel(&self) -> Result<()> {
        match &self.cancel {
            Some(c) if c.is_cancelled() => Err(Error::Cancelled),
            _ => Ok(()),
        }
    }

    /// The header of the bundle this session reads, if it reads one.
    pub fn bundle_header(&self) -> Option<&rgit_bundle::Header> {
        match &self.proto {
            Proto::Bundle { header, .. } => Some(header),
            _ => None,
        }
    }

    /// The `key=value` lines of the server's bundle list (protocol v2
    /// `bundle-uri`); `None` when the server does not offer the command.
    pub fn bundle_uri_lines(&mut self) -> Result<Option<Vec<String>>> {
        match &mut self.proto {
            Proto::V2(c) if c.supports_bundle_uri() => Ok(Some(c.bundle_uri()?)),
            _ => Ok(None),
        }
    }

    /// Accept promisor remotes the server advertises (`promisor-remote`,
    /// see [`crate::promisor`]); the next request names the accepted
    /// ones. The caller writes the configuration they need
    /// ([`crate::promisor::Accepted::write`]). `None` without an
    /// advertisement.
    pub fn accept_promisor_remotes(
        &mut self,
        config: &ConfigSet,
    ) -> Option<crate::promisor::Accepted> {
        let Proto::V2(c) = &mut self.proto else {
            return None;
        };
        let advertised = c.capabilities().value("promisor-remote")?.to_owned();
        let accepted = crate::promisor::accept(config, &advertised, &self.options.sink);
        c.set_promisor_reply(accepted.reply());
        Some(accepted)
    }

    /// Protocol v2 `object-info` for `ids` (`attrs`: `size`, `type`);
    /// `None` when the server does not offer the command.
    pub fn object_info(
        &mut self,
        attrs: &[&str],
        ids: &[ObjectId],
    ) -> Result<Option<Vec<rgit_protocol::v2::ObjectInfo>>> {
        match &mut self.proto {
            Proto::V2(c) if c.supports_object_info() => Ok(Some(c.object_info(attrs, ids)?)),
            _ => Ok(None),
        }
    }

    /// The `shallow-info` sections received so far (merged), taken out.
    pub fn take_shallow_info(&mut self) -> Option<ShallowInfo> {
        self.shallow_info.take()
    }

    /// The URL this session talks to.
    pub fn url(&self) -> &str {
        &self.url
    }

    /// The protocol version the server answered with.
    pub fn version(&self) -> ProtocolVersion {
        match &self.proto {
            Proto::V2(_) => ProtocolVersion::V2,
            Proto::V0 { adv, .. } => adv.version,
            Proto::Helper(_) | Proto::Dumb { .. } => ProtocolVersion::V0,
            Proto::Bundle { .. } => ProtocolVersion::V0,
        }
    }

    /// The server's hash algorithm.
    pub fn object_format(&self) -> HashKind {
        match &self.proto {
            Proto::V2(c) => c.object_format(),
            Proto::V0 { adv, .. } => adv.format,
            Proto::Helper(h) => h.format,
            Proto::Dumb { remote, .. } => remote.object_format(),
            Proto::Bundle { header, .. } => header.hash,
        }
    }

    /// Whether the server accepts a `filter` line.
    pub fn supports_filter(&self) -> bool {
        match &self.proto {
            Proto::V2(c) => c.supports_filter(),
            Proto::V0 { adv, .. } => adv.caps.contains("filter"),
            Proto::Helper(_) | Proto::Bundle { .. } | Proto::Dumb { .. } => false,
        }
    }

    /// Whether the server takes `want-ref` lines (protocol v2 with the
    /// `ref-in-want` fetch feature).
    pub fn supports_ref_in_want(&self) -> bool {
        matches!(self.proto, Proto::V2(_))
            && self.capabilities().has_feature("fetch", "ref-in-want")
    }

    /// The server's capabilities (v2: the capability advertisement; v0/v1:
    /// the capabilities of the first ref line).
    pub fn capabilities(&self) -> &Capabilities {
        match &self.proto {
            Proto::V2(c) => c.capabilities(),
            Proto::V0 { adv, .. } => &adv.caps,
            Proto::Helper(h) => &h.caps,
            Proto::Bundle { caps, .. } | Proto::Dumb { caps, .. } => caps,
        }
    }

    /// Server options given on the command line need protocol v2 (those
    /// from `remote.<name>.serverOption` are dropped silently): prints the
    /// hint and fails otherwise.
    pub fn check_server_options(&self, cmdline: &[String]) -> Result<()> {
        if cmdline.is_empty() || self.version() == ProtocolVersion::V2 {
            return Ok(());
        }
        self.options.sink.hint(crate::messages::SERVER_OPTIONS_HINT);
        Err(crate::Error::fatal(crate::messages::SERVER_OPTIONS_NEED_V2))
    }

    /// `ls-refs` with `peel`, `symrefs` and `unborn` (if supported) and the
    /// given `ref-prefix` lines (none: all refs) and server options.
    pub fn ls_refs(
        &mut self,
        prefixes: &[String],
        server_options: &[String],
    ) -> Result<Vec<RemoteRef>> {
        let mut args = LsRefsArgs::standard();
        args.ref_prefixes = prefixes.to_vec();
        args.server_options = server_options.to_vec();
        self.list_refs(&args)
    }

    /// The remote's refs: v2 `ls-refs` with `args`; v0/v1 the advertised
    /// refs (all of them; the prefixes only narrow a v2 request).
    pub fn list_refs(&mut self, args: &LsRefsArgs) -> Result<Vec<RemoteRef>> {
        match &mut self.proto {
            Proto::V2(c) => Ok(c.ls_refs(args)?),
            Proto::V0 { adv, .. } => Ok(adv.refs.clone()),
            Proto::Helper(h) => Ok(h.refs.clone()),
            Proto::Dumb { refs, .. } => Ok(refs.clone()),
            Proto::Bundle { header, .. } => Ok(crate::bundle::remote_refs(header)),
        }
    }

    /// Fetch `wants` and store the pack in `repo` (`objects/pack`, with a
    /// `.keep` file that the caller removes with
    /// [`ReceivedPack::release`] once the new refs are written).
    ///
    /// `haves` selects the negotiation: `Some(advertised)` runs the
    /// default (`consecutive`) algorithm over all local refs, using the
    /// remote's advertised tips that exist locally as known common
    /// commits; `None` sends no `have` lines (clone). Returns `None` when
    /// `wants` is empty or the server sent no pack.
    ///
    /// The server's messages (sideband channels 2 and 3) go to
    /// `progress`; the local meters of indexing are shown by the pack
    /// code. The [`ConnectSettings::cancel`] token is checked before the
    /// request and for every packet of the pack.
    ///
    /// # Errors
    ///
    /// The transfer, the protocol, indexing or the object checks failed;
    /// [`Error::Cancelled`] when the token was cancelled (the partial pack
    /// is removed).
    pub fn fetch_pack(
        &mut self,
        repo: &LocalRepo,
        wants: &[ObjectId],
        haves: Option<&[ObjectId]>,
        opts: &PackOptions,
        progress: &mut dyn RemoteProgress,
    ) -> Result<Option<ReceivedPack>> {
        if wants.is_empty() && opts.want_refs.is_empty() {
            return Ok(None);
        }
        self.check_cancel()?;
        if let Proto::Helper(h) = &mut self.proto {
            return helper_fetch(h, repo, wants);
        }
        if let Proto::Dumb { remote, .. } = &mut self.proto {
            let walked = remote.walk(repo, wants, false)?;
            let mut keeps = walked.keeps.into_iter();
            return Ok(Some(ReceivedPack {
                pack: None,
                keep: keeps.next(),
                more_keeps: keeps.collect(),
                objects: walked.objects,
                rounds: 0,
                wanted_refs: Vec::new(),
            }));
        }
        if let Proto::Bundle {
            path,
            header,
            unbundled,
            ..
        } = &mut self.proto
        {
            if *unbundled {
                return Ok(None);
            }
            *unbundled = true;
            let check = crate::bundle::check_prerequisites(repo, header);
            if check != crate::bundle::Prerequisites::Ok {
                check.report(&repo.sink);
                return Err(Error::fatal(messages::REMOTE_TRANSPORT_ERROR));
            }
            let mut bundle = match crate::bundle::open(path) {
                Ok(b) => b,
                Err(crate::bundle::OpenError::CannotOpen(e)) => return Err(e.into()),
                Err(crate::bundle::OpenError::Header(_)) => {
                    return Err(Error::fatal(messages::REMOTE_TRANSPORT_ERROR));
                }
            };
            let uopts = crate::bundle::UnbundleOptions {
                progress: opts.meters.when(!opts.no_progress),
                title: None,
                fsck: opts.fsck.clone(),
            };
            let pack = crate::bundle::unbundle(repo, &mut bundle, &uopts)?;
            return Ok(Some(pack));
        }
        // The local tips are looked at before anything is sent.
        if haves.is_some() && opts.tips.is_none() {
            let mut tips: Vec<ObjectId> =
                repo.list_refs("").into_iter().map(|(_, id)| id).collect();
            tips.extend(repo.resolve("HEAD"));
            graph::refuse_graph_only_tips(repo, &tips)?;
        }
        let mut args = FetchArgs {
            wants: wants.to_vec(),
            want_refs: opts.want_refs.clone(),
            thin_pack: true,
            no_progress: opts.no_progress,
            include_tag: opts.include_tag,
            ofs_delta: true,
            local_format: Some(repo.hash),
            shallow: repo.shallow(),
            deepen: opts.deepen,
            deepen_relative: opts.deepen_relative,
            deepen_since: opts.deepen_since,
            deepen_not: opts.deepen_not.clone(),
            filter: opts.filter.clone(),
            sideband_all: self.sideband_all,
            packfile_uris: self.uri_protocols.clone(),
            ..FetchArgs::default()
        };
        args.server_options.clone_from(&opts.server_options);
        if let Some(spec) = &opts.filter {
            let supported = match &self.proto {
                Proto::V2(client) => client.supports_filter(),
                Proto::V0 { adv, .. } => adv.caps.contains("filter"),
                Proto::Helper(_) => unreachable!("helpers fetch above"),
                Proto::Bundle { .. } | Proto::Dumb { .. } => unreachable!("handled above"),
            };
            if supported {
                args.filter = Some(spec.clone());
            } else {
                self.options
                    .sink
                    .warning(crate::messages::FILTER_NOT_RECOGNIZED);
            }
        }

        // A v0/v1 service that sent a pack has ended: connect again.
        if let Proto::V0 { adv, client } = &mut self.proto {
            if client.is_none() {
                let transport = self.transport.as_mut().expect("v0 has a transport");
                let (a, c) = reconnect(transport.as_mut(), &self.options, self.program)?;
                *adv = a;
                *client = Some(c);
            }
        }

        let odb = &repo.odb;
        // Shallow commits have no parents here.
        let shallow: HashSet<ObjectId> = args.shallow.iter().copied().collect();
        let mut source = |id: &ObjectId| {
            let mut info = graph::commit_info(odb, id)?;
            if shallow.contains(id) {
                info.parents.clear();
            }
            Some(info)
        };
        let mut consecutive;
        let mut skipping;
        let mut noop = rgit_protocol::v2::NoopNegotiator;
        // The commits the walk knows to be common (advertised and present
        // here) and its starting points.
        // Advertised objects we have are common, unless their history is
        // incomplete (left by a fetch whose refs were rejected).
        let mut complete: HashSet<ObjectId> =
            repo.list_refs("").into_iter().map(|(_, id)| id).collect();
        let common: Vec<ObjectId> = haves
            .unwrap_or_default()
            .iter()
            .filter(|id| {
                repo.has_object(id)
                    && graph::history_complete(&repo.odb, &[**id], &mut complete, &shallow)
            })
            .copied()
            .collect();
        let starts = |known: &mut dyn FnMut(ObjectId), tip: &mut dyn FnMut(ObjectId)| {
            for id in &common {
                known(*id);
            }
            if let Some(tips) = &opts.tips {
                for id in tips {
                    tip(*id);
                }
            } else {
                if let Some(h) = repo.resolve("HEAD") {
                    tip(h);
                }
                for (_, id) in repo.list_refs("") {
                    tip(id);
                }
                // The refs of alternates are tips too: their history is
                // here.
                for id in repo.alternate_tips() {
                    if repo.has_object(&id) {
                        tip(id);
                    }
                }
            }
        };
        let negotiator: &mut dyn Negotiator = match (haves, opts.negotiation) {
            (None, _) | (Some(_), Negotiation::Noop) => &mut noop,
            (Some(_), Negotiation::Consecutive) => {
                consecutive = ConsecutiveNegotiator::new(&mut source);
                let n = std::cell::RefCell::new(&mut consecutive);
                starts(&mut |id| n.borrow_mut().known_common(id), &mut |id| {
                    n.borrow_mut().add_tip(id)
                });
                &mut consecutive
            }
            (Some(_), Negotiation::Skipping) => {
                skipping = SkippingNegotiator::new(&mut source);
                let n = std::cell::RefCell::new(&mut skipping);
                starts(&mut |id| n.borrow_mut().known_common(id), &mut |id| {
                    n.borrow_mut().add_tip(id)
                });
                &mut skipping
            }
        };
        let mut included;
        let negotiator: &mut dyn Negotiator = if haves.is_some() && !opts.include.is_empty() {
            included = rgit_protocol::v2::IncludeHaves::new(negotiator, opts.include.clone());
            &mut included
        } else {
            negotiator
        };

        let pack_dir = repo.objects_dir().join("pack");
        rgit_fs::create_dir_all_shared(&pack_dir, repo.shared())?;
        let mut tmp = TempFile::with_mode(&pack_dir, rgit_fs::PACK_PREFIX, 0o444, repo.shared())?;
        let tmp_path = tmp.path().to_path_buf();
        let mut file = tmp.file_mut().try_clone()?;

        let ip_opts = index_pack_options(repo);
        let (tx, rx) = mpsc::sync_channel::<Vec<u8>>(64);
        let proto = &mut self.proto;
        let show_progress = !opts.no_progress;
        let meters = opts.meters.when(show_progress);
        // A promisor pack is always kept; with object checks git hands the
        // pack to `index-pack --strict`, which keeps it too.
        let unpack_limit = if opts.promisor.is_some() || opts.fsck.is_some() {
            0
        } else {
            u64::from(opts.unpack_limit.unwrap_or(0))
        };
        let fsck_hook = match &opts.fsck {
            Some(check) => Some(FsckHook {
                hash: repo.hash,
                check: check.settings(repo.hash, &repo.sink)?,
                gitmodules: Mutex::new(Vec::new()),
                sink: repo.sink.clone(),
            }),
            None => None,
        };
        let hook_ref = fsck_hook.as_ref();
        let cancel = self.cancel.as_ref();
        let (outcome, indexed) = std::thread::scope(|s| {
            let worker = s.spawn(move || {
                let mut meter =
                    ip::meter::PackMeter::new(None, true, meters).unpack_below(unpack_limit);
                let mut reader = ChannelReader {
                    rx,
                    buf: Vec::new(),
                    pos: 0,
                };
                ip::index_pack(
                    Input::Stream {
                        reader: &mut reader,
                        dest: &mut file,
                        dest_path: &tmp_path,
                    },
                    &ip_opts,
                    Some(odb as &dyn ObjectDb),
                    hook_ref.map(|h| h as &dyn ip::ObjectHook),
                    Some(&mut meter),
                )
            });
            let trace = std::cell::RefCell::new(trace_packfile());
            let sink = |data: &[u8]| {
                if let Some(c) = cancel {
                    c.check()?;
                }
                if let Some(f) = trace.borrow_mut().as_mut() {
                    let _ = f.write_all(data);
                }
                tx.send(data.to_vec())
                    .map_err(|_| io::Error::other("index-pack stopped"))
            };
            let outcome: rgit_protocol::Result<FetchOutcome> = match proto {
                Proto::V2(client) => client.fetch(&args, negotiator, progress, sink),
                Proto::V0 { client, .. } => {
                    let c = client.as_mut().expect("connected above");
                    c.fetch(&args, negotiator, progress, sink)
                }
                Proto::Helper(_) => unreachable!("helpers fetch above"),
                Proto::Bundle { .. } | Proto::Dumb { .. } => unreachable!("handled above"),
            };
            drop(tx);
            let indexed = match worker.join() {
                Ok(r) => r,
                Err(panic) => std::panic::resume_unwind(panic),
            };
            (outcome, indexed)
        });
        // An object that fsck rejects stops the indexing while the pack
        // may still be coming in: that error is the one to report, not
        // the failed write to the stopped indexer.
        if outcome.is_err() {
            self.check_cancel()?;
        }
        let outcome = match (outcome, &indexed) {
            (Err(_), Err(ip::Error::Hook(msg))) => {
                repo.sink.fatal(msg);
                let failed = opts
                    .fsck
                    .as_ref()
                    .map(|c| c.failed.clone())
                    .unwrap_or_default();
                return Err(Error::fatal(failed));
            }
            (outcome, _) => outcome?,
        };
        let mut outcome = outcome;
        let uris = std::mem::take(&mut outcome.packfile_uris);
        if let Some(info) = &outcome.shallow_info {
            let merged = self.shallow_info.get_or_insert_with(ShallowInfo::default);
            merged.shallow.extend(info.shallow.iter().copied());
            merged.unshallow.extend(info.unshallow.iter().copied());
        }
        // A stateful v0/v1 connection is used up after the pack.
        if let Proto::V0 { client, .. } = &mut self.proto {
            let stateless = client.as_ref().is_some_and(|c| c.is_stateless());
            if outcome.packfile && !stateless {
                if let Some(c) = client.take() {
                    c.into_inner().close()?;
                }
            }
        }
        if !outcome.packfile {
            return Ok(None);
        }
        let indexed = match indexed {
            Err(ip::Error::Hook(msg)) => {
                // git: `fatal: fsck error in packed object`, then the
                // caller's own line.
                repo.sink.fatal(&msg);
                let failed = opts
                    .fsck
                    .as_ref()
                    .map(|c| c.failed.clone())
                    .unwrap_or_default();
                return Err(Error::fatal(failed));
            }
            r => r?,
        };
        // `.gitmodules` blobs named by the pack's trees: those in the pack
        // are checked now, the others once every pack is here.
        let mut gitmodules_elsewhere = Vec::new();
        if let Some(hook) = &fsck_hook {
            let named = hook.take_gitmodules();
            let failed = check_gitmodules_in_pack(
                repo,
                hook,
                tmp.path(),
                &indexed,
                named,
                &mut gitmodules_elsewhere,
            )?;
            if failed {
                repo.sink.fatal(messages::FSCK_ERROR);
                let last = opts
                    .fsck
                    .as_ref()
                    .map(|c| c.failed.clone())
                    .unwrap_or_default();
                return Err(Error::fatal(last));
            }
        }
        // An empty pack (e.g. deepening to the current depth) is not kept.
        if indexed.objects().is_empty() && uris.is_empty() {
            return Ok(None);
        }
        let mut objects: HashSet<ObjectId> = indexed.objects().iter().map(|o| o.id).collect();
        // A shallow v0/v1 server lists all its shallow commits up front;
        // those that came with the pack are shallow here too (v2 sends
        // them in its shallow-info).
        if let Proto::V0 { adv, .. } = &self.proto {
            let reached: Vec<ObjectId> = adv
                .shallow
                .iter()
                .filter(|id| objects.contains(id))
                .copied()
                .collect();
            if !reached.is_empty() {
                let merged = self.shallow_info.get_or_insert_with(ShallowInfo::default);
                for id in reached {
                    if !merged.shallow.contains(&id) {
                        merged.shallow.push(id);
                    }
                }
            }
        }
        // Objects in the pack as sent (without bases appended for a thin
        // pack): below the unpack limit they become loose objects.
        let sent = indexed.objects().len() as u64 - indexed.local_objects();
        let unpack = opts.promisor.is_none()
            && opts.fsck.is_none()
            // With packfile URIs git keeps the inline pack as it is.
            && uris.is_empty()
            && opts
                .unpack_limit
                .is_some_and(|limit| sent < u64::from(limit));
        if uris.is_empty() && !shallow_transfer(repo, opts) {
            trace_child(&index_argv(
                self.program == "clone",
                show_progress,
                unpack,
                opts,
                sent,
            ));
        }
        if unpack {
            unpack_to_loose(repo, &tmp, &indexed)?;
            drop(tmp);
            return Ok(Some(ReceivedPack {
                objects,
                pack: None,
                keep: None,
                more_keeps: Vec::new(),
                rounds: outcome.rounds,
                wanted_refs: outcome.wanted_refs,
            }));
        }
        let mut received = ReceivedPack {
            objects: HashSet::new(),
            pack: None,
            keep: None,
            more_keeps: Vec::new(),
            rounds: outcome.rounds,
            wanted_refs: std::mem::take(&mut outcome.wanted_refs),
        };
        if !indexed.objects().is_empty() {
            let stored = store_pack(repo, tmp, &indexed, opts.promisor.as_deref())?;
            received.pack = Some(stored.0);
            received.keep = stored.1;
        }
        if !uris.is_empty() {
            if let Err(e) = self.fetch_uris(
                repo,
                &uris,
                fsck_hook.as_ref(),
                opts.promisor.as_deref(),
                &mut received,
            ) {
                received.release();
                return Err(e);
            }
            if self.program == "clone" {
                rgit_trace::trace2::region_leave();
            }
            objects.extend(received.objects.drain());
            if let Some(hook) = &fsck_hook {
                gitmodules_elsewhere.extend(hook.take_gitmodules());
            }
            // Observed from git 2.56.0: `git fetch` leaves the `.keep`
            // file of the inline pack in place when packs came from URIs
            // (clone removes it with the others).
            if self.program != "clone" {
                received.keep = None;
            }
        }
        repo.rescan_packs();
        // Observed from git 2.56.0: only clone checks the `.gitmodules`
        // blobs that arrived in another pack than their tree.
        let check_elsewhere = self.program == "clone";
        if let Some(hook) = fsck_hook.as_ref().filter(|_| check_elsewhere) {
            if check_gitmodules_elsewhere(repo, hook, gitmodules_elsewhere) {
                received.release();
                return Err(Error::fatal(messages::FSCK_FAILED));
            }
        }
        received.objects = objects;
        Ok(Some(received))
    }

    /// Download, index and keep the packs of a `packfile-uris` section,
    /// in order, like git's `http-fetch --packfile`. Each is checked
    /// against the hash the server sent. Their `.keep` files join
    /// `received.more_keeps`, their objects `received.objects`; with
    /// `hook`, the `.gitmodules` blobs their trees name and they do not
    /// contain are left in it.
    fn fetch_uris(
        &self,
        repo: &LocalRepo,
        uris: &[(String, String)],
        hook: Option<&FsckHook>,
        promisor: Option<&str>,
        received: &mut ReceivedPack,
    ) -> Result<()> {
        // Observed from git 2.56.0: only clone traces the region, and the
        // caller leaves it on success (git does not when it dies).
        if self.program == "clone" {
            rgit_trace::trace2::region_enter("fetch-pack", "packfile-uris", None, true);
            rgit_trace::trace2::data_int(
                "fetch-pack",
                "packfile-uris/count",
                uris.len() as i64,
                true,
            );
        }
        let env = rgit_config::SystemEnv::default();
        let sink = &self.options.sink;
        let settings = Settings {
            env: &env,
            config: &self.config,
            ip: self.ip,
            base_env: self.base_env.clone(),
            sink: sink.clone(),
            credentials: self.credentials.clone(),
            resolver: self.resolver.clone(),
        };
        let pack_dir = repo.objects_dir().join("pack");
        for (hash, uri) in uris {
            self.check_cancel()?;
            let mut body = rgit_http::download_stream(uri, &settings).map_err(|e| {
                // git's `http-fetch` reports the failure, then fetch-pack
                // finds no `pack\t<hash>` line in its output.
                if redact() {
                    let (scheme, host) = uri_scheme_host(uri);
                    sink.fatal(&messages::failed_to_get_url(scheme, host));
                } else {
                    sink.fatal(&messages::unable_to_get_pack_file(uri));
                }
                match &e {
                    rgit_http::Error::Access { reason, .. } => sink.info(reason),
                    other => sink.info(&other.to_string()),
                }
                Error::fatal(messages::NO_HTTP_FETCH_OUTPUT)
            })?;
            let mut tmp =
                TempFile::with_mode(&pack_dir, rgit_fs::PACK_PREFIX, 0o444, repo.shared())?;
            let tmp_path = tmp.path().to_path_buf();
            let mut file = tmp.file_mut().try_clone()?;
            let indexed = ip::index_pack(
                Input::Stream {
                    reader: &mut body,
                    dest: &mut file,
                    dest_path: &tmp_path,
                },
                &index_pack_options(repo),
                Some(&repo.odb as &dyn ObjectDb),
                hook.map(|h| h as &dyn ip::ObjectHook),
                None,
            );
            let indexed = match indexed {
                Err(ip::Error::Hook(msg)) => {
                    repo.sink.fatal(&msg);
                    return Err(Error::fatal(messages::NO_HTTP_FETCH_OUTPUT));
                }
                r => r?,
            };
            if let Some(hook) = hook {
                let named = hook.take_gitmodules();
                let mut elsewhere = Vec::new();
                if check_gitmodules_in_pack(repo, hook, &tmp_path, &indexed, named, &mut elsewhere)?
                {
                    repo.sink.fatal(messages::FSCK_ERROR);
                    return Err(Error::fatal(messages::NO_HTTP_FETCH_OUTPUT));
                }
                hook.gitmodules
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .extend(elsewhere);
            }
            let checksum = indexed.checksum().to_hex();
            // From a promisor remote these are promisor packs too.
            let stored = store_pack(repo, tmp, &indexed, promisor)?;
            received.more_keeps.extend(stored.1);
            received
                .objects
                .extend(indexed.objects().iter().map(|o| o.id));
            if checksum != *hash {
                return Err(Error::fatal(messages::pack_hash_mismatch(uri, hash)));
            }
        }
        Ok(())
    }

    /// `fetch --negotiate-only` over protocol v2: negotiate from `tips`
    /// with `negotiation` and return the commits the server has in common
    /// with us. `None` when the session is not protocol v2; an error when
    /// the server lacks `wait-for-done`.
    pub fn negotiate_only(
        &mut self,
        repo: &LocalRepo,
        tips: &[ObjectId],
        negotiation: Negotiation,
        server_options: &[String],
    ) -> Result<Option<Vec<ObjectId>>> {
        let Proto::V2(client) = &mut self.proto else {
            return Ok(None);
        };
        if !client.supports_wait_for_done() {
            return Err(Error::fatal(messages::NO_WAIT_FOR_DONE));
        }
        let odb = &repo.odb;
        let shallow: HashSet<ObjectId> = repo.shallow().into_iter().collect();
        let mut source = |id: &ObjectId| {
            let mut info = graph::commit_info(odb, id)?;
            if shallow.contains(id) {
                info.parents.clear();
            }
            Some(info)
        };
        let mut consecutive;
        let mut skipping;
        let mut noop = rgit_protocol::v2::NoopNegotiator;
        let negotiator: &mut dyn Negotiator = match negotiation {
            Negotiation::Noop => &mut noop,
            Negotiation::Consecutive => {
                consecutive = ConsecutiveNegotiator::new(&mut source);
                for id in tips {
                    consecutive.add_tip(*id);
                }
                &mut consecutive
            }
            Negotiation::Skipping => {
                skipping = SkippingNegotiator::new(&mut source);
                for id in tips {
                    skipping.add_tip(*id);
                }
                &mut skipping
            }
        };
        let outcome = client.negotiate_only(server_options, negotiator)?;
        Ok(Some(outcome.common))
    }

    /// End the session (flush on stateful connections) and wait for the
    /// remote side.
    pub fn close(self) -> Result<()> {
        match self.proto {
            Proto::V2(mut client) => {
                client.close()?;
                client.into_inner().close()?;
            }
            Proto::V0 {
                client: Some(mut client),
                ..
            } => {
                // The service may end any way after the final flush.
                client.close()?;
                let _ = client.into_inner().close();
            }
            Proto::V0 { client: None, .. } | Proto::Bundle { .. } | Proto::Dumb { .. } => {}
            Proto::Helper(h) => h.helper.disconnect()?,
        }
        Ok(())
    }

    /// End the session without a final flush and wait for the remote
    /// side, however it ends: a server still waiting for a request then
    /// reports the hang-up before this returns.
    pub fn hang_up(self) {
        match self.proto {
            Proto::V2(client) => {
                let _ = client.into_inner().close();
            }
            Proto::V0 {
                client: Some(client),
                ..
            } => {
                let _ = client.into_inner().close();
            }
            Proto::Helper(h) => {
                let _ = h.helper.disconnect();
            }
            Proto::V0 { client: None, .. } | Proto::Bundle { .. } | Proto::Dumb { .. } => {}
        }
    }

    /// A session with a dumb HTTP server: its refs are read at once.
    pub fn with_dumb(
        url: &str,
        http: rgit_http::DumbHttp,
        settings: &ConnectSettings<'_>,
        program: &'static str,
    ) -> Result<Session> {
        let mut remote = crate::dumb::DumbRemote::new(http, settings.sink.clone());
        let refs = remote.refs()?;
        let mut caps = Capabilities::new();
        caps.push(
            "object-format",
            Some(remote.object_format().name().to_owned()),
        );
        let mut options = ConnectOptions::new(Service::UploadPack);
        options.trace_name = Some(program.to_owned());
        options.sink = settings.sink.clone();
        Ok(Session {
            proto: Proto::Dumb {
                remote: Box::new(remote),
                refs,
                caps,
            },
            url: url.to_owned(),
            transport: None,
            options,
            program,
            shallow_info: None,
            config: settings.config.clone(),
            base_env: settings.base_env.clone(),
            ip: settings.ip,
            uri_protocols: None,
            sideband_all: false,
            cancel: settings.cancel.clone(),
            credentials: settings.credentials.clone(),
            resolver: settings.resolver.clone(),
        })
    }

    /// A session with a remote helper that has no `connect`: set the
    /// usual options and read its `list`.
    /// A session through a helper that got its standard options already.
    fn with_helper(
        url: &str,
        mut helper: Helper,
        settings: &ConnectSettings<'_>,
        program: &'static str,
    ) -> Result<Session> {
        let list = helper.list(false)?;
        let format = list
            .object_format
            .as_deref()
            .and_then(HashKind::from_name)
            .unwrap_or(HashKind::Sha1);
        let refs = listed_refs(&list, format);
        let mut options = ConnectOptions::new(Service::UploadPack);
        options.trace_name = Some(program.to_owned());
        options.sink = settings.sink.clone();
        Ok(Session {
            proto: Proto::Helper(HelperSession {
                helper,
                refs,
                format,
                caps: Capabilities::default(),
                debug: settings.env.var("GIT_TRANSPORT_HELPER_DEBUG").is_some(),
            }),
            url: url.to_owned(),
            transport: None,
            options,
            program,
            shallow_info: None,
            // Helpers without `connect` speak no pack protocol.
            config: settings.config.clone(),
            base_env: settings.base_env.clone(),
            ip: settings.ip,
            uri_protocols: None,
            sideband_all: false,
            cancel: settings.cancel.clone(),
            credentials: settings.credentials.clone(),
            resolver: settings.resolver.clone(),
        })
    }

    /// Whether the remote is a helper that can only `import`: its refs
    /// are listed without values, [`Session::import_refs`] brings them in.
    pub fn needs_import(&self) -> bool {
        match &self.proto {
            Proto::Helper(h) => {
                let caps = h.helper.capabilities();
                caps.import && !caps.fetch
            }
            _ => false,
        }
    }

    /// `option <name> <value>` for a remote helper (an unsupported option
    /// is ignored); nothing for other remotes.
    pub fn helper_option(&mut self, name: &str, value: &str) -> Result<()> {
        if let Proto::Helper(h) = &mut self.proto {
            h.helper.set_option(name, value)?;
        }
        Ok(())
    }

    /// Import the remote refs `names` (a symbolic ref stands for its
    /// target) through `git fast-import` and fill in their values in
    /// `refs` from the helper's private refs. Nothing for other remotes.
    pub fn import_refs(
        &mut self,
        repo: &LocalRepo,
        refs: &mut [RemoteRef],
        names: &[Vec<u8>],
    ) -> Result<()> {
        let Proto::Helper(h) = &mut self.proto else {
            return Ok(());
        };
        let target = |name: &[u8]| -> Vec<u8> {
            h.refs
                .iter()
                .find(|r| r.name == name)
                .and_then(|r| r.symref_target.clone())
                .unwrap_or_else(|| name.to_vec())
        };
        let list: Vec<String> = names
            .iter()
            .map(|n| rgit_bstr::from_bytes(&target(n)).into_owned())
            .collect();
        if list.is_empty() {
            return Ok(());
        }
        let stats = if h.debug { "--stats" } else { "--quiet" };
        h.helper
            .import(&list, &["--allow-unsafe-features".into(), stats.into()])
            .map_err(|e| Error::fatal(e.to_string()))?;
        repo.rescan_packs();
        let caps = h.helper.capabilities().clone();
        for name in &list {
            let Some(private) = caps.private_ref(name) else {
                continue;
            };
            let oid = repo
                .resolve(&private)
                .ok_or_else(|| Error::fatal(messages::could_not_read_ref(&private)))?;
            for r in refs.iter_mut().chain(h.refs.iter_mut()) {
                let symref_to = r.symref_target.as_deref() == Some(name.as_bytes());
                if r.name == name.as_bytes() || symref_to {
                    r.oid = Some(oid);
                }
            }
        }
        Ok(())
    }
}

/// The refs of a helper's `list` in the object format it names (SHA-1
/// when it names none); see [`listed_refs`].
pub fn helper_refs(list: &rgit_transport::helper::RefList) -> Vec<RemoteRef> {
    let format = list
        .object_format
        .as_deref()
        .and_then(HashKind::from_name)
        .unwrap_or(HashKind::Sha1);
    listed_refs(list, format)
}

/// The refs of a helper's `list`: unknown values (`?`) are the null id,
/// a symbolic ref has the value of its target (as `ls-remote` shows).
fn listed_refs(list: &rgit_transport::helper::RefList, format: HashKind) -> Vec<RemoteRef> {
    let value = |v: Option<&String>| {
        v.and_then(|v| ObjectId::from_hex(format, v.as_bytes()).ok())
            .unwrap_or_else(|| ObjectId::null(format))
    };
    list.refs
        .iter()
        .map(|r| {
            let oid = match &r.symref {
                Some(t) => value(
                    list.refs
                        .iter()
                        .find(|x| &x.name == t)
                        .and_then(|x| x.value.as_ref()),
                ),
                None => value(r.value.as_ref()),
            };
            RemoteRef {
                name: r.name.clone().into_bytes(),
                oid: Some(oid),
                symref_target: r.symref.clone().map(String::into_bytes),
                peeled: None,
            }
        })
        .collect()
}

/// `fetch` through a helper: the helper stores the objects itself.
fn helper_fetch(
    h: &mut HelperSession,
    repo: &LocalRepo,
    wants: &[ObjectId],
) -> Result<Option<ReceivedPack>> {
    if !h.helper.capabilities().fetch {
        return Ok(None);
    }
    let pairs: Vec<(String, String)> = wants
        .iter()
        .map(|w| {
            let name = h
                .refs
                .iter()
                .find(|r| r.oid == Some(*w) && r.symref_target.is_none())
                .map(|r| rgit_bstr::from_bytes(&r.name).into_owned())
                .unwrap_or_else(|| w.to_hex());
            (w.to_hex(), name)
        })
        .collect();
    let reply = h.helper.fetch(&pairs)?;
    repo.rescan_packs();
    let mut locks = reply.locks.into_iter();
    let keep = locks.next();
    for extra in locks {
        let _ = std::fs::remove_file(extra);
    }
    Ok(Some(ReceivedPack {
        pack: None,
        keep,
        more_keeps: Vec::new(),
        objects: HashSet::new(),
        rounds: 0,
        wanted_refs: Vec::new(),
    }))
}

/// Settings for [`Session::fetch_pack`].
#[derive(Debug, Clone, Default)]
pub struct PackOptions {
    /// Ask the server not to send progress (`no-progress`).
    pub no_progress: bool,
    /// Where the meters of the received pack are drawn when progress is
    /// shown (not `no_progress`).
    pub meters: rgit_progress::Meters,
    /// Ask for tags pointing at sent objects (`include-tag`).
    pub include_tag: bool,
    /// `server-option=` lines.
    pub server_options: Vec<String>,
    /// Store packs with fewer objects than this as loose objects
    /// (`fetch.unpackLimit`); `None` always keeps the pack.
    pub unpack_limit: Option<u32>,
    /// `--negotiation-restrict`: the only tips the negotiation walks from
    /// (`None`: every ref, `HEAD` and the alternates' refs).
    pub tips: Option<Vec<ObjectId>>,
    /// `--negotiation-include`: commits offered first as plain `have`
    /// lines (not walked, not counted as new haves).
    pub include: Vec<ObjectId>,
    /// `deepen <depth>` (`--depth`, `--deepen`, `--unshallow`).
    pub deepen: Option<u32>,
    /// `deepen-relative` (`--deepen`).
    pub deepen_relative: bool,
    /// `deepen-since <time>` (`--shallow-since`).
    pub deepen_since: Option<i64>,
    /// `deepen-not <rev>` (`--shallow-exclude`).
    pub deepen_not: Vec<String>,
    /// `fetch.negotiationAlgorithm`.
    pub negotiation: Negotiation,
    /// Refs asked for by name (`want-ref`, protocol v2 servers with
    /// `ref-in-want`) instead of by object.
    pub want_refs: Vec<String>,
    /// Check every received object (`fetch.fsckObjects`,
    /// `transfer.fsckObjects`).
    pub fsck: Option<FsckCheck>,
    /// `filter <spec>` (partial clone); dropped with a warning when the
    /// server does not support filters.
    pub filter: Option<String>,
    /// The server is a promisor remote: the pack is always kept and marked
    /// with a `.promisor` file holding this text.
    pub promisor: Option<String>,
}

/// Object checks of `fetch.fsckObjects` / `transfer.fsckObjects`, at the
/// severities of `fetch.fsck.<msg-id>` (`fsck.<msg-id>` does not apply,
/// as observed from git).
#[derive(Debug, Clone)]
pub struct FsckCheck {
    /// The `fetch.fsck.*` entries in config order: key (lower case) and
    /// value. git checks them only when a pack arrives
    /// ([`FsckCheck::settings`]).
    pub entries: Vec<(String, Option<String>)>,
    /// The last fatal line when an object fails (it differs between
    /// fetch and clone).
    pub failed: String,
}

/// [`FsckCheck`] after its entries were checked.
#[derive(Debug, Default)]
struct FsckSettings {
    /// Severities set by `fetch.fsck.<msg-id>`.
    severities: Vec<(MsgId, Severity)>,
    /// Objects not checked (`fetch.fsck.skipList`).
    skip: HashSet<ObjectId>,
}

impl FsckCheck {
    /// The checks the configuration asks for; `failed` as in
    /// [`FsckCheck::failed`].
    pub fn from_config(
        config: &rgit_config::ConfigSet,
        _hash: HashKind,
        failed: &str,
    ) -> Option<FsckCheck> {
        let on = config
            .bool("fetch.fsckobjects")
            .ok()
            .flatten()
            .or_else(|| config.bool("transfer.fsckobjects").ok().flatten())
            .unwrap_or(false);
        if !on {
            return None;
        }
        let entries = config
            .entries()
            .iter()
            .filter_map(|entry| {
                let name = String::from_utf8_lossy(&entry.name);
                let key = name.strip_prefix("fetch.fsck.")?;
                if key.contains('.') {
                    return None;
                }
                let value = entry.value.as_ref().map(|v| v.to_str_lossy().into_owned());
                Some((key.to_ascii_lowercase(), value))
            })
            .collect();
        Some(FsckCheck {
            entries,
            failed: failed.to_owned(),
        })
    }

    /// Check the entries like git when a pack arrives. git's fetch checks
    /// the values itself (a missing value or an unknown severity ends it,
    /// unknown ids are skipped with a warning) and hands the rest to
    /// index-pack, which reads the skip lists and refuses to demote the ids
    /// that stop a check; its failures end with [`FsckCheck::failed`].
    fn settings(&self, hash: HashKind, sink: &Sink) -> Result<FsckSettings> {
        let mut passed = Vec::new();
        for (key, value) in &self.entries {
            let Some(value) = value else {
                let name = format!("fetch.fsck.{key}");
                sink.error(&messages::missing_config_value(&name));
                return Err(Error::fatal(messages::unable_to_parse_config(&name)));
            };
            if key != "skiplist" {
                if !rgit_object::fsck::is_known_id(key) {
                    sink.warning(&messages::skipping_unknown_msg_id(key));
                    continue;
                }
                if rgit_object::fsck::parse_severity(value).is_none() {
                    return Err(Error::fatal(rgit_object::messages::fsck::unknown_severity(
                        value,
                    )));
                }
            }
            passed.push((key, value));
        }
        let child_failed = |msg: String| {
            sink.fatal(&msg);
            Error::fatal(self.failed.clone())
        };
        let mut out = FsckSettings::default();
        for (key, value) in passed {
            if key == "skiplist" {
                let data = std::fs::read(value)
                    .map_err(|_| child_failed(messages::could_not_open_skiplist(value)))?;
                let ids = rgit_object::fsck::parse_skiplist(hash, &data).map_err(child_failed)?;
                out.skip.extend(ids);
                continue;
            }
            if let Some(setting) =
                rgit_object::fsck::check_setting(key, value).map_err(child_failed)?
            {
                out.severities.push(setting);
            }
        }
        Ok(out)
    }
}

impl FsckSettings {
    /// What `fsck` only warns about is an error here, as it is for the
    /// receiving side (`hasDotgit`, `hasDot`, `hasDotdot`, ...): fetching
    /// with `fetch.fsckObjects` keeps such a tree out of the repository.
    /// A setting for the message itself stands.
    fn severity(&self, id: MsgId) -> Severity {
        self.severities
            .iter()
            .rev()
            .find(|(i, _)| *i == id)
            .map_or_else(
                || match id.default_severity() {
                    Severity::Warn => Severity::Error,
                    severity => severity,
                },
                |(_, s)| *s,
            )
    }
}

/// Runs [`FsckCheck`] on each object index-pack resolves.
struct FsckHook {
    hash: rgit_hash::HashKind,
    check: FsckSettings,
    /// `.gitmodules` blobs named by the trees seen so far.
    gitmodules: Mutex<Vec<ObjectId>>,
    /// Where the findings go (from the index-pack thread).
    sink: Sink,
}

impl FsckHook {
    /// The `.gitmodules` blobs named since the last call.
    fn take_gitmodules(&self) -> Vec<ObjectId> {
        std::mem::take(&mut *self.gitmodules.lock().unwrap_or_else(|p| p.into_inner()))
    }

    /// Report the findings for `.gitmodules` blob `id` (git prints each
    /// finding of a submodule name once per key of that submodule);
    /// `true` if one is an error.
    fn check_gitmodules(&self, id: &ObjectId, kind: rgit_object::ObjectKind, data: &[u8]) -> bool {
        let findings = if kind == rgit_object::ObjectKind::Blob {
            rgit_submodule::fsck::check(data)
        } else {
            vec![(MsgId::GitmodulesBlob, messages::GITMODULES_BLOB.to_owned())]
        };
        let mut failed = false;
        for (msg_id, text) in findings {
            let finding = format!("{}: {text}", msg_id.name());
            match self.check.severity(msg_id) {
                Severity::Ignore => {}
                Severity::Warn | Severity::Info => {
                    self.sink.warning(&messages::fsck_finding(id, &finding));
                }
                Severity::Error | Severity::Fatal => {
                    self.sink.error(&messages::fsck_finding(id, &finding));
                    failed = true;
                }
            }
        }
        failed
    }
}

/// Check the `.gitmodules` blobs `named` that are in the pack just indexed
/// (`pack_path`, not yet stored); the others go to `elsewhere`. `true` if
/// one fails.
fn check_gitmodules_in_pack(
    repo: &LocalRepo,
    hook: &FsckHook,
    pack_path: &Path,
    indexed: &ip::IndexedPack,
    named: Vec<ObjectId>,
    elsewhere: &mut Vec<ObjectId>,
) -> Result<bool> {
    let mut named: Vec<ObjectId> = named
        .into_iter()
        .filter(|id| !hook.check.skip.contains(id))
        .collect();
    named.sort();
    named.dedup();
    if named.is_empty() {
        return Ok(false);
    }
    let in_pack: HashSet<ObjectId> = indexed.objects().iter().map(|o| o.id).collect();
    let idx = indexed.index_bytes(IndexVersion::default())?;
    let pack = rgit_pack::Pack::with_index(idx, pack_path, repo.hash)
        .map_err(|e| Error::fatal(e.to_string()))?;
    let mut cache = rgit_pack::DeltaBaseCache::default();
    let mut failed = false;
    for id in named {
        if !in_pack.contains(&id) {
            elsewhere.push(id);
            continue;
        }
        match pack.read(&id, &mut cache) {
            Ok(Some(obj)) => failed |= hook.check_gitmodules(&id, obj.kind, &obj.data),
            _ => elsewhere.push(id),
        }
    }
    Ok(failed)
}

/// Check the `.gitmodules` blobs that were not in the pack naming them,
/// once every pack is stored (missing ones are skipped). `true` if one
/// fails.
fn check_gitmodules_elsewhere(repo: &LocalRepo, hook: &FsckHook, mut ids: Vec<ObjectId>) -> bool {
    ids.sort();
    ids.dedup();
    let mut failed = false;
    for id in ids {
        if hook.check.skip.contains(&id) {
            continue;
        }
        if let Ok(Some(obj)) = repo.odb.read(&id) {
            failed |= hook.check_gitmodules(&id, obj.kind, &obj.data);
        }
    }
    failed
}

/// `GIT_TRACE_REDACT` (default true).
fn redact() -> bool {
    match rgit_trace::setting("GIT_TRACE_REDACT") {
        None => true,
        Some(v) => rgit_config::value::parse_bool(Some(v.as_encoded_bytes())).unwrap_or(true),
    }
}

/// The scheme and host (without port or user) of `uri`.
fn uri_scheme_host(uri: &str) -> (&str, &str) {
    let Some((scheme, rest)) = uri.split_once("://") else {
        return ("", uri);
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = authority.rsplit_once('@').map_or(authority, |(_, h)| h);
    let host = if host.starts_with('[') {
        host.split_once(']')
            .map_or(host, |(h, _)| &host[..h.len() + 1])
    } else {
        host.split(':').next().unwrap_or(host)
    };
    (scheme, host)
}

impl ip::ObjectHook for FsckHook {
    fn object(
        &self,
        id: &ObjectId,
        kind: rgit_pack::ObjectKind,
        data: &[u8],
    ) -> std::result::Result<(), String> {
        if self.check.skip.contains(id) {
            return Ok(());
        }
        if kind == rgit_pack::ObjectKind::Tree {
            let mut found = Vec::new();
            for e in rgit_object::TreeIter::new(self.hash, data) {
                let Ok(e) = e else { break };
                if e.mode_bits & 0o170000 == 0o100000
                    && rgit_object::fsck::special_file(e.name)
                        == Some(rgit_object::fsck::SpecialFile::Gitmodules)
                {
                    found.push(e.oid);
                }
            }
            if !found.is_empty() {
                self.gitmodules
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .extend(found);
            }
        }
        let okind = match kind {
            rgit_pack::ObjectKind::Commit => rgit_object::ObjectKind::Commit,
            rgit_pack::ObjectKind::Tree => rgit_object::ObjectKind::Tree,
            rgit_pack::ObjectKind::Blob => rgit_object::ObjectKind::Blob,
            rgit_pack::ObjectKind::Tag => rgit_object::ObjectKind::Tag,
        };
        let mut failed = false;
        let mut lines: Vec<(Level, String)> = Vec::new();
        rgit_object::fsck::check_object(
            okind,
            self.hash,
            data,
            &rgit_object::fsck::Options::default(),
            &mut |f| {
                match self.check.severity(f.id) {
                    Severity::Ignore => {}
                    Severity::Warn | Severity::Info => {
                        lines.push((Level::Warning, messages::fsck_finding(id, &f)));
                    }
                    Severity::Error | Severity::Fatal => {
                        if let Some(c) = &f.cause {
                            lines.push((Level::Error, c.to_string()));
                        }
                        lines.push((Level::Error, messages::fsck_finding(id, &f)));
                        failed = true;
                        return rgit_object::fsck::Control::Stop;
                    }
                }
                rgit_object::fsck::Control::Continue
            },
        );
        for (level, text) in lines {
            self.sink.message(level, &text);
        }
        if failed {
            Err(messages::FSCK_ERROR.to_string())
        } else {
            Ok(())
        }
    }
}

/// The negotiation algorithm (`fetch.negotiationAlgorithm`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Negotiation {
    /// Every commit, newest first.
    #[default]
    Consecutive,
    /// Skip a growing number of commits after each `have`.
    Skipping,
    /// No `have` lines at all.
    Noop,
}

impl Negotiation {
    /// `fetch.negotiationAlgorithm` (`default` and unset: `skipping` under
    /// `feature.experimental`, else `consecutive`). An unknown value is an
    /// error.
    pub fn from_config(config: &ConfigSet) -> Result<Negotiation> {
        let experimental = config
            .bool("feature.experimental")
            .ok()
            .flatten()
            .unwrap_or(false);
        let default = if experimental {
            Negotiation::Skipping
        } else {
            Negotiation::Consecutive
        };
        let Some(v) = config
            .string("fetch.negotiationalgorithm")
            .map_err(|e| Error::fatal(e.to_string()))?
        else {
            return Ok(default);
        };
        let v = v.to_str_lossy();
        Ok(match v.to_ascii_lowercase().as_str() {
            "consecutive" => Negotiation::Consecutive,
            "skipping" => Negotiation::Skipping,
            "noop" => Negotiation::Noop,
            "default" => default,
            _ => return Err(Error::fatal(messages::unknown_negotiation_algorithm(&v))),
        })
    }
}

impl PackOptions {
    /// Whether the history is to be deepened or cut.
    pub fn deepens(&self) -> bool {
        self.deepen.is_some() || self.deepen_since.is_some() || !self.deepen_not.is_empty()
    }
}

/// A pack stored by [`Session::fetch_pack`].
#[derive(Debug, Clone)]
pub struct ReceivedPack {
    /// Path of the `.pack` file; `None` when the objects were stored as
    /// loose objects.
    pub pack: Option<PathBuf>,
    /// The `.keep` file protecting it until the refs are written.
    pub keep: Option<PathBuf>,
    /// The `.keep` files of the packs downloaded from the URIs of a
    /// `packfile-uris` section (an existing `.keep` is left alone).
    pub more_keeps: Vec<PathBuf>,
    /// Ids of every object in the pack.
    pub objects: HashSet<ObjectId>,
    /// Requests sent during negotiation.
    pub rounds: usize,
    /// The `wanted-refs` section: the objects the server sent for the
    /// refs asked for by name (`want-ref`), as `(object, name)`.
    pub wanted_refs: Vec<(ObjectId, Vec<u8>)>,
}

impl ReceivedPack {
    /// Remove the `.keep` file.
    pub fn release(&self) {
        for k in self.keep.iter().chain(&self.more_keeps) {
            let _ = std::fs::remove_file(k);
        }
    }
}

/// Index the pack read from `reader` and store it in `repo` like a
/// fetched pack (`objects/pack`, with a `.keep` file the caller releases).
/// `GIT_TRACE_PACKFILE` (Documentation/git.adoc): the received pack is
/// written verbatim to the named file (an absolute path; appended to).
fn trace_packfile() -> Option<std::fs::File> {
    let path = rgit_trace::setting("GIT_TRACE_PACKFILE")?;
    if !rgit_fs::path::is_absolute(std::path::Path::new(&path)) {
        return None;
    }
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
        .ok()
}

pub fn store_pack_stream(repo: &LocalRepo, reader: &mut dyn Read) -> Result<ReceivedPack> {
    index_stream(repo, reader, None, &rgit_progress::Meters::hidden(), None)
}

/// Index the pack read from `reader` (with meters titled `title` drawn
/// to `progress`, objects checked with `fsck`) and store it like a fetched
/// pack, kept until the caller releases it.
pub(crate) fn index_stream(
    repo: &LocalRepo,
    reader: &mut dyn Read,
    title: Option<&str>,
    progress: &rgit_progress::Meters,
    fsck: Option<&FsckCheck>,
) -> Result<ReceivedPack> {
    let pack_dir = repo.objects_dir().join("pack");
    rgit_fs::create_dir_all_shared(&pack_dir, repo.shared())?;
    let mut tmp = TempFile::with_mode(&pack_dir, rgit_fs::PACK_PREFIX, 0o444, repo.shared())?;
    let tmp_path = tmp.path().to_path_buf();
    let mut file = tmp.file_mut().try_clone()?;
    let ip_opts = index_pack_options(repo);
    let fsck_hook = match fsck {
        Some(check) => Some(FsckHook {
            hash: repo.hash,
            check: check.settings(repo.hash, &repo.sink)?,
            gitmodules: Mutex::new(Vec::new()),
            sink: repo.sink.clone(),
        }),
        None => None,
    };
    let mut meter = ip::meter::PackMeter::new(title, true, progress.clone());
    let indexed = ip::index_pack(
        Input::Stream {
            reader,
            dest: &mut file,
            dest_path: &tmp_path,
        },
        &ip_opts,
        Some(&repo.odb as &dyn ObjectDb),
        fsck_hook.as_ref().map(|h| h as &dyn ip::ObjectHook),
        Some(&mut meter),
    );
    let indexed = match indexed {
        Err(ip::Error::Hook(msg)) => {
            repo.sink.fatal(&msg);
            let failed = fsck.map(|c| c.failed.clone()).unwrap_or_default();
            return Err(Error::fatal(failed));
        }
        r => r?,
    };
    let stored = store_pack(repo, tmp, &indexed, None)?;
    repo.rescan_packs();
    Ok(ReceivedPack {
        objects: indexed.objects().iter().map(|o| o.id).collect(),
        pack: Some(stored.0),
        keep: stored.1,
        more_keeps: Vec::new(),
        rounds: 0,
        wanted_refs: Vec::new(),
    })
}

fn index_pack_options(repo: &LocalRepo) -> Options {
    let cfg = &repo.config;
    let mut o = Options::new(repo.hash);
    o.fix_thin = true;
    o.threads = cfg
        .int("pack.threads")
        .ok()
        .flatten()
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(0);
    o.compression_level = cfg
        .int("core.loosecompression")
        .ok()
        .flatten()
        .or_else(|| cfg.int("core.compression").ok().flatten())
        .unwrap_or(1) as i32;
    o.big_file_threshold = repo.odb.big_file_threshold();
    o
}

/// Write the objects of the received pack (except bases appended to
/// complete a thin pack) as loose objects, like `git unpack-objects`.
fn unpack_to_loose(repo: &LocalRepo, tmp: &TempFile, indexed: &ip::IndexedPack) -> Result<()> {
    let idx = indexed.index_bytes(IndexVersion::default())?;
    let pack = rgit_pack::Pack::with_index(idx, tmp.path(), repo.hash)
        .map_err(|e| Error::fatal(e.to_string()))?;
    let mut cache = rgit_pack::DeltaBaseCache::default();
    let sent = indexed.objects().len() - indexed.local_objects() as usize;
    for o in &indexed.objects()[..sent] {
        // The empty tree is known without being stored; git writes it.
        if o.id != repo.hash.empty_tree() && repo.has_object(&o.id) {
            continue;
        }
        // Large whole objects are copied as a stream.
        if !o.delta {
            let size = pack.object_info(o.offset).map(|(_, s)| s).unwrap_or(0);
            if repo.odb.is_big(size) {
                if let Ok(Some((kind, size, mut r))) = pack.stream_at(o.offset) {
                    repo.odb.loose().write_stream(kind, size, &mut r)?;
                    continue;
                }
            }
        }
        let obj = pack
            .read_at(o.offset, &mut cache, &mut |_| None)
            .map_err(|e| Error::fatal(e.to_string()))?;
        repo.odb.write(obj.kind, &obj.data)?;
    }
    Ok(())
}

/// Move the received pack to `pack-<checksum>.pack` with `.keep`, `.rev`
/// and `.idx` next to it.
fn store_pack(
    repo: &LocalRepo,
    tmp: TempFile,
    indexed: &ip::IndexedPack,
    promisor: Option<&str>,
) -> Result<(PathBuf, Option<PathBuf>)> {
    let dir = tmp.path().parent().expect("in objects/pack").to_path_buf();
    let base = dir.join(format!("pack-{}", indexed.checksum().to_hex()));
    let with = |ext: &str| base.with_extension(ext);
    let keep = with("keep");
    let kept = write_keep(&keep)?;
    if let Some(text) = promisor {
        write_file(
            &with("promisor"),
            "tmp_promisor_",
            repo.shared(),
            text.as_bytes(),
        )?;
    }
    tmp.persist(with("pack"))?;
    let write_rev = repo
        .config
        .bool("pack.writereverseindex")
        .ok()
        .flatten()
        .unwrap_or(true);
    if write_rev {
        write_file(
            &with("rev"),
            "tmp_rev_",
            repo.shared(),
            &indexed.rev_bytes()?,
        )?;
    }
    let version = match repo.config.int("pack.indexversion").ok().flatten() {
        Some(1) => IndexVersion {
            version: 1,
            ..IndexVersion::default()
        },
        _ => IndexVersion::default(),
    };
    write_file(
        &with("idx"),
        "tmp_idx_",
        repo.shared(),
        &indexed.index_bytes(version)?,
    )?;
    Ok((with("pack"), kept.then_some(keep)))
}

fn write_file(
    dest: &Path,
    prefix: &str,
    shared: rgit_fs::SharedRepository,
    data: &[u8],
) -> Result<()> {
    let dir = dest.parent().unwrap_or(Path::new("."));
    let mut tmp = TempFile::with_mode(dir, prefix, 0o444, shared)?;
    tmp.file_mut().write_all(data)?;
    tmp.persist(dest)?;
    Ok(())
}

/// git runs `index-pack` or `unpack-objects` for a received pack and
/// `rev-list` for the connectivity check as child processes; rgit does
/// that work in-process and reports it in `GIT_TRACE` and as trace2
/// `child_start` / `child_exit` events with the command line git uses.
pub fn trace_child(args: &[String]) {
    let argv = rgit_trace::trace2::git_argv(args);
    rgit_trace::trace_run_command::<String>(&[], &argv);
    if let Some(t) = rgit_trace::trace2::child_start(Default::default(), &argv) {
        t.exit(i64::from(std::process::id()), 0);
    }
}

/// A transfer that may change the shallow boundary: git runs its
/// children with `--shallow-file`, which rgit does not report.
fn shallow_transfer(repo: &LocalRepo, opts: &PackOptions) -> bool {
    opts.deepen.is_some()
        || opts.deepen_since.is_some()
        || !opts.deepen_not.is_empty()
        || repo.shallow_file().exists()
}

/// The command line git uses to store a received pack of `count` objects
/// (observed from git 2.56): `unpack-objects` below the unpack limit,
/// else `index-pack`; `--keep` when the pack is kept whatever its size
/// (clone, `fetch -k`), else the pack header it read to decide.
fn index_argv(
    clone: bool,
    progress: bool,
    unpack: bool,
    opts: &PackOptions,
    count: u64,
) -> Vec<String> {
    let header = format!("--pack_header=2,{count}");
    if unpack {
        let mut args = vec!["unpack-objects".to_owned()];
        if !progress {
            args.push("-q".to_owned());
        }
        args.push(header);
        return args;
    }
    let mut args = vec!["index-pack".to_owned(), "--stdin".to_owned()];
    if progress {
        args.push("-v".to_owned());
    }
    args.push("--fix-thin".to_owned());
    let forced_keep = opts.unpack_limit.is_none();
    if opts
        .unpack_limit
        .is_none_or(|limit| count >= u64::from(limit))
    {
        args.push(format!(
            "--keep=fetch-pack {} on {}",
            std::process::id(),
            rgit_ident::system::hostname()
        ));
    }
    if clone && opts.promisor.is_none() {
        args.push("--check-self-contained-and-connected".to_owned());
    }
    if opts.promisor.is_some() {
        args.push("--promisor".to_owned());
    }
    if !forced_keep {
        args.push(header);
    }
    if opts.fsck.is_some() {
        args.push(
            if opts.promisor.is_some() {
                "--fsck-objects"
            } else {
                "--strict"
            }
            .to_owned(),
        );
    }
    args
}

/// Create the `.keep` file; `false` if one exists already (the pack was
/// there before and stays kept).
fn write_keep(path: &Path) -> Result<bool> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    match o.open(path) {
        Ok(mut f) => {
            writeln!(
                f,
                "fetch-pack {} on {}",
                std::process::id(),
                rgit_ident::system::hostname()
            )?;
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(e.into()),
    }
}

/// A connection that notes whether any byte was read.
struct Watched {
    inner: Box<dyn Connection>,
    read_any: Arc<AtomicBool>,
}

impl Read for Watched {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        if n > 0 {
            self.read_any.store(true, Ordering::Relaxed);
        }
        Ok(n)
    }
}

impl Write for Watched {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.inner.write(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Connection for Watched {
    fn is_stateless(&self) -> bool {
        self.inner.is_stateless()
    }
    fn end_request(&mut self) -> rgit_transport::Result<()> {
        self.inner.end_request()
    }
    fn split(&mut self) -> (&mut (dyn Read + Send), &mut dyn rgit_transport::WriteHalf) {
        self.inner.split()
    }
    fn close(self: Box<Self>) -> rgit_transport::Result<()> {
        self.inner.close()
    }
}

/// The pack data arriving from the protocol thread.
struct ChannelReader {
    rx: mpsc::Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

impl Read for ChannelReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.buf.len() {
            match self.rx.recv() {
                Ok(b) => {
                    self.buf = b;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scheme_and_host_for_messages() {
        // As in http-fetch's "failed to get 'http' url from '127.0.0.1'".
        assert_eq!(
            uri_scheme_host("http://u:pw@127.0.0.1:8080/a/b.pack"),
            ("http", "127.0.0.1")
        );
        assert_eq!(uri_scheme_host("https://[::1]:1/x"), ("https", "[::1]"));
        assert_eq!(uri_scheme_host("https://host"), ("https", "host"));
    }

    fn fsck() -> Option<FsckCheck> {
        Some(FsckCheck {
            entries: Vec::new(),
            failed: String::new(),
        })
    }

    #[test]
    fn index_command_lines_as_git_runs_them() {
        let keep = format!(
            "--keep=fetch-pack {} on {}",
            std::process::id(),
            rgit_ident::system::hostname()
        );
        let fetch = PackOptions {
            unpack_limit: Some(100),
            ..PackOptions::default()
        };
        // Below the unpack limit.
        assert_eq!(
            index_argv(false, false, true, &fetch, 3),
            ["unpack-objects", "-q", "--pack_header=2,3"]
        );
        assert_eq!(
            index_argv(false, true, true, &fetch, 3),
            ["unpack-objects", "--pack_header=2,3"]
        );
        // At the limit.
        assert_eq!(
            index_argv(false, false, false, &fetch, 100),
            [
                "index-pack",
                "--stdin",
                "--fix-thin",
                &keep,
                "--pack_header=2,100"
            ]
        );
        // Object checks below the limit.
        let checked = PackOptions {
            fsck: fsck(),
            ..fetch.clone()
        };
        assert_eq!(
            index_argv(false, true, false, &checked, 3),
            [
                "index-pack",
                "--stdin",
                "-v",
                "--fix-thin",
                "--pack_header=2,3",
                "--strict"
            ]
        );
        // Clone (always kept).
        assert_eq!(
            index_argv(true, false, false, &PackOptions::default(), 3),
            [
                "index-pack",
                "--stdin",
                "--fix-thin",
                &keep,
                "--check-self-contained-and-connected"
            ]
        );
        // Partial clone with object checks, then a lazy fetch.
        let partial = PackOptions {
            promisor: Some(String::new()),
            fsck: fsck(),
            ..PackOptions::default()
        };
        assert_eq!(
            index_argv(true, false, false, &partial, 3),
            [
                "index-pack",
                "--stdin",
                "--fix-thin",
                &keep,
                "--promisor",
                "--fsck-objects"
            ]
        );
        let lazy = PackOptions {
            unpack_limit: Some(100),
            ..partial
        };
        assert_eq!(
            index_argv(false, false, false, &lazy, 1),
            [
                "index-pack",
                "--stdin",
                "--fix-thin",
                "--promisor",
                "--pack_header=2,1",
                "--fsck-objects"
            ]
        );
    }
}
