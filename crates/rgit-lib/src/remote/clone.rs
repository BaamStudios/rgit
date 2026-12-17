// SPDX-License-Identifier: MIT
//! `Repository::clone` (`git clone`), on the clone steps of
//! `rgit_porcelain::clone` that `rgit clone` runs too.

use std::collections::{BTreeSet, HashSet};
use std::path::{Path, PathBuf};

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_porcelain::clone::{self as steps, NewHead};
use rgit_protocol::v2::LsRefsArgs;
use rgit_refs::RefUpdate as Update;
use rgit_remote::refspec::{CloneOptions as SpecOptions, Direction, RefspecSet, clone_refspec};

use std::sync::{Arc, Mutex};

use super::{
    Messages, Meters, Progress, RemoteOut, SharedCredentials, Transfer, anonymize, fetch_error,
};
use crate::{ConfigScope, Error, OpenOptions, Repository, Result};

/// How [`Repository::clone`] creates the repository.
///
/// ```
/// let options = rgit::CloneOptions::new().branch("main").depth(1);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct CloneOptions {
    bare: bool,
    branch: Option<String>,
    depth: Option<u32>,
    single_branch: Option<bool>,
    no_checkout: bool,
    remote_name: Option<String>,
    open: Option<OpenOptions>,
    references: Vec<PathBuf>,
    shared: bool,
    dissociate: bool,
    filter: Option<String>,
    separate_git_dir: Option<PathBuf>,
    mirror: bool,
    revision: Option<String>,
    sparse: bool,
    bundle_uri: Option<String>,
    no_hardlinks: bool,
    recurse_submodules: bool,
    pub(super) transfer: Transfer,
}

transfer_setters!(CloneOptions);

impl CloneOptions {
    /// A clone with a work tree, the remote's default branch checked out.
    #[must_use]
    pub fn new() -> CloneOptions {
        CloneOptions::default()
    }

    /// A bare repository (`--bare`): the remote's branches become local
    /// branches, nothing is checked out.
    #[must_use]
    pub fn bare(mut self, bare: bool) -> CloneOptions {
        self.bare = bare;
        self
    }

    /// Check out this branch instead of the remote's `HEAD` (`--branch`).
    /// Any reference name works, also one that is not UTF-8 (`&str`,
    /// `&[u8]`, `&BStr` and their owned forms).
    #[must_use]
    pub fn branch(mut self, branch: impl AsRef<[u8]>) -> CloneOptions {
        self.branch = Some(rgit_bstr::from_bytes(branch.as_ref()).into_owned());
        self
    }

    /// A shallow clone of the last `depth` commits (`--depth`).
    #[must_use]
    pub fn depth(mut self, depth: u32) -> CloneOptions {
        self.depth = Some(depth.max(1));
        self
    }

    /// Fetch only one branch (`--single-branch`; the default with
    /// [`CloneOptions::depth`]): that of [`CloneOptions::branch`], else
    /// the one the remote's `HEAD` names. The remote's fetch refspec names
    /// only that branch, also later.
    #[must_use]
    pub fn single_branch(mut self, single: bool) -> CloneOptions {
        self.single_branch = Some(single);
        self
    }

    /// Fetch and set up the branch, but write no work tree files and no
    /// index (`--no-checkout`).
    #[must_use]
    pub fn no_checkout(mut self, no_checkout: bool) -> CloneOptions {
        self.no_checkout = no_checkout;
        self
    }

    /// The name of the remote (`--origin`, default `origin`).
    #[must_use]
    pub fn remote_name(mut self, name: impl Into<String>) -> CloneOptions {
        self.remote_name = Some(name.into());
        self
    }

    /// How the new repository is created and opened (environment,
    /// configuration overrides); default [`OpenOptions::new`].
    #[must_use]
    pub fn open_options(mut self, options: OpenOptions) -> CloneOptions {
        self.open = Some(options);
        self
    }
    /// Borrow objects from the local repository at `path`
    /// (`--reference`): its object directory goes into
    /// `objects/info/alternates`, and objects found there are not
    /// fetched. May be given several times.
    #[must_use]
    pub fn reference(mut self, path: impl Into<PathBuf>) -> CloneOptions {
        self.references.push(path.into());
        self
    }

    /// For a local source: borrow its objects instead of copying them
    /// (`--shared`).
    #[must_use]
    pub fn shared(mut self, shared: bool) -> CloneOptions {
        self.shared = shared;
        self
    }

    /// Copy the borrowed objects ([`CloneOptions::reference`],
    /// [`CloneOptions::shared`]) into the new repository after the fetch
    /// and stop borrowing (`--dissociate`).
    #[must_use]
    pub fn dissociate(mut self, dissociate: bool) -> CloneOptions {
        self.dissociate = dissociate;
        self
    }

    /// A partial clone (`--filter=<spec>`, for instance `blob:none` or
    /// `tree:0`): the server leaves out the objects the filter excludes,
    /// the remote becomes a promisor remote with
    /// `remote.<name>.partialCloneFilter`.
    #[must_use]
    pub fn filter(mut self, spec: impl Into<String>) -> CloneOptions {
        self.filter = Some(spec.into());
        self
    }

    /// Put the repository at `git_dir` instead of `<path>/.git`
    /// (`--separate-git-dir`); the work tree gets a `.git` file naming
    /// it. `git_dir` must not exist or be an empty directory.
    ///
    /// ```
    /// let options = rgit::CloneOptions::new().separate_git_dir("/srv/git/project.git");
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn separate_git_dir(mut self, git_dir: impl Into<PathBuf>) -> CloneOptions {
        self.separate_git_dir = Some(git_dir.into());
        self
    }

    /// A mirror (`--mirror`): a bare repository with every reference of
    /// the remote under the same name (`+refs/*:refs/*`,
    /// `remote.<name>.mirror`), so that a later fetch overwrites them.
    #[must_use]
    pub fn mirror(mut self, mirror: bool) -> CloneOptions {
        self.mirror = mirror;
        self
    }

    /// Fetch only the history of `revision` (`--revision`: a reference
    /// name or a commit id the server allows to fetch) and detach `HEAD`
    /// at it; no fetch refspec is configured. Not with
    /// [`CloneOptions::branch`] or [`CloneOptions::mirror`].
    ///
    /// ```
    /// let options = rgit::CloneOptions::new().revision("refs/tags/v1.0");
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn revision(mut self, revision: impl Into<String>) -> CloneOptions {
        self.revision = Some(revision.into());
        self
    }

    /// Start with a sparse checkout of the files at the top level only
    /// (`--sparse`: cone mode, `core.sparseCheckout`); widen it later
    /// with the sparse checkout patterns.
    #[must_use]
    pub fn sparse(mut self, sparse: bool) -> CloneOptions {
        self.sparse = sparse;
        self
    }

    /// Unbundle the bundles at `uri` first (`--bundle-uri`: a bundle
    /// file or URL, or a bundle list); the server then sends only what
    /// they lack. A bundle that cannot be used is skipped.
    #[must_use]
    pub fn bundle_uri(mut self, uri: impl Into<String>) -> CloneOptions {
        self.bundle_uri = Some(uri.into());
        self
    }

    /// For a local source: copy its object files instead of
    /// hard-linking them (`--no-hardlinks`). A local source is otherwise
    /// cloned by hard-linking its object store, like git (not with
    /// [`CloneOptions::shared`], [`CloneOptions::depth`] or
    /// [`CloneOptions::filter`], and not from a shallow repository).
    #[must_use]
    pub fn no_hardlinks(mut self, no_hardlinks: bool) -> CloneOptions {
        self.no_hardlinks = no_hardlinks;
        self
    }

    /// Initialise and clone the submodules after the checkout
    /// (`--recurse-submodules`): `submodule.active` becomes `.`, then
    /// [`Repository::submodule_update`] runs with
    /// [`SubmoduleUpdateOptions::init`](crate::SubmoduleUpdateOptions::init)
    /// and [`recursive`](crate::SubmoduleUpdateOptions::recursive).
    #[must_use]
    pub fn recurse_submodules(mut self, recurse: bool) -> CloneOptions {
        self.recurse_submodules = recurse;
        self
    }
}

/// A porcelain error of the clone steps.
fn step_error(e: rgit_porcelain::Error) -> Error {
    Error::Transfer {
        message: e.to_string(),
    }
}

impl Repository {
    /// Clone the repository at `url` (a URL or a path) into `path`
    /// (`git clone`): a new repository with the remote `origin`, every
    /// branch fetched into `refs/remotes/origin/` (into `refs/heads/` for
    /// a bare clone) with the tags, the remote's default branch (or
    /// [`CloneOptions::branch`]) as the local branch, checked out.
    ///
    /// The steps are those of `rgit clone`: list the remote's refs, choose
    /// the branch, write the remote's configuration (refspec, partial
    /// clone filter), fetch the objects (without those found in
    /// [`CloneOptions::reference`] repositories), check that they are
    /// connected, write the refs as one `packed-refs` file, set up `HEAD`
    /// and the branch, check out. A shallow clone without a branch
    /// fetches only the branch the remote's `HEAD` names, like git.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::clone(
    ///     "https://example.com/project.git",
    ///     "/tmp/project",
    ///     rgit::CloneOptions::new().depth(1).filter("blob:none"),
    /// )?;
    /// println!("{:?}", repo.head()?.id());
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    ///
    /// The errors of [`Repository::init`] (for instance a `path` that
    /// exists and is not empty) and of [`Repository::fetch`];
    /// [`Error::ReferenceNotFound`] when the branch asked for does not
    /// exist on the remote; [`Error::InvalidArgument`] for a filter that
    /// does not parse or a reference repository that cannot be used;
    /// [`Error::Transfer`] when the objects are incomplete;
    /// [`Error::Conversion`] when a checkout filter fails;
    /// [`Error::InvalidArgument`] for [`CloneOptions::revision`] with
    /// [`CloneOptions::branch`] or [`CloneOptions::mirror`], or a
    /// revision that is not a commit. A clone that fails before the
    /// checkout removes what it created (only the contents of a directory
    /// that existed empty); a failed checkout leaves the repository.
    pub fn clone(url: &str, path: impl AsRef<Path>, options: CloneOptions) -> Result<Repository> {
        let path = std::path::absolute(path.as_ref()).map_err(|e| Error::io(path.as_ref(), e))?;
        let path = path.as_path();
        let invalid = |argument: &str, message: String| Error::InvalidArgument {
            argument: argument.to_owned(),
            message,
        };
        let cmsg = |a: &str, b: &str| rgit_porcelain::messages::clone::incompatible(a, b);
        if options.revision.is_some() && options.branch.is_some() {
            return Err(invalid("--revision", cmsg("--revision", "--branch")));
        }
        if options.revision.is_some() && options.mirror {
            return Err(invalid("--revision", cmsg("--revision", "--mirror")));
        }
        let existed = path.exists();
        if existed && !(path.is_dir() && steps::is_empty_dir(path)) {
            return Err(Error::Create {
                path: path.to_path_buf(),
                message: crate::messages::clone_destination_exists(path),
                diagnostics: Vec::new(),
            });
        }
        let separate = match &options.separate_git_dir {
            Some(g) => {
                let g = std::path::absolute(g).map_err(|e| Error::io(g, e))?;
                if g.exists() && !(g.is_dir() && steps::is_empty_dir(&g)) {
                    return Err(Error::Create {
                        message: rgit_porcelain::messages::clone::repository_path_exists(
                            &g.to_string_lossy(),
                        ),
                        path: g,
                        diagnostics: Vec::new(),
                    });
                }
                Some(g)
            }
            None => None,
        };
        let bare = options.bare || options.mirror;
        // What a failure removes again.
        let mut cleanup = steps::Cleanup::new(existed);
        cleanup.work_tree = Some(path.to_path_buf());
        if let Some(g) = &separate {
            cleanup.git_dir_existed = g.exists();
            cleanup.git_dir = Some(g.clone());
        }
        let filter = match &options.filter {
            Some(spec) => Some(
                rgit_pack::write::ObjectFilter::parse(spec)
                    .map_err(|e| Error::InvalidArgument {
                        argument: spec.clone(),
                        message: e.to_string(),
                    })?
                    .to_spec(),
            ),
            None => None,
        };
        let mut alternates: Vec<PathBuf> = Vec::new();
        for r in &options.references {
            // The path argument is resolved once (ADR 0005 section 5).
            let r = std::path::absolute(r).map_err(|e| Error::io(r, e))?;
            let dir = steps::reference_objects(&r.to_string_lossy(), Path::new("/")).map_err(
                |message| Error::InvalidArgument {
                    argument: r.to_string_lossy().into_owned(),
                    message,
                },
            )?;
            if !alternates.contains(&dir) {
                alternates.push(dir);
            }
        }
        // A local path is remembered absolute, as git does.
        let local = Path::new(url).exists();
        let local_dir =
            local && steps::is_git_directory(&steps::repository_git_dir(Path::new(url)));
        let url = match local {
            // As given (separators and `.` kept), like git.
            true => std::env::current_dir()
                .map(|cwd| rgit_fs::path::join(cwd, url))
                .map_err(|e| Error::io(url, e))?
                .to_string_lossy()
                .into_owned(),
            false => url.to_owned(),
        };
        if options.shared && local {
            let dir = steps::shared_objects(Path::new(&url));
            if !alternates.contains(&dir) {
                alternates.push(dir);
            }
        }
        let open = options.open.clone().unwrap_or_default();
        let origin = options.remote_name.as_deref().unwrap_or("origin");
        let init = crate::InitOptions::new()
            .bare(bare)
            .open_options(open.clone());
        let repo = Repository::init(path, init)?;
        // `--separate-git-dir`: the repository moves there, the work tree
        // gets a `.git` file naming it.
        let repo = match &separate {
            Some(g) => {
                let from = repo.git_dir().to_path_buf();
                drop(repo);
                rgit_porcelain::submodule::move_git_dir(&from, g).map_err(step_error)?;
                let real = rgit_fs::path::canonicalize(g).unwrap_or_else(|_| g.clone());
                let file = path.join(".git");
                std::fs::write(&file, format!("gitdir: {}\n", real.display()))
                    .map_err(|e| Error::io(&file, e))?;
                open.open(path)?
            }
            None => repo,
        };
        // A local repository (not shallow) is copied: its object files
        // hard-linked, what it borrows borrowed.
        let src_git_dir = steps::repository_git_dir(Path::new(&url));
        let local_mode = local_dir
            && !options.shared
            && options.depth.is_none()
            && options.filter.is_none()
            && !src_git_dir.join("shallow").is_file();
        if local_mode {
            let src = steps::common_dir_of(&src_git_dir).join("objects");
            let mut copy = steps::LocalCopy {
                hardlink: !options.no_hardlinks,
                alternates: &mut alternates,
            };
            copy.objects(&src, &repo.common_dir().join("objects"))
                .map_err(|message| Error::Transfer { message })?;
        }
        let alternates_file =
            steps::write_alternates(repo.git_dir(), &alternates).map_err(step_error)?;
        let repo = open.open(path)?;
        let transfer = &options.transfer;
        let sink = repo.transfer_sink(transfer);
        let config = repo.fresh_config()?;

        // List the remote's refs.
        let (net_env, net_config) = transfer.net(&repo.env, &config);
        let connect = rgit_fetch::ConnectSettings {
            connector: transfer.connector.clone(),
            local_connector: transfer.local_connector(&repo.env),
            resolver: transfer.resolver.clone(),
            env: &net_env,
            config: &net_config,
            base_env: Vec::new(),
            upload_pack: None,
            ip: rgit_transport::IpVersion::Any,
            verbose: false,
            sink: sink.clone(),
            cancel: transfer.cancel.clone(),
            credentials: Repository::credential_source(transfer),
        };
        let helper = rgit_transport::helper::HelperContext {
            remote: Some(origin.to_owned()),
            vcs: None,
            git_dir: Some(repo.git_dir().to_path_buf()),
            sink: sink.clone(),
            ..Default::default()
        }
        .with_env(&*repo.env);
        // `--bundle-uri`: the bundles come first; their refs
        // (`refs/bundles/*`) make the server send less.
        let mut bundles_used = false;
        if let Some(uri) = &options.bundle_uri {
            let local_repo = repo.local_repo(config.clone(), sink.clone())?;
            let hash = repo.object_format();
            let adopt = |h: rgit_hash::HashKind| {
                (h == hash)
                    .then(|| repo.local_repo(config.clone(), sink.clone()).ok())
                    .flatten()
            };
            let o = rgit_fetch::bundle_uri::fetch_bundle_uri_adopting(
                &local_repo,
                &connect,
                uri,
                &adopt,
            );
            bundles_used = o.unbundled;
            if let (true, Some(token)) = (o.heuristic, o.token) {
                let editor = repo.config_mut(ConfigScope::Local)?;
                editor.set("fetch.bundleURI", uri)?;
                editor.set("fetch.bundleCreationToken", token.to_string())?;
            }
        }
        let mut session = rgit_fetch::Session::connect_with(&url, &connect, "clone", &helper)
            .map_err(fetch_error)?;
        let single = options.single_branch.unwrap_or(options.depth.is_some());
        let mut ls = LsRefsArgs::standard();
        ls.ref_prefixes = steps::ref_prefixes(&steps::Listing {
            mirror: options.mirror,
            revision: options.revision.is_some(),
            tags: true,
            branch: options.branch.as_deref(),
            single_branch: single,
            ..steps::Listing::default()
        });
        let mut refs = session.list_refs(&ls).map_err(fetch_error)?;
        steps::clean_advertised(&mut refs, &ls.ref_prefixes, &sink);
        let default_branch = || {
            config
                .string("init.defaultbranch")
                .ok()
                .flatten()
                .map_or_else(|| "master".to_owned(), |v| v.to_string())
        };
        let head_target = steps::head_target(&refs, default_branch);
        let hash = session.object_format();
        let our = steps::choose_head(
            &refs,
            options.revision.as_deref(),
            options.branch.as_deref(),
            head_target.as_deref(),
            origin,
            hash,
            default_branch,
        )
        .map_err(|e| Error::ReferenceNotFound {
            name: rgit_bstr::to_bytes(
                options
                    .revision
                    .as_deref()
                    .or(options.branch.as_deref())
                    .unwrap_or_default(),
            )
            .into_owned()
            .into(),
            message: e.to_string(),
        })?;
        let empty = refs.iter().all(|r| r.oid.is_none())
            || (our.is_none() && options.revision.is_none() && !options.mirror && single);
        let single_ref = match (&our, single) {
            (Some(NewHead::Branch(r, _) | NewHead::Tag(r, _)), true) => Some(r.clone()),
            _ => None,
        };
        let detached_single = options.revision.is_some()
            || (options.single_branch == Some(true)
                && !options.mirror
                && matches!(our, Some(NewHead::Detached(_))));
        let spec = clone_refspec(
            origin,
            &SpecOptions {
                bare,
                mirror: options.mirror,
                single: single_ref.as_deref(),
            },
        );

        // The remote's configuration; the remote's object format.
        let editor = repo.config_mut(ConfigScope::Local)?;
        editor.set(format!("remote.{origin}.url"), &url)?;
        if options.mirror {
            editor.set(format!("remote.{origin}.tagOpt"), "--no-tags")?;
        }
        let unborn_single = our.is_none() && options.branch.is_none() && !options.mirror && single;
        if let (Some(f), false) = (&spec.configured, detached_single || unborn_single) {
            editor.add(format!("remote.{origin}.fetch"), f)?;
        }
        if options.mirror {
            editor.set(format!("remote.{origin}.mirror"), "true")?;
        }
        if let Some(text) = &filter {
            editor.set("core.repositoryformatversion", "1")?;
            editor.set(format!("remote.{origin}.promisor"), "true")?;
            editor.set(format!("remote.{origin}.partialclonefilter"), text)?;
        }
        if hash != repo.object_format() {
            editor.set("core.repositoryformatversion", "1")?;
            editor.set("extensions.objectformat", hash.name())?;
        }
        let repo = open.open(path)?;
        let config = repo.fresh_config()?;
        let local_repo = repo.local_repo(config.clone(), sink.clone())?;
        let message = format!("clone: from {}", anonymize(&url));

        let mut packs = Vec::new();
        let mut all_tips: Vec<ObjectId> = Vec::new();
        let mut remote_head = None;
        if empty {
            session.close().map_err(fetch_error)?;
        } else {
            let default_spec = (!detached_single).then_some(spec.fetch.as_str());
            let specs = RefspecSet::parse_with_hash(default_spec, Direction::Fetch, hash)
                .map_err(Error::config)?;
            let follow_tags = !options.mirror && options.revision.is_none();
            let all_tags = follow_tags && single_ref.is_none() && !detached_single;
            let mut initial = steps::map_initial_refs(&specs, &refs, hash, all_tags, &sink)
                .map_err(step_error)?;
            let wants = steps::wants(&local_repo, &initial, our.as_ref(), local_mode);
            let advertised: Vec<ObjectId> = refs.iter().filter_map(|r| r.oid).collect();
            let haves = (!alternates.is_empty() || bundles_used).then_some(advertised.as_slice());
            let partial = filter.is_some();
            let quiet = transfer.progress.is_none() && transfer.remote_messages.is_none();
            let pack_opts = rgit_fetch::PackOptions {
                no_progress: quiet,
                meters: transfer.meters.clone(),
                include_tag: single_ref.is_some() && !options.mirror,
                unpack_limit: None,
                fsck: rgit_fetch::FsckCheck::from_config(
                    &config,
                    hash,
                    rgit_fetch::messages::INVALID_INDEX_PACK_OUTPUT,
                ),
                filter: filter.clone(),
                promisor: partial.then(|| steps::promisor_refs(&refs)),
                deepen: options.depth,
                ..rgit_fetch::PackOptions::default()
            };
            let mut out = RemoteOut {
                transfer,
                line: Vec::new(),
            };
            packs.extend(
                session
                    .fetch_pack(&local_repo, &wants, haves, &pack_opts, &mut out)
                    .map_err(fetch_error)?,
            );
            if follow_tags && !all_tags {
                let more = steps::follow_tags(&local_repo, &refs, &mut initial);
                let tag_opts = rgit_fetch::PackOptions {
                    deepen: None,
                    ..pack_opts.clone()
                };
                packs.extend(
                    session
                        .fetch_pack(&local_repo, &more, Some(&advertised), &tag_opts, &mut out)
                        .map_err(fetch_error)?,
                );
            }
            let info = session.take_shallow_info();
            session.close().map_err(fetch_error)?;
            let shallow: HashSet<ObjectId> = info
                .map(|i| rgit_fetch::shallow::apply(&[], &i).into_iter().collect())
                .unwrap_or_default();
            if let Some(dup) = initial.duplicate.take() {
                return Err(Error::Transfer {
                    message: rgit_refs::messages::duplicate(&dup),
                });
            }
            let received: HashSet<ObjectId> = packs
                .iter()
                .flat_map(|p: &rgit_fetch::ReceivedPack| p.objects.iter().copied())
                .collect();
            let tips: Vec<ObjectId> = initial.refs.iter().map(|(_, o)| *o).collect();
            all_tips.extend(&tips);
            all_tips.extend(our.as_ref().map(NewHead::id));
            if rgit_fetch::graph::check_connected(
                &local_repo.odb,
                &all_tips,
                &received,
                &shallow,
                partial,
            )
            .is_err()
            {
                return Err(Error::Transfer {
                    message: rgit_porcelain::messages::clone::REMOTE_DID_NOT_SEND_ALL.into(),
                });
            }
            if !shallow.is_empty() {
                let set: BTreeSet<ObjectId> = shallow.into_iter().collect();
                rgit_fetch::shallow::write(&local_repo.shallow_file(), &set, local_repo.shared())
                    .map_err(fetch_error)?;
            }
            let packed = steps::packed_refs(&local_repo, initial.refs);
            let store = repo.ref_store()?;
            if rgit_refs::reftable::backend::uses_reftable(store.git_dir()) {
                let updates = packed
                    .iter()
                    .map(|r| Update::create(r.name.clone(), r.oid))
                    .collect();
                repo.run_updates(&store, updates, &[])?;
            } else {
                steps::write_packed_refs(&store.packed_refs_path(), &packed, repo.repo.shared())
                    .map_err(step_error)?;
            }
            if let (Some(t), false) = (&head_target, bare)
                && let Some(dst) = specs.map_src(t.as_bytes())
            {
                let dst = rgit_bstr::from_bytes(&dst).into_owned();
                if packed.iter().any(|p| p.name == dst) {
                    remote_head = Some(dst);
                }
            }
        }
        drop(local_repo);
        if options.dissociate && !alternates.is_empty() {
            let repo = open.open(path)?;
            let local_repo = repo.local_repo(config.clone(), sink.clone())?;
            steps::dissociate(&local_repo, &all_tips, &alternates, &alternates_file)
                .map_err(step_error)?;
        }

        // HEAD, the local branch and its upstream.
        let repo = open.open(path)?;
        let store = repo.ref_store()?;
        let mut updates = Vec::new();
        if let Some(r) = &remote_head {
            let name = format!("refs/remotes/{origin}/HEAD");
            updates.push(Update::symref_update(name, r.as_str(), None).message(&message));
        }
        let mut branch = None;
        let mut checkout = None;
        match &our {
            _ if empty => {
                branch = options
                    .branch
                    .as_ref()
                    .map(|b| format!("refs/heads/{b}"))
                    .or_else(|| head_target.clone());
                if let Some(b) = &branch {
                    updates.push(Update::symref_update("HEAD", b.as_str(), None));
                }
            }
            Some(NewHead::Branch(name, oid)) => {
                updates.push(
                    Update::symref_update("HEAD", name.as_str(), None)
                        .no_deref(true)
                        .message(&message),
                );
                if !bare {
                    updates.push(Update::update(name.as_str(), *oid, None).message(&message));
                }
                branch = Some(name.clone());
                checkout = Some(*oid);
            }
            Some(NewHead::Tag(_, oid) | NewHead::Detached(oid)) => {
                let commit = repo.peel_to_commit_id(oid);
                if options.revision.is_some() {
                    let kind = repo.odb.read(&commit).ok().flatten().map(|o| o.kind);
                    if kind != Some(rgit_object::ObjectKind::Commit) {
                        let kind = kind.map_or("object", rgit_object::ObjectKind::name);
                        return Err(invalid(
                            options.revision.as_deref().unwrap_or_default(),
                            rgit_porcelain::messages::clone::object_not_a_commit(
                                &commit.to_hex(),
                                kind,
                            ),
                        ));
                    }
                }
                updates.push(
                    Update::update("HEAD", commit, None)
                        .no_deref(true)
                        .message(&message),
                );
                checkout = Some(commit);
            }
            None => {
                if let Some(t) = &head_target {
                    updates.push(Update::symref_update("HEAD", t.as_str(), None));
                    branch = Some(t.clone());
                }
            }
        }
        // HEAD in a transaction of its own: the branch it names may be the
        // one the initial HEAD points to already (`init.defaultBranch`).
        let remote_head_name = format!("refs/remotes/{origin}/HEAD");
        let (head, others): (Vec<Update>, Vec<Update>) =
            updates.into_iter().partition(|u| u.name == "HEAD");
        repo.run_updates(&store, others, &[remote_head_name.as_str()])?;
        repo.run_updates(&store, head, &["HEAD"])?;
        for p in &packs {
            p.release();
        }
        // From here on the repository stays, even when the checkout fails.
        cleanup.armed = false;
        if bare {
            return Ok(repo);
        }
        if let Some(full) = &branch {
            let editor = repo.config_mut(ConfigScope::Local)?;
            for (key, value) in steps::branch_config(&config, origin, full) {
                editor.set(rgit_bstr::to_bytes(&key), rgit_bstr::to_bytes(&value))?;
            }
        }
        if options.sparse {
            // A cone-mode sparse checkout of the top level files.
            // In the work tree's own configuration, like git.
            let set = |file: &str, key: &str| {
                rgit_porcelain::submodule::set_in_file(
                    &repo.git_dir().join(file),
                    repo.repo.shared(),
                    key,
                    Some("true"),
                )
                .map_err(step_error)
            };
            set("config", "extensions.worktreeConfig")?;
            set("config.worktree", "core.sparseCheckout")?;
            set("config.worktree", "core.sparseCheckoutCone")?;
            let file = rgit_porcelain::sparse::file_path(repo.git_dir());
            if let Some(dir) = file.parent() {
                std::fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
            }
            std::fs::write(&file, b"/*\n!/*/\n").map_err(|e| Error::io(&file, e))?;
        }
        let repo = open.open(path)?;
        if let (Some(commit), false) = (checkout, options.no_checkout) {
            repo.initial_checkout(commit, transfer)?;
            if options.recurse_submodules {
                let editor = repo.config_mut(ConfigScope::Local)?;
                editor.add("submodule.active", ".")?;
                let mut update = crate::SubmoduleUpdateOptions::new()
                    .init(true)
                    .recursive(true)
                    .open_options(open.clone());
                update.transfer = transfer.clone();
                open.open(path)?.submodule_update(update)?;
            }
        }
        open.open(path)
    }

    /// The commit `id` peels to (itself when it is none or not a tag).
    fn peel_to_commit_id(&self, id: &ObjectId) -> ObjectId {
        rgit_fetch::graph::peel(&self.odb, id).unwrap_or(*id)
    }

    /// The checkout of a fresh clone.
    pub(super) fn initial_checkout(&self, commit: ObjectId, transfer: &Transfer) -> Result<()> {
        let top = self.require_work_dir()?.to_path_buf();
        let tree = self.parse_commit(&commit)?.tree;
        let attrs = self.attribute_options();
        let index_path: PathBuf = self.repo.index_path();
        let sparse = rgit_porcelain::sparse::load(&self.config, self.git_dir(), true, &mut |_| {});
        let target = steps::Checkout {
            sparse: sparse.as_ref(),
            config: &self.config,
            attr_options: &attrs,
            odb: &self.odb,
            work_tree: &top,
            git_dir: self.git_dir(),
            index_path: &index_path,
            stat: crate::status::stat_options(self),
            child_env: &self.repo.child_env,
        };
        let sink = self.transfer_sink(transfer);
        let errors =
            steps::initial_checkout(&target, tree, &transfer.meters, &sink).map_err(|e| {
                Error::Conversion {
                    path: BString::default(),
                    message: e.to_string(),
                    diagnostics: Vec::new(),
                }
            })?;
        match errors.first() {
            Some(e) => Err(Error::Transfer { message: e.clone() }),
            None => Ok(()),
        }
    }
}
