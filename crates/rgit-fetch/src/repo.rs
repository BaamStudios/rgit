// SPDX-License-Identifier: MIT
//! The local repository as a fetch sees it: objects, references, reflog
//! identity and configuration.

use std::path::{Path, PathBuf};

use rgit_config::{ConfigSet, SystemEnv};
use rgit_hash::{HashKind, ObjectId};
use rgit_object::ObjectKind;
use rgit_odb::{ObjectDatabase, ObjectDirs};
use rgit_refs::files::{FilesOptions, FilesStore};
use rgit_refs::reflog::{Committer, FilesReflog, ReflogWriter};
use rgit_refs::{IterItem, IterOptions, LogAllRefUpdates, RefStore, Target};

use crate::{Error, Result};
use rgit_progress::callback::Sink;

/// Everything a fetch reads and writes locally.
pub struct LocalRepo {
    /// `$GIT_DIR` (per work tree; `FETCH_HEAD` lives here).
    pub git_dir: PathBuf,
    /// The common directory (objects, refs).
    pub common_dir: PathBuf,
    /// The work tree, if any.
    pub work_tree: Option<PathBuf>,
    /// Hash algorithm.
    pub hash: HashKind,
    /// The configuration.
    pub config: ConfigSet,
    /// Objects (loose, packs, alternates).
    pub odb: ObjectDatabase,
    /// References.
    pub refs: FilesStore,
    /// Identity and time for reflog entries; `None` when no identity can be
    /// determined (then no reflog entries are written).
    pub committer: Option<Committer>,
    /// Configuration warnings to print (`warning: ` prefix).
    pub warnings: Vec<String>,
    /// Runs the `reference-transaction` hook for the ref updates of the
    /// fetch (set by the caller, which knows how to run hooks).
    pub transaction_hook: Option<Box<TransactionHook>>,
    /// Where the messages of the local side of a fetch go: ref updates
    /// that failed, object check findings, promisor remotes accepted,
    /// bundle prerequisites. The command line prints them on standard
    /// error with their prefixes.
    pub sink: Sink,
    /// The `shallow` file ([`LocalRepo::set_shallow_file`]).
    shallow_file: PathBuf,
    /// [`LocalRepo::set_child_env`].
    child_env: Option<rgit_fs::spawn::ChildEnv>,
    /// `core.sharedRepository`, read from [`LocalRepo::config`] on first use.
    shared: std::sync::OnceLock<rgit_fs::SharedRepository>,
    /// Errors of the ref update that git reports after the table of
    /// updated refs and ends the fetch with exit code 255 for (a lock
    /// whose permission bits could not be fixed).
    pub(crate) late_errors: std::sync::Mutex<Vec<String>>,
}

/// The `reference-transaction` hook: called with the state and the
/// `(old, new, name)` updates; an `Err` in the `preparing` or `prepared`
/// state aborts the
/// transaction with that message.
pub type TransactionHook =
    dyn Fn(rgit_refs::HookState, &[(String, String, String)]) -> std::result::Result<(), String>;

impl LocalRepo {
    /// `core.sharedRepository` of the repository, read once on first use;
    /// what the fetch creates inside the git directory (packs, shallow file,
    /// bundle lists) gets these permissions.
    pub fn shared(&self) -> rgit_fs::SharedRepository {
        *self.shared.get_or_init(|| self.config.shared_repository())
    }

    /// Open the repository described by `setup` with its configuration,
    /// its objects in the directories `dirs` (`GIT_OBJECT_DIRECTORY` and
    /// `GIT_ALTERNATE_OBJECT_DIRECTORIES` on the command line;
    /// [`ObjectDirs::default`] for where the layout puts them). Messages go
    /// to `sink` ([`Sink::discard`] drops them): problems with a
    /// multi-pack index found while opening (also when opening fails) and,
    /// later, object copies the database skips because they are damaged
    /// (one [`Sink::error`] per line, as git prints them).
    ///
    /// The object database fetches nothing lazily; the caller hands it a
    /// [`rgit_odb::lazy::LazyFetch`] if it should.
    ///
    /// # Errors
    ///
    /// The object database cannot be opened.
    pub fn open(
        setup: &rgit_repo::Setup,
        config: ConfigSet,
        dirs: &ObjectDirs,
        sink: Sink,
    ) -> Result<LocalRepo> {
        let mut warnings = Vec::new();
        let mut errors = Vec::new();
        let opened =
            ObjectDatabase::open_for_repo(setup, &config, dirs, &mut warnings, &mut errors);
        for e in &errors {
            sink.error(e);
        }
        let mut odb = opened?;
        let skipped = sink.clone();
        odb.set_error_sink(move |e| {
            for line in e.skipped_copy_lines() {
                skipped.error(&line);
            }
        });
        let refs = ref_store(setup, &config);
        let committer = committer(&config);
        let abs = |p: &Path| std::path::absolute(setup.cwd.join(p)).unwrap_or(p.to_path_buf());
        Ok(LocalRepo {
            git_dir: abs(&setup.git_dir),
            common_dir: abs(&setup.common_dir),
            work_tree: setup.work_tree.as_deref().map(abs),
            hash: setup.format.object_format,
            config,
            odb,
            refs,
            committer,
            warnings,
            transaction_hook: None,
            sink,
            shallow_file: abs(&setup.common_dir).join("shallow"),
            child_env: None,
            shared: std::sync::OnceLock::new(),
            late_errors: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// Whether the repository has no work tree.
    pub fn is_bare(&self) -> bool {
        self.work_tree.is_none()
    }

    /// The `objects` directory new packs are written to
    /// ([`ObjectDirs::objects_dir`] of the directories the repository was
    /// opened with).
    pub fn objects_dir(&self) -> PathBuf {
        self.odb.object_dirs().objects_dir(&self.common_dir)
    }

    /// The branch `HEAD` points to (`refs/heads/...`), also when unborn.
    pub fn current_branch(&self) -> Option<String> {
        match self.refs.read_raw("HEAD") {
            Ok(Some(Target::Symbolic(t))) if t.starts_with("refs/heads/") => Some(t),
            _ => None,
        }
    }

    /// The object a reference resolves to.
    pub fn resolve(&self, name: &str) -> Option<ObjectId> {
        self.refs.resolve_oid(name).ok().flatten()
    }

    /// Every reference below `prefix` (`""`: all of `refs/`) with its
    /// object, in name order.
    pub fn list_refs(&self, prefix: &str) -> Vec<(String, ObjectId)> {
        let opts = IterOptions {
            prefix: prefix.to_owned(),
            include_root_refs: false,
        };
        self.refs
            .iter(&opts)
            .unwrap_or_default()
            .into_iter()
            .filter_map(|i| match i {
                IterItem::Ref(r) => r.oid.map(|o| (r.name, o)),
                _ => None,
            })
            .collect()
    }

    /// The kind of an object, if it exists.
    pub fn kind(&self, id: &ObjectId) -> Option<ObjectKind> {
        self.odb.header(id).ok().flatten().map(|h| h.kind)
    }

    /// Whether the object exists.
    pub fn has_object(&self, id: &ObjectId) -> bool {
        self.odb.contains(id)
    }

    /// The `shallow` file: `<common dir>/shallow` unless
    /// [`LocalRepo::set_shallow_file`] named another.
    pub fn shallow_file(&self) -> PathBuf {
        self.shallow_file.clone()
    }

    /// Use `path` as the `shallow` file (`GIT_SHALLOW_FILE`, see
    /// [`crate::shallow::file_for`]).
    pub fn set_shallow_file(&mut self, path: PathBuf) {
        self.shallow_file = path;
    }

    /// Start the programs of this repository (`core.alternateRefsCommand`)
    /// with `env`, and hand their standard error to [`LocalRepo::sink`]
    /// instead of the process's. Without it they inherit the environment
    /// and standard error of the process, as for the command line.
    pub fn set_child_env(&mut self, env: rgit_fs::spawn::ChildEnv) {
        self.child_env = Some(env);
    }

    /// The shallow commits (see `Documentation/technical/shallow.adoc`), in
    /// file order.
    pub fn shallow(&self) -> Vec<ObjectId> {
        crate::shallow::read(&self.shallow_file(), self.hash)
    }

    /// The repositories whose objects this one borrows: the directory
    /// holding each alternate object directory (`<repo>/objects`), as an
    /// absolute path.
    pub fn alternate_repositories(&self) -> Vec<PathBuf> {
        alternate_repositories(&self.objects_dir(), self.odb.object_dirs())
    }

    /// The reference tips of the alternate repositories ("alternate
    /// refs", see `core.alternateRefsCommand` and
    /// `core.alternateRefsPrefixes` in git-config), which a fetch may
    /// announce as `have`s.
    pub fn alternate_tips(&self) -> Vec<ObjectId> {
        match &self.child_env {
            None => alternate_tips_inner(
                &self.config,
                self.hash,
                &self.objects_dir(),
                self.odb.object_dirs(),
                &rgit_fs::spawn::ChildEnv::inherit(),
                None,
                Some(&self.sink),
            ),
            Some(env) => alternate_tips_inner(
                &self.config,
                self.hash,
                &self.objects_dir(),
                self.odb.object_dirs(),
                env,
                Some(&self.sink),
                Some(&self.sink),
            ),
        }
    }

    /// See packs written since the database was opened.
    pub fn rescan_packs(&self) {
        if let Some(p) = self.odb.packs() {
            p.set().rescan();
        }
    }

    /// Hooks writing reflog entries for reference updates.
    pub(crate) fn reflog_hooks(&self) -> Option<ReflogWriter> {
        let logs = FilesReflog::new(self.git_dir.clone(), self.common_dir.clone(), self.hash)
            .with_shared(self.shared());
        self.committer.clone().map(|c| ReflogWriter::new(logs, c))
    }
}

/// The files reference store with `core.logAllRefUpdates` and lock
/// timeouts from the configuration.
fn ref_store(setup: &rgit_repo::Setup, config: &ConfigSet) -> FilesStore {
    let mut options = FilesOptions {
        shared: config.shared_repository(),
        ..FilesOptions::default()
    };
    let log_all = config
        .string("core.logallrefupdates")
        .ok()
        .flatten()
        .and_then(|v| LogAllRefUpdates::parse(&v.to_string()));
    options.log_all_ref_updates = match log_all {
        Some(v) => v,
        None => LogAllRefUpdates::default_for(setup.is_bare()),
    };
    options.ignore_case = config
        .bool("core.ignorecase")
        .ok()
        .flatten()
        .unwrap_or(false);
    if let Ok(Some(ms)) = config.int("core.packedrefstimeout") {
        options.packed_refs_timeout = rgit_fs::Timeout::from_millis(ms);
    }
    if let Ok(Some(ms)) = config.int("core.filesreflocktimeout") {
        options.ref_lock_timeout = rgit_fs::Timeout::from_millis(ms);
    }
    // Absolute, as git names the lock files in its messages.
    let abs = |p: &Path| std::path::absolute(setup.cwd.join(p)).unwrap_or(p.to_path_buf());
    FilesStore::with_options(abs(&setup.common_dir), setup.format.object_format, options)
        .with_worktree(abs(&setup.git_dir))
}

fn committer(config: &ConfigSet) -> Option<Committer> {
    let env = SystemEnv::default();
    let ic = rgit_ident::IdentConfig::from_config(config).ok()?;
    let id = rgit_ident::Resolver::new(&ic, &env)
        .ident(rgit_ident::Role::Committer, rgit_ident::Strictness::Lenient)
        .ok()?;
    Some(Committer::new(&id.name, &id.email, id.time, id.tz))
}

impl From<String> for Error {
    fn from(s: String) -> Error {
        Error::Fatal(s)
    }
}

/// The repositories whose objects the object directory `objects` borrows
/// (with the extra alternates of `dirs`): the directory holding each
/// alternate object directory (`<repo>/objects`), as an absolute path.
pub fn alternate_repositories(objects: &Path, dirs: &ObjectDirs) -> Vec<PathBuf> {
    rgit_odb::resolve_alternates(objects, dirs)
        .into_iter()
        .filter(|d| d.file_name().is_some_and(|n| n == "objects"))
        .filter_map(|d| {
            let d = std::path::absolute(&d).unwrap_or(d);
            d.parent().map(Path::to_path_buf)
        })
        .collect()
}

/// The reference tips of the repositories the object directory `objects`
/// borrows from ("alternate refs"): the output of
/// `core.alternateRefsCommand` run with each repository, or else their
/// references, limited to `core.alternateRefsPrefixes` when that is set.
/// `dirs` adds alternates ([`rgit_odb::resolve_alternates`]).
pub fn alternate_tips(
    config: &ConfigSet,
    hash: HashKind,
    objects: &Path,
    dirs: &ObjectDirs,
) -> Vec<ObjectId> {
    alternate_tips_with(
        config,
        hash,
        objects,
        dirs,
        &rgit_fs::spawn::ChildEnv::inherit(),
        None,
    )
}

/// [`alternate_tips`] that reports lines that are no ids of `hash` (an
/// alternate of the other object format, or a failing
/// `core.alternateRefsCommand`) as warnings to `warnings`.
pub fn alternate_tips_warning(
    config: &ConfigSet,
    hash: HashKind,
    objects: &Path,
    dirs: &ObjectDirs,
    warnings: &rgit_progress::callback::Sink,
) -> Vec<ObjectId> {
    alternate_tips_inner(
        config,
        hash,
        objects,
        dirs,
        &rgit_fs::spawn::ChildEnv::inherit(),
        None,
        Some(warnings),
    )
}

/// [`alternate_tips`], with `core.alternateRefsCommand` started with
/// `env`; its standard error goes to `stderr` as partial messages, or to
/// the process's standard error when that is `None`.
///
/// ```no_run
/// use rgit_config::{ConfigSet, Environment, MapEnv};
/// use rgit_fs::spawn::ChildEnv;
/// let env = MapEnv::new([("PATH", "/usr/bin:/bin")]).child_env();
/// let tips = rgit_fetch::alternate_tips_with(
///     &ConfigSet::default(),
///     rgit_hash::HashKind::Sha1,
///     std::path::Path::new("/srv/repo.git/objects"),
///     &rgit_odb::ObjectDirs::default(),
///     &env,
///     Some(&rgit_progress::callback::Sink::discard()),
/// );
/// # let _ = (tips, ChildEnv::inherit());
/// ```
pub fn alternate_tips_with(
    config: &ConfigSet,
    hash: HashKind,
    objects: &Path,
    dirs: &ObjectDirs,
    env: &rgit_fs::spawn::ChildEnv,
    stderr: Option<&rgit_progress::callback::Sink>,
) -> Vec<ObjectId> {
    alternate_tips_inner(config, hash, objects, dirs, env, stderr, stderr)
}

/// [`alternate_tips_with`]; the warnings about lines that are no ids of
/// `hash` go to `warnings` (dropped without one).
fn alternate_tips_inner(
    config: &ConfigSet,
    hash: HashKind,
    objects: &Path,
    dirs: &ObjectDirs,
    env: &rgit_fs::spawn::ChildEnv,
    stderr: Option<&rgit_progress::callback::Sink>,
    warnings: Option<&rgit_progress::callback::Sink>,
) -> Vec<ObjectId> {
    let mut out = Vec::new();
    let command = config
        .string("core.alternaterefscommand")
        .ok()
        .flatten()
        .map(|v| v.to_string())
        .filter(|v| !v.is_empty());
    let prefixes: Vec<String> = config
        .string("core.alternaterefsprefixes")
        .ok()
        .flatten()
        .map(|v| {
            v.to_string()
                .split_whitespace()
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    for repo in alternate_repositories(objects, dirs) {
        match &command {
            Some(cmd) => {
                let output = rgit_fs::spawn::command_with(rgit_fs::spawn::shell_path(), None, env)
                    .arg("-c")
                    .arg(format!("{cmd} \"$@\""))
                    .arg(cmd)
                    .arg(&repo)
                    .stdin(std::process::Stdio::null())
                    .stderr(match stderr {
                        Some(_) => std::process::Stdio::piped(),
                        None => std::process::Stdio::inherit(),
                    })
                    .output();
                let Ok(output) = output else { continue };
                if let Some(sink) = stderr {
                    if !output.stderr.is_empty() {
                        sink.partial(&String::from_utf8_lossy(&output.stderr));
                    }
                }
                let mut lines: Vec<&[u8]> = output.stdout.split(|&b| b == b'\n').collect();
                // The text after the last newline is no line when empty.
                if lines.last().is_some_and(|l| l.is_empty()) {
                    lines.pop();
                }
                for line in lines {
                    let text = String::from_utf8_lossy(line);
                    match ObjectId::from_hex(hash, text.as_bytes()) {
                        Ok(id) => out.push(id),
                        Err(_) => warn(
                            warnings,
                            &crate::messages::invalid_alternate_ref_line(&text),
                        ),
                    }
                }
            }
            None => {
                // The alternate lists its references in its own object
                // format: ids of another algorithm are invalid lines.
                let theirs = repository_hash(&repo).unwrap_or(hash);
                let store = FilesStore::new(repo, theirs);
                let all = IterOptions {
                    prefix: String::new(),
                    include_root_refs: false,
                };
                for item in store.iter(&all).unwrap_or_default() {
                    if let IterItem::Ref(r) = item {
                        let wanted = prefixes.is_empty()
                            || prefixes.iter().any(|p| r.name.starts_with(p.as_str()));
                        if let (true, Some(id)) = (wanted, r.oid) {
                            if theirs == hash {
                                out.push(id);
                            } else {
                                warn(
                                    warnings,
                                    &crate::messages::invalid_alternate_ref_line(&id.to_hex()),
                                );
                            }
                        }
                    }
                }
            }
        }
    }
    out
}

/// The object format of the repository at `git_dir` (`None`: not readable).
fn repository_hash(git_dir: &Path) -> Option<HashKind> {
    let path = git_dir.join("config");
    let data = std::fs::read(&path).ok()?;
    let set = rgit_config::parse_bytes(
        &data,
        rgit_config::Origin::File(path),
        rgit_config::Scope::Local,
    )
    .ok()?;
    rgit_repo::RepositoryFormat::from_config(&set)
        .ok()
        .map(|f| f.object_format)
}

/// A warning to `sink`.
fn warn(sink: Option<&rgit_progress::callback::Sink>, message: &str) {
    if let Some(sink) = sink {
        sink.warning(message);
    }
}
