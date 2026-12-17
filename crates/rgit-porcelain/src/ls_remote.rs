// SPDX-License-Identifier: MIT
//! `git ls-remote`: the references a remote advertises ([`list`]) and
//! the entries the command shows of them ([`entries`]), shared by
//! `rgit ls-remote` and the facade's `Repository::ls_remote`.

use std::io::Write as _;

use bstr::ByteSlice;
use rgit_pathspec::wildmatch::{WildmatchFlags, wildmatch};
use rgit_protocol::v2::{Client, LsRefsArgs, RemoteRef};
use rgit_protocol::{Capabilities, Packet, ProtocolVersion, Reader};
use rgit_transport::helper::{HelperContext, Target};
use rgit_transport::{ConnectOptions, Connection, Service, Settings};

use rgit_hash::ObjectId;

use crate::messages::ls_remote as msg;
use crate::{Error, Result};

/// What to ask the remote for ([`list`]).
#[derive(Debug, Clone, Default)]
pub struct Query {
    /// Only `refs/heads/` (`--branches`).
    pub branches: bool,
    /// Only `refs/tags/` (`--tags`).
    pub tags: bool,
    /// The program to run on the remote side (`--upload-pack`), else
    /// `remote.<name>.uploadpack`.
    pub upload_pack: Option<String>,
    /// Server options (`-o`); empty: `remote.<name>.serverOption`.
    pub server_options: Vec<String>,
    /// Opens SSH locations instead of running `ssh` (a library host's own
    /// SSH).
    pub connector: Option<std::sync::Arc<dyn rgit_transport::connector::Connector>>,
    /// Serves a local repository in this process
    /// ([`ConnectOptions::local_connector`]).
    pub local_connector: Option<std::sync::Arc<dyn rgit_transport::connector::Connector>>,
}

fn fatal(e: &dyn std::fmt::Display) -> Error {
    Error::fatal(e.to_string())
}

/// Skip the `# service=git-upload-pack` header and its flush in front of
/// a smart HTTP advertisement.
fn skip_service_header(reader: &mut Reader<Box<dyn Connection>>) -> rgit_protocol::Result<()> {
    if !reader.get_ref().is_stateless() {
        return Ok(());
    }
    if matches!(reader.peek()?, Some(Packet::Data(d)) if d.starts_with(b"# service=")) {
        reader.read()?;
        match reader.read()? {
            Packet::Flush => {}
            other => return Err(other.unexpected()),
        }
    }
    Ok(())
}

/// The error for a bundle file that cannot be read.
pub fn bundle_open_error(url: &str, e: rgit_fetch::bundle::OpenError) -> Error {
    use rgit_bundle::HeaderError;
    match e {
        rgit_fetch::bundle::OpenError::CannotOpen(e) => fatal(&e),
        rgit_fetch::bundle::OpenError::Header(HeaderError::NotABundle) => {
            Error::fatal(rgit_bundle::messages::not_a_bundle(url))
        }
        rgit_fetch::bundle::OpenError::Header(HeaderError::Error(m) | HeaderError::Fatal(m)) => {
            Error::fatal(m)
        }
        rgit_fetch::bundle::OpenError::Header(HeaderError::Io(e)) => fatal(&e),
    }
}

/// The references the remote at `url` advertises (`git ls-remote`):
/// read from a bundle file, listed by a remote helper, asked with
/// protocol v2 `ls-refs` (restricted by `query`), read from a v0/v1
/// advertisement or from a dumb HTTP server. `remote` is the remote's
/// configuration (its `uploadpack`, `serverOption`, `vcs`); messages go
/// to `settings.sink`.
///
/// # Errors
///
/// The protocol is not allowed, the remote cannot be reached or read,
/// server options with a v0/v1 server (git's messages).
pub fn list(
    url: &str,
    remote: &rgit_remote::Remote,
    query: &Query,
    settings: &Settings<'_>,
    helper_ctx: &HelperContext,
) -> Result<Vec<RemoteRef>> {
    if let Some(path) = rgit_fetch::bundle::bundle_path(url) {
        return match rgit_fetch::bundle::open(&path) {
            Ok(b) => Ok(rgit_fetch::bundle::remote_refs(&b.header)),
            Err(e) => Err(bundle_open_error(url, e)),
        };
    }
    let sink = &settings.sink;
    let protocol = helper_ctx
        .vcs
        .clone()
        .unwrap_or_else(|| rgit_fetch::protocol_name(url));
    rgit_remote::check_allowed(protocol.as_bytes(), settings.config, settings.env)
        .map_err(|e| fatal(&e))?;
    let target = rgit_http::target_for(url, settings, helper_ctx).map_err(|e| fatal(&e))?;
    let version =
        rgit_fetch::protocol_version(settings.config, settings.env).map_err(|e| fatal(&e))?;
    let (transport, helper) = match target {
        Some(Target::Transport(t)) => (Some(t), None),
        Some(Target::Helper(mut h)) => {
            h.standard_options(false, 1).map_err(|e| fatal(&e))?;
            // Protocol v2 goes through `stateless-connect` when the helper
            // offers it.
            if version == ProtocolVersion::V2 && h.capabilities().stateless_connect {
                match h
                    .stateless_connect(Service::UploadPack, helper_ctx)
                    .map_err(|e| fatal(&e))?
                {
                    Ok(t) => (Some(t), None),
                    Err(h) => (None, Some(Box::new(h))),
                }
            } else {
                (None, Some(h))
            }
        }
        None => (None, None),
    };
    if let Some(mut helper) = helper {
        let list = helper.list(false).map_err(|e| fatal(&e))?;
        helper.disconnect().map_err(|e| fatal(&e))?;
        return Ok(rgit_fetch::helper_refs(&list));
    }
    let Some(mut transport) = transport else {
        return Err(Error::fatal(msg::no_remote_helper(
            url.split("://").next().unwrap_or(url),
        )));
    };
    let mut options = ConnectOptions::new(Service::UploadPack);
    options.sink = sink.clone();
    options.program = query.upload_pack.clone().or_else(|| {
        remote
            .upload_pack
            .as_ref()
            .map(|p| p.to_str_lossy().into_owned())
    });
    options.protocol_version = version;
    options.trace_name = Some("ls-remote".into());
    options.connector = query.connector.clone();
    options.local_connector = query.local_connector.clone();
    let conn = match transport.connect(&options) {
        Ok(c) => c,
        Err(e) => {
            // A dumb HTTP server: its `info/refs` and `HEAD`.
            let Some(Ok(dumb)) = transport
                .take_dumb()
                .map(|d| d.downcast::<rgit_http::DumbHttp>())
            else {
                return Err(fatal(&e));
            };
            let mut remote = rgit_fetch::dumb::DumbRemote::new(*dumb, sink.clone());
            return remote.refs().map_err(|e| fatal(&e));
        }
    };
    let mut reader = Reader::new(conn, "ls-remote");
    skip_service_header(&mut reader).map_err(|e| fatal(&e))?;
    // A service that ends without saying anything (no repository, a
    // failing upload-pack) has printed its own error already.
    if reader.peek().map_err(|e| fatal(&e))?.is_none() {
        let _ = reader.into_inner().close();
        return Err(Error::fatal(msg::READ_FAILED));
    }
    match ProtocolVersion::read(&mut reader).map_err(|e| fatal(&e))? {
        ProtocolVersion::V2 => {
            let caps = Capabilities::read_v2(&mut reader).map_err(|e| fatal(&e))?;
            let mut client = Client::with_capabilities(reader, caps).map_err(|e| fatal(&e))?;
            let mut ls = LsRefsArgs::standard();
            // `-o` replaces `remote.<name>.serverOption`.
            ls.server_options = if query.server_options.is_empty() {
                remote
                    .server_options
                    .iter()
                    .map(|o| o.to_str_lossy().into_owned())
                    .collect()
            } else {
                query.server_options.clone()
            };
            if query.branches {
                ls.ref_prefixes.push("refs/heads/".into());
            }
            if query.tags {
                ls.ref_prefixes.push("refs/tags/".into());
            }
            let refs = client.ls_refs(&ls).map_err(|e| fatal(&e))?;
            client.close().map_err(|e| fatal(&e))?;
            client.into_inner().close().map_err(|e| fatal(&e))?;
            Ok(refs)
        }
        v => {
            // The advertisement is read first, as git does: a server that
            // is still writing it would otherwise fail on a closed pipe.
            let refs = rgit_protocol::v0::read_advertisement(&mut reader, v)
                .map_err(|e| fatal(&e))?
                .refs;
            if !query.server_options.is_empty() {
                sink.hint(rgit_fetch::messages::SERVER_OPTIONS_HINT);
                return Err(Error::fatal(rgit_fetch::messages::SERVER_OPTIONS_NEED_V2));
            }
            let mut conn = reader.into_inner();
            if !conn.is_stateless() {
                // End the session: a flush packet instead of wants. A
                // server that is gone already does not need it.
                let _ = conn.write_all(b"0000");
                let _ = conn.end_request();
            }
            // How the server ends after the flush does not matter (git
            // does not look at its exit status either).
            let _ = conn.close();
            Ok(refs)
        }
    }
}

/// Tail match of git's ls-remote patterns: `<pattern>` matches a ref whose
/// name is the pattern or ends in `/<pattern>` (globs allowed).
pub fn tail_match(patterns: &[String], name: &[u8]) -> bool {
    if patterns.is_empty() {
        return true;
    }
    patterns.iter().any(|p| {
        let glob = format!("*/{p}");
        wildmatch(p.as_bytes(), name, WildmatchFlags::NONE)
            || wildmatch(glob.as_bytes(), name, WildmatchFlags::NONE)
    })
}

/// Which of the listed references to show ([`entries`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct Show<'a> {
    /// Only `refs/heads/` (with `tags`: and `refs/tags/`).
    pub branches: bool,
    /// Only `refs/tags/` (with `branches`: and `refs/heads/`).
    pub tags: bool,
    /// Only names below `refs/`, no peeled `^{}` entries (`--refs`).
    pub refs_only: bool,
    /// The targets of symbolic references (`--symref`).
    pub symref: bool,
    /// Tail patterns ([`tail_match`]).
    pub patterns: &'a [String],
}

/// One line of the listing.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// The reference name (`<name>^{}` for a peeled tag).
    pub name: String,
    /// Its value.
    pub oid: ObjectId,
    /// The target of a symbolic reference (with [`Show::symref`]).
    pub symref: Option<String>,
}

/// Whether the reference `name` passes the name filters of `show`
/// (`refs_only`, `branches`, `tags`, `patterns`).
pub fn shows(show: &Show<'_>, name: &[u8]) -> bool {
    if show.refs_only && !name.starts_with(b"refs/") {
        return false;
    }
    if (show.branches || show.tags)
        && !((show.branches && name.starts_with(b"refs/heads/"))
            || (show.tags && name.starts_with(b"refs/tags/")))
    {
        return false;
    }
    tail_match(show.patterns, name)
}

/// The entries `git ls-remote` shows of `refs`, in their order: unborn
/// references are left out, then the [`Show`] filters apply; a peeled
/// tag follows its tag as `<name>^{}`.
pub fn entries(refs: &[RemoteRef], show: &Show<'_>) -> Vec<Entry> {
    let mut out = Vec::new();
    for r in refs {
        let Some(oid) = r.oid else { continue };
        let name = r.name.as_slice();
        if !shows(show, name) {
            continue;
        }
        let name = rgit_bstr::from_bytes(name).into_owned();
        let target = r
            .symref_target
            .as_ref()
            .filter(|_| show.symref)
            .map(|t| rgit_bstr::from_bytes(t).into_owned());
        let peeled = r.peeled.filter(|_| !show.refs_only);
        out.push(Entry {
            name: name.clone(),
            oid,
            symref: target,
        });
        if let Some(p) = peeled {
            let peeled_name = format!("{name}^{{}}");
            if tail_match(show.patterns, peeled_name.as_bytes()) {
                out.push(Entry {
                    name: peeled_name,
                    oid: p,
                    symref: None,
                });
            }
        }
    }
    out
}
