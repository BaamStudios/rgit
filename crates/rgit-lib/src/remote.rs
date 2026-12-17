// SPDX-License-Identifier: MIT
//! Remotes and transfers (ADR 0005, step 10, #732): listing and managing
//! remotes, `fetch`, `push` and `clone`.
//!
//! The work is done by the code the command line uses: the fetch of
//! `rgit_fetch::fetch`, the push core of `rgit_porcelain::push` (matching,
//! checks, leases, exchange, report), the name checks and ref planning of
//! `rgit_porcelain::remote` and the clone pieces of
//! `rgit_porcelain::clone`. What git prints (the ref table, advice) is
//! returned as data instead.
//!
//! Operations of this module read the configuration files again, so they
//! see remotes added through this or another handle since it was opened.

use std::sync::{Arc, Mutex};

use bstr::{BString, ByteSlice};
use rgit_config::{ConfigSet, OverlayEnv};
use rgit_hash::ObjectId;
use rgit_porcelain::push::{self as core, Status as CoreStatus};
use rgit_progress::callback::{Level as SinkLevel, Sink};
use rgit_refs::{IterItem, IterOptions, RefStore, RefUpdate as Update, Target as RefTarget};
use rgit_remote::{RefspecSet, Remotes, TagOpt};
use rgit_transport::credential::CredentialSource;

use crate::{ConfigScope, Error, Repository, Result};

pub use rgit_progress::Meters;
pub use rgit_progress::callback::{Level as MessageLevel, Messages, Progress};
pub use rgit_transport::Service as RemoteService;
pub use rgit_transport::connector::{ConnectRequest, Connector, Resolver, Streams};
pub use rgit_transport::credential::{SharedCredentials, shared as shared_credentials};

/// A configured remote (`remote.<name>.*`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Remote {
    /// The name (`origin`).
    pub name: String,
    /// `remote.<name>.url`, after `url.<base>.insteadOf`.
    pub urls: Vec<String>,
    /// `remote.<name>.pushurl`, after `pushInsteadOf`; empty when pushes
    /// go to [`urls`](Self::urls).
    pub push_urls: Vec<String>,
    /// `remote.<name>.fetch`.
    pub fetch_refspecs: Vec<String>,
    /// `remote.<name>.push`.
    pub push_refspecs: Vec<String>,
    /// The legacy `remotes/<name>` or `branches/<name>` file the remote
    /// comes from instead of the configuration;
    /// [`Repository::rename_remote`] with the same name twice moves it
    /// into the configuration.
    pub legacy_file: Option<std::path::PathBuf>,
}

impl Remote {
    fn from_core(r: &rgit_remote::Remote) -> Remote {
        let strings = |v: &[BString]| v.iter().map(|u| u.to_str_lossy().into_owned()).collect();
        let specs = |s: &RefspecSet| {
            s.items
                .iter()
                .map(|r| r.as_bstr().to_str_lossy().into_owned())
                .collect()
        };
        Remote {
            name: r.name.to_str_lossy().into_owned(),
            urls: strings(&r.url),
            push_urls: if r.has_pushurl {
                strings(&r.push_url)
            } else {
                Vec::new()
            },
            fetch_refspecs: specs(&r.fetch),
            push_refspecs: specs(&r.push),
            legacy_file: None,
        }
    }
}

/// Which tags a fetch brings along.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum TagFetch {
    /// `remote.<name>.tagOpt`, else the tags that point into the fetched
    /// history (git's default).
    #[default]
    Auto,
    /// Every tag (`--tags`).
    All,
    /// No tags (`--no-tags`).
    None,
}

/// Callbacks and credentials shared by the transfer options.
#[derive(Clone, Default)]
struct Transfer {
    credentials: Option<SharedCredentials>,
    meters: Meters,
    messages: Option<Arc<dyn Messages>>,
    remote_messages: Option<Arc<dyn Messages>>,
    progress: Option<Arc<Mutex<dyn Progress>>>,
    cancel: Option<crate::Cancel>,
    connector: Option<Arc<dyn Connector>>,
    resolver: Option<Resolver>,
    in_process_local: bool,
    http_proxy: Option<String>,
    tls_roots: Option<std::path::PathBuf>,
}

impl Transfer {
    /// The connector that serves local repositories in this process, if
    /// [`Transfer::in_process_local`] asks for it.
    fn local_connector(&self, env: &Arc<crate::repository::Env>) -> Option<Arc<dyn Connector>> {
        self.in_process_local
            .then(|| local::connector(Arc::clone(env), self.cancel.clone()))
    }

    /// The environment and configuration the transports of this transfer
    /// see. The proxy ([`Transfer::http_proxy`]) and the TLS roots
    /// ([`Transfer::tls_roots`]) of the options replace the settings
    /// of every other source: the variables are hidden from the
    /// transport and `http.proxy`, `remote.<name>.proxy`,
    /// `http.sslCAInfo` (also the URL-specific ones) are overridden.
    fn net(
        &self,
        env: &Arc<crate::repository::Env>,
        config: &ConfigSet,
    ) -> (OverlayEnv<Arc<crate::repository::Env>>, ConfigSet) {
        let mut env = OverlayEnv::new(Arc::clone(env));
        let mut config = config.clone();
        if let Some(proxy) = &self.http_proxy {
            for name in [
                "http_proxy",
                "https_proxy",
                "HTTPS_PROXY",
                "all_proxy",
                "ALL_PROXY",
                "no_proxy",
                "NO_PROXY",
            ] {
                env.remove(name);
            }
            override_entries(&mut config, "proxy", proxy.as_bytes());
        }
        if let Some(roots) = &self.tls_roots {
            for name in ["GIT_SSL_CAINFO", "GIT_SSL_CAPATH"] {
                env.remove(name);
            }
            override_entries(
                &mut config,
                "sslcainfo",
                roots.as_os_str().as_encoded_bytes(),
            );
            override_entries(&mut config, "sslcapath", b"");
        }
        (env, config)
    }
}

/// Make `key` of the sections `http` and `remote` (with every
/// subsection that sets it) have `value`, whatever the files say.
fn override_entries(config: &mut ConfigSet, key: &str, value: &[u8]) {
    let source = Arc::new(rgit_config::Source {
        origin: rgit_config::Origin::CommandLine,
        scope: rgit_config::Scope::Command,
    });
    let mut names: Vec<BString> = vec![format!("http.{key}").into()];
    for e in config.entries() {
        let (section, _, k) = rgit_config::key::split_canonical(e.name.as_bstr());
        if (section == "http" || section == "remote") && k == key.as_bytes() {
            names.push(e.name.clone());
        }
    }
    for name in names {
        config.push(rgit_config::Entry {
            name,
            value: Some(value.into()),
            source: Arc::clone(&source),
            line: 0,
            include_depth: 0,
        });
    }
}

impl std::fmt::Debug for Transfer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Transfer")
            .field("credentials", &self.credentials.is_some())
            .field("meters", &self.meters)
            .field("cancel", &self.cancel)
            .field("connector", &self.connector.is_some())
            .field("resolver", &self.resolver.is_some())
            .field("in_process_local", &self.in_process_local)
            .field("http_proxy", &self.http_proxy.is_some())
            .field("tls_roots", &self.tls_roots)
            .finish_non_exhaustive()
    }
}

macro_rules! transfer_setters {
    ($t:ty) => {
        impl $t {
            /// Where an HTTP connection gets a user name and password:
            /// this callback. Without it the configured credential
            /// helpers are asked and nothing else (the library never
            /// prompts).
            #[must_use]
            pub fn credentials(mut self, credentials: SharedCredentials) -> Self {
                self.transfer.credentials = Some(credentials);
                self
            }

            /// Where the local progress meters (`Receiving objects`,
            /// `Writing objects`) are drawn; hidden by default.
            #[must_use]
            pub fn meters(mut self, meters: Meters) -> Self {
                self.transfer.meters = meters;
                self
            }

            /// Where the messages of the local side go (warnings, refs
            /// that could not be written); by default they are kept as
            /// [`Repository::take_diagnostics`] of the handle.
            #[must_use]
            pub fn messages(mut self, messages: Arc<dyn Messages>) -> Self {
                self.transfer.messages = Some(messages);
                self
            }

            /// The server's messages (what git shows as `remote: ...`),
            /// one complete line at a time at [`MessageLevel::Info`](crate::MessageLevel::Info); the
            /// lines a server redraws with `\r` (its progress meters) are
            /// given in their final form.
            #[must_use]
            pub fn remote_messages(mut self, messages: Arc<dyn Messages>) -> Self {
                self.transfer.remote_messages = Some(messages);
                self
            }

            /// The server's text as it arrives
            /// ([`Progress::remote_message`], pieces of lines with `\r`).
            #[must_use]
            pub fn progress(mut self, progress: Arc<Mutex<dyn Progress>>) -> Self {
                self.transfer.progress = Some(progress);
                self
            }

            /// Stop the transfer when `cancel` is cancelled (at the next
            /// packet; nothing is left half written). [`Error::Cancelled`](crate::Error::Cancelled).
            #[must_use]
            pub fn cancel(mut self, cancel: crate::Cancel) -> Self {
                self.transfer.cancel = Some(cancel);
                self
            }

            /// Open `ssh://` and scp-like locations (`host:path`,
            /// `user@host:path`) through `connector` instead of running
            /// `ssh`: the library starts no child process for them.
            /// Other URLs are not affected. See [`Connector`](crate::Connector).
            #[must_use]
            pub fn connector(mut self, connector: Arc<dyn $crate::Connector>) -> Self {
                self.transfer.connector = Some(connector);
                self
            }

            /// Resolve the host of every `http://` and `https://`
            /// connection through `resolver` instead of the system
            /// resolver: the repository, each redirect target, the proxy
            /// and bundle or pack downloads. The connection goes to
            /// the returned addresses only, so a caller that validated
            /// an address can pin it; TLS still checks the certificate
            /// against the host name of the URL. See [`Resolver`].
            #[must_use]
            pub fn resolver(mut self, resolver: $crate::Resolver) -> Self {
                self.transfer.resolver = Some(resolver);
                self
            }

            /// Serve fetches, clones and `ls_remote` of a local path or
            /// `file://` URL in this process instead of running
            /// `git-upload-pack`: no child process is started for them.
            /// `--upload-pack` style settings (`remote.<name>.uploadpack`)
            /// are not used then. Pushes still run `git-receive-pack`.
            #[must_use]
            pub fn in_process_local(mut self, on: bool) -> Self {
                self.transfer.in_process_local = on;
                self
            }

            /// The HTTP proxy for `http://` and `https://` remotes
            /// (`http.proxy` syntax: `[protocol://][user[:password]@]host[:port]`).
            /// With it set neither the proxy variables (`http_proxy`,
            /// `https_proxy`, `all_proxy`, `no_proxy`) nor `http.proxy` or
            /// `remote.<name>.proxy` are consulted; an empty string
            /// means no proxy at all.
            #[must_use]
            pub fn http_proxy(mut self, proxy: impl Into<String>) -> Self {
                self.transfer.http_proxy = Some(proxy.into());
                self
            }

            /// The file of PEM certificates a server's certificate is
            /// checked against (the CA bundle). With it set the system's
            /// roots, `SSL_CERT_FILE`, `GIT_SSL_CAINFO`, `GIT_SSL_CAPATH`
            /// and `http.sslCAInfo` / `http.sslCAPath` are not consulted.
            #[must_use]
            pub fn tls_roots(mut self, roots: impl Into<std::path::PathBuf>) -> Self {
                self.transfer.tls_roots = Some(roots.into());
                self
            }
        }
    };
}

/// What [`Repository::fetch`] fetches and how.
///
/// ```
/// let options = rgit::FetchOptions::new()
///     .refspec("+refs/heads/main:refs/remotes/origin/main")
///     .prune(true)
///     .tags(rgit::TagFetch::None);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct FetchOptions {
    refspecs: Vec<String>,
    prune: Option<bool>,
    tags: TagFetch,
    depth: Option<u32>,
    unshallow: bool,
    force: bool,
    dry_run: bool,
    write_fetch_head: bool,
    prefetch: bool,
    transfer: Transfer,
}

transfer_setters!(FetchOptions);

mod clone;
mod legacy;
mod local;
mod ls_remote;
mod pull;
mod push_extra;
mod submodule;
mod submodule_ops;

pub use clone::CloneOptions;
pub use ls_remote::{LsRemoteOptions, RemoteReference};
pub use pull::{PullOptions, PullOutcome, PullRebase, TodoEditor};
pub use push_extra::{PushSigner, SubmodulePush};
pub use submodule::{
    Submodule, SubmoduleState, SubmoduleUpdateMode, SubmoduleUpdateOptions, UpdateCommand,
};
pub use submodule_ops::SubmoduleVisit;

impl FetchOptions {
    /// The defaults: the remote's configured refspecs, `FETCH_HEAD`
    /// written, configured pruning and tags.
    #[must_use]
    pub fn new() -> FetchOptions {
        FetchOptions {
            write_fetch_head: true,
            ..FetchOptions::default()
        }
    }

    /// Fetch this refspec instead of `remote.<name>.fetch` (can be given
    /// several times; `tag <name>` is not accepted here, use
    /// `refs/tags/<name>:refs/tags/<name>`).
    #[must_use]
    pub fn refspec(mut self, refspec: impl Into<String>) -> FetchOptions {
        self.refspecs.push(refspec.into());
        self
    }

    /// Delete remote-tracking refs whose remote ref is gone (`--prune`);
    /// default `remote.<name>.prune`, then `fetch.prune`.
    #[must_use]
    pub fn prune(mut self, prune: bool) -> FetchOptions {
        self.prune = Some(prune);
        self
    }

    /// Which tags come along.
    #[must_use]
    pub fn tags(mut self, tags: TagFetch) -> FetchOptions {
        self.tags = tags;
        self
    }

    /// Fetch only the last `depth` commits of each history (`--depth`);
    /// the repository becomes (or stays) shallow.
    #[must_use]
    pub fn depth(mut self, depth: u32) -> FetchOptions {
        self.depth = Some(depth.max(1));
        self
    }

    /// Fetch the whole history of a shallow repository (`--unshallow`).
    #[must_use]
    pub fn unshallow(mut self, unshallow: bool) -> FetchOptions {
        self.unshallow = unshallow;
        self
    }

    /// Allow every update, also those that are not fast-forwards
    /// (`--force`).
    #[must_use]
    pub fn force(mut self, force: bool) -> FetchOptions {
        self.force = force;
        self
    }

    /// Change no ref and no `FETCH_HEAD` (`--dry-run`); objects are still
    /// downloaded.
    #[must_use]
    pub fn dry_run(mut self, dry_run: bool) -> FetchOptions {
        self.dry_run = dry_run;
        self
    }

    /// Whether `FETCH_HEAD` is written (default yes).
    #[must_use]
    pub fn write_fetch_head(mut self, write: bool) -> FetchOptions {
        self.write_fetch_head = write;
        self
    }

    /// Fetch into `refs/prefetch/` (`--prefetch`, the `prefetch`
    /// maintenance task): each refspec's destination moves below
    /// `refs/prefetch/`, tag refspecs and the remote's `HEAD` are left
    /// out; the remote-tracking branches stay as they are.
    ///
    /// ```
    /// let options = rgit::FetchOptions::new().prefetch(true).write_fetch_head(false);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn prefetch(mut self, prefetch: bool) -> FetchOptions {
        self.prefetch = prefetch;
        self
    }
}

/// What happened to one ref in a fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FetchStatus {
    /// A new local ref for a remote branch (`[new branch]`).
    NewBranch,
    /// A new tag (`[new tag]`).
    NewTag,
    /// A new local ref for another remote ref (`[new ref]`).
    NewRef,
    /// A fast-forward.
    FastForward,
    /// A forced update that is not a fast-forward (`+`).
    Forced,
    /// A tag that moved (forced).
    TagUpdate,
    /// Nothing to change.
    UpToDate,
    /// Refused: not a fast-forward and not forced.
    RejectedNonFastForward,
    /// Refused: an existing tag would change.
    RejectedTag,
    /// Refused: a branch would point to something that is not a commit.
    RejectedNotCommit,
    /// The ref could not be written.
    Failed,
    /// Stored in `FETCH_HEAD` only.
    FetchHead,
    /// Deleted by pruning.
    Pruned,
}

impl FetchStatus {
    /// Whether the ref was refused or could not be written (git's exit
    /// code 1).
    #[must_use]
    pub fn is_error(self) -> bool {
        matches!(
            self,
            FetchStatus::RejectedNonFastForward
                | FetchStatus::RejectedTag
                | FetchStatus::RejectedNotCommit
                | FetchStatus::Failed
        )
    }

    fn from_core(s: &rgit_fetch::update::Status) -> FetchStatus {
        use rgit_fetch::update::Status as S;
        match s {
            S::NewBranch => FetchStatus::NewBranch,
            S::NewTag => FetchStatus::NewTag,
            S::NewRef => FetchStatus::NewRef,
            S::FastForward(_) => FetchStatus::FastForward,
            S::Forced(_) => FetchStatus::Forced,
            S::TagUpdate(_) => FetchStatus::TagUpdate,
            S::UpToDate => FetchStatus::UpToDate,
            S::RejectedNonFastForward => FetchStatus::RejectedNonFastForward,
            S::RejectedTag => FetchStatus::RejectedTag,
            S::NotCommit(_) => FetchStatus::RejectedNotCommit,
            S::Failed(_) => FetchStatus::Failed,
            S::FetchHead => FetchStatus::FetchHead,
            S::Deleted => FetchStatus::Pruned,
        }
    }
}

/// One ref of a fetch.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FetchUpdate {
    /// The remote ref (full name); `None` for a pruned ref.
    pub remote: Option<BString>,
    /// The local ref (full name); `None` for `FETCH_HEAD` only.
    pub local: Option<BString>,
    /// The value of the local ref before the fetch.
    pub old: Option<ObjectId>,
    /// The new value (for a pruned ref: the value it had).
    pub new: ObjectId,
    /// What happened.
    pub status: FetchStatus,
}

/// The result of [`Repository::fetch`].
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct FetchOutcome {
    /// The URL fetched from, as git shows it (`From <url>`, without a
    /// password).
    pub url: String,
    /// One entry per ref, in git's display order (pruned refs first).
    pub updates: Vec<FetchUpdate>,
    /// Problems git reports with `error:` (a ref that could not be
    /// written, a ref asked for that the remote does not have).
    pub errors: Vec<String>,
}

impl FetchOutcome {
    /// Whether some ref was refused or failed, or something asked for
    /// could not be fetched (git's exit code 1).
    #[must_use]
    pub fn has_errors(&self) -> bool {
        !self.errors.is_empty() || self.updates.iter().any(|u| u.status.is_error())
    }
}

/// What [`Repository::push`] pushes and how.
///
/// ```
/// let options = rgit::PushOptions::new()
///     .refspec("refs/heads/main:refs/heads/main")
///     .force_with_lease("refs/heads/main", None);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct PushOptions {
    refspecs: Vec<String>,
    force: bool,
    leases: Vec<(String, core::Expect)>,
    lease_all: bool,
    atomic: bool,
    dry_run: bool,
    prune: bool,
    push_options: Vec<String>,
    follow_tags: Option<bool>,
    run_hooks: bool,
    if_includes: bool,
    signing: Option<push_extra::Signing>,
    negotiate: Option<bool>,
    recurse: Option<rgit_porcelain::push::submodules::Mode>,
    transfer: Transfer,
}

transfer_setters!(PushOptions);

impl PushOptions {
    /// The defaults: `remote.<name>.push`, else `push.default` (`simple`)
    /// for the current branch.
    #[must_use]
    pub fn new() -> PushOptions {
        PushOptions::default()
    }

    /// Push this refspec (`<src>:<dst>`, `+` to force, `:<dst>` to delete;
    /// can be given several times).
    #[must_use]
    pub fn refspec(mut self, refspec: impl Into<String>) -> PushOptions {
        self.refspecs.push(refspec.into());
        self
    }

    /// Allow updates that are not fast-forwards for every ref
    /// (`--force`).
    #[must_use]
    pub fn force(mut self, force: bool) -> PushOptions {
        self.force = force;
        self
    }

    /// `--force-with-lease=<dst>[:<expect>]`: force the remote ref `dst`
    /// only while it still has the value `expect` (`Some(None)`: it must
    /// not exist), or with `None` the value of our remote-tracking ref for
    /// it. Can be given for several refs.
    #[must_use]
    pub fn force_with_lease(
        mut self,
        dst: impl Into<String>,
        expect: Option<Option<ObjectId>>,
    ) -> PushOptions {
        let e = match expect {
            None => core::Expect::Tracking,
            Some(v) => core::Expect::Value(v),
        };
        self.leases.push((dst.into(), e));
        self
    }

    /// `--force-with-lease` without a ref: every ref pushed is forced
    /// while the remote still has the value of our remote-tracking ref.
    #[must_use]
    pub fn force_with_lease_all(mut self, all: bool) -> PushOptions {
        self.lease_all = all;
        self
    }

    /// All refs or none (`--atomic`); the server must support it.
    #[must_use]
    pub fn atomic(mut self, atomic: bool) -> PushOptions {
        self.atomic = atomic;
        self
    }

    /// Do everything but send the updates (`--dry-run`).
    #[must_use]
    pub fn dry_run(mut self, dry_run: bool) -> PushOptions {
        self.dry_run = dry_run;
        self
    }

    /// Delete remote refs that no local ref matches any more
    /// (`--prune`, for pattern refspecs).
    #[must_use]
    pub fn prune(mut self, prune: bool) -> PushOptions {
        self.prune = prune;
        self
    }

    /// A push option (`-o`) for the server's hooks.
    #[must_use]
    pub fn push_option(mut self, option: impl Into<String>) -> PushOptions {
        self.push_options.push(option.into());
        self
    }

    /// Also push the annotated tags that point into the history being
    /// pushed and that the remote does not have (`--follow-tags`);
    /// default `push.followTags`.
    #[must_use]
    pub fn follow_tags(mut self, follow: bool) -> PushOptions {
        self.follow_tags = Some(follow);
        self
    }

    /// Run the `pre-push` hook before anything is sent (git runs it
    /// unless `--no-verify`; the library only when asked). A refusal is
    /// [`Error::HookFailed`]; what the hook writes goes to the
    /// diagnostics ([`Repository::take_diagnostics`]) as
    /// [`Level::HookOutput`](crate::Level::HookOutput) lines.
    #[must_use]
    pub fn run_hooks(mut self, run: bool) -> PushOptions {
        self.run_hooks = run;
        self
    }

    /// With a lease ([`PushOptions::force_with_lease`],
    /// [`PushOptions::force_with_lease_all`]): also require that the
    /// remote-tracking value the lease expects is part of the pushed
    /// history or of the reflog of the local ref
    /// (`--force-if-includes`), so that remote work fetched but not
    /// looked at is not overwritten. A ref failing the test is
    /// [`PushStatus::RejectedRemoteUpdated`].
    ///
    /// ```
    /// let options = rgit::PushOptions::new()
    ///     .force_with_lease_all(true)
    ///     .force_if_includes(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn force_if_includes(mut self, yes: bool) -> PushOptions {
        self.if_includes = yes;
        self
    }

    /// Send a signed push certificate (`--signed`): `signer` signs the
    /// certificate (pusher = the committer, the remote's URL, the
    /// server's nonce, the push options and the ref updates), the server
    /// keeps it for its hooks. A server that does not ask for
    /// certificates refuses the push ([`Error::Refused`]); a signer
    /// failing is [`Error::Refused`] too.
    ///
    /// ```
    /// let options = rgit::PushOptions::new().sign(std::sync::Arc::new(|cert: &[u8]| {
    ///     let _ = cert;
    ///     Ok(b"-----BEGIN PGP SIGNATURE-----\n...\n".to_vec())
    /// }));
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn sign(mut self, signer: PushSigner) -> PushOptions {
        self.signing = Some(push_extra::Signing {
            if_asked: false,
            signer,
        });
        self
    }

    /// [`PushOptions::sign`] only when the server asks for certificates
    /// (`--signed=if-asked`); otherwise the push goes on unsigned with a
    /// warning to the messages.
    #[must_use]
    pub fn sign_if_asked(mut self, signer: PushSigner) -> PushOptions {
        self.signing = Some(push_extra::Signing {
            if_asked: true,
            signer,
        });
        self
    }

    /// Ask the server which commits it has before the pack is built, so
    /// that less is sent (`push.negotiate`, the default). Needs a
    /// protocol v2 server; when the negotiation fails the push goes on
    /// with a warning.
    #[must_use]
    pub fn negotiate(mut self, yes: bool) -> PushOptions {
        self.negotiate = Some(yes);
        self
    }

    /// What to do about the submodule commits the pushed history records
    /// (`--recurse-submodules`); default `push.recurseSubmodules`, else
    /// `submodule.recurse` (`on-demand`), else nothing. With
    /// [`SubmodulePush::OnDemand`] each submodule is pushed to the same
    /// remote name and refspecs (or its own default remote when the
    /// superproject's remote is a URL) through [`Repository::push`].
    ///
    /// ```
    /// let options = rgit::PushOptions::new().recurse_submodules(rgit::SubmodulePush::Check);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn recurse_submodules(mut self, mode: SubmodulePush) -> PushOptions {
        self.recurse = Some(mode.mode());
        self
    }
}

/// What happened to one remote ref in a push.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum PushStatus {
    /// Updated (or would be, in a dry run).
    Ok,
    /// The remote ref already had the value.
    UpToDate,
    /// Refused here: not a fast-forward.
    RejectedNonFastForward,
    /// Refused here: the tag exists on the remote.
    RejectedAlreadyExists,
    /// Refused here: the remote ref has an object that is not here
    /// (fetch first).
    RejectedFetchFirst,
    /// Refused here: the update needs force (not a commit).
    RejectedNeedsForce,
    /// Refused here: the remote ref is not at the value of the lease.
    RejectedStale,
    /// Refused here: the remote-tracking tip is not part of the local
    /// history (`--force-if-includes`).
    RejectedRemoteUpdated,
    /// Refused by the server; [`PushUpdate::message`] says why.
    RemoteRejected,
    /// The server did not report on it.
    RemoteFailure,
    /// Not sent: another ref of an atomic push was rejected.
    AtomicFailed,
}

impl PushStatus {
    /// Whether the ref was not updated as asked.
    #[must_use]
    pub fn is_rejected(self) -> bool {
        !matches!(self, PushStatus::Ok | PushStatus::UpToDate)
    }

    fn from_core(s: CoreStatus) -> PushStatus {
        match s {
            CoreStatus::None | CoreStatus::Ok => PushStatus::Ok,
            CoreStatus::UpToDate => PushStatus::UpToDate,
            CoreStatus::RejectNonFf => PushStatus::RejectedNonFastForward,
            CoreStatus::RejectAlreadyExists => PushStatus::RejectedAlreadyExists,
            CoreStatus::RejectFetchFirst => PushStatus::RejectedFetchFirst,
            CoreStatus::RejectNeedsForce => PushStatus::RejectedNeedsForce,
            CoreStatus::RejectStale => PushStatus::RejectedStale,
            CoreStatus::RejectRemoteUpdated => PushStatus::RejectedRemoteUpdated,
            CoreStatus::RemoteReject => PushStatus::RemoteRejected,
            CoreStatus::RemoteFailure => PushStatus::RemoteFailure,
            CoreStatus::AtomicFailed => PushStatus::AtomicFailed,
        }
    }
}

/// One remote ref of a push.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PushUpdate {
    /// The local source as named (a full ref name, `HEAD` or an object
    /// name); `None` for a deletion.
    pub local: Option<String>,
    /// The remote ref (full name).
    pub remote: String,
    /// Its value on the server before the push; `None` if it did not
    /// exist.
    pub old: Option<ObjectId>,
    /// The value pushed; `None` deletes.
    pub new: Option<ObjectId>,
    /// What happened.
    pub status: PushStatus,
    /// A forced update that is not a fast-forward.
    pub forced: bool,
    /// The server's reason for a [`PushStatus::RemoteRejected`].
    pub message: Option<String>,
}

/// The result of [`Repository::push`]. Refs the server or the client-side
/// checks refused are part of the outcome, not an error.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PushOutcome {
    /// The URL pushed to, without a password.
    pub url: String,
    /// One entry per remote ref.
    pub updates: Vec<PushUpdate>,
    /// The server could not unpack the pack (`unpack <reason>`).
    pub unpack_error: Option<String>,
}

impl PushOutcome {
    /// Whether some ref was not updated as asked (git: `failed to push
    /// some refs`, exit code 1).
    #[must_use]
    pub fn has_rejections(&self) -> bool {
        self.unpack_error.is_some() || self.updates.iter().any(|u| u.status.is_rejected())
    }

    /// Whether every ref was already up to date (`Everything up-to-date`).
    #[must_use]
    pub fn is_up_to_date(&self) -> bool {
        self.updates
            .iter()
            .all(|u| u.status == PushStatus::UpToDate)
    }
}

/// The server's text as lines for a [`Messages`] receiver, and raw for a
/// [`Progress`].
struct RemoteOut<'a> {
    transfer: &'a Transfer,
    line: Vec<u8>,
}

impl RemoteOut<'_> {
    fn line_end(&mut self, keep: bool) {
        if let (true, Some(m)) = (keep, &self.transfer.remote_messages) {
            let text = String::from_utf8_lossy(&self.line);
            if !text.trim().is_empty() {
                m.message(SinkLevel::Info, text.trim_end());
            }
        }
        self.line.clear();
    }
}

impl Progress for RemoteOut<'_> {
    fn remote_message(&mut self, text: &[u8]) {
        if let Some(p) = &self.transfer.progress {
            if let Ok(mut p) = p.lock() {
                p.remote_message(text);
            }
        }
        if self.transfer.remote_messages.is_none() {
            return;
        }
        for &b in text {
            match b {
                b'\n' => self.line_end(true),
                // A redrawn line: only its last form counts.
                b'\r' => self.line.clear(),
                _ => self.line.push(b),
            }
        }
    }

    fn remote_end(&mut self) {
        self.line_end(true);
        if let Some(p) = &self.transfer.progress {
            if let Ok(mut p) = p.lock() {
                p.remote_end();
            }
        }
    }

    fn remote_error(&mut self, text: &[u8]) {
        if let Some(p) = &self.transfer.progress {
            if let Ok(mut p) = p.lock() {
                p.remote_error(text);
            }
        }
    }
}

/// Whether a transport message is about a refused or missing login.
fn is_authentication(message: &str) -> bool {
    message.starts_with("Authentication failed")
        || message.starts_with("could not read Username")
        || message.starts_with("could not read Password")
}

fn transport_error(e: rgit_transport::Error) -> Error {
    use rgit_transport::Error as T;
    let message = e.to_string();
    match e {
        T::Other(_) if is_authentication(&message) => Error::Authentication { message },
        T::Refused(_) => Error::Transfer { message },
        T::Protocol(p) => protocol_error(p),
        _ => Error::Network { message },
    }
}

fn protocol_error(e: rgit_protocol::Error) -> Error {
    use rgit_protocol::Error as P;
    let message = e.to_string();
    match e {
        P::Io(_) | P::HungUp => Error::Network { message },
        _ => Error::Transfer { message },
    }
}

/// The facade's error for an error of a fetch.
fn fetch_error(e: rgit_fetch::Error) -> Error {
    use rgit_fetch::Error as F;
    match e {
        F::Cancelled => Error::Cancelled,
        F::Transport(t) => transport_error(t),
        F::Protocol(p) => protocol_error(p),
        F::Fatal(message) if is_authentication(&message) => Error::Authentication { message },
        other => Error::Transfer {
            message: other.to_string(),
        },
    }
}

/// An error message of the push core (connection, exchange).
fn push_error(message: String) -> Error {
    if is_authentication(&message) {
        Error::Authentication { message }
    } else if message.contains("hung up")
        || message == core::messages::COULD_NOT_READ
        || message.starts_with(rgit_transport::messages::CONNECTOR_FAILED)
    {
        Error::Network { message }
    } else {
        Error::Transfer { message }
    }
}

fn no_such_remote(name: &str) -> Error {
    Error::InvalidArgument {
        argument: name.to_owned(),
        message: rgit_porcelain::remote::messages::no_such_remote_colon(name),
    }
}

/// `user:password@` taken out of a URL for display.
fn anonymize(url: &str) -> String {
    rgit_fetch::display::anonymize(url)
}

impl Repository {
    /// The configuration as the files have it now (see the module
    /// documentation).
    pub(crate) fn fresh_config(&self) -> Result<ConfigSet> {
        crate::repository::load_config(&self.setup, &*self.env, &self.command_line)
    }

    fn transfer_sink(&self, transfer: &Transfer) -> Sink {
        match &transfer.messages {
            Some(m) => Sink::new(Arc::clone(m)),
            None => self.credential_sink(),
        }
    }

    fn credential_source(transfer: &Transfer) -> CredentialSource {
        match &transfer.credentials {
            Some(c) => CredentialSource::Callback(Arc::clone(c)),
            None => CredentialSource::Helpers,
        }
    }

    /// The remotes of the repository, sorted by name.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new())?;
    /// repo.add_remote("origin", "https://example.com/project.git")?;
    /// let remotes = repo.remotes()?;
    /// assert_eq!(remotes[0].name, "origin");
    /// assert_eq!(remotes[0].fetch_refspecs, ["+refs/heads/*:refs/remotes/origin/*"]);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Config`] for configuration that cannot be read or a bad
    /// `remote.*` value.
    pub fn remotes(&self) -> Result<Vec<Remote>> {
        let config = self.fresh_config()?;
        let remotes = Remotes::from_config(&config).map_err(Error::config)?;
        let mut names: Vec<BString> = config.subsections("remote");
        names.sort();
        names.dedup();
        let mut out = Vec::with_capacity(names.len());
        for name in names {
            let r = remotes
                .get(&name, Some(&self.setup.git_dir))
                .map_err(Error::config)?;
            out.push(Remote::from_core(&r));
        }
        Ok(out)
    }

    /// The remote `name`.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when there is no remote of that name,
    /// [`Error::Config`] for bad configuration.
    pub fn remote(&self, name: &str) -> Result<Remote> {
        let config = self.fresh_config()?;
        let r = self.core_remote(&config, name)?;
        if !r.is_configured() {
            return Err(no_such_remote(name));
        }
        let mut remote = Remote::from_core(&r);
        if r.source != rgit_remote::RemoteSource::Config {
            remote.legacy_file = rgit_porcelain::remote::legacy_file(self.common_dir(), name);
        }
        Ok(remote)
    }

    fn core_remote(&self, config: &ConfigSet, name: &str) -> Result<rgit_remote::Remote> {
        let remotes = Remotes::from_config(config).map_err(Error::config)?;
        remotes
            .get(name.as_bytes(), Some(&self.setup.git_dir))
            .map_err(|e| Error::InvalidArgument {
                argument: name.to_owned(),
                message: e.to_string(),
            })
    }

    /// Add the remote `name` fetching every branch of `url` into
    /// `refs/remotes/<name>/` (`git remote add`). Nothing is fetched.
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for a name that exists, is not valid or
    /// is nested in another remote's name space; [`Error::Config`] when
    /// the configuration cannot be written.
    pub fn add_remote(&self, name: &str, url: &str) -> Result<Remote> {
        let config = self.fresh_config()?;
        let invalid = |message: String| Error::InvalidArgument {
            argument: name.to_owned(),
            message,
        };
        let existing = config.subsections("remote");
        if existing.iter().any(|n| n == name.as_bytes()) {
            return Err(invalid(rgit_porcelain::remote::messages::already_exists(
                name,
            )));
        }
        let others: Vec<String> = existing
            .iter()
            .map(|n| n.to_str_lossy().into_owned())
            .collect();
        rgit_porcelain::remote::check_new_name(name, others.iter().map(String::as_str))
            .map_err(invalid)?;
        let editor = self.config_mut(ConfigScope::Local)?;
        editor.set(format!("remote.{name}.url"), url)?;
        editor.add(
            format!("remote.{name}.fetch"),
            rgit_porcelain::remote::default_fetch_refspec(name, false),
        )?;
        self.remote(name)
    }

    /// Remove the remote `name` (`git remote remove`): its configuration,
    /// the upstream settings of branches that track it, and the
    /// remote-tracking refs only it fetches into. Local branches stay.
    ///
    /// A remote of a legacy `remotes/` or `branches/` file is refused like
    /// git does; move it into the configuration first
    /// ([`Repository::rename_remote`] to its own name).
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when there is no such remote;
    /// [`Error::Config`], [`Error::Locked`] and the errors of a reference
    /// transaction when writing fails.
    pub fn remove_remote(&self, name: &str) -> Result<()> {
        let config = self.fresh_config()?;
        let remote = self.core_remote(&config, name)?;
        if !config
            .subsections("remote")
            .iter()
            .any(|n| n == name.as_bytes())
        {
            return Err(no_such_remote(name));
        }
        let editor = self.config_mut(ConfigScope::Local)?;
        for (branch, key) in branch_keys(&config, name) {
            if key == "remote" {
                editor.unset_all(format!("branch.{branch}.remote"))?;
                editor.unset_all(format!("branch.{branch}.merge"))?;
            } else {
                editor.unset_all(format!("branch.{branch}.pushRemote"))?;
            }
        }
        let remotes = Remotes::from_config(&config).map_err(Error::config)?;
        let store = self.ref_store()?;
        let (doomed, _kept) =
            rgit_porcelain::remote::refs_to_remove(&remotes, &remote, raw_refs(&store, ""));
        if !doomed.is_empty() {
            let hash = self.object_format();
            let updates = doomed
                .iter()
                .map(|(n, t)| {
                    match t {
                        RefTarget::Object(oid) => Update::delete(n.as_str(), hash, Some(*oid)),
                        RefTarget::Symbolic(_) => Update::symref_delete(n.as_str(), hash, None),
                    }
                    .no_deref(true)
                })
                .collect();
            self.run_updates(&store, updates, &[])?;
        }
        editor.remove_section(format!("remote.{name}"))?;
        if push_default_is(&config, name) {
            editor.unset_all("remote.pushDefault")?;
        }
        Ok(())
    }

    /// Rename the remote `old` to `new` (`git remote rename`): its
    /// configuration, fetch refspecs storing into `refs/remotes/<old>/`,
    /// those remote-tracking refs, and the branches tracking it. Other
    /// fetch refspecs are left alone (git warns about them).
    ///
    /// The reflogs of the renamed remote-tracking refs start anew.
    ///
    /// A remote of a legacy `remotes/<old>` or `branches/<old>` file is
    /// moved into the configuration (the file is removed) when `new` is
    /// `old` (git's way to migrate); another name is refused, like git.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new())?;
    /// std::fs::create_dir(repo.git_dir().join("branches")).unwrap();
    /// std::fs::write(repo.git_dir().join("branches/old"), "https://example.com/r.git#main\n").unwrap();
    /// assert!(repo.remote("old")?.legacy_file.is_some());
    /// repo.rename_remote("old", "old")?;
    /// let remote = repo.remote("old")?;
    /// assert_eq!(remote.legacy_file, None);
    /// assert_eq!(remote.fetch_refspecs, ["refs/heads/main:refs/heads/old"]);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] when `old` does not exist, `new` does or
    /// is not a valid name; [`Error::Refused`] for a legacy remote and
    /// another name; the errors of writing configuration and refs.
    pub fn rename_remote(&self, old: &str, new: &str) -> Result<()> {
        use rgit_porcelain::remote::{messages, renamed_refspec, valid_name};
        let config = self.fresh_config()?;
        let names = config.subsections("remote");
        if !names.iter().any(|n| n == old.as_bytes()) {
            return self.migrate_legacy_remote(&config, old, new);
        }
        let invalid = |message: String| Error::InvalidArgument {
            argument: new.to_owned(),
            message,
        };
        if names.iter().any(|n| n == new.as_bytes()) {
            return Err(invalid(messages::already_exists(new)));
        }
        if !valid_name(new) {
            return Err(invalid(messages::invalid_name(new)));
        }
        let editor = self.config_mut(ConfigScope::Local)?;
        rgit_config::write::rename_section_in_file(
            editor.file(),
            &rgit_fs::LockOptions::new(self.repo.shared()),
            format!("remote.{old}").as_bytes(),
            Some(format!("remote.{new}").as_bytes()),
        )
        .map_err(Error::config)?;
        let specs: Vec<String> = config
            .get_all(format!("remote.{old}.fetch").as_str())
            .filter_map(|e| e.value.as_ref().map(|v| v.to_str_lossy().into_owned()))
            .collect();
        let moves = specs.iter().any(|s| renamed_refspec(s, old, new).is_some());
        if !specs.is_empty() {
            let key = format!("remote.{new}.fetch");
            editor.unset_all(&key)?;
            for spec in &specs {
                let updated = renamed_refspec(spec, old, new).unwrap_or_else(|| spec.clone());
                editor.add(&key, updated)?;
            }
        }
        if moves {
            self.rename_tracking_refs(old, new)?;
        }
        for (branch, key) in branch_keys(&config, old) {
            let key = if key == "remote" {
                "remote"
            } else {
                "pushRemote"
            };
            editor.set(format!("branch.{branch}.{key}"), new)?;
        }
        if push_default_is(&config, old) {
            editor.set("remote.pushDefault", new)?;
        }
        Ok(())
    }

    /// `refs/remotes/<old>/*` to `refs/remotes/<new>/*` in one
    /// transaction; symbolic refs keep pointing into the renamed space.
    fn rename_tracking_refs(&self, old: &str, new: &str) -> Result<()> {
        let old_prefix = format!("refs/remotes/{old}/");
        let new_prefix = format!("refs/remotes/{new}/");
        let store = self.ref_store()?;
        let refs = raw_refs(&store, &old_prefix);
        if refs.is_empty() {
            return Ok(());
        }
        let hash = self.object_format();
        let mut updates = Vec::with_capacity(refs.len() * 2);
        let mut symbolic = Vec::new();
        for (name, target) in &refs {
            let to = format!("{new_prefix}{}", &name[old_prefix.len()..]);
            match target {
                RefTarget::Object(oid) => {
                    updates.push(Update::delete(name.as_str(), hash, Some(*oid)).no_deref(true));
                    updates.push(Update::create(to.as_str(), *oid).no_deref(true));
                }
                RefTarget::Symbolic(t) => {
                    let t = match t.strip_prefix(&old_prefix) {
                        Some(rest) => format!("{new_prefix}{rest}"),
                        None => t.clone(),
                    };
                    updates.push(Update::symref_delete(name.as_str(), hash, None).no_deref(true));
                    updates.push(Update::symref_update(to.as_str(), t, None).no_deref(true));
                    symbolic.push(to);
                }
            }
        }
        let symbolic: Vec<&str> = symbolic.iter().map(String::as_str).collect();
        self.run_updates(&store, updates, &symbolic)
    }

    /// The repository as `rgit_fetch` reads and writes it, with
    /// configuration `config` and messages to `sink`.
    pub(crate) fn local_repo(
        &self,
        config: ConfigSet,
        sink: Sink,
    ) -> Result<rgit_fetch::LocalRepo> {
        let mut repo =
            rgit_fetch::LocalRepo::open(&self.setup, config, self.repo.object_dirs_env(), sink)
                .map_err(fetch_error)?;
        repo.set_shallow_file(rgit_fetch::shallow::file_for(
            &self.setup.common_dir,
            &*self.env,
        ));
        repo.set_child_env(self.repo.child_env.clone());
        Ok(repo)
    }

    /// Fetch from the remote `remote` (a configured name, or a URL or
    /// path) into this repository (`git fetch <remote>`): its refspecs or
    /// those of `options`, then pruning, tags and `FETCH_HEAD`.
    ///
    /// Refs that could not be updated (not a fast-forward, a moved tag)
    /// are reported in the outcome, not as an error.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/srv/checkout")?;
    /// let outcome = repo.fetch("origin", rgit::FetchOptions::new().prune(true))?;
    /// for u in &outcome.updates {
    ///     println!("{:?} {:?} -> {:?}", u.status, u.remote, u.local);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for an unknown remote,
    /// [`Error::Authentication`] when the server refuses the login,
    /// [`Error::Network`] when it cannot be reached or hangs up,
    /// [`Error::Transfer`] for other failures of the transfer (protocol,
    /// pack, a bad refspec), [`Error::Cancelled`].
    pub fn fetch(&self, remote: &str, options: FetchOptions) -> Result<FetchOutcome> {
        let config = self.fresh_config()?;
        let core_remote = self.core_remote(&config, remote)?;
        self.fetch_core(config, &core_remote, &options)
    }

    fn fetch_core(
        &self,
        config: ConfigSet,
        remote: &rgit_remote::Remote,
        options: &FetchOptions,
    ) -> Result<FetchOutcome> {
        let transfer = &options.transfer;
        let sink = self.transfer_sink(transfer);
        let local = self.local_repo(config.clone(), sink.clone())?;
        for w in local.warnings.iter().chain(&remote.warnings) {
            sink.warning(w);
        }
        let mut deepen = options.depth;
        if options.unshallow {
            deepen = Some(i32::MAX as u32);
        }
        let quiet = transfer.progress.is_none() && transfer.remote_messages.is_none();
        let checked_out = rgit_porcelain::worktrees::checked_out_branches(&self.setup, &config);
        let opts = rgit_fetch::FetchOptions {
            refspecs: options.refspecs.clone(),
            tags: match options.tags {
                TagFetch::Auto => None,
                TagFetch::All => Some(TagOpt::All),
                TagFetch::None => Some(TagOpt::NoTags),
            },
            prune: options.prune,
            force: options.force,
            dry_run: options.dry_run,
            write_fetch_head: options.write_fetch_head,
            prefetch: options.prefetch,
            reflog_action: format!("fetch {}", anonymize(&remote.name.to_str_lossy())),
            no_progress: quiet,
            meters: transfer.meters.clone(),
            checked_out,
            deepen,
            ..rgit_fetch::FetchOptions::default()
        };
        let (net_env, net_config) = transfer.net(&self.env, &config);
        let connect = rgit_fetch::ConnectSettings {
            connector: transfer.connector.clone(),
            local_connector: transfer.local_connector(&self.env),
            resolver: transfer.resolver.clone(),
            env: &net_env,
            config: &net_config,
            base_env: Vec::new(),
            upload_pack: remote
                .upload_pack
                .as_ref()
                .map(|u| u.to_str_lossy().into_owned()),
            ip: rgit_transport::IpVersion::Any,
            verbose: false,
            sink: sink.clone(),
            cancel: transfer.cancel.clone(),
            credentials: Self::credential_source(transfer),
        };
        let mut out = RemoteOut {
            transfer,
            line: Vec::new(),
        };
        let result =
            rgit_fetch::fetch(&local, remote, &opts, &connect, &mut out).map_err(fetch_error)?;
        for w in &result.warnings {
            sink.warning(w);
        }
        let updates = result
            .lines
            .iter()
            .map(|l| FetchUpdate {
                remote: l.remote.clone(),
                local: l.local.clone(),
                old: l.old,
                new: l.new,
                status: FetchStatus::from_core(&l.status),
            })
            .collect();
        Ok(FetchOutcome {
            url: result.url,
            updates,
            errors: result.errors,
        })
    }

    /// Push to the remote `remote` (a configured name, or a URL or path)
    /// (`git push <remote>`): the refspecs of `options`, else
    /// `remote.<name>.push`, else what `push.default` says for the current
    /// branch. Remote-tracking refs of a configured remote follow.
    ///
    /// Refs refused by the checks here (not a fast-forward, a stale
    /// lease) or by the server are part of the [`PushOutcome`]
    /// ([`PushOutcome::has_rejections`]), not an error. The `pre-push`
    /// hook runs with [`PushOptions::run_hooks`]. Signed pushes
    /// ([`PushOptions::sign`]), `--force-if-includes`, `push.negotiate`
    /// and `--recurse-submodules` ([`PushOptions::recurse_submodules`])
    /// are options; a remote helper without `connect` gets the updates
    /// through its `push` or `export` command.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/srv/checkout")?;
    /// let outcome = repo.push("origin", rgit::PushOptions::new().refspec("refs/heads/main"))?;
    /// if outcome.has_rejections() {
    ///     for u in outcome.updates.iter().filter(|u| u.status.is_rejected()) {
    ///         println!("{} rejected: {:?}", u.remote, u.status);
    ///     }
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`] for an unknown remote or a refspec that
    /// is not valid; [`Error::Refused`] when the refspecs match nothing or
    /// are ambiguous, or `push.default` gives nothing to push, a signed
    /// push the server does not accept, submodule commits on no remote
    /// ([`SubmodulePush::Check`]); [`Error::Transfer`] when a remote
    /// helper fails; [`Error::Authentication`], [`Error::Network`],
    /// [`Error::Transfer`] as for [`Repository::fetch`].
    pub fn push(&self, remote: &str, options: PushOptions) -> Result<PushOutcome> {
        let config = self.fresh_config()?;
        let core_remote = self.core_remote(&config, remote)?;
        let transfer = &options.transfer;
        let sink = self.transfer_sink(transfer);
        let hash = self.object_format();
        let url = core_remote
            .push_url
            .first()
            .or(core_remote.url.first())
            .map(|u| u.to_str_lossy().into_owned())
            .ok_or_else(|| Error::InvalidArgument {
                argument: remote.to_owned(),
                message: rgit_fetch::messages::NO_URL.to_owned(),
            })?;
        let shown = anonymize(&url);
        let store = self.ref_store()?;
        let head_branch = self
            .current_branch(&store)
            .map(|b| format!("refs/heads/{b}"));

        // The refspecs.
        let invalid_spec = |s: &str, e: String| Error::InvalidArgument {
            argument: s.to_owned(),
            message: e,
        };
        let parse = |s: &str| {
            rgit_remote::Refspec::parse_with_hash(
                rgit_bstr::to_bytes(s),
                rgit_remote::Direction::Push,
                hash,
            )
            .map_err(|e| invalid_spec(s, e.to_string()))
        };
        let mut specs = RefspecSet::default();
        for s in &options.refspecs {
            specs.items.push(parse(s)?);
        }
        let remote_push = (!options.refspecs.is_empty() && !core_remote.push.items.is_empty())
            .then_some(&core_remote.push);
        if specs.items.is_empty() {
            if core_remote.push.items.is_empty() {
                let remotes = Remotes::from_config(&config).map_err(Error::config)?;
                let mode = rgit_remote::PushDefault::from_config(&config).map_err(Error::config)?;
                let branch = match &head_branch {
                    Some(b) => Some(
                        rgit_remote::BranchConfig::from_config(
                            &config,
                            b.strip_prefix("refs/heads/").unwrap_or(b).as_bytes(),
                        )
                        .map_err(Error::config)?,
                    ),
                    None => None,
                };
                let auto_setup = config
                    .bool("push.autosetupremote")
                    .ok()
                    .flatten()
                    .unwrap_or(false);
                let mut set_upstream = false;
                let spec = core::default_refspec(
                    mode,
                    &remotes,
                    &core_remote.name.to_str_lossy(),
                    branch.as_ref(),
                    auto_setup,
                    &mut set_upstream,
                )
                .map_err(|message| Error::Refused {
                    message,
                    diagnostics: Vec::new(),
                })?;
                specs.items.push(parse(&spec)?);
            } else {
                specs = core_remote.push.clone();
            }
        }

        // The local side.
        let mut local_refs: Vec<(String, ObjectId)> = Vec::new();
        if let Ok(Some(h)) = store.resolve_oid("HEAD") {
            local_refs.push(("HEAD".to_owned(), h));
        }
        for item in store
            .iter(&IterOptions::prefix("refs/"))
            .map_err(Error::corrupt)?
        {
            if let IterItem::Ref(r) = item {
                if let Some(oid) = r.oid {
                    local_refs.push((r.name, oid));
                }
            }
        }
        let objects = core::Objects {
            odb: &self.odb,
            hash,
        };
        let resolve = |s: &str| self.rev_parse(s).ok();
        let kind = |id: &ObjectId| objects.kind(id);
        let local = core::matching::Local {
            refs: &local_refs,
            head: head_branch.as_deref(),
            resolve: &resolve,
            kind: &kind,
            upstream: None,
        };
        let refused = |errors: &[core::matching::MatchError]| Error::Refused {
            message: errors[0].error.clone(),
            diagnostics: errors[1..]
                .iter()
                .map(|e| crate::Diagnostic {
                    level: crate::Level::Error,
                    text: e.error.clone(),
                })
                .collect(),
        };
        let (_, early) = core::matching::match_refs(&local, &[], &specs, remote_push, false, false);
        let early: Vec<_> = early
            .into_iter()
            .filter(|e| e.error.starts_with("src refspec "))
            .collect();
        if !early.is_empty() {
            return Err(refused(&early));
        }

        // Connect.
        let (net_env, net_config) = transfer.net(&self.env, &config);
        let settings = rgit_transport::Settings {
            env: &net_env,
            config: &net_config,
            ip: rgit_transport::IpVersion::Any,
            base_env: Vec::new(),
            sink: sink.clone(),
            credentials: Self::credential_source(transfer),
            resolver: transfer.resolver.clone(),
        };
        let helper_ctx = rgit_transport::helper::HelperContext {
            remote: core_remote
                .is_configured()
                .then(|| core_remote.name.to_str_lossy().into_owned()),
            vcs: core_remote
                .vcs
                .as_ref()
                .map(|v| v.to_str_lossy().into_owned()),
            git_dir: Some(self.setup.git_dir.clone()),
            sink: sink.clone(),
            ..Default::default()
        }
        .with_env(&*self.env);
        let options_fn = || -> std::result::Result<rgit_transport::ConnectOptions, String> {
            let mut opts =
                rgit_transport::ConnectOptions::new(rgit_transport::Service::ReceivePack);
            opts.sink = sink.clone();
            opts.connector = transfer.connector.clone();
            opts.program = core_remote
                .receive_pack
                .as_ref()
                .map(|p| p.to_str_lossy().into_owned());
            opts.protocol_version = match rgit_fetch::protocol_version(&config, &*self.env)
                .map_err(|e| e.to_string())?
            {
                rgit_protocol::ProtocolVersion::V1 => rgit_protocol::ProtocolVersion::V1,
                _ => rgit_protocol::ProtocolVersion::V0,
            };
            Ok(opts)
        };
        let show = transfer.progress.is_some() || transfer.remote_messages.is_some();
        let (mut helper, mut session) =
            match core::connect(&url, &settings, &helper_ctx, options_fn).map_err(push_error)? {
                core::Opened::Pack(conn) => {
                    if let Some(c) = &transfer.cancel {
                        c.check()?;
                    }
                    let session = core::send::start(conn, hash)
                        .map_err(|e| push_error(core::send::advertisement_error(&e)))?;
                    (None, session)
                }
                // A remote helper without `connect`: `list for-push`, then
                // `push` or `export`.
                core::Opened::Helper(mut h) => {
                    let adv =
                        core::helper::advertisement(&mut h, show, i32::from(show), hash, &sink)
                            .map_err(|message| Error::Transfer { message })?;
                    let session = core::send::Session {
                        conn: Box::new(core::helper::NoConnection),
                        adv,
                    };
                    (Some(*h), session)
                }
            };
        // A helper is asked with `option atomic` / `option push-option`.
        if options.atomic && helper.is_none() && !session.adv.caps.contains("atomic") {
            core::send::finish_empty(session);
            return Err(Error::Refused {
                message: crate::messages::NO_ATOMIC_PUSH.to_owned(),
                diagnostics: Vec::new(),
            });
        }
        if !options.push_options.is_empty()
            && helper.is_none()
            && !session.adv.caps.contains("push-options")
        {
            core::send::finish_empty(session);
            return Err(Error::Refused {
                message: crate::messages::NO_PUSH_OPTIONS.to_owned(),
                diagnostics: Vec::new(),
            });
        }

        // Match and check.
        let (mut list, errors) = core::matching::match_refs(
            &local,
            &session.adv.refs,
            &specs,
            remote_push,
            options.force,
            options.prune,
        );
        if !errors.is_empty() {
            core::send::finish_empty(session);
            return Err(refused(&errors));
        }
        // A helper's unknown values (`?`): the ref is taken as new, the
        // helper decides.
        if helper.is_some() {
            let null = ObjectId::null(hash);
            for r in list.iter_mut().filter(|r| r.old == Some(null)) {
                r.old = None;
            }
        }
        let follow_tags = options.follow_tags.unwrap_or_else(|| {
            config
                .bool("push.followtags")
                .ok()
                .flatten()
                .unwrap_or(false)
        });
        if follow_tags {
            core::follow_tags(&mut list, &local_refs, &session.adv.refs, &objects);
        }
        // The nonce the server asks to be signed (`push-cert=<nonce>`).
        let nonce = match (&options.signing, session.adv.caps.value("push-cert")) {
            (None, _) => None,
            (Some(_), Some(n)) => Some(n.to_owned()),
            (Some(s), None) if !s.if_asked => {
                drop(session);
                return Err(Error::Refused {
                    message: core::messages::NO_SIGNED.to_owned(),
                    diagnostics: Vec::new(),
                });
            }
            (Some(_), None) => {
                sink.warning(core::messages::NO_SIGNED_IF_ASKED);
                None
            }
        };
        let negotiate = match options.negotiate {
            Some(n) => n,
            None => config
                .bool("push.negotiate")
                .map_err(Error::config)?
                .unwrap_or(false),
        };
        let tracking = core_remote.is_configured().then_some(&core_remote);
        let leases = core::Leases {
            named: &options.leases,
            all: options.lease_all,
            if_includes: options.if_includes,
        };
        // `--force-if-includes`: the expected tip is in the pushed
        // history or in the reflog of the local ref.
        let integrated = |src: Option<&str>, new: ObjectId, tip: &ObjectId| {
            let local = match src {
                Some("HEAD") => head_branch.as_deref(),
                other => other,
            };
            let mut reflog: Vec<ObjectId> = local
                .and_then(|l| self.reflog(l).ok())
                .map(|r| r.map(|e| e.new).collect())
                .unwrap_or_default();
            reflog.reverse();
            core::integrated(&self.odb, &reflog, new, tip)
        };
        core::apply_leases(
            &mut list,
            &leases,
            &|dst| {
                let t = tracking?.fetch.map_src(dst.as_bytes())?;
                store.resolve_oid(&t.to_str_lossy()).ok().flatten()
            },
            &integrated,
        );
        core::check_refs(&mut list, &objects);
        if options.atomic && list.iter().any(|r| r.status.is_error()) {
            for r in list.iter_mut().filter(|r| r.status == CoreStatus::None) {
                r.status = CoreStatus::AtomicFailed;
            }
        }

        // Submodules first (`recurse_submodules`).
        let mode = push_extra::effective_mode(options.recurse, &config, &sink)?;
        if mode != rgit_porcelain::push::submodules::Mode::No {
            // Like git: every pushed value (up to date or not) against the
            // remote-tracking refs of a configured remote.
            let new: Vec<ObjectId> = list.iter().filter_map(|r| r.new).collect();
            let sub_remote = core_remote
                .is_configured()
                .then(|| core_remote.name.to_str_lossy().into_owned());
            let remote_has = match &sub_remote {
                Some(name) => self.ref_values(&format!("refs/remotes/{name}/"))?,
                None => Vec::new(),
            };
            match self.push_submodules(
                mode,
                sub_remote.as_deref(),
                head_branch.as_deref(),
                &options,
                &new,
                &remote_has,
                &sink,
            ) {
                Ok(true) => {}
                // `only`: the superproject is left as it is.
                Ok(false) => {
                    core::send::finish_empty(session);
                    return Ok(PushOutcome {
                        url: shown,
                        updates: Vec::new(),
                        unpack_error: None,
                    });
                }
                Err(e) => {
                    drop(session);
                    return Err(e);
                }
            }
        }

        // Send.
        let null = ObjectId::null(hash);
        if options.run_hooks && !options.dry_run {
            let name = match core_remote.is_configured() {
                true => core_remote.name.to_str_lossy().into_owned(),
                false => url.clone(),
            };
            if let Err(e) = self.pre_push(&name, &url, &core::pre_push_input(&list, null)) {
                core::send::finish_empty(session);
                return Err(e);
            }
        }
        let commands: Vec<rgit_protocol::push::Command> = list
            .iter()
            .filter(|r| r.status == CoreStatus::None)
            .map(|r| rgit_protocol::push::Command {
                old: r.old.unwrap_or(null),
                new: r.new.unwrap_or(null),
                name: r.dst.clone(),
            })
            .collect();
        let mut unpack_error = None;
        if let Some(mut h) = helper.take() {
            let listed = session.adv.refs.clone();
            core::send::finish_empty(session);
            let failed = || Error::Transfer {
                message: core::messages::failed_to_push(&shown),
            };
            // Neither `push` nor `export`: nothing can be sent.
            if !core::helper::can_send(&h) {
                let _ = h.disconnect();
                return Err(failed());
            }
            let flags = core::helper::Flags {
                dry_run: options.dry_run,
                force: options.force,
                atomic: options.atomic,
                push_options: &options.push_options,
            };
            let resolve = |name: &str| store.resolve_oid(name).ok().flatten();
            let sent = core::helper::send(
                &mut h,
                &mut list,
                &listed,
                &flags,
                &resolve,
                head_branch.as_deref(),
                hash,
            )
            .map_err(|message| Error::Transfer { message })?;
            match sent {
                core::helper::Sent::Failed => return Err(failed()),
                core::helper::Sent::Done(updates) => {
                    for u in updates {
                        if let Err(e) = self.run_updates(&store, vec![u], &[]) {
                            sink.error(&e.to_string());
                        }
                    }
                }
            }
            let _ = h.disconnect();
        } else if options.dry_run || commands.is_empty() {
            for r in list.iter_mut().filter(|r| r.status == CoreStatus::None) {
                r.status = CoreStatus::Ok;
            }
            if !core::send::finish_empty(session) && !options.dry_run {
                return Err(Error::Network {
                    message: core::messages::COULD_NOT_READ.to_owned(),
                });
            }
        } else {
            let mut out = core::send::Outgoing {
                commands,
                request: rgit_protocol::push::Request {
                    quiet: !show,
                    atomic: options.atomic,
                    push_options: options.push_options.clone(),
                    push_options_requested: false,
                    advertise_sid: config
                        .bool("transfer.advertiseSID")
                        .ok()
                        .flatten()
                        .unwrap_or(false),
                },
                odb: &self.odb,
                hash,
                objects: Vec::new(),
                shallow: rgit_fetch::shallow::read(
                    &rgit_fetch::shallow::file_for(&self.setup.common_dir, &*self.env),
                    hash,
                ),
                bases: Vec::new(),
                thin: true,
                pack: core::pack_options(&config).map_err(|message| Error::Config { message })?,
                progress: false,
                meters: transfer.meters.clone(),
                sink: sink.clone(),
                use_bitmaps: !matches!(config.bool("push.usebitmaps"), Ok(Some(false))),
                cert: None,
            };
            if let (Some(nonce), Some(signing)) = (&nonce, &options.signing) {
                let push_options: &[String] = if session.adv.caps.contains("push-options") {
                    &out.request.push_options
                } else {
                    &[]
                };
                match self.push_cert(signing, push_options, &out.commands, nonce, &shown) {
                    Ok(cert) => out.cert = Some(cert),
                    Err(e) => {
                        drop(session);
                        return Err(e);
                    }
                }
            }
            if negotiate {
                let tips: Vec<ObjectId> = out
                    .commands
                    .iter()
                    .filter(|c| !c.new.is_null())
                    .map(|c| c.new)
                    .collect();
                let common = self.negotiate_common(&core_remote, &url, &tips, &options, &sink);
                session.adv.haves.extend(common);
            }
            (out.objects, out.bases) = match core::send::pack_objects(&out, &session.adv) {
                Ok(o) => o,
                Err(message) => {
                    core::send::finish_empty(session);
                    return Err(Error::Transfer { message });
                }
            };
            let mut remote_out = RemoteOut {
                transfer,
                line: Vec::new(),
            };
            let result = core::send::exchange(&mut session, &out, &mut remote_out);
            let closed = session.conn.close();
            match result {
                Ok(Some(report)) => {
                    unpack_error = report.unpack_error.clone();
                    core::apply_report(&mut list, &report.refs);
                }
                Ok(None) => {
                    if let Err(e) = closed {
                        return Err(transport_error(e));
                    }
                    for r in list.iter_mut().filter(|r| r.status == CoreStatus::None) {
                        r.status = CoreStatus::Ok;
                    }
                }
                Err(message) => return Err(push_error(message)),
            }
        }

        // Remote-tracking refs follow.
        if let (Some(remote), false) = (tracking, options.dry_run) {
            let mut updates = Vec::new();
            for r in &list {
                let exists = |name: &str| store.resolve_oid(name).ok().flatten().is_some();
                if let Some((_, u)) = core::tracking_update(remote, r, hash, exists) {
                    updates.push(u);
                }
            }
            for u in updates {
                if let Err(e) = self.run_updates(&store, vec![u], &[]) {
                    sink.error(&e.to_string());
                }
            }
        }

        Ok(PushOutcome {
            url: shown,
            updates: list
                .into_iter()
                .map(|r| PushUpdate {
                    local: r.src,
                    remote: r.dst,
                    old: r.old,
                    new: r.new,
                    status: PushStatus::from_core(r.status),
                    forced: r.forced_update,
                    message: r.remote_msg,
                })
                .collect(),
            unpack_error,
        })
    }
}

/// Collects what a hook writes (an [`rgit_hook::Output`] writer).
#[derive(Clone, Default)]
struct HookText(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl std::io::Write for HookText {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl Repository {
    /// The `pre-push` hook with the remote's `name` and `url` as
    /// arguments and `input` on its standard input. Its output goes to the
    /// diagnostics; a refusal is [`Error::HookFailed`].
    fn pre_push(&self, name: &str, url: &str, input: &str) -> Result<()> {
        let text = HookText::default();
        let hooks = self
            .hook_set()?
            .with_output(rgit_hook::Output::writer(text.clone()));
        let opts = rgit_hook::RunOptions::with_args([name, url])
            .stdin(rgit_hook::Input::Data(input.as_bytes()));
        let outcome = hooks
            .run("pre-push", &opts)
            .map_err(|message| Error::Config { message })?;
        let output = std::mem::take(&mut *text.0.borrow_mut());
        if !outcome.ok() {
            return Err(Error::HookFailed {
                hook: "pre-push".to_owned(),
                code: outcome.code,
                output: output.into(),
            });
        }
        let lines = String::from_utf8_lossy(&output);
        self.push_diagnostics(lines.lines().map(|line| crate::Diagnostic {
            level: crate::Level::HookOutput,
            text: line.to_owned(),
        }));
        Ok(())
    }
}

/// Every reference below `prefix` with its stored value.
fn raw_refs(store: &rgit_refs::files::FilesStore, prefix: &str) -> Vec<(String, RefTarget)> {
    store
        .iter(&IterOptions::prefix(prefix))
        .unwrap_or_default()
        .into_iter()
        .filter_map(|i| match i {
            IterItem::Ref(r) => Some((r.name, r.target)),
            _ => None,
        })
        .collect()
}

/// The branches whose `branch.<name>.remote` (`"remote"`) or
/// `branch.<name>.pushRemote` (`"pushremote"`) in the repository's own
/// configuration names `remote`.
fn branch_keys(config: &ConfigSet, remote: &str) -> Vec<(String, &'static str)> {
    let mut out = Vec::new();
    for e in config.entries() {
        if !matches!(
            e.source.scope,
            rgit_config::Scope::Local | rgit_config::Scope::Worktree
        ) || e.value.as_ref().is_none_or(|v| v != remote.as_bytes())
        {
            continue;
        }
        let name = e.name.to_str_lossy();
        let Some(rest) = name.strip_prefix("branch.") else {
            continue;
        };
        let key = if let Some(b) = rest.strip_suffix(".remote") {
            (b.to_owned(), "remote")
        } else if let Some(b) = rest.strip_suffix(".pushremote") {
            (b.to_owned(), "pushremote")
        } else {
            continue;
        };
        if !out.contains(&key) {
            out.push(key);
        }
    }
    out
}

/// Whether the repository's own `remote.pushDefault` names `remote`.
fn push_default_is(config: &ConfigSet, remote: &str) -> bool {
    config.get("remote.pushdefault").is_some_and(|e| {
        matches!(
            e.source.scope,
            rgit_config::Scope::Local | rgit_config::Scope::Worktree
        ) && e.value.as_ref().is_some_and(|v| v == remote.as_bytes())
    })
}
