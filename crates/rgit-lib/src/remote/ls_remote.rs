// SPDX-License-Identifier: MIT
//! `Repository::ls_remote` (`git ls-remote`), on
//! `rgit_porcelain::ls_remote` as `rgit ls-remote` uses it.

use std::sync::{Arc, Mutex};

use bstr::{BString, ByteSlice};
use rgit_hash::ObjectId;

use super::{Messages, Meters, Progress, SharedCredentials, Transfer};
use crate::{Repository, Result};

/// What [`Repository::ls_remote`] lists.
///
/// ```
/// let options = rgit::LsRemoteOptions::new().branches(true).pattern("main");
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct LsRemoteOptions {
    branches: bool,
    tags: bool,
    patterns: Vec<String>,
    upload_pack: Option<String>,
    server_options: Vec<String>,
    transfer: Transfer,
}

transfer_setters!(LsRemoteOptions);

impl LsRemoteOptions {
    /// Every reference of the remote.
    #[must_use]
    pub fn new() -> LsRemoteOptions {
        LsRemoteOptions::default()
    }

    /// Only branches, `refs/heads/` (`--branches`; with
    /// [`LsRemoteOptions::tags`] branches and tags).
    #[must_use]
    pub fn branches(mut self, yes: bool) -> LsRemoteOptions {
        self.branches = yes;
        self
    }

    /// Only tags, `refs/tags/` (`--tags`).
    #[must_use]
    pub fn tags(mut self, yes: bool) -> LsRemoteOptions {
        self.tags = yes;
        self
    }

    /// Only references whose name is `pattern` or ends in `/<pattern>`
    /// (globs allowed; `git ls-remote <remote> <pattern>...`). May be
    /// given several times.
    #[must_use]
    pub fn pattern(mut self, pattern: impl Into<String>) -> LsRemoteOptions {
        self.patterns.push(pattern.into());
        self
    }

    /// The program to run on the remote side (`--upload-pack`).
    #[must_use]
    pub fn upload_pack(mut self, program: impl Into<String>) -> LsRemoteOptions {
        self.upload_pack = Some(program.into());
        self
    }

    /// A server option (`-o`, protocol v2); replaces
    /// `remote.<name>.serverOption`.
    #[must_use]
    pub fn server_option(mut self, option: impl Into<String>) -> LsRemoteOptions {
        self.server_options.push(option.into());
        self
    }
}

/// A reference the remote advertises.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteReference {
    /// The full name (`HEAD`, `refs/heads/main`).
    pub name: BString,
    /// Its value.
    pub id: ObjectId,
    /// What an annotated tag points to (`<name>^{}` in `git ls-remote`).
    pub peeled: Option<ObjectId>,
    /// The target of a symbolic reference (`HEAD`), when the server
    /// names it (`git ls-remote --symref`).
    pub symref_target: Option<BString>,
}

impl Repository {
    /// The references of the remote `remote` (a configured name, or a URL
    /// or path) in the order the server lists them (`git ls-remote`).
    /// Unborn references are left out.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/srv/checkout")?;
    /// for r in repo.ls_remote("origin", rgit::LsRemoteOptions::new().tags(true))? {
    ///     println!("{} {}", r.id, r.name);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::InvalidArgument`](crate::Error::InvalidArgument) for an unknown remote name without a
    /// URL; [`Error::Network`](crate::Error::Network), [`Error::Authentication`](crate::Error::Authentication) or
    /// [`Error::Transfer`](crate::Error::Transfer) when the remote cannot be listed.
    pub fn ls_remote(
        &self,
        remote: &str,
        options: LsRemoteOptions,
    ) -> Result<Vec<RemoteReference>> {
        let config = self.fresh_config()?;
        let core = self.core_remote(&config, remote)?;
        let url = core
            .fetch_url()
            .map(|u| u.to_str_lossy().into_owned())
            .ok_or_else(|| super::no_such_remote(remote))?;
        let transfer = &options.transfer;
        let sink = self.transfer_sink(transfer);
        for w in &core.warnings {
            sink.warning(w);
        }
        let (net_env, net_config) = transfer.net(&self.env, &config);
        let settings = rgit_transport::Settings {
            env: &net_env,
            config: &net_config,
            ip: rgit_transport::IpVersion::Any,
            base_env: Vec::new(),
            sink: sink.clone(),
            credentials: Repository::credential_source(transfer),
            resolver: transfer.resolver.clone(),
        };
        let helper = rgit_transport::helper::HelperContext {
            remote: core
                .is_configured()
                .then(|| core.name.to_str_lossy().into_owned()),
            vcs: core.vcs.as_ref().map(|v| v.to_str_lossy().into_owned()),
            git_dir: Some(self.git_dir().to_path_buf()),
            sink: sink.clone(),
            ..Default::default()
        }
        .with_env(&*self.env);
        let query = rgit_porcelain::ls_remote::Query {
            branches: options.branches,
            tags: options.tags,
            upload_pack: options.upload_pack.clone(),
            server_options: options.server_options.clone(),
            connector: transfer.connector.clone(),
            local_connector: transfer.local_connector(&self.env),
        };
        let refs = rgit_porcelain::ls_remote::list(&url, &core, &query, &settings, &helper)
            .map_err(|e| super::push_error(e.to_string()))?;
        let show = rgit_porcelain::ls_remote::Show {
            branches: options.branches,
            tags: options.tags,
            refs_only: false,
            symref: true,
            patterns: &options.patterns,
        };
        Ok(refs
            .into_iter()
            .filter_map(|r| {
                let id = r.oid?;
                rgit_porcelain::ls_remote::shows(&show, &r.name).then(|| RemoteReference {
                    name: r.name.into(),
                    id,
                    peeled: r.peeled,
                    symref_target: r.symref_target.map(BString::from),
                })
            })
            .collect())
    }
}
