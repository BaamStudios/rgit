// SPDX-License-Identifier: MIT
//! The parts of a push beyond the plain exchange: signed pushes
//! (`--signed`), `push.negotiate`, `--recurse-submodules` and the
//! submodule pushes it starts.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use bstr::ByteSlice;
use rgit_hash::ObjectId;
use rgit_porcelain::push::messages as msg;
use rgit_porcelain::push::submodules::{self as subs, Mode};
use rgit_progress::callback::Sink;
use rgit_refs::RefStore as _;

use super::PushOptions;
use crate::{Error, Repository, Result};

/// Signs the certificate of a signed push (`git push --signed`): it
/// gets the certificate and returns the detached signature that is
/// appended to it. The library does not run `gpg` itself; the signer
/// may. Shared, so that [`PushOptions`] stays cheap to clone.
///
/// ```
/// let signer: rgit::PushSigner = std::sync::Arc::new(|cert: &[u8]| {
///     let _ = cert; // hand it to the signing program of your choice
///     Ok(b"-----BEGIN PGP SIGNATURE-----\n...\n-----END PGP SIGNATURE-----\n".to_vec())
/// });
/// let options = rgit::PushOptions::new().sign(signer);
/// # let _ = options;
/// ```
pub type PushSigner = Arc<dyn Fn(&[u8]) -> std::result::Result<Vec<u8>, String> + Send + Sync>;

/// A signer and whether the push may go on unsigned.
#[derive(Clone)]
pub(super) struct Signing {
    pub(super) if_asked: bool,
    pub(super) signer: PushSigner,
}

impl std::fmt::Debug for Signing {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Signing")
            .field("if_asked", &self.if_asked)
            .finish_non_exhaustive()
    }
}

/// What a push does about the submodule commits its history records
/// (`--recurse-submodules`, `push.recurseSubmodules`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum SubmodulePush {
    /// Nothing (`no`).
    No,
    /// Refuse the push when a recorded submodule commit is on no remote
    /// of its submodule (`check`).
    Check,
    /// Push those submodules first (`on-demand`).
    OnDemand,
    /// Push those submodules and not the superproject (`only`).
    Only,
}

impl SubmodulePush {
    pub(super) fn mode(self) -> Mode {
        match self {
            SubmodulePush::No => Mode::No,
            SubmodulePush::Check => Mode::Check,
            SubmodulePush::OnDemand => Mode::OnDemand,
            SubmodulePush::Only => Mode::Only,
        }
    }
}

/// A submodule with commits its remotes do not have.
struct Unpushed {
    path: String,
    git_dir: PathBuf,
}

impl Repository {
    /// The certificate of a signed push of `commands` with its signature
    /// (`--signed`): the committer as pusher, stamped now.
    pub(super) fn push_cert(
        &self,
        signing: &Signing,
        push_options: &[String],
        commands: &[rgit_protocol::push::Command],
        nonce: &str,
        pushee: &str,
    ) -> Result<Vec<u8>> {
        let config = self.fresh_config()?;
        let icfg = rgit_ident::IdentConfig::from_config(&config)
            .map_err(|p| Error::config(p.stderr_text()))?;
        let (name, email) = rgit_ident::Resolver::new(&icfg, &*self.env)
            .name_email(rgit_ident::Role::Committer, rgit_ident::Strictness::Strict)
            .map_err(|e| Error::config(e.stderr_text()))?;
        let (time, tz) = rgit_ident::ident::now();
        let pusher = rgit_ident::Ident {
            name,
            email,
            time,
            tz,
        };
        let mut cert = rgit_protocol::push::push_cert_payload(
            &pusher.to_bstring(),
            pushee,
            nonce,
            push_options,
            commands,
        );
        let signature = (signing.signer)(&cert).map_err(|message| Error::Refused {
            message: format!("{}: {message}", msg::FAILED_TO_SIGN_CERT),
            diagnostics: Vec::new(),
        })?;
        cert.extend_from_slice(&signature);
        Ok(cert)
    }

    /// `push.negotiate`: the commits the remote at `url` has in common
    /// with the new values `tips`, found by a protocol v2 negotiation
    /// (git's `fetch --negotiate-only` child). A failure is a warning;
    /// the push goes on with what the advertisement says.
    pub(super) fn negotiate_common(
        &self,
        remote: &rgit_remote::Remote,
        url: &str,
        tips: &[ObjectId],
        options: &PushOptions,
        sink: &Sink,
    ) -> Vec<ObjectId> {
        if tips.is_empty() {
            return Vec::new();
        }
        let found = (|| -> Option<Vec<ObjectId>> {
            let config = self.fresh_config().ok()?;
            let local = self.local_repo(config.clone(), sink.clone()).ok()?;
            let (net_env, net_config) = options.transfer.net(&self.env, &config);
            let connect = rgit_fetch::ConnectSettings {
                connector: options.transfer.connector.clone(),
                local_connector: options.transfer.local_connector(&self.env),
                resolver: options.transfer.resolver.clone(),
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
                cancel: options.transfer.cancel.clone(),
                credentials: Self::credential_source(&options.transfer),
            };
            let negotiation = rgit_fetch::Negotiation::from_config(&config).ok()?;
            let mut session = rgit_fetch::Session::connect(url, &connect, "fetch").ok()?;
            let server_options: Vec<String> = remote
                .server_options
                .iter()
                .map(|o| o.to_str_lossy().into_owned())
                .collect();
            let common = session
                .negotiate_only(&local, tips, negotiation, &server_options)
                .ok()
                .flatten();
            if common.is_none() {
                session.hang_up();
            }
            common
        })();
        found.unwrap_or_else(|| {
            sink.warning(msg::NEGOTIATION_FAILED);
            Vec::new()
        })
    }

    /// `--recurse-submodules` before the superproject's own push of
    /// `new` to a remote that has `remote_has`. Returns whether the
    /// superproject's push goes on (false for `only`).
    #[allow(clippy::too_many_arguments)]
    pub(super) fn push_submodules(
        &self,
        mode: Mode,
        remote: Option<&str>,
        head: Option<&str>,
        options: &PushOptions,
        new: &[ObjectId],
        remote_has: &[ObjectId],
        sink: &Sink,
    ) -> Result<bool> {
        let unpushed = self.find_unpushed(new, remote_has)?;
        let refused = |message: String| Error::Refused {
            message,
            diagnostics: Vec::new(),
        };
        match mode {
            Mode::No => Ok(true),
            Mode::Check => {
                if unpushed.is_empty() {
                    return Ok(true);
                }
                let mut text = String::from(msg::UNPUSHED_HEAD);
                for u in &unpushed {
                    text.push_str(&format!("  {}\n", u.path));
                }
                text.push_str(msg::UNPUSHED_TAIL);
                text.push_str(msg::ABORTING);
                Err(refused(text))
            }
            Mode::OnDemand | Mode::Only | Mode::OnlyIsOnDemand => {
                if let Some(remote) = remote {
                    for u in &unpushed {
                        self.submodule_push_check(u, remote, &options.refspecs, head)?;
                    }
                }
                let mut ok = true;
                for u in &unpushed {
                    sink.info(&msg::pushing_submodule(&u.path));
                    if !self.push_one_submodule(u, remote, options) {
                        sink.info(&msg::unable_to_push_submodule(&u.path));
                        ok = false;
                    }
                }
                // What could not be pushed after all (e.g. a detached
                // HEAD whose commits no ref pushes) fails the push too.
                if ok && !options.dry_run && !unpushed.is_empty() {
                    ok = self.find_unpushed(new, remote_has)?.is_empty();
                }
                if !ok {
                    return Err(refused(msg::FAILED_SUBMODULES.to_owned()));
                }
                Ok(mode != Mode::Only)
            }
        }
    }

    /// The submodules (in order of path) whose commits recorded in the
    /// pushed history are on none of their remotes. Submodules without a
    /// remote, or without those commits at all, are left out.
    fn find_unpushed(&self, new: &[ObjectId], remote_has: &[ObjectId]) -> Result<Vec<Unpushed>> {
        let hash = self.object_format();
        let found = subs::pushed_gitlinks(&self.odb, hash, new, remote_has);
        let Some(top) = self.work_dir().map(Path::to_path_buf) else {
            return Ok(Vec::new());
        };
        let open = self.nested_open_options();
        let mut out = Vec::new();
        for link in found {
            let path = link.path.to_str_lossy().into_owned();
            let dir = top.join(&path);
            let git_dir = match rgit_submodule::gitdir::git_dir_of(&dir)
                .filter(|g| g.join("HEAD").exists())
            {
                Some(g) => g,
                None => {
                    let m = rgit_submodule::gitdir::modules_dir(self.common_dir(), &link.name);
                    if !m.join("HEAD").exists() {
                        continue;
                    }
                    m
                }
            };
            let Ok(sub) = open.open(&git_dir) else {
                continue;
            };
            for id in &link.commits {
                if sub
                    .odb
                    .read(id)
                    .ok()
                    .flatten()
                    .is_some_and(|o| o.kind == rgit_object::ObjectKind::Tag)
                {
                    return Err(Error::Refused {
                        message: msg::submodule_entry_is_tag(&path, &id.to_hex()),
                        diagnostics: Vec::new(),
                    });
                }
            }
            if !sub.has_remote_url() {
                continue;
            }
            // Commits the submodule does not have at all cannot be pushed.
            if !link.commits.iter().all(|id| sub.odb.contains(id)) {
                continue;
            }
            let remotes = sub.ref_values("refs/remotes/")?;
            if subs::first_missing(&sub.odb, hash, &link.commits, &remotes).is_some() {
                out.push(Unpushed { path, git_dir });
            }
        }
        Ok(out)
    }

    /// Whether some `remote.<name>.url` is configured.
    fn has_remote_url(&self) -> bool {
        self.config.entries().iter().any(|e| {
            let name = e.name.to_str_lossy();
            name.starts_with("remote.") && name.ends_with(".url")
        })
    }

    /// The values of the references below `prefix`.
    pub(super) fn ref_values(&self, prefix: &str) -> Result<Vec<ObjectId>> {
        let store = self.ref_store()?;
        Ok(store
            .iter(&rgit_refs::IterOptions::prefix(prefix))
            .map_err(Error::corrupt)?
            .into_iter()
            .filter_map(|i| match i {
                rgit_refs::IterItem::Ref(r) => r.oid,
                _ => None,
            })
            .collect())
    }

    /// With a configured remote: the submodule must have that remote,
    /// every refspec source must name one of its refs, and its `HEAD`
    /// must be on the superproject's branch for a source `HEAD`.
    fn submodule_push_check(
        &self,
        u: &Unpushed,
        remote: &str,
        refspecs: &[String],
        head: Option<&str>,
    ) -> Result<()> {
        let fail = |m: String| Error::Refused {
            message: msg::process_failed(&u.path),
            diagnostics: vec![crate::Diagnostic {
                level: crate::Level::Error,
                text: m,
            }],
        };
        let sub = self.nested_open_options().open(&u.git_dir)?;
        let config = sub.fresh_config()?;
        if config.get(format!("remote.{remote}.url")).is_none()
            && config.get(format!("remote.{remote}.pushurl")).is_none()
        {
            return Err(fail(msg::remote_not_configured(remote)));
        }
        let store = sub.ref_store()?;
        for spec in refspecs {
            let spec = spec.strip_prefix('+').unwrap_or(spec);
            let src = spec.split_once(':').map_or(spec, |(s, _)| s);
            if src.is_empty() || src.contains('*') {
                continue;
            }
            if src == "HEAD" {
                let sub_head = match store.read_raw("HEAD") {
                    Ok(Some(rgit_refs::Target::Symbolic(r))) => Some(r),
                    _ => None,
                };
                if sub_head.is_none() || sub_head.as_deref() != head {
                    return Err(fail(msg::HEAD_MISMATCH.to_owned()));
                }
                continue;
            }
            let full = ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"]
                .iter()
                .map(|p| format!("{p}{src}"))
                .find(|n| n.starts_with("refs/") && store.resolve_oid(n).ok().flatten().is_some());
            if full.is_none() {
                return Err(fail(msg::src_must_name_ref(src)));
            }
        }
        Ok(())
    }

    /// The push of one submodule (git's `push
    /// --recurse-submodules=only-is-on-demand [<remote> <refspec>...]`).
    fn push_one_submodule(
        &self,
        u: &Unpushed,
        remote: Option<&str>,
        options: &PushOptions,
    ) -> bool {
        let Ok(sub) = self.nested_open_options().open(&u.git_dir) else {
            return false;
        };
        let mut sub_options = PushOptions {
            dry_run: options.dry_run,
            push_options: options.push_options.clone(),
            transfer: options.transfer.clone(),
            recurse: Some(Mode::OnlyIsOnDemand),
            ..PushOptions::default()
        };
        let name = match remote {
            Some(r) => {
                sub_options.refspecs = options.refspecs.clone();
                r.to_owned()
            }
            None => sub.default_push_remote(),
        };
        sub.push(&name, sub_options)
            .is_ok_and(|o| !o.has_rejections())
    }

    /// The remote a push without one goes to: `branch.<name>.pushRemote`,
    /// `remote.pushDefault`, `branch.<name>.remote`, else `origin`.
    pub(super) fn default_push_remote(&self) -> String {
        let config = self.fresh_config().unwrap_or_else(|_| self.config.clone());
        let branch = self.ref_store().ok().and_then(|s| self.current_branch(&s));
        let get = |key: String| {
            config
                .string(&key)
                .ok()
                .flatten()
                .map(|v| v.to_str_lossy().into_owned())
        };
        branch
            .as_ref()
            .and_then(|b| get(format!("branch.{b}.pushremote")))
            .or_else(|| get("remote.pushdefault".to_owned()))
            .or_else(|| {
                branch
                    .as_ref()
                    .and_then(|b| get(format!("branch.{b}.remote")))
            })
            .unwrap_or_else(|| "origin".to_owned())
    }
}

/// The mode of a push: the option, else the configuration; a
/// superproject's `only-is-on-demand` recurses on demand only where the
/// configuration asks for recursion.
pub(super) fn effective_mode(
    option: Option<Mode>,
    config: &rgit_config::ConfigSet,
    sink: &Sink,
) -> Result<Mode> {
    let configured = || {
        Mode::configured(config).map_err(|v| Error::Config {
            message: msg::bad_push_recurse_submodules(&v),
        })
    };
    match option {
        Some(Mode::OnlyIsOnDemand) => Ok(match configured()? {
            Mode::Only => {
                sink.warning(msg::ONLY_IS_ON_DEMAND);
                Mode::OnDemand
            }
            Mode::OnDemand => Mode::OnDemand,
            _ => Mode::No,
        }),
        Some(m) => Ok(m),
        None => configured(),
    }
}
