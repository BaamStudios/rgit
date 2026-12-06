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
    /// [`Error::Conversion`] when a checkout filter fails. A failed clone
    /// leaves the new directory as it is.
    pub fn clone(url: &str, path: impl AsRef<Path>, options: CloneOptions) -> Result<Repository> {
        let path = path.as_ref();
        if path.exists()
            && std::fs::read_dir(path)
                .map(|mut d| d.next().is_some())
                .unwrap_or(true)
        {
            return Err(Error::Create {
                path: path.to_path_buf(),
                message: crate::messages::clone_destination_exists(path),
                diagnostics: Vec::new(),
            });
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
            .bare(options.bare)
            .open_options(open.clone());
        let repo = Repository::init(path, init)?;
        let alternates_file =
            steps::write_alternates(repo.git_dir(), &alternates).map_err(step_error)?;
        let repo = open.open(repo.git_dir())?;
        let transfer = &options.transfer;
        let sink = repo.transfer_sink(transfer);
        let config = repo.fresh_config()?;

        // List the remote's refs.
        let connect = rgit_fetch::ConnectSettings {
            env: &*repo.env,
            config: &config,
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
        let mut session = rgit_fetch::Session::connect_with(&url, &connect, "clone", &helper)
            .map_err(fetch_error)?;
        let single = options.single_branch.unwrap_or(options.depth.is_some());
        let mut ls = LsRefsArgs::standard();
        ls.ref_prefixes = steps::ref_prefixes(&steps::Listing {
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
            None,
            options.branch.as_deref(),
            head_target.as_deref(),
            origin,
            hash,
            default_branch,
        )
        .map_err(|e| Error::ReferenceNotFound {
            name: rgit_bstr::to_bytes(options.branch.as_deref().unwrap_or_default())
                .into_owned()
                .into(),
            message: e.to_string(),
        })?;
        let empty = refs.iter().all(|r| r.oid.is_none()) || (our.is_none() && single);
        let single_ref = match (&our, single) {
            (Some(NewHead::Branch(r, _) | NewHead::Tag(r, _)), true) => Some(r.clone()),
            _ => None,
        };
        let detached_single =
            options.single_branch == Some(true) && matches!(our, Some(NewHead::Detached(_)));
        let spec = clone_refspec(
            origin,
            &SpecOptions {
                bare: options.bare,
                mirror: false,
                single: single_ref.as_deref(),
            },
        );

        // The remote's configuration; the remote's object format.
        let editor = repo.config_mut(ConfigScope::Local)?;
        editor.set(format!("remote.{origin}.url"), &url)?;
        let unborn_single = our.is_none() && options.branch.is_none() && single;
        if let (Some(f), false) = (&spec.configured, detached_single || unborn_single) {
            editor.add(format!("remote.{origin}.fetch"), f)?;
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
        let repo = open.open(repo.git_dir())?;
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
            let all_tags = single_ref.is_none() && !detached_single;
            let mut initial = steps::map_initial_refs(&specs, &refs, hash, all_tags, &sink)
                .map_err(step_error)?;
            let wants = steps::wants(&local_repo, &initial, our.as_ref(), false);
            let advertised: Vec<ObjectId> = refs.iter().filter_map(|r| r.oid).collect();
            let haves = (!alternates.is_empty()).then_some(advertised.as_slice());
            let partial = filter.is_some();
            let quiet = transfer.progress.is_none() && transfer.remote_messages.is_none();
            let pack_opts = rgit_fetch::PackOptions {
                no_progress: quiet,
                meters: transfer.meters.clone(),
                include_tag: single_ref.is_some(),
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
            if !all_tags {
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
                rgit_fetch::shallow::write(&local_repo.shallow_file(), &set)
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
                steps::write_packed_refs(&store.packed_refs_path(), &packed).map_err(step_error)?;
            }
            if let (Some(t), false) = (&head_target, options.bare)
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
            let repo = open.open(repo.git_dir())?;
            let local_repo = repo.local_repo(config.clone(), sink.clone())?;
            steps::dissociate(&local_repo, &all_tips, &alternates, &alternates_file)
                .map_err(step_error)?;
        }

        // HEAD, the local branch and its upstream.
        let repo = open.open(repo.git_dir())?;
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
                if !options.bare {
                    updates.push(Update::update(name.as_str(), *oid, None).message(&message));
                }
                branch = Some(name.clone());
                checkout = Some(*oid);
            }
            Some(NewHead::Tag(_, oid) | NewHead::Detached(oid)) => {
                let commit = repo.peel_to_commit_id(oid);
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
        if options.bare {
            return Ok(repo);
        }
        if let Some(full) = &branch {
            let editor = repo.config_mut(ConfigScope::Local)?;
            for (key, value) in steps::branch_config(&config, origin, full) {
                editor.set(rgit_bstr::to_bytes(&key), rgit_bstr::to_bytes(&value))?;
            }
        }
        if let (Some(commit), false) = (checkout, options.no_checkout) {
            repo.initial_checkout(commit, transfer)?;
        }
        open.open(repo.git_dir())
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
        let index_path: PathBuf = self.git_dir().join("index");
        let target = steps::Checkout {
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
