// SPDX-License-Identifier: MIT
//! Serving fetch and push from an open [`Repository`].
//!
//! A server that embeds rgit answers `git fetch`/`git clone`
//! ([`upload_pack`]) and `git push` ([`receive_pack`]) in its own process,
//! on one shared [`Repository`] handle, without starting a child process
//! (no `pack-objects`, `index-pack`, hook scripts, `git` or `rgit`
//! binary). The two calls speak the wire protocol on any [`Read`] and
//! [`Write`]; the transport (smart HTTP, SSH, a socket, a test duplex) is
//! the caller's.
//!
//! Nothing here reads the environment or the current directory: the
//! protocol version the client asked for (the value of the `GIT_PROTOCOL`
//! environment variable or the `Git-Protocol` HTTP header) is passed in
//! ([`Protocol::from_git_protocol`]), the namespace is the one the handle
//! was opened with ([`OpenOptions::namespace`](crate::OpenOptions::namespace)),
//! hooks are Rust callbacks ([`ReceiveHooks`]) and the work stops when the
//! [`Cancel`] token is cancelled.
//!
//! The calls are blocking. From async code run them on a blocking thread
//! (`spawn_blocking`) with a channel-backed reader and writer.
//!
//! # Smart HTTP
//!
//! Smart HTTP needs the same two calls, once per request:
//!
//! * `GET /info/refs?service=git-upload-pack`: the call with
//!   `advertise_refs` and `stateless_rpc` set and an empty input. The
//!   response is `# service=git-upload-pack`, a flush packet and then the
//!   output of the call (the `# service` header is the HTTP layer's, for
//!   protocol v2 it is left out).
//! * `POST /git-upload-pack`: the call with `stateless_rpc` set, the
//!   request body as the input, the output as the response body.
//!
//! `git-receive-pack` is the same with [`receive_pack`]. Over SSH both
//! calls run once per connection with the options at their defaults
//! (stateful, advertisement included).
//!
//! ```no_run
//! use rgit::serve::{self, Protocol, UploadPackOptions};
//! use rgit::{Cancel, Repository};
//!
//! # fn demo(body: &[u8], git_protocol_header: Option<&str>) -> rgit::Result<()> {
//! let repo = Repository::open("/srv/git/project.git")?;
//! let mut options = UploadPackOptions::default();
//! options.protocol = Protocol::from_git_protocol(git_protocol_header);
//! options.stateless_rpc = true;
//! let mut response = Vec::new();
//! serve::upload_pack(&repo, &options, body, &mut response, &Cancel::new())?;
//! # Ok(())
//! # }
//! ```
//!
//! A push with a hook that refuses pushes to `refs/heads/protected`:
//!
//! ```no_run
//! use rgit::serve::{self, HookContext, HookUpdate, HookVerdict, ReceiveHooks, ReceivePackOptions};
//! use rgit::{Cancel, Repository};
//!
//! struct Policy;
//! impl ReceiveHooks for Policy {
//!     fn update(&self, ctx: &HookContext<'_>, update: &HookUpdate) -> HookVerdict {
//!         if update.name == "refs/heads/protected" {
//!             ctx.message("protected branch");
//!             return HookVerdict::Refuse;
//!         }
//!         HookVerdict::Accept
//!     }
//! }
//!
//! # fn demo(input: impl std::io::Read, output: impl std::io::Write + Send) -> rgit::Result<()> {
//! let repo = Repository::open("/srv/git/project.git")?;
//! let options = ReceivePackOptions::default();
//! serve::receive_pack(&repo, &options, &Policy, input, output, &Cancel::new())?;
//! # Ok(())
//! # }
//! ```

use std::io::{Read, Write};
use std::path::Path;

use rgit_odb::LooseOptions;
use rgit_refs::RefStore;
use rgit_server::receive_pack as rp;
use rgit_server::upload_pack as up;

pub use rgit_server::receive_pack::{
    AcceptAll, HookContext, HookUpdate, HookVerdict, ProcReceiveOk, ProcReceiveOutcome,
    ReceiveHooks,
};

pub use crate::quarantine::{NewObject, NewObjects, QuarantineView};
use crate::{Cancel, Error, Repository, Result};

/// The wire protocol version a client asked for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Default)]
pub enum Protocol {
    /// The original protocol (no `version=` in `GIT_PROTOCOL`).
    #[default]
    V0,
    /// Version 1: v0 with a `version 1` line first.
    V1,
    /// Version 2 (`gitprotocol-v2`): commands instead of one advertisement.
    /// A push is always served with v0 or v1 (git has no v2 for it).
    V2,
}

impl Protocol {
    /// The version in a `GIT_PROTOCOL` value (`version=2`, possibly with
    /// other colon-separated parameters), the highest one named; versions
    /// this library does not know are ignored. `None` or an empty value
    /// is [`Protocol::V0`]. Pass the `Git-Protocol` header of an HTTP
    /// request or the `GIT_PROTOCOL` variable of an SSH session here.
    #[must_use]
    pub fn from_git_protocol(value: Option<&str>) -> Protocol {
        let mut best = Protocol::V0;
        for part in value.unwrap_or_default().split(':') {
            let found = match part.strip_prefix("version=") {
                Some("1") => Protocol::V1,
                Some("2") => Protocol::V2,
                _ => continue,
            };
            best = best.max(found);
        }
        best
    }

    fn wire(self) -> rgit_protocol::ProtocolVersion {
        match self {
            Protocol::V0 => rgit_protocol::ProtocolVersion::V0,
            Protocol::V1 => rgit_protocol::ProtocolVersion::V1,
            Protocol::V2 => rgit_protocol::ProtocolVersion::V2,
        }
    }
}

/// How [`upload_pack`] serves.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct UploadPackOptions {
    /// The protocol version the client asked for.
    pub protocol: Protocol,
    /// One request, one response (smart HTTP): without it the call serves
    /// a whole connection, advertisement first (v0, v1).
    pub stateless_rpc: bool,
    /// Only write the advertisement (`GET /info/refs`) and return.
    pub advertise_refs: bool,
}

/// How [`receive_pack`] serves.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct ReceivePackOptions {
    /// The protocol version the client asked for ([`Protocol::V2`] is
    /// served as v0: git's `receive-pack` has no version 2).
    pub protocol: Protocol,
    /// One request, one response (smart HTTP): without it the call serves
    /// a whole connection, advertisement first.
    pub stateless_rpc: bool,
    /// Only write the advertisement (`GET /info/refs`) and return.
    pub advertise_refs: bool,
    /// Do not send progress messages (`receive-pack --quiet`).
    pub quiet: bool,
    /// Skip the check that the new tips are fully connected.
    pub skip_connectivity_check: bool,
    /// The `agent=` capability to advertise (default: rgit's own).
    pub agent: Option<String>,
    /// The session id to advertise with `transfer.advertiseSID`.
    pub session_id: Option<String>,
    /// The nonce to advertise for signed pushes (the caller makes it, as
    /// the `receive.certNonce*` settings describe).
    pub push_cert_nonce: Option<String>,
}

fn refused(message: impl Into<String>) -> Error {
    Error::Refused {
        message: message.into(),
        diagnostics: Vec::new(),
    }
}

fn io_error(repo: &Repository, e: std::io::Error) -> Error {
    if rgit_progress::callback::is_cancelled(&e) {
        return Error::Cancelled;
    }
    Error::io(repo.git_dir(), e)
}

/// The namespace the handle was opened with, as the services take it.
fn namespace(repo: &Repository) -> Option<&str> {
    repo.namespace.as_deref().filter(|n| !n.is_empty())
}

/// Where the attributes of the repository come from, for the `delta`
/// attribute of the packs a fetch gets: the files outside the work tree
/// (as the handle's environment names them), the work tree and its index.
fn delta_attributes(repo: &Repository) -> rgit_server::pack_gen::delta_attr::DeltaAttributes<'_> {
    let options = rgit_porcelain::worktree_content::attribute_options(
        &repo.config,
        Some(repo.common_dir()),
        &*repo.env,
    );
    let work_tree = repo.work_dir().map(Path::to_path_buf);
    let hash = repo.object_format();
    rgit_server::pack_gen::delta_attr::DeltaAttributes::new(options, work_tree, move || {
        let index = match repo.work_dir() {
            Some(_) => repo.read_index().ok(),
            None => None,
        };
        index.unwrap_or_else(|| rgit_index::Index::new(hash))
    })
}

/// Answers a fetch (`git-upload-pack`): reads the request from `input`
/// and writes the response (the advertisement, the negotiation, the pack)
/// to `output`.
///
/// The pack is made in this process, on a thread of its own that ends
/// before the call returns; no child process is started. Features that
/// would need one are refused: a `sparse:oid=` filter and the program of
/// `uploadpack.packObjectsHook` (which is ignored). `cancel` stops the
/// pack at its next object; the call then returns [`Error::Cancelled`]
/// (a failed write to the client cancels it as well, so use a token per
/// request).
///
/// # Errors
/// [`Error::Refused`] for a request the service refuses or a protocol
/// violation (the client was told, as far as the protocol allows),
/// [`Error::Io`] when reading or writing fails, [`Error::Cancelled`].
pub fn upload_pack<R: Read, W: Write>(
    repo: &Repository,
    options: &UploadPackOptions,
    input: R,
    output: W,
    cancel: &Cancel,
) -> Result<()> {
    cancel.check()?;
    let hash = repo.object_format();
    let shallow = rgit_fetch::shallow::read(
        &rgit_fetch::shallow::file_for(repo.common_dir(), &*repo.env),
        hash,
    );
    // `-delta` in the attributes keeps objects out of the delta search.
    let attributes = delta_attributes(repo);
    let served = up::Repository {
        hash,
        odb: &repo.odb,
        refs: &repo.refs,
        config: &repo.config,
        shallow,
        attributes: Some(&attributes),
    };
    let mut opts = up::Options::in_process();
    opts.protocol = options.protocol.wire();
    opts.stateless_rpc = options.stateless_rpc;
    opts.advertise_refs = options.advertise_refs;
    opts.namespace = namespace(repo).map(str::to_owned);
    opts.cancel = Some(cancel.clone());
    let result = up::upload_pack(&served, &opts, input, output);
    if cancel.is_cancelled() && result.is_err() {
        return Err(Error::Cancelled);
    }
    result.map_err(|e| match e {
        up::Error::Fatal(m) | up::Error::Refused(m) => refused(m),
        up::Error::Io(e) => io_error(repo, e),
    })
}

/// Answers a push (`git-receive-pack`): advertises the references, reads
/// the commands and the pack from `input`, checks and stores the objects,
/// asks `hooks`, updates the references and writes the report to
/// `output`.
///
/// The objects of a push go to a quarantine directory of the repository
/// first and are moved in only when every check and `hooks.pre_receive`
/// accepted; a refused or cancelled push leaves no objects and no
/// temporary files behind. References change through the repository's
/// reference transactions, which lock them: pushes to the same reference
/// at the same time have one winner, the others are told
/// `failed to update ref`. The settings (`receive.*`, `transfer.*`) are
/// those of the repository's configuration. Not served: `proc-receive`,
/// `receive.denyCurrentBranch=updateInstead`, the maintenance after a
/// push (`receive.autogc`), see `docs/serving.md`.
///
/// A push that fails or is refused is not an error of the call: the
/// client gets the report (`ng <ref> <reason>`, `unpack failed`) and the
/// call returns `Ok`.
///
/// # Errors
/// [`Error::Refused`] for a protocol violation or a fatal condition,
/// [`Error::Config`] for a `receive.*` value that is not valid,
/// [`Error::Io`] when reading or writing fails, [`Error::Cancelled`].
pub fn receive_pack<R: Read, W: Write + Send>(
    repo: &Repository,
    options: &ReceivePackOptions,
    hooks: &dyn ReceiveHooks,
    input: R,
    output: W,
    cancel: &Cancel,
) -> Result<()> {
    cancel.check()?;
    let hash = repo.object_format();
    let settings = rp::Settings::from_config(&repo.config).map_err(Error::config)?;
    let mut warnings = Vec::new();
    let loose = LooseOptions::from_config(&repo.config, &mut warnings).map_err(Error::config)?;
    let pack = rgit_ingest::PackSettings::from_config(&repo.config).map_err(Error::config)?;
    let objects_dir = repo
        .repo
        .object_dirs()
        .into_iter()
        .next()
        .unwrap_or_else(|| repo.common_dir().join("objects"));
    let cfg = rp::LibraryConfig {
        git_dir: repo.common_dir().to_path_buf(),
        objects_dir,
        hash,
        bare: repo.is_bare(),
        loose,
        pack,
    };
    let store: &dyn RefStore = &repo.refs;
    let mut backend = rp::LibraryBackend::new(cfg, store, hooks);
    let opts = rp::Options {
        stateless_rpc: options.stateless_rpc,
        advertise_refs: options.advertise_refs,
        skip_connectivity_check: options.skip_connectivity_check,
        quiet: options.quiet,
        protocol_v1: options.protocol == Protocol::V1,
        namespace: namespace(repo).map(|n| {
            n.split('/')
                .filter(|c| !c.is_empty())
                .map(|c| format!("refs/namespaces/{c}/"))
                .collect::<String>()
        }),
        agent: options
            .agent
            .clone()
            .unwrap_or_else(|| rgit_protocol::agent::agent().to_string()),
        session_id: options.session_id.clone(),
        push_cert_nonce: options.push_cert_nonce.clone(),
        cancel: Some(cancel.clone()),
        stderr: None,
    };
    let result = rp::serve(&mut backend, &settings, &opts, input, output);
    drop(backend);
    if cancel.is_cancelled() {
        return Err(Error::Cancelled);
    }
    result.map_err(|rp::Fatal(m)| refused(m))
}
