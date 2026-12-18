// SPDX-License-Identifier: MIT
//! `git-upload-pack`: the server side of fetch and clone.
//!
//! Protocol v2 (`Documentation/gitprotocol-v2.adoc`): the capability
//! advertisement and the commands `ls-refs`, `fetch` and `object-info`
//! (and `bundle-uri`, the `bundle.*` configuration). Protocol v0 and
//! v1 (`Documentation/gitprotocol-pack.adoc`): the reference
//! advertisement, `want`/`have` negotiation in all three acknowledgment
//! modes, shallow and filtered requests. Both with namespaces and hidden
//! references (`transfer.hideRefs`). The behaviour not written down in
//! the documentation (messages, the order of sections and capabilities,
//! when `ready` is sent, what `pack-objects` is given) follows
//! observations of the git 2.56 binary.
//!
//! The pack is made in this process ([`crate::pack_gen`]) and streamed
//! to the client on sideband 1, the progress on sideband 2. With
//! [`PackBackend::Child`] (or for `uploadpack.packObjectsHook`, see
//! [`PackBackend::InProcess`]) a `pack-objects` child makes it, as in git;
//! see [`PackObjectsCommand`].
//!
//! ```no_run
//! # fn demo(repo: &rgit_server::upload_pack::Repository<'_>) {
//! use rgit_server::upload_pack::{Options, upload_pack};
//! let mut opts = Options::new(vec!["git".into()]);
//! opts.protocol = rgit_protocol::ProtocolVersion::V2;
//! upload_pack(repo, &opts, std::io::stdin().lock(), std::io::stdout().lock()).unwrap();
//! # }
//! ```

mod bundle_uri;
mod error;
mod fetch;
mod graph;
mod ls_refs;
pub mod messages;
mod object_info;
mod pack;
mod promisor;
mod refs;
mod serve;
mod shallow;
mod v0;

use std::ffi::OsString;
use std::io::{Read, Write};
use std::path::PathBuf;

use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_messages::Level;
use rgit_odb::ObjectDatabase;
use rgit_protocol::ProtocolVersion;
use rgit_refs::RefStore;

pub use error::{Error, Result};

/// The repository that is served.
pub struct Repository<'a> {
    /// Hash algorithm.
    pub hash: HashKind,
    /// Objects.
    pub odb: &'a ObjectDatabase,
    /// References.
    pub refs: &'a dyn RefStore,
    /// The configuration (`uploadpack.*`, `lsrefs.*`, `transfer.*`).
    pub config: &'a ConfigSet,
    /// The repository's own shallow commits (its `shallow` file).
    pub shallow: Vec<ObjectId>,
    /// Where the `delta` attribute is read from (`-delta` keeps objects
    /// out of the delta search); without it the attribute is not applied.
    pub attributes: Option<&'a crate::pack_gen::delta_attr::DeltaAttributes<'a>>,
}

/// How to start `pack-objects`.
///
/// The service runs `<git>... [--shallow-file ""] pack-objects --revs
/// --stdout ...` and writes the revisions to its standard input, the way
/// git's `upload-pack` does. With `uploadpack.packObjectsHook` set (in
/// protected configuration) the hook is run through the shell instead,
/// with `git pack-objects ...` as its arguments.
#[derive(Debug, Clone)]
pub struct PackObjectsCommand {
    /// The command that runs git, e.g. `["/usr/bin/rgit"]`; the global
    /// options and `pack-objects ...` are appended.
    pub git: Vec<OsString>,
    /// Environment for the child on top of this process's (`GIT_DIR` and
    /// the other global options).
    pub env: Vec<(OsString, OsString)>,
}

/// Who makes the pack of a fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PackBackend {
    /// This process, on a thread of its own ([`crate::pack_gen`]); no
    /// child process is started. Two requests are only served by a child,
    /// and only when [`PackObjectsCommand::git`] is set: the command of
    /// `uploadpack.packObjectsHook` (ignored without a command to start)
    /// and a `sparse:oid=` filter (refused without one).
    #[default]
    InProcess,
    /// A `pack-objects` child process, as git does.
    Child,
}

/// A callback, see [`Options::on_activity`].
pub type Activity = Box<dyn Fn() + Send + Sync>;

/// A callback, see [`Options::on_diagnostic`].
pub type Diagnostics = Box<dyn Fn(Level, &str) + Send + Sync>;

/// A callback, see [`Options::on_stderr`].
pub type StderrSink = Box<dyn Fn(&[u8]) + Send + Sync>;

/// How to serve.
pub struct Options {
    /// The protocol version the client asked for (`GIT_PROTOCOL`).
    pub protocol: ProtocolVersion,
    /// `--stateless-rpc`: one request, one response.
    pub stateless_rpc: bool,
    /// `--http-backend-info-refs` / `--advertise-refs`: only the
    /// advertisement.
    pub advertise_refs: bool,
    /// Who makes the pack.
    pub pack_backend: PackBackend,
    /// How to start `pack-objects` where a child is used (see
    /// [`PackBackend`]); an empty [`PackObjectsCommand::git`] starts none.
    pub pack_objects: PackObjectsCommand,
    /// Called whenever the client or `pack-objects` sent something
    /// (`--timeout`: the caller restarts its timer).
    pub on_activity: Option<Activity>,
    /// `GIT_TEST_SIDEBAND_ALL`: `Some(true)` allows `sideband-all` whatever
    /// `uploadpack.allowSidebandAll` says.
    pub sideband_all: Option<bool>,
    /// The namespace whose references are served (`GIT_NAMESPACE`,
    /// gitnamespaces(7)).
    pub namespace: Option<String>,
    /// Receives the messages git's upload-pack prints to its own standard
    /// error, not to the client (an `error:` line before a fatal error, a
    /// `warning:` about the configuration): the level and the text
    /// without prefix or newline. `None` drops them. The command line
    /// prints them with [`rgit_messages::prefixed`].
    pub on_diagnostic: Option<Diagnostics>,
    /// Receives what git's upload-pack writes to its own standard error
    /// when the client asked for no sideband: the progress and error text
    /// of the pack. `None` drops it. The command line writes it to the
    /// process's standard error.
    pub on_stderr: Option<StderrSink>,
    /// The directory configuration files are named relative to in
    /// messages (git names them relative to its current directory).
    /// `None` names them as they were loaded.
    pub message_dir: Option<PathBuf>,
    /// Stops making a pack (the delta search, the writing) once cancelled;
    /// the fetch then fails. A failed write to the client cancels it too,
    /// so give each request a token of its own.
    pub cancel: Option<rgit_progress::callback::Cancel>,
    /// Called now and then while a pack is made in this process, to give
    /// memory back to the system (the allocator's free pages). The command
    /// line sets one.
    pub release_memory: Option<fn()>,
    /// Called with `true` before a pack is made in this process if the
    /// objects of promisor remotes missing here may be fetched for it, with
    /// `false` if they are left out (`--missing=allow-promisor`), as
    /// `pack-objects` decides for itself when it is a child.
    pub lazy_fetch: Option<fn(bool)>,
    /// Called after a pack was made in this process for the messages the
    /// fetching of missing promisor objects was refused with (`warning: ...`
    /// and `fatal: ...` lines); they go to the client on the progress
    /// channel like the standard error of a `pack-objects` child, and a
    /// `fatal:` line replaces the failure's own message.
    pub refusals: Option<fn() -> Vec<String>>,
    /// Read the reverse index of a multi-pack index bitmap from the
    /// index (`false` is the `GIT_TEST_MIDX_READ_RIDX=0` knob of git's
    /// test suite).
    pub midx_read_ridx: bool,
}

impl Options {
    /// Protocol v0, stateful, packs made in this process, with `git` as
    /// the command that runs git where a child is still needed (see
    /// [`PackBackend::InProcess`]).
    pub fn new(git: Vec<OsString>) -> Options {
        Options {
            protocol: ProtocolVersion::V0,
            stateless_rpc: false,
            advertise_refs: false,
            pack_backend: PackBackend::InProcess,
            pack_objects: PackObjectsCommand {
                git,
                env: Vec::new(),
            },
            on_activity: None,
            sideband_all: None,
            namespace: None,
            on_diagnostic: None,
            on_stderr: None,
            message_dir: None,
            cancel: None,
            release_memory: None,
            lazy_fetch: None,
            refusals: None,
            midx_read_ridx: true,
        }
    }

    /// Protocol v0, stateful, and no child process at all: the packs are
    /// made in this process.
    pub fn in_process() -> Options {
        Options::new(Vec::new())
    }

    pub(crate) fn diagnostic(&self, level: Level, text: &str) {
        if let Some(f) = &self.on_diagnostic {
            f(level, text);
        }
    }

    pub(crate) fn active(&self) {
        if let Some(f) = &self.on_activity {
            f();
        }
    }
}

/// Serve one connection: read requests from `input` and write the
/// responses to `output` until the client is done.
///
/// On [`Error::Fatal`] the caller prints `fatal: <message>`, on
/// [`Error::Refused`] `error: <message>`, and exits with 128; the client
/// has been told already where the protocol allows it.
pub fn upload_pack<R: Read, W: Write>(
    repo: &Repository<'_>,
    opts: &Options,
    input: R,
    output: W,
) -> Result<()> {
    match opts.protocol {
        ProtocolVersion::V2 => serve::serve(repo, opts, input, output),
        _ => v0::serve(repo, opts, input, output),
    }
}

/// The settings of the served repository that `upload-pack` reads.
#[derive(Debug, Clone)]
pub(crate) struct Settings {
    /// `uploadpack.allowFilter`.
    pub allow_filter: bool,
    /// `uploadpack.allowTipSHA1InWant` (or `allowAnySHA1InWant`).
    pub allow_tip: bool,
    /// `uploadpack.allowReachableSHA1InWant` (or `allowAnySHA1InWant`).
    pub allow_reachable: bool,
    /// `uploadpack.allowAnySHA1InWant`.
    pub allow_any: bool,
    /// `uploadpack.allowRefInWant`.
    pub allow_ref_in_want: bool,
    /// `uploadpack.allowSidebandAll`.
    pub allow_sideband_all: bool,
    /// `transfer.advertiseSID`.
    pub advertise_sid: bool,
    /// `transfer.advertiseObjectInfo`.
    pub advertise_object_info: bool,
    /// `uploadpack.advertiseBundleURIs`.
    pub advertise_bundle_uris: bool,
    /// `lsrefs.unborn`.
    pub unborn: Unborn,
    /// `uploadpack.keepAlive` in seconds; 0: none.
    pub keep_alive: u64,
    /// `uploadpack.packObjectsHook`, from protected configuration only.
    pub pack_objects_hook: Option<String>,
    /// The `promisor-remote` capability (`promisor.advertise`).
    pub promisor_remotes: Option<String>,
    /// `uploadpack.blobPackfileUri` is set: `fetch` offers
    /// `packfile-uris`.
    pub blob_packfile_uris: bool,
}

/// `lsrefs.unborn`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unborn {
    Advertise,
    Allow,
    Ignore,
}

impl Settings {
    pub fn load(repo: &Repository<'_>, opts: &Options) -> Result<Settings> {
        let config = repo.config;
        check_filter_config(config, opts)?;
        let flag = |name: &str| -> Result<bool> {
            config
                .bool(name)
                .map(|v| v.unwrap_or(false))
                .map_err(|e| Error::fatal(e.to_string()))
        };
        let unborn = match config.string("lsrefs.unborn").ok().flatten() {
            Some(v) if v == "allow" => Unborn::Allow,
            Some(v) if v == "ignore" => Unborn::Ignore,
            _ => Unborn::Advertise,
        };
        let keep_alive = match config
            .int("uploadpack.keepalive")
            .map_err(|e| Error::fatal(e.to_string()))?
        {
            Some(v) if v > 0 => v as u64,
            Some(_) => 0,
            None => 5,
        };
        // Only protected configuration (system, global, command line) may
        // name a command to run: the repository is not trusted.
        let pack_objects_hook = config
            .get_all("uploadpack.packobjectshook")
            .filter(|e| {
                matches!(
                    e.source.scope,
                    rgit_config::Scope::System
                        | rgit_config::Scope::Global
                        | rgit_config::Scope::Command
                )
            })
            .last()
            .and_then(|e| e.value.as_ref())
            .map(|v| v.to_string())
            .filter(|v| !v.is_empty());
        let allow_any = flag("uploadpack.allowanysha1inwant")?;
        Ok(Settings {
            allow_filter: flag("uploadpack.allowfilter")?,
            allow_tip: allow_any || flag("uploadpack.allowtipsha1inwant")?,
            allow_reachable: allow_any || flag("uploadpack.allowreachablesha1inwant")?,
            allow_any,
            allow_ref_in_want: flag("uploadpack.allowrefinwant")?,
            // The variable can only turn it on (an empty one, as the
            // test web server passes it, does not turn it off).
            allow_sideband_all: opts.sideband_all == Some(true)
                || flag("uploadpack.allowsidebandall")?,
            advertise_sid: flag("transfer.advertisesid")?,
            advertise_object_info: flag("transfer.advertiseobjectinfo")?,
            advertise_bundle_uris: flag("uploadpack.advertisebundleuris")?,
            unborn,
            keep_alive,
            pack_objects_hook,
            promisor_remotes: promisor::advertisement(config),
            blob_packfile_uris: config.get("uploadpack.blobpackfileuri").is_some(),
        })
    }
}

/// The `uploadpackfilter.*` variables are read when upload-pack starts, and
/// one that does not parse is fatal: `uploadpackfilter.allow` and
/// `uploadpackfilter.<filter>.allow` are booleans,
/// `uploadpackfilter.tree.maxDepth` an unsigned number.
fn check_filter_config(config: &ConfigSet, opts: &Options) -> Result<()> {
    for e in config.entries() {
        let Some(rest) = e.name.strip_prefix(b"uploadpackfilter.") else {
            continue;
        };
        if rest == b"allow" || rest.ends_with(b".allow") {
            e.bool().map_err(|err| Error::fatal(err.to_string()))?;
        } else if rest == b"tree.maxdepth" {
            if e.value.is_none() {
                return Err(missing_value(e, opts));
            }
            e.int(rgit_config::IntWidth::U64)
                .map_err(|err| Error::fatal(err.to_string()))?;
        }
    }
    // `uploadpack.blobPackfileUri` is a string.
    if let Some(e) = config
        .get_all("uploadpack.blobpackfileuri")
        .find(|e| e.value.is_none())
    {
        return Err(missing_value(e, opts));
    }
    Ok(())
}

/// A variable that needs a value has none: reported as git does.
fn missing_value(e: &rgit_config::Entry, opts: &Options) -> Error {
    use messages as msg;
    let name = String::from_utf8_lossy(&e.name);
    opts.diagnostic(Level::Error, &msg::missing_config_value(&name));
    let fatal = match &e.source.origin {
        rgit_config::Origin::File(p) => {
            let shown = opts
                .message_dir
                .as_deref()
                .and_then(|c| p.strip_prefix(c).ok())
                .unwrap_or(p);
            msg::bad_config_variable(&name, &shown.display().to_string(), e.line)
        }
        rgit_config::Origin::CommandLine => {
            msg::unable_to_parse_config(&name, "command-line config")
        }
        other => msg::unable_to_parse_config(&name, &other.describe()),
    };
    Error::fatal(fatal)
}
