// SPDX-License-Identifier: MIT
//! Maintenance and object plumbing (ADR 0005, step 11, #733): counting
//! objects, packing references, pruning, the commit-graph and the
//! multi-pack index, checking (`fsck`), repacking, `gc` and the tasks of
//! `git maintenance run`.
//!
//! The work is done by `rgit_porcelain::maintenance`, the same code the
//! `rgit` commands run; this file turns options into its arguments and
//! its results into the types of this crate.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rgit_hash::ObjectId;
use rgit_porcelain::maintenance as pm;

mod auto;
mod modes;
mod steps;

use crate::error::{Diagnostic, Level};
use crate::{Cancel, Error, ObjectKind, Repository, Result};

/// Progress meters: where a long operation draws its meters
/// (`Counting objects: 42% (21/50)`) as text, and the delay before they
/// appear. [`Meters::hidden`] (the default) draws nothing.
pub use rgit_progress::Meters;

pub use auto::{MaintenanceAutoOptions, MaintenanceAutoReport};

/// A porcelain error as the library reports it.
pub(crate) fn porcelain_error(e: rgit_porcelain::Error) -> Error {
    let message = e.to_string();
    let (_, diagnostics) = e.into_parts();
    Error::Maintenance {
        message,
        diagnostics: diagnostics.into_iter().map(diagnostic).collect(),
    }
}

/// A porcelain diagnostic as the library reports it.
pub(crate) fn diagnostic(d: rgit_porcelain::Diagnostic) -> Diagnostic {
    let level = match d.level {
        rgit_porcelain::Level::Hint => Level::Hint,
        rgit_porcelain::Level::Warning => Level::Warning,
        _ => Level::Error,
    };
    Diagnostic {
        level,
        text: d.text,
    }
}

/// [`Error::Cancelled`] when `cancel` is set, else `e`: an operation that
/// stops at a cancelled token reports a generic failure below the facade.
fn cancelled_or(cancel: Option<&Cancel>, e: Error) -> Error {
    if cancel.is_some_and(Cancel::is_cancelled) {
        Error::Cancelled
    } else {
        e
    }
}

fn check(cancel: Option<&Cancel>) -> Result<()> {
    match cancel {
        Some(c) => c.check().map_err(Error::from),
        None => Ok(()),
    }
}

fn seconds(t: SystemTime) -> u64 {
    t.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// What [`Repository::count_objects`] found. Sizes are in bytes, as
/// `git count-objects -v` reports them (in KiB): loose objects by the disk
/// space they take, packs and garbage by their file sizes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ObjectCounts {
    /// Loose objects.
    pub loose: u64,
    /// Disk space the loose objects take.
    pub loose_size: u64,
    /// Objects in the packs.
    pub in_pack: u64,
    /// Packs.
    pub packs: u64,
    /// Size of the packs and their indexes.
    pub pack_size: u64,
    /// Loose objects that a pack holds as well (`git prune-packed`
    /// removes them).
    pub prune_packable: u64,
    /// Files in the object directory that do not belong there; each is
    /// reported as a warning in [`Repository::take_diagnostics`].
    pub garbage: u64,
    /// Size of those files.
    pub garbage_size: u64,
    /// The alternate object directories, resolved.
    pub alternates: Vec<PathBuf>,
}

/// What [`Repository::pack_refs`] packs, as `git pack-refs` takes it.
///
/// ```
/// let options = rgit::PackRefsOptions::new().all(true).exclude("refs/heads/wip/*");
/// # let _ = options;
/// ```
#[derive(Debug, Clone)]
pub struct PackRefsOptions {
    all: bool,
    prune: bool,
    auto: bool,
    includes: Vec<String>,
    excludes: Vec<String>,
}

impl Default for PackRefsOptions {
    fn default() -> Self {
        PackRefsOptions::new()
    }
}

impl PackRefsOptions {
    /// Pack the tags and remove their loose files (`git pack-refs`).
    #[must_use]
    pub fn new() -> PackRefsOptions {
        PackRefsOptions {
            all: false,
            prune: true,
            auto: false,
            includes: Vec::new(),
            excludes: Vec::new(),
        }
    }

    /// Pack every reference, not only the tags (`--all`).
    #[must_use]
    pub fn all(mut self, yes: bool) -> PackRefsOptions {
        self.all = yes;
        self
    }

    /// Remove the loose files of packed references (`--prune`, on by
    /// default).
    #[must_use]
    pub fn prune(mut self, yes: bool) -> PackRefsOptions {
        self.prune = yes;
        self
    }

    /// Pack only when enough loose references have piled up (`--auto`).
    #[must_use]
    pub fn auto(mut self, yes: bool) -> PackRefsOptions {
        self.auto = yes;
        self
    }

    /// Also pack the references matching the glob `pattern`
    /// (`--include`); without [`PackRefsOptions::all`], the tags are then
    /// packed only if a pattern says so.
    #[must_use]
    pub fn include(mut self, pattern: impl Into<String>) -> PackRefsOptions {
        self.includes.push(pattern.into());
        self
    }

    /// Never pack the references matching the glob `pattern`
    /// (`--exclude`).
    #[must_use]
    pub fn exclude(mut self, pattern: impl Into<String>) -> PackRefsOptions {
        self.excludes.push(pattern.into());
        self
    }
}

/// How [`Repository::prune`] works.
///
/// ```
/// use std::time::{Duration, SystemTime};
///
/// // Like `git prune --expire=2.weeks.ago`.
/// let two_weeks_ago = SystemTime::now() - Duration::from_secs(14 * 24 * 3600);
/// let options = rgit::PruneOptions::new().expire(two_weeks_ago);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct PruneOptions {
    expire: Option<SystemTime>,
    dry_run: bool,
    heads: Vec<ObjectId>,
    run_hooks: bool,
    cancel: Option<Cancel>,
}

impl PruneOptions {
    /// Remove every unreachable loose object (`git prune`).
    #[must_use]
    pub fn new() -> PruneOptions {
        PruneOptions::default()
    }

    /// Keep unreachable objects (and what they reach) modified after
    /// `time` (`--expire`).
    #[must_use]
    pub fn expire(mut self, time: SystemTime) -> PruneOptions {
        self.expire = Some(time);
        self
    }

    /// Only report what would be removed (`--dry-run`).
    #[must_use]
    pub fn dry_run(mut self, yes: bool) -> PruneOptions {
        self.dry_run = yes;
        self
    }

    /// Run the `gc.recentObjectsHook` commands (with the handle's child
    /// environment): what they name, and what that reaches, is kept
    /// whatever its age. Without it a configured hook makes the prune
    /// fail with [`Error::Unsupported`]: the library runs no command
    /// unasked, and pruning without the hook could drop what it keeps.
    ///
    /// ```
    /// let options = rgit::PruneOptions::new().run_hooks(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn run_hooks(mut self, yes: bool) -> PruneOptions {
        self.run_hooks = yes;
        self
    }

    /// Keep what `id` reaches as well (`git prune <head>`).
    #[must_use]
    pub fn keep(mut self, id: ObjectId) -> PruneOptions {
        self.heads.push(id);
        self
    }

    /// Stop with [`Error::Cancelled`] when `cancel` is cancelled (checked
    /// between the steps and the 256 fan-out directories).
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> PruneOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// One thing [`Repository::prune_each`] removes, or would remove in a
/// dry run, in the order git reports them.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub enum Pruned<'a> {
    /// An unreachable loose object. Reported before its file is removed.
    Object(ObjectId),
    /// The loose copy of an object a pack holds (reported in a dry run
    /// only; git prints `rm -f <path>`).
    PackedCopy(&'a Path),
    /// A stale temporary file of an interrupted write.
    StaleFile(&'a Path),
}

/// What [`Repository::prune`] removed (or would remove, in a dry run).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PruneReport {
    /// Unreachable loose objects.
    pub objects: u64,
    /// Stale temporary files.
    pub stale_files: u64,
}

/// How [`Repository::commit_graph_write`] writes the commit-graph of the
/// reachable commits.
#[derive(Debug, Clone, Default)]
pub struct CommitGraphOptions {
    split: bool,
    meters: Meters,
    cancel: Option<Cancel>,
}

impl CommitGraphOptions {
    /// One file with every reachable commit (what `git gc` writes).
    #[must_use]
    pub fn new() -> CommitGraphOptions {
        CommitGraphOptions::default()
    }

    /// Write a new layer of a split graph instead (`--split`, what `git
    /// fetch` writes).
    #[must_use]
    pub fn split(mut self, yes: bool) -> CommitGraphOptions {
        self.split = yes;
        self
    }

    /// Draw progress meters there.
    #[must_use]
    pub fn meters(mut self, meters: Meters) -> CommitGraphOptions {
        self.meters = meters;
        self
    }

    /// Return [`Error::Cancelled`] instead of starting when `cancel` is
    /// cancelled.
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> CommitGraphOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// What [`Repository::commit_graph_write`] wrote.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct CommitGraphReport {
    /// Commits in the new file; 0 when nothing was written
    /// (`core.commitGraph` is off, grafts or a shallow history, or the
    /// graph is up to date).
    pub commits: u32,
}

/// How [`Repository::multi_pack_index_write`] writes the multi-pack index
/// of the packs in `objects/pack`.
#[derive(Debug, Clone, Default)]
pub struct MultiPackIndexOptions {
    preferred: Option<String>,
    incremental: bool,
    meters: Meters,
    cancel: Option<Cancel>,
}

impl MultiPackIndexOptions {
    /// One index of every pack (`git multi-pack-index write`).
    #[must_use]
    pub fn new() -> MultiPackIndexOptions {
        MultiPackIndexOptions::default()
    }

    /// The pack whose copy of an object wins (`--preferred-pack`, the
    /// file name of its `.pack` or `.idx`).
    #[must_use]
    pub fn preferred_pack(mut self, name: impl Into<String>) -> MultiPackIndexOptions {
        self.preferred = Some(name.into());
        self
    }

    /// Write a new layer of an incremental chain (`--incremental`).
    #[must_use]
    pub fn incremental(mut self, yes: bool) -> MultiPackIndexOptions {
        self.incremental = yes;
        self
    }

    /// Draw progress meters there.
    #[must_use]
    pub fn meters(mut self, meters: Meters) -> MultiPackIndexOptions {
        self.meters = meters;
        self
    }

    /// Return [`Error::Cancelled`] instead of starting when `cancel` is
    /// cancelled (the index is written in one step, which then
    /// completes).
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> MultiPackIndexOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// How [`Repository::maintenance_run_with`] runs its tasks.
///
/// ```
/// let cancel = rgit::Cancel::new();
/// let options = rgit::MaintenanceRunOptions::new().cancel(cancel.clone());
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct MaintenanceRunOptions {
    cancel: Option<Cancel>,
}

impl MaintenanceRunOptions {
    /// Run every task given.
    #[must_use]
    pub fn new() -> MaintenanceRunOptions {
        MaintenanceRunOptions::default()
    }

    /// Stop with [`Error::Cancelled`] when `cancel` is cancelled: checked
    /// before each task and handed to the tasks that check it themselves
    /// (`gc`, `commit-graph`). Tasks that finished stay done.
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> MaintenanceRunOptions {
        self.cancel = Some(cancel);
        self
    }
}

impl Repository {
    /// The repository's own object directory (`objects`), absolute.
    pub(crate) fn objects_dir(&self) -> PathBuf {
        self.odb.loose().objects_dir().to_path_buf()
    }

    /// The reachability walk's starting points as the library sees them:
    /// every work tree, index files as they are, broken references fatal.
    pub(crate) fn reach_sources(&self) -> pm::reach::Sources<'static> {
        pm::reach::Sources::of_repository(&self.setup)
    }

    /// Count the objects of the repository, like `git count-objects -v`.
    ///
    /// Garbage files in the object directory are reported as warnings
    /// ([`Repository::take_diagnostics`]).
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new()).unwrap();
    /// let counts = repo.count_objects()?;
    /// assert_eq!(counts.loose, 0);
    /// assert_eq!(counts.packs, 0);
    /// # Ok::<(), rgit::Error>(())
    /// ```
    ///
    /// # Errors
    /// None at the moment; files that cannot be read are left out.
    pub fn count_objects(&self) -> Result<ObjectCounts> {
        let objects = self.objects_dir();
        let collected = CollectSink::default();
        let sink = collected.sink();
        let c = pm::count_objects(&objects, self.object_format(), true, &sink);
        self.push_diagnostics(collected.take());
        let alternates = self
            .odb
            .object_dirs()
            .resolve_alternates(&objects)
            .into_iter()
            .map(|alt| rgit_fs::path::canonicalize(&alt).unwrap_or(alt))
            .collect();
        Ok(ObjectCounts {
            loose: c.count,
            loose_size: c.size,
            in_pack: c.in_pack,
            packs: c.packs,
            pack_size: c.size_pack,
            prune_packable: c.prune_packable,
            garbage: c.garbage,
            garbage_size: c.size_garbage,
            alternates,
        })
    }

    /// Move loose references into `packed-refs`, like `git pack-refs`; in
    /// a reftable repository, compact the tables.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.pack_refs(&rgit::PackRefsOptions::new().all(true))?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Maintenance`] when `packed-refs` cannot be written or the
    /// tables cannot be compacted.
    pub fn pack_refs(&self, options: &PackRefsOptions) -> Result<()> {
        let opts = pm::pack_refs::PackRefsOptions {
            all: options.all,
            prune: options.prune,
            auto: options.auto,
            includes: &options.includes,
            excludes: &options.excludes,
        };
        let peel = |id: &ObjectId| pm::pack_refs::peel_tag(&self.odb, id);
        pm::pack_refs::pack_refs(&self.refs, &self.setup.common_dir, &opts, &peel).map_err(|e| {
            let message = match e {
                pm::pack_refs::PackRefsError::Compact(m) => {
                    format!("unable to compact stack: {m}")
                }
                pm::pack_refs::PackRefsError::Pack { message: m, .. } => m,
            };
            Error::Maintenance {
                message,
                diagnostics: Vec::new(),
            }
        })
    }

    /// Delete the unreachable loose objects, like `git prune`: what no
    /// reference, `HEAD`, reflog entry or index of any work tree reaches.
    /// Then the loose copies of packed objects and stale temporary files
    /// go, and `shallow` loses the commits that are gone.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let report = repo.prune(&rgit::PruneOptions::new().dry_run(true))?;
    /// println!("{} objects could go", report.objects);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Maintenance`] when a reference cannot be read or an object
    /// a reference reaches is missing (the walk stops rather than delete
    /// objects on an incomplete picture);
    /// [`Error::Cancelled`].
    pub fn prune(&self, options: &PruneOptions) -> Result<PruneReport> {
        let mut report = PruneReport::default();
        self.prune_each(options, |p| match p {
            Pruned::Object(_) => report.objects += 1,
            Pruned::StaleFile(_) => report.stale_files += 1,
            Pruned::PackedCopy(_) => {}
        })?;
        Ok(report)
    }

    /// [`Repository::prune`], handing every removal to `each` as it
    /// happens.
    ///
    /// # Errors
    /// As [`Repository::prune`].
    pub fn prune_each(
        &self,
        options: &PruneOptions,
        mut each: impl FnMut(Pruned<'_>),
    ) -> Result<()> {
        let cancel = options.cancel.as_ref();
        check(cancel)?;
        if self.setup.format.precious_objects {
            return Err(Error::Maintenance {
                message: PRUNE_PRECIOUS.into(),
                diagnostics: Vec::new(),
            });
        }
        if !options.run_hooks {
            self.refuse_unasked_hook("prune")?;
        }
        let hook_error = std::cell::RefCell::new(None);
        let recent = || {
            self.recent_hook_objects(&self.odb).map_err(|e| {
                let m = e.to_string();
                *hook_error.borrow_mut() = Some(e);
                rgit_porcelain::Error::fatal(m)
            })
        };
        let hooked = options.run_hooks && self.config.get("gc.recentobjectshook").is_some();
        let opts = pm::prune::PruneOptions {
            expire: options.expire.map_or(u64::MAX, seconds),
            dry_run: options.dry_run,
            heads: &options.heads,
            promisor: pm::has_promisor_remote(&self.config),
            recent: if hooked { Some(&recent) } else { None },
            cancel,
        };
        let mut report = |p: pm::prune::Pruned<'_>| {
            each(match p {
                pm::prune::Pruned::Object { id } => Pruned::Object(id),
                pm::prune::Pruned::Packed { path } => Pruned::PackedCopy(path),
                pm::prune::Pruned::Stale { path } => Pruned::StaleFile(path),
            });
        };
        pm::prune::prune(
            &self.reach_sources(),
            &self.odb,
            &self.objects_dir(),
            &opts,
            &mut report,
        )
        .map_err(|e| match hook_error.borrow_mut().take() {
            Some(hook) => hook,
            None => cancelled_or(cancel, porcelain_error(e)),
        })
    }

    /// Write the commit-graph of every commit the references reach, as
    /// `git gc` does (`gc.writeCommitGraph`); with
    /// [`CommitGraphOptions::split`] a new layer, as `git fetch` does.
    /// Nothing is written when `core.commitGraph` is off or grafts or a
    /// shallow history change what the graph would describe.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let report = repo.commit_graph_write(&rgit::CommitGraphOptions::new())?;
    /// println!("{} commits in the graph", report.commits);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Maintenance`] when the graph cannot be written;
    /// [`Error::Cancelled`].
    pub fn commit_graph_write(&self, options: &CommitGraphOptions) -> Result<CommitGraphReport> {
        check(options.cancel.as_ref())?;
        if !pm::commit_graph::enabled(&self.config) {
            return Ok(CommitGraphReport::default());
        }
        let common = &self.setup.common_dir;
        if !pm::commit_graph::history_unchanged(
            &common.join("info").join("grafts"),
            &common.join("shallow"),
        ) {
            return Ok(CommitGraphReport::default());
        }
        let hash = self.object_format();
        let objects = self.objects_dir();
        let mut object_dirs = vec![objects.clone()];
        object_dirs.extend(self.odb.object_dirs().resolve_alternates(&objects));
        let mut tips = Vec::new();
        let items = rgit_refs::RefStore::iter(&self.refs, &rgit_refs::IterOptions::default())
            .map_err(Error::corrupt)?;
        for item in items {
            if let rgit_refs::IterItem::Ref(r) = item
                && let Some(id) = r.oid
                && r.name.starts_with("refs/")
            {
                tips.push(id);
            }
        }
        let mut write_options = pm::commit_graph::write_options(
            &self.config,
            hash,
            pm::commit_graph::shared_repository(&self.config),
        );
        if options.split {
            write_options.split = Some(rgit_commitgraph::write::Split::Merge);
        }
        write_options.progress = options.meters.clone();
        let mut found = Vec::new();
        let written = pm::commit_graph::write_reachable(
            pm::commit_graph::ReachableWrite {
                odb: &self.odb,
                objects_dir: &objects,
                object_dirs: &object_dirs,
                tips: &tips,
                options: write_options,
                load: pm::commit_graph::load_options_for_write(&self.config, hash),
                meters: &options.meters,
            },
            &mut |diags| found.extend(diags),
        );
        self.push_diagnostics(found.into_iter().map(|d| match d {
            rgit_commitgraph::Diag::Error(text) => Diagnostic {
                level: Level::Error,
                text,
            },
            rgit_commitgraph::Diag::Warning(text) => Diagnostic::warning(text),
        }));
        let report = written.map_err(|message| Error::Maintenance {
            message,
            diagnostics: Vec::new(),
        })?;
        Ok(CommitGraphReport {
            commits: report.written,
        })
    }

    /// Write the multi-pack index of the packs in `objects/pack`, like
    /// `git multi-pack-index write`. Returns the checksum of the new file,
    /// `None` when nothing was written. Warnings go to
    /// [`Repository::take_diagnostics`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// if let Some(sum) = repo.multi_pack_index_write(&rgit::MultiPackIndexOptions::new())? {
    ///     println!("multi-pack-index {sum}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Maintenance`] when there are no packs, the preferred pack
    /// is not there, or the file cannot be written; [`Error::Cancelled`]
    /// when the token of [`MultiPackIndexOptions::cancel`] is cancelled.
    pub fn multi_pack_index_write(
        &self,
        options: &MultiPackIndexOptions,
    ) -> Result<Option<ObjectId>> {
        check(options.cancel.as_ref())?;
        let pack_dir = self.objects_dir().join("pack");
        let opts = rgit_pack::midx::write::WriteOptions {
            version: match self.config.int("midx.version").ok().flatten() {
                Some(2) => 2,
                _ => 1,
            },
            preferred: options.preferred.clone(),
            incremental: options.incremental,
            progress: options.meters.clone(),
            ..Default::default()
        };
        let mut notes = Vec::new();
        let mut notice = |n: rgit_pack::Notice<'_>| notes.push(notice_diagnostic(&n));
        let display = pack_dir.display().to_string();
        let outcome = rgit_pack::midx::write::write(
            &pack_dir,
            &display,
            self.object_format(),
            &opts,
            self.repo.shared(),
            &mut notice,
        );
        self.push_diagnostics(notes);
        let outcome = outcome.map_err(|e| Error::Maintenance {
            message: e.to_string(),
            diagnostics: Vec::new(),
        })?;
        self.push_diagnostics(outcome.warnings.into_iter().map(Diagnostic::warning));
        Ok(outcome.written)
    }
}

use crate::messages::PRUNE_PRECIOUS;

/// A notice of the pack crate as a diagnostic.
pub(crate) fn notice_diagnostic(n: &rgit_pack::Notice<'_>) -> Diagnostic {
    match n {
        rgit_pack::Notice::Error(t) => Diagnostic {
            level: Level::Error,
            text: (*t).to_string(),
        },
        other => Diagnostic::warning(other.text()),
    }
}

/// Collects the messages of a [`rgit_progress::callback::Sink`] as
/// diagnostics.
#[derive(Default, Clone)]
pub(crate) struct CollectSink(std::sync::Arc<std::sync::Mutex<Vec<Diagnostic>>>);

impl rgit_progress::callback::Messages for CollectSink {
    fn message(&self, level: rgit_progress::callback::Level, text: &str) {
        use rgit_progress::callback::Level as L;
        let level = match level {
            L::Hint => Level::Hint,
            L::Warning => Level::Warning,
            L::Fatal | L::Error => Level::Error,
            _ => return,
        };
        if let Ok(mut list) = self.0.lock() {
            list.push(Diagnostic {
                level,
                text: text.to_string(),
            });
        }
    }
}

impl CollectSink {
    pub(crate) fn sink(&self) -> rgit_progress::callback::Sink {
        rgit_progress::callback::Sink::new(std::sync::Arc::new(self.clone()))
    }

    pub(crate) fn take(&self) -> Vec<Diagnostic> {
        self.0
            .lock()
            .map(|mut l| std::mem::take(&mut *l))
            .unwrap_or_default()
    }
}

/// How [`Repository::repack`] packs, as `git repack` takes it.
///
/// The library writes ordinary packs, cruft packs
/// ([`RepackOptions::cruft`]), geometric repacks
/// ([`RepackOptions::geometric`]) and filtered packs
/// ([`RepackOptions::filter`]). Reachability bitmaps are written by
/// the command line only.
///
/// ```
/// // Like `git repack -a -d -l`.
/// let options = rgit::RepackOptions::new().all(true).delete(true).local(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct RepackOptions {
    all: bool,
    loosen: bool,
    unpack_unreachable: Option<SystemTime>,
    keep_unreachable: bool,
    delete: bool,
    local: bool,
    keep_packs: Vec<String>,
    pack_kept_objects: Option<bool>,
    no_reuse_delta: bool,
    depth: Option<u32>,
    window: Option<usize>,
    max_pack_size: Option<u64>,
    write_midx: bool,
    update_server_info: Option<bool>,
    cruft: bool,
    cruft_expiration: Option<SystemTime>,
    max_cruft_size: Option<u64>,
    combine_cruft_below_size: Option<u64>,
    geometric: Option<u64>,
    filter: Vec<String>,
    filter_to: Option<PathBuf>,
    run_hooks: bool,
    meters: Meters,
    cancel: Option<Cancel>,
}

impl RepackOptions {
    /// Pack the reachable loose objects no pack has into a new pack
    /// (`git repack`).
    #[must_use]
    pub fn new() -> RepackOptions {
        RepackOptions::default()
    }

    /// Pack everything reachable into one new pack (`-a`); with
    /// [`RepackOptions::delete`] the old packs and their unreachable
    /// objects go.
    #[must_use]
    pub fn all(mut self, yes: bool) -> RepackOptions {
        self.all = yes;
        self
    }

    /// Like [`RepackOptions::all`], but the unreachable objects of the
    /// replaced packs are kept as loose objects (`-A`), unless older than
    /// [`RepackOptions::unpack_unreachable`].
    #[must_use]
    pub fn loosen_unreachable(mut self, yes: bool) -> RepackOptions {
        self.loosen = yes;
        self
    }

    /// With [`RepackOptions::loosen_unreachable`]: unreachable objects
    /// older than `time` are dropped instead (`--unpack-unreachable`).
    #[must_use]
    pub fn unpack_unreachable(mut self, time: SystemTime) -> RepackOptions {
        self.unpack_unreachable = Some(time);
        self
    }

    /// Like [`RepackOptions::all`], but the unreachable objects of the
    /// replaced packs and the unreachable loose objects go into a cruft
    /// pack (`--cruft`): one pack with a `.mtimes` file recording each
    /// object's time, replacing the cruft packs there were.
    ///
    /// ```
    /// // Like `git repack -d -l --cruft --cruft-expiration=2.weeks.ago`.
    /// let two_weeks = std::time::Duration::from_secs(14 * 86400);
    /// let options = rgit::RepackOptions::new()
    ///     .cruft(true)
    ///     .cruft_expiration(std::time::SystemTime::now() - two_weeks)
    ///     .delete(true)
    ///     .local(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cruft(mut self, yes: bool) -> RepackOptions {
        self.cruft = yes;
        self
    }

    /// With [`RepackOptions::cruft`]: unreachable objects older than
    /// `time` are dropped instead (`--cruft-expiration`), unless a newer
    /// one of them refers to them.
    #[must_use]
    pub fn cruft_expiration(mut self, time: SystemTime) -> RepackOptions {
        self.cruft_expiration = Some(time);
        self
    }

    /// With [`RepackOptions::cruft`]: split the cruft pack at this size
    /// in bytes (`--max-cruft-size`, `gc.maxCruftSize`; at least 1 MiB;
    /// default [`RepackOptions::max_pack_size`]).
    ///
    /// ```
    /// let options = rgit::RepackOptions::new().cruft(true).delete(true).max_cruft_size(64 << 20);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn max_cruft_size(mut self, bytes: u64) -> RepackOptions {
        self.max_cruft_size = Some(bytes);
        self
    }

    /// With [`RepackOptions::cruft`]: existing cruft packs of at least
    /// this size in bytes stay as they are instead of being combined
    /// into the new one (`--combine-cruft-below-size`).
    #[must_use]
    pub fn combine_cruft_below_size(mut self, bytes: u64) -> RepackOptions {
        self.combine_cruft_below_size = Some(bytes);
        self
    }

    /// Keep the packs in a geometric progression of object counts
    /// (`--geometric=<factor>`): the smallest packs that break it are
    /// rolled up, with the loose objects, into one new pack. Cannot be
    /// combined with [`RepackOptions::all`],
    /// [`RepackOptions::loosen_unreachable`] or [`RepackOptions::cruft`].
    ///
    /// ```
    /// // Like `git repack --geometric=2 -d --write-midx`.
    /// let options = rgit::RepackOptions::new().geometric(2).delete(true).write_midx(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn geometric(mut self, factor: u64) -> RepackOptions {
        self.geometric = Some(factor);
        self
    }

    /// Leave the objects that `spec` filters out (`blob:none`,
    /// `blob:limit=<n>`, `tree:<depth>`, `object:type=<type>`; several
    /// combine) out of the new pack and put them into a pack of their
    /// own (`--filter`, `gc.repackFilter`); the blobs of the index are
    /// always kept. When the filter leaves nothing out, that pack is
    /// empty, as with git. The `sparse:oid=` filter is refused.
    ///
    /// ```
    /// // Like `git repack -a -d --filter=blob:limit=1m --filter-to=/srv/blobs/pack`.
    /// let options = rgit::RepackOptions::new()
    ///     .all(true)
    ///     .delete(true)
    ///     .filter("blob:limit=1m")
    ///     .filter_to("/srv/blobs/pack");
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn filter(mut self, spec: impl Into<String>) -> RepackOptions {
        self.filter.push(spec.into());
        self
    }

    /// With [`RepackOptions::filter`]: write the pack of the filtered-out
    /// objects with this path prefix (`<dir>/pack`) instead of into the
    /// pack directory (`--filter-to`, `gc.repackFilterTo`). The objects
    /// are then gone from the repository unless `<dir>` is made an
    /// alternate.
    #[must_use]
    pub fn filter_to(mut self, prefix: impl Into<PathBuf>) -> RepackOptions {
        self.filter_to = Some(prefix.into());
        self
    }

    /// Run the `gc.recentObjectsHook` commands (with the handle's child
    /// environment) to learn which unreachable objects count as recent.
    /// Without it a configured hook makes an expiring cruft repack fail
    /// with [`Error::Unsupported`]: the library runs no command unasked.
    #[must_use]
    pub fn run_hooks(mut self, yes: bool) -> RepackOptions {
        self.run_hooks = yes;
        self
    }

    /// Put the unreachable objects into the new pack as well (`-k`).
    #[must_use]
    pub fn keep_unreachable(mut self, yes: bool) -> RepackOptions {
        self.keep_unreachable = yes;
        self
    }

    /// Delete what the new pack makes redundant (`-d`).
    #[must_use]
    pub fn delete(mut self, yes: bool) -> RepackOptions {
        self.delete = yes;
        self
    }

    /// Leave out objects borrowed from alternates (`-l`).
    #[must_use]
    pub fn local(mut self, yes: bool) -> RepackOptions {
        self.local = yes;
        self
    }

    /// Leave the pack `name` (`pack-<hash>.pack`) alone (`--keep-pack`),
    /// as packs with a `.keep` file are.
    #[must_use]
    pub fn keep_pack(mut self, name: impl Into<String>) -> RepackOptions {
        self.keep_packs.push(name.into());
        self
    }

    /// Pack the objects of kept packs too (`--pack-kept-objects`; default
    /// `repack.packKeptObjects`, else no).
    #[must_use]
    pub fn pack_kept_objects(mut self, yes: bool) -> RepackOptions {
        self.pack_kept_objects = Some(yes);
        self
    }

    /// Do not reuse deltas of the old packs (`-f`).
    #[must_use]
    pub fn no_reuse_delta(mut self, yes: bool) -> RepackOptions {
        self.no_reuse_delta = yes;
        self
    }

    /// Longest delta chain (`--depth`, default 50).
    #[must_use]
    pub fn depth(mut self, depth: u32) -> RepackOptions {
        self.depth = Some(depth);
        self
    }

    /// Objects each object is compared with in the delta search
    /// (`--window`, default 10).
    #[must_use]
    pub fn window(mut self, window: usize) -> RepackOptions {
        self.window = Some(window);
        self
    }

    /// Split the new pack at this size in bytes (`--max-pack-size`;
    /// default `pack.packSizeLimit`; at least 1 MiB).
    #[must_use]
    pub fn max_pack_size(mut self, bytes: u64) -> RepackOptions {
        self.max_pack_size = Some(bytes);
        self
    }

    /// Write a multi-pack index of the packs afterwards (`--write-midx`).
    #[must_use]
    pub fn write_midx(mut self, yes: bool) -> RepackOptions {
        self.write_midx = yes;
        self
    }

    /// Rewrite the catalog files of dumb transports afterwards (default
    /// `repack.updateServerInfo`, else yes; `-n` turns it off).
    #[must_use]
    pub fn update_server_info(mut self, yes: bool) -> RepackOptions {
        self.update_server_info = Some(yes);
        self
    }

    /// Draw progress meters there (`Writing objects`, ...).
    #[must_use]
    pub fn meters(mut self, meters: Meters) -> RepackOptions {
        self.meters = meters;
        self
    }

    /// Stop with [`Error::Cancelled`] when `cancel` is cancelled (checked
    /// between the steps; nothing is deleted before the new pack is
    /// complete).
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> RepackOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// What [`Repository::repack`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct RepackReport {
    /// The checksums of the packs written (empty: nothing new to pack).
    pub packs: Vec<ObjectId>,
    /// Objects of the replaced packs written as loose objects.
    pub loosened: u64,
    /// Packs deleted.
    pub deleted_packs: u64,
}

/// What [`Repository::gc`] removes besides packing, as `git gc` takes it.
///
/// ```
/// let options = rgit::GcOptions::new().aggressive(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct GcOptions {
    auto: bool,
    aggressive: bool,
    prune: Option<Option<SystemTime>>,
    keep_largest_pack: bool,
    force: bool,
    run_hooks: bool,
    meters: Meters,
    cancel: Option<Cancel>,
}

impl GcOptions {
    /// A full run with the settings of the repository (`git gc`).
    #[must_use]
    pub fn new() -> GcOptions {
        GcOptions::default()
    }

    /// Only run when there is enough to do (`--auto`): more loose objects
    /// than `gc.auto` or more packs than `gc.autoPackLimit`. With only too
    /// many loose objects, the old packs are left alone.
    #[must_use]
    pub fn auto(mut self, yes: bool) -> GcOptions {
        self.auto = yes;
        self
    }

    /// Search deltas anew, deeper (`--aggressive`, `gc.aggressiveDepth`).
    #[must_use]
    pub fn aggressive(mut self, yes: bool) -> GcOptions {
        self.aggressive = yes;
        self
    }

    /// Unreachable objects modified before `time` go (`--prune=<date>`;
    /// default `gc.pruneExpire`, else two weeks ago).
    #[must_use]
    pub fn prune_before(mut self, time: SystemTime) -> GcOptions {
        self.prune = Some(Some(time));
        self
    }

    /// Keep every unreachable object (`--no-prune`).
    #[must_use]
    pub fn no_prune(mut self) -> GcOptions {
        self.prune = Some(None);
        self
    }

    /// Leave the largest pack alone (`--keep-largest-pack`).
    #[must_use]
    pub fn keep_largest_pack(mut self, yes: bool) -> GcOptions {
        self.keep_largest_pack = yes;
        self
    }

    /// Ask the `pre-auto-gc` hook before an automatic run
    /// ([`GcOptions::auto`]; a hook that fails stops the run) and run the
    /// `gc.recentObjectsHook` commands ([`RepackOptions::run_hooks`],
    /// [`PruneOptions::run_hooks`]). Off by default: a library call runs
    /// no programs unless asked to.
    ///
    /// ```
    /// let options = rgit::GcOptions::new().auto(true).run_hooks(true);
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn run_hooks(mut self, yes: bool) -> GcOptions {
        self.run_hooks = yes;
        self
    }

    /// Run even if another gc seems to run (`--force`).
    #[must_use]
    pub fn force(mut self, yes: bool) -> GcOptions {
        self.force = yes;
        self
    }

    /// Draw progress meters there.
    #[must_use]
    pub fn meters(mut self, meters: Meters) -> GcOptions {
        self.meters = meters;
        self
    }

    /// Stop with [`Error::Cancelled`] when `cancel` is cancelled (checked
    /// between the steps).
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> GcOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// What [`Repository::gc`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct GcReport {
    /// Whether it ran (an automatic run with nothing to do, or one that
    /// found another gc running, does not).
    pub ran: bool,
    /// The repack.
    pub repack: RepackReport,
    /// The prune.
    pub prune: PruneReport,
    /// The commit-graph write.
    pub commit_graph: CommitGraphReport,
    /// The reflog expiry.
    pub reflogs: crate::ReflogExpireReport,
    /// The ids of the stale work trees pruned (below `worktrees/`).
    pub worktrees: Vec<String>,
}

/// A task of [`Repository::maintenance_run`] (git-maintenance(1),
/// "TASKS").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MaintenanceTask {
    /// `gc`: [`Repository::gc`].
    Gc,
    /// `commit-graph`: a new layer of the commit-graph of the reachable
    /// commits.
    CommitGraph,
    /// `pack-refs`: [`Repository::pack_refs`] with `--all --auto`.
    PackRefs,
    /// `incremental-repack`: write the multi-pack index, delete the packs
    /// it takes no object from (`multi-pack-index expire`) and roll the
    /// small packs into one (`multi-pack-index repack` with a batch size
    /// one more than the second-largest pack). Skipped with
    /// `core.multiPackIndex=false`.
    IncrementalRepack,
    /// `prefetch`: fetch every remote into `refs/prefetch/`
    /// ([`FetchOptions::prefetch`](crate::FetchOptions::prefetch)).
    Prefetch,
    /// `loose-objects`: delete the loose objects a pack has, then pack up
    /// to `maintenance.loose-objects.batchSize` loose objects into a
    /// `loose-*.pack`.
    LooseObjects,
    /// `reflog-expire`: [`Repository::expire_reflogs`] of all reflogs.
    ReflogExpire,
    /// `worktree-prune`: remove stale work trees
    /// (`gc.worktreePruneExpire`).
    WorktreePrune,
    /// `rerere-gc`: remove old `rerere` records.
    RerereGc,
    /// `geometric-repack`: [`RepackOptions::geometric`] with
    /// `maintenance.geometric-repack.splitFactor` (default 2) and a
    /// multi-pack index; when every pack would be rolled up, a cruft
    /// repack expiring at `gc.pruneExpire` instead.
    GeometricRepack,
}

impl MaintenanceTask {
    /// git's name of the task.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            MaintenanceTask::Gc => "gc",
            MaintenanceTask::CommitGraph => "commit-graph",
            MaintenanceTask::PackRefs => "pack-refs",
            MaintenanceTask::IncrementalRepack => "incremental-repack",
            MaintenanceTask::Prefetch => "prefetch",
            MaintenanceTask::LooseObjects => "loose-objects",
            MaintenanceTask::ReflogExpire => "reflog-expire",
            MaintenanceTask::WorktreePrune => "worktree-prune",
            MaintenanceTask::RerereGc => "rerere-gc",
            MaintenanceTask::GeometricRepack => "geometric-repack",
        }
    }
}

use crate::messages::{GC_TOO_MANY_LOOSE, REPACK_PRECIOUS, gc_running};

pub(super) fn maintenance(message: impl Into<String>) -> Error {
    Error::Maintenance {
        message: message.into(),
        diagnostics: Vec::new(),
    }
}

impl Repository {
    /// A database of the repository's object directory that knows its
    /// main pack directory as such (the steps of a repack look at the
    /// local packs), opened for one maintenance call.
    pub(super) fn maintenance_odb(&self) -> Result<rgit_odb::ObjectDatabase> {
        let mut warnings = Vec::new();
        let mut errors = Vec::new();
        let odb = rgit_odb::ObjectDatabase::open_for_repo(
            &self.setup,
            &self.config,
            self.repo.object_dirs_env(),
            &mut warnings,
            &mut errors,
        );
        self.push_diagnostics(warnings.into_iter().map(Diagnostic::warning).chain(
            errors.into_iter().map(|text| Diagnostic {
                level: Level::Error,
                text,
            }),
        ));
        odb.map_err(|e| maintenance(e.to_string()))
    }

    pub(super) fn date_context(&self) -> rgit_date::DateContext {
        rgit_date::DateContext::from_vars(|name| self.env.var(name))
    }

    /// Pack the objects of the repository, like `git repack`: by default
    /// the reachable loose objects no pack has go into a new pack; with
    /// [`RepackOptions::all`] everything reachable goes into one.
    ///
    /// The handle sees the new packs afterwards.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let options = rgit::RepackOptions::new().all(true).delete(true);
    /// let report = repo.repack(&options)?;
    /// println!("{} new packs, {} deleted", report.packs.len(), report.deleted_packs);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Maintenance`] for a broken reference or missing object (the
    /// walk stops before anything is deleted), a pack that cannot be
    /// written, or [`RepackOptions::delete`] in a repository whose
    /// objects must not be deleted (`extensions.preciousObjects`);
    /// [`Error::Cancelled`].
    pub fn repack(&self, options: &RepackOptions) -> Result<RepackReport> {
        let cancel = options.cancel.as_ref();
        self.repack_inner(options)
            .map_err(|e| cancelled_or(cancel, e))
    }

    fn repack_inner(&self, options: &RepackOptions) -> Result<RepackReport> {
        let cancel = options.cancel.as_ref();
        check(cancel)?;
        let odb = &self.maintenance_odb()?;
        let config = &self.config;
        if options.delete && self.setup.format.precious_objects {
            return Err(maintenance(REPACK_PRECIOUS));
        }
        let kind = self.object_format();
        let objects_dir = self.objects_dir();
        let pack_dir = objects_dir.join("pack");
        let loosen = options.loosen && !options.all && !options.cruft;
        let pack_everything = options.all || options.loosen || options.cruft;
        let mut opts = pm::store::PackOptions::from_config(config).map_err(porcelain_error)?;
        opts.write.reuse_delta = !options.no_reuse_delta;
        if let Some(d) = options.depth {
            opts.write.max_depth = d.min(rgit_pack::write::MAX_DEPTH);
        }
        if let Some(w) = options.window {
            opts.write.window = w;
        }
        if options.meters.is_shown() {
            opts.write.progress = rgit_pack::write::WriteProgress {
                meters: options.meters.clone(),
                compress: true,
                write: true,
                throughput: false,
            };
        }
        let pack_kept = options.pack_kept_objects.unwrap_or_else(|| {
            config
                .bool("repack.packkeptobjects")
                .ok()
                .flatten()
                .unwrap_or(false)
        });
        let size_limit = match options.max_pack_size {
            Some(0) => None,
            Some(v) => Some(v),
            None => config
                .int64("pack.packsizelimit")
                .map_err(Error::config)?
                .filter(|&v| v > 0)
                .map(|v| v as u64),
        }
        .map(|v| v.max(1 << 20));
        if let Some(factor) = options.geometric {
            if options.all || options.loosen || options.cruft {
                return Err(Error::InvalidArgument {
                    argument: "geometric".into(),
                    message: pm::messages::REPACK_GEOMETRIC_AND_ALL.into(),
                });
            }
            return self.repack_geometric(odb, options, factor, &opts, pack_kept, size_limit);
        }
        if options.filter_to.is_some() && options.filter.is_empty() {
            return Err(Error::InvalidArgument {
                argument: "filter_to".into(),
                message: pm::messages::REPACK_FILTER_TO_NEEDS_FILTER.into(),
            });
        }

        let collected = CollectSink::default();
        let sink = collected.sink();
        let packs = pm::store::local_packs(odb, &options.keep_packs);
        let dropped = std::collections::HashSet::new();
        let selection = pm::repack::select(
            &self.reach_sources(),
            odb,
            &objects_dir,
            packs,
            &opts,
            &pm::repack::SelectOptions {
                dropped: &dropped,
                pack_kept,
                local: options.local,
                pack_everything,
                keep_unreachable: options.keep_unreachable,
                partial: pm::has_promisor_remote(config),
                check_closure: false,
            },
            &sink,
        );
        self.push_diagnostics(collected.take());
        let selection = selection.map_err(porcelain_error)?;
        check(cancel)?;
        let mut ordered = rgit_pack::write::pack_order_tagged(
            selection.chosen(),
            &selection.tag_targets(odb),
            &selection.tagged,
        );
        if !options.filter.is_empty() {
            let keep = self.filter_keep(odb, &options.filter)?;
            ordered.retain(|o| keep.contains(&o.id));
        }
        let new_packs = pm::store::write_packs(odb, &pack_dir, &ordered, &opts, size_limit)
            .map_err(porcelain_error)?;
        pm::repack::drop_stale_companions(&pack_dir, &new_packs, false, opts.rev);
        let mut new_names: Vec<String> = new_packs
            .iter()
            .map(|c| format!("pack-{}.pack", c.to_hex()))
            .collect();
        new_names.extend(selection.promisor_pack.clone());
        let new_ids: std::collections::HashSet<ObjectId> = ordered.iter().map(|o| o.id).collect();
        let mut new_packs = new_packs;
        if !options.filter.is_empty() && pack_everything {
            // What the filter left out of the replaced packs goes into a
            // pack of its own.
            check(cancel)?;
            let (replaced, staying): (Vec<&pm::store::LocalPack>, Vec<&pm::store::LocalPack>) =
                selection
                    .packs
                    .iter()
                    .filter(|p| !new_names.contains(&p.file_name))
                    .partition(|p| !((p.keep && !pack_kept) || p.pack.is_promisor()));
            let left = self.write_left_out(
                odb,
                (&replaced, &staying),
                &new_ids,
                options.filter_to.as_deref(),
                &opts,
                size_limit,
            )?;
            if options.filter_to.is_none() {
                new_names.extend(left.iter().map(|c| format!("pack-{}.pack", c.to_hex())));
            }
            new_packs.extend(left);
        }
        let mut replaced: Vec<&pm::store::LocalPack> = selection
            .packs
            .iter()
            .filter(|p| !p.keep && !new_names.contains(&p.file_name))
            .collect();
        let mut report = RepackReport {
            packs: new_packs,
            ..RepackReport::default()
        };
        if options.delete {
            check(cancel)?;
            if options.cruft && !options.keep_unreachable {
                if let Some(combine) = options.combine_cruft_below_size {
                    let size = |p: &pm::store::LocalPack| {
                        std::fs::metadata(p.pack.path()).map_or(0, |m| m.len())
                    };
                    replaced.retain(|p| !(p.pack.is_cruft() && size(p) >= combine));
                }
                let max_size = options.max_cruft_size.map(Some).unwrap_or(size_limit);
                for id in self.write_cruft(odb, &pack_dir, &opts, options, &replaced, max_size)? {
                    let name = format!("pack-{}.pack", id.to_hex());
                    replaced.retain(|p| p.file_name != name);
                    report.packs.push(id);
                }
            }
            if pack_everything {
                if loosen && !options.keep_unreachable {
                    report.loosened = pm::repack::loosen_unreachable(
                        odb,
                        &selection,
                        &pm::repack::Loosen {
                            replaced: &replaced,
                            new_ids: &new_ids,
                            expire: options.unpack_unreachable.map(seconds),
                            recent: &[],
                            common: &self.setup.common_dir,
                        },
                    )
                    .map_err(porcelain_error)? as u64;
                }
                pm::repack::delete_replaced(&pack_dir, kind, &replaced);
                report.deleted_packs = replaced.len() as u64;
            }
            pm::store::remove_pack_garbage(&pack_dir);
            if let Some(packs) = odb.packs() {
                packs.set().rescan();
            }
            let packs_now = pm::store::local_packs(odb, &options.keep_packs);
            pm::store::prune_packed(
                &objects_dir,
                &objects_dir,
                kind,
                &packs_now,
                false,
                &mut |_| {},
            )
            .map_err(porcelain_error)?;
            if pack_everything {
                // Commits dropped with the old packs leave `shallow`.
                pm::reach::prune_shallow(odb, &self.setup.common_dir, kind);
            }
        }
        drop(selection);
        if let Some(packs) = odb.packs() {
            packs.set().rescan();
        }
        if options.write_midx && !pm::store::local_packs(odb, &[]).is_empty() {
            self.multi_pack_index_write(&MultiPackIndexOptions::new())?;
        }
        self.repack_server_info(odb, options, &opts);
        // The handle sees the new packs and forgets the deleted ones.
        self.repo.local_packs().rescan();
        Ok(report)
    }

    /// Rewrite the catalog files of dumb transports after a repack
    /// (`repack.updateServerInfo`, default yes).
    pub(super) fn repack_server_info(
        &self,
        odb: &rgit_odb::ObjectDatabase,
        options: &RepackOptions,
        opts: &pm::store::PackOptions,
    ) {
        let server_info = options.update_server_info.unwrap_or_else(|| {
            self.config
                .bool("repack.updateserverinfo")
                .ok()
                .flatten()
                .unwrap_or(true)
        });
        if server_info {
            let packs_now = pm::store::local_packs(odb, &options.keep_packs);
            let collected = CollectSink::default();
            let _ = pm::server_info::update(
                &self.setup,
                &self.objects_dir(),
                odb,
                &packs_now,
                opts.shared,
                false,
                &collected.sink(),
            );
            self.push_diagnostics(collected.take());
        }
    }

    /// The cruft pack of a repack with [`RepackOptions::cruft`]: the
    /// candidates are the loose objects and those of the `replaced`
    /// packs that no staying pack (now including the new one) has.
    fn write_cruft(
        &self,
        odb: &rgit_odb::ObjectDatabase,
        pack_dir: &Path,
        opts: &pm::store::PackOptions,
        options: &RepackOptions,
        replaced: &[&pm::store::LocalPack],
        max_size: Option<u64>,
    ) -> Result<Vec<ObjectId>> {
        if let Some(packs) = odb.packs() {
            packs.set().rescan();
        }
        let packs_now = pm::store::local_packs(odb, &options.keep_packs);
        let discarded: Vec<bool> = packs_now
            .iter()
            .map(|p| replaced.iter().any(|r| r.file_name == p.file_name))
            .collect();
        // "now" is the present: objects dated in the future stay.
        let now = u64::try_from(self.date_context().now.max(0)).unwrap_or(0);
        let expire = options
            .cruft_expiration
            .map(seconds)
            .filter(|&t| t != 0)
            .map(|t| t.min(now));
        let recent = match expire {
            Some(_) if options.run_hooks => self.recent_hook_objects(odb)?,
            Some(_) => {
                self.refuse_unasked_hook("repack --cruft")?;
                Vec::new()
            }
            None => Vec::new(),
        };
        let selection =
            pm::cruft::select(odb, &packs_now, &discarded, expire, &recent, options.local)
                .map_err(porcelain_error)?;
        pm::store::write_cruft_packs(odb, pack_dir, &selection, opts, max_size)
            .map_err(porcelain_error)
    }

    /// Clean up the repository, like `git gc`: pack the references
    /// (`gc.packRefs`), expire the reflogs (`gc.reflogExpire`,
    /// `gc.reflogExpireUnreachable`), prune stale work trees
    /// (`gc.worktreePruneExpire`) and old `rerere` records
    /// (`gc.rerereResolved`, `gc.rerereUnresolved`), repack everything
    /// reachable into one pack, put the unreachable objects younger than
    /// the prune date into a cruft pack (`gc.cruftPacks`, default; with
    /// `gc.cruftPacks=false` they stay loose; split at `gc.maxCruftSize`)
    /// and drop the older ones, and write the commit-graph
    /// (`gc.writeCommitGraph`). `gc.repackFilter` and `gc.repackFilterTo`
    /// move filtered-out objects into a pack of their own. `gc.pid` keeps
    /// two runs apart, also with the `git` command. With
    /// [`GcOptions::run_hooks`] an automatic run asks the `pre-auto-gc`
    /// hook first and the `gc.recentObjectsHook` commands name objects to
    /// keep; both run with the handle's child environment.
    ///
    /// There is no detached background run (`gc.autoDetach`): a caller
    /// that wants one runs `gc` on a thread of its own, with a handle
    /// opened there, and can stop it through [`GcOptions::cancel`]:
    ///
    /// ```no_run
    /// let path = std::path::PathBuf::from(".");
    /// let worker = std::thread::spawn(move || -> rgit::Result<rgit::GcReport> {
    ///     let repo = rgit::Repository::open(&path)?;
    ///     repo.gc(&rgit::GcOptions::new().auto(true))
    /// });
    /// // ... carry on; collect the result when convenient.
    /// let report = worker.join().expect("gc thread panicked")?;
    /// # let _ = report;
    /// # Ok::<(), rgit::Error>(())
    /// ```
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let report = repo.gc(&rgit::GcOptions::new().auto(true))?;
    /// if report.ran {
    ///     println!("{} objects pruned", report.prune.objects);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Config`] for an expiry setting that does not parse,
    /// [`Error::Maintenance`] when another gc runs (and the run is not
    /// automatic or forced) or the `pre-auto-gc` hook cannot be run,
    /// [`Error::Unsupported`] for a configured `gc.recentObjectsHook`
    /// without [`GcOptions::run_hooks`], and the errors of
    /// [`Repository::expire_reflogs`], [`Repository::repack`] and
    /// [`Repository::prune`]; [`Error::Cancelled`].
    pub fn gc(&self, options: &GcOptions) -> Result<GcReport> {
        let cancel = options.cancel.as_ref();
        check(cancel)?;
        let date = self.date_context();
        let settings =
            pm::gc::Settings::read(&self.config, self.is_bare(), options.prune.is_some(), &date)
                .map_err(|e| Error::Config { message: e.message })?;
        let prune_expire: Option<u64> = match options.prune {
            Some(t) => t.map(seconds),
            None => match settings.prune_expire.as_deref() {
                Some("never") | None => None,
                Some(e) => Some(rgit_date::parse_expiry_date(e, &date).unwrap_or(0)),
            },
        };
        let objects = self.objects_dir();
        let kind = self.object_format();
        let mut full_repack = true;
        if options.auto {
            if settings.auto <= 0 {
                return Ok(GcReport::default());
            }
            let packs_too_many = settings.auto_pack_limit > 0
                && pm::gc::count_packs(&objects) > settings.auto_pack_limit;
            if !packs_too_many && !pm::gc::too_many_loose(&objects, settings.auto, kind) {
                return Ok(GcReport::default());
            }
            full_repack = packs_too_many;
            if options.run_hooks && !self.pre_auto_gc()? {
                return Ok(GcReport::default());
            }
        }
        let _lock = match pm::gc::PidLock::take(
            &self.setup.common_dir,
            options.force,
            self.repo.shared(),
        ) {
            Ok(Ok(lock)) => lock,
            Ok(Err(_)) if options.auto => return Ok(GcReport::default()),
            Ok(Err(r)) => return Err(maintenance(gc_running(&r.host, r.pid))),
            Err(e) => {
                return Err(Error::io(
                    self.setup.common_dir.join("gc.pid"),
                    std::io::Error::other(e.to_string()),
                ));
            }
        };
        let mut report = GcReport {
            ran: true,
            ..GcReport::default()
        };
        if settings.pack_refs {
            self.pack_refs(&PackRefsOptions::new().all(true))?;
        }
        if settings.reflog_expire {
            report.reflogs = self.gc_expire_reflogs()?;
        }
        report.worktrees = self.gc_prune_worktrees(&settings.worktree_prune_expire)?;
        self.gc_rerere()?;
        if self.setup.format.precious_objects {
            return Ok(report);
        }
        check(cancel)?;
        // The plan of `git gc`.
        let prune_text = match options.prune {
            Some(Some(_)) => Some(String::new()),
            Some(None) => None,
            None => settings.prune_expire.clone(),
        };
        let plan = pm::gc::repack_plan(
            &settings,
            &pm::gc::PlanOptions {
                prune_expire: prune_text.as_deref(),
                aggressive: options.aggressive,
                quiet: true,
                full: full_repack,
                cruft: None,
                max_cruft_size: None,
                expire_to: None,
                keep_largest_pack: options.keep_largest_pack,
            },
            &self.maintenance_odb()?,
        );
        let mut repack = RepackOptions::new()
            .delete(true)
            .local(true)
            .run_hooks(options.run_hooks)
            .meters(options.meters.clone());
        if let Some(f) = &plan.filter {
            repack = repack.filter(f.clone());
        }
        if let Some(to) = &plan.filter_to {
            repack = repack.filter_to(to.clone());
        }
        if let Some((depth, window)) = plan.aggressive {
            repack = repack
                .no_reuse_delta(true)
                .depth(u32::try_from(depth.max(0)).unwrap_or(u32::MAX))
                .window(usize::try_from(window.max(0)).unwrap_or(usize::MAX));
        }
        if let Some(cancel) = &options.cancel {
            repack = repack.cancel(cancel.clone());
        }
        match &plan.full {
            Some(pm::gc::Unreachable::Delete) => repack = repack.all(true),
            Some(pm::gc::Unreachable::Cruft { max_size, .. }) => {
                repack = repack.cruft(true);
                if let Some(n) = max_size {
                    repack = repack.max_cruft_size(*n);
                }
                if let Some(t) = prune_expire {
                    repack = repack.cruft_expiration(steps::time_of(t));
                }
            }
            Some(_) => {
                repack = repack.loosen_unreachable(true);
                if let Some(t) = prune_expire {
                    repack = repack.unpack_unreachable(UNIX_EPOCH + Duration::from_secs(t));
                }
            }
            None => repack = repack.update_server_info(true),
        }
        for p in &plan.keep_packs {
            repack = repack.keep_pack(p.clone());
        }
        report.repack = self.repack(&repack)?;
        if let Some(t) = prune_expire {
            let mut prune = PruneOptions::new().run_hooks(options.run_hooks);
            if t != u64::MAX {
                prune = prune.expire(UNIX_EPOCH + Duration::from_secs(t));
            }
            if let Some(cancel) = &options.cancel {
                prune = prune.cancel(cancel.clone());
            }
            report.prune = self.prune(&prune)?;
        }
        if settings.write_commit_graph {
            report.commit_graph = self.commit_graph_write(&CommitGraphOptions::new())?;
        }
        if options.auto && pm::gc::too_many_loose(&objects, settings.auto, kind) {
            self.push_diagnostics([Diagnostic::warning(GC_TOO_MANY_LOOSE)]);
        }
        Ok(report)
    }

    /// Run maintenance tasks, like `git maintenance run --task=<task>`,
    /// in the order given, in this process (no detached run).
    /// `commit-graph` is skipped with `core.commitGraph=false`.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::MaintenanceTask;
    /// let repo = rgit::Repository::open(".")?;
    /// repo.maintenance_run(&[
    ///     MaintenanceTask::Prefetch,
    ///     MaintenanceTask::LooseObjects,
    ///     MaintenanceTask::PackRefs,
    ///     MaintenanceTask::CommitGraph,
    /// ])?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// The errors of the tasks (the first one stops the run; `prefetch`
    /// fetches the other remotes before reporting a failed one).
    pub fn maintenance_run(&self, tasks: &[MaintenanceTask]) -> Result<()> {
        self.maintenance_run_with(tasks, &MaintenanceRunOptions::new())
    }

    /// [`Repository::maintenance_run`] with options: a [`Cancel`] token
    /// checked before each task.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::{MaintenanceRunOptions, MaintenanceTask};
    /// let repo = rgit::Repository::open(".")?;
    /// let cancel = rgit::Cancel::new();
    /// let options = MaintenanceRunOptions::new().cancel(cancel.clone());
    /// repo.maintenance_run_with(&[MaintenanceTask::Gc], &options)?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::maintenance_run`]; [`Error::Cancelled`] when the
    /// token is cancelled before a task (or inside `gc`).
    pub fn maintenance_run_with(
        &self,
        tasks: &[MaintenanceTask],
        options: &MaintenanceRunOptions,
    ) -> Result<()> {
        let cancel = options.cancel.as_ref();
        for task in tasks {
            check(cancel)?;
            match task {
                MaintenanceTask::Gc => {
                    let mut gc = GcOptions::new();
                    if let Some(c) = cancel {
                        gc = gc.cancel(c.clone());
                    }
                    self.gc(&gc)?;
                }
                MaintenanceTask::CommitGraph => {
                    if self.config.bool("core.commitgraph").ok().flatten() != Some(false) {
                        let mut graph = CommitGraphOptions::new().split(true);
                        if let Some(c) = cancel {
                            graph = graph.cancel(c.clone());
                        }
                        self.commit_graph_write(&graph)?;
                    }
                }
                MaintenanceTask::PackRefs => {
                    self.pack_refs(&PackRefsOptions::new().all(true).auto(true))?;
                }
                MaintenanceTask::Prefetch => self.prefetch_task()?,
                MaintenanceTask::LooseObjects => {
                    self.loose_objects_task()?;
                }
                MaintenanceTask::ReflogExpire => {
                    self.gc_expire_reflogs()?;
                }
                MaintenanceTask::WorktreePrune => {
                    let expire = self
                        .config
                        .string("gc.worktreepruneexpire")
                        .ok()
                        .flatten()
                        .map_or_else(|| "3.months.ago".to_owned(), |v| v.to_string());
                    self.gc_prune_worktrees(&expire)?;
                }
                MaintenanceTask::RerereGc => self.gc_rerere()?,
                MaintenanceTask::IncrementalRepack => self.incremental_repack_task()?,
                MaintenanceTask::GeometricRepack => self.geometric_repack_task(false)?,
            }
        }
        Ok(())
    }
}

/// What [`Repository::fsck`] checks, as `git fsck` takes it.
///
/// ```
/// let options = rgit::FsckOptions::new().strict(true).unreachable(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct FsckOptions {
    strict: bool,
    unreachable: bool,
    connectivity_only: bool,
    no_dangling: bool,
    root: bool,
    tags: bool,
    no_reflogs: bool,
    local_only: bool,
    no_references: bool,
    lost_found: bool,
    meters: Meters,
    cancel: Option<Cancel>,
}

impl FsckOptions {
    /// Check every object, the connectivity and the reference database
    /// (`git fsck`).
    #[must_use]
    pub fn new() -> FsckOptions {
        FsckOptions::default()
    }

    /// Informational findings count as errors (`--strict`).
    #[must_use]
    pub fn strict(mut self, yes: bool) -> FsckOptions {
        self.strict = yes;
        self
    }

    /// Report unreachable objects that other unreachable objects refer
    /// to as [`FsckFinding::Unreachable`] (`--unreachable`).
    #[must_use]
    pub fn unreachable(mut self, yes: bool) -> FsckOptions {
        self.unreachable = yes;
        self
    }

    /// Report dangling objects as [`FsckFinding::Dangling`] (the
    /// default; `--no-dangling` turns it off). They are counted either way.
    #[must_use]
    pub fn dangling(mut self, yes: bool) -> FsckOptions {
        self.no_dangling = !yes;
        self
    }

    /// Only follow the links; do not check the content of the objects or
    /// their hashes (`--connectivity-only`).
    #[must_use]
    pub fn connectivity_only(mut self, yes: bool) -> FsckOptions {
        self.connectivity_only = yes;
        self
    }

    /// Report root commits as [`FsckFinding::Root`] (`--root`).
    #[must_use]
    pub fn root(mut self, yes: bool) -> FsckOptions {
        self.root = yes;
        self
    }

    /// Report tags as [`FsckFinding::Tagged`] (`--tags`).
    #[must_use]
    pub fn tags(mut self, yes: bool) -> FsckOptions {
        self.tags = yes;
        self
    }

    /// Whether reflog entries keep objects reachable (the default;
    /// `--no-reflogs`).
    #[must_use]
    pub fn reflogs(mut self, yes: bool) -> FsckOptions {
        self.no_reflogs = !yes;
        self
    }

    /// Whether the objects of the alternates are checked too (the
    /// default; `--no-full`).
    #[must_use]
    pub fn full(mut self, yes: bool) -> FsckOptions {
        self.local_only = !yes;
        self
    }

    /// Whether the reference files are checked (the default;
    /// `--no-references`).
    #[must_use]
    pub fn references(mut self, yes: bool) -> FsckOptions {
        self.no_references = !yes;
        self
    }

    /// Write the dangling objects to `lost-found/commit/<id>` and
    /// `lost-found/other/<id>` in the git directory (`--lost-found`).
    #[must_use]
    pub fn lost_found(mut self, yes: bool) -> FsckOptions {
        self.lost_found = yes;
        self
    }

    /// Draw the meters of the checks there (`Checking objects`, ...).
    #[must_use]
    pub fn meters(mut self, meters: Meters) -> FsckOptions {
        self.meters = meters;
        self
    }

    /// Stop with [`Error::Cancelled`] when `cancel` is cancelled (checked
    /// between objects).
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> FsckOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// One thing [`Repository::fsck_each`] found, in the order `git fsck`
/// reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FsckFinding<'a> {
    /// The content of an object fails a check of fsck-msgids
    /// (`error in commit <id>: <msgId>: <detail>` in git's words).
    Object {
        /// The object.
        id: ObjectId,
        /// Its type.
        kind: ObjectKind,
        /// The message id (`missingEmail`, `badTree`, ...).
        message_id: &'static str,
        /// [`Level::Error`] or [`Level::Warning`], after `fsck.<msg-id>`
        /// and [`FsckOptions::strict`].
        level: Level,
        /// What is wrong.
        detail: &'a str,
    },
    /// The content of an object does not hash to its name.
    HashMismatch {
        /// The name of the object.
        id: ObjectId,
        /// What its content hashes to.
        actual: ObjectId,
    },
    /// An object cannot be read (damaged loose file or pack entry).
    Unreadable {
        /// The object.
        id: ObjectId,
        /// Why.
        message: &'a str,
    },
    /// The links of an object cannot be followed: a tree that cannot be
    /// parsed, or a link to an object of another type.
    BrokenLinks {
        /// The object.
        id: ObjectId,
        /// Its type.
        kind: ObjectKind,
    },
    /// An object is referred to as another type than it has.
    TypeMismatch {
        /// The object.
        id: ObjectId,
        /// The type it has.
        kind: ObjectKind,
        /// The type it is referred to as.
        expected: ObjectKind,
    },
    /// A reachable object refers to one that does not exist (`broken
    /// link`).
    BrokenLink {
        /// The object that refers to it.
        from: ObjectId,
        /// The missing object.
        id: ObjectId,
        /// Its type, as the reference says.
        kind: ObjectKind,
    },
    /// A reachable object does not exist (`missing blob <id>`).
    Missing {
        /// The missing object.
        id: ObjectId,
        /// Its type, as the references say.
        kind: ObjectKind,
    },
    /// A reference, reflog entry or branch does not resolve to a usable
    /// object (`invalid sha1 pointer`, `not a commit`, ...).
    BadReference {
        /// The reference, as git names it.
        name: &'a str,
        /// What is wrong.
        message: &'a str,
    },
    /// A reference file fails a check of fsck-msgids
    /// (`error: refs/heads/x: badRefContent: ...`).
    Reference {
        /// The reference.
        name: &'a str,
        /// The message id (`badRefContent`, `badHeadTarget`, ...).
        message_id: &'static str,
        /// [`Level::Error`] or [`Level::Warning`].
        level: Level,
        /// What is wrong.
        detail: &'a str,
    },
    /// An index cannot be read, or its cache tree names a tree that does
    /// not exist.
    Index {
        /// The index file.
        path: &'a Path,
        /// What is wrong.
        message: &'a str,
    },
    /// A pack, reverse index, bitmap or multi-pack index file is
    /// damaged.
    Pack {
        /// The file, or the pack directory for a multi-pack index.
        path: &'a Path,
        /// What is wrong.
        message: &'a str,
    },
    /// A problem of the commit-graph, as `git commit-graph verify`
    /// reports it.
    CommitGraph {
        /// What is wrong.
        message: &'a str,
    },
    /// A root commit (only with [`FsckOptions::root`]).
    Root {
        /// The commit.
        id: ObjectId,
    },
    /// A tag (only with [`FsckOptions::tags`]).
    Tagged {
        /// The tag object.
        tag: ObjectId,
        /// What it points to.
        id: ObjectId,
        /// The type of that.
        kind: ObjectKind,
        /// The tag name.
        name: &'a [u8],
    },
    /// An unreachable object that no other object refers to.
    Dangling {
        /// The object.
        id: ObjectId,
        /// Its type.
        kind: ObjectKind,
    },
    /// An unreachable object that another unreachable object refers to
    /// (only with [`FsckOptions::unreachable`]).
    Unreachable {
        /// The object.
        id: ObjectId,
        /// Its type.
        kind: ObjectKind,
    },
}

/// The totals of [`Repository::fsck`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct FsckReport {
    /// Objects checked.
    pub objects: u64,
    /// Findings at the error level: everything but warnings, dangling
    /// and unreachable objects, root commits and tags.
    pub errors: u64,
    /// Findings at the warning level.
    pub warnings: u64,
    /// Dangling objects.
    pub dangling: u64,
    /// Unreachable objects that are not dangling.
    pub unreachable: u64,
    /// The exit code `git fsck` would end with: 1 bad objects, 2 missing
    /// objects or bad pointers, 4 bad packs, 8 bad references or
    /// indexes, 16 a bad commit-graph, combined.
    pub exit_code: i32,
}

impl FsckReport {
    /// Whether nothing is wrong (dangling objects are not wrong).
    #[must_use]
    pub fn is_ok(&self) -> bool {
        self.errors == 0 && self.exit_code == 0
    }
}

fn object_kind(kind: rgit_object::ObjectKind) -> ObjectKind {
    match kind {
        rgit_object::ObjectKind::Commit => ObjectKind::Commit,
        rgit_object::ObjectKind::Tree => ObjectKind::Tree,
        rgit_object::ObjectKind::Blob => ObjectKind::Blob,
        rgit_object::ObjectKind::Tag => ObjectKind::Tag,
    }
}

fn level(severity: rgit_object::fsck::Severity) -> Level {
    if severity == rgit_object::fsck::Severity::Error {
        Level::Error
    } else {
        Level::Warning
    }
}

impl Repository {
    /// Verify the objects of the repository and their connectivity, like
    /// `git fsck`, and count the findings. [`Repository::fsck_each`]
    /// hands every finding over as well.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let report = repo.fsck(&rgit::FsckOptions::new())?;
    /// if !report.is_ok() {
    ///     eprintln!("{} problems", report.errors);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Maintenance`] for a bad `fsck.<msg-id>` setting, an
    /// unreadable `fsck.skipList` or a `lost-found` file that cannot be
    /// written; [`Error::Cancelled`]. Problems in the repository are
    /// findings, not errors.
    pub fn fsck(&self, options: &FsckOptions) -> Result<FsckReport> {
        self.fsck_each(options, |_| {})
    }

    /// [`Repository::fsck`], handing every finding to `found` as it is
    /// made, in the order `git fsck` reports them: the reference files,
    /// then the objects as they are read (each once), the heads (refs,
    /// reflogs, indexes), broken links of reachable objects, damaged pack
    /// files, then missing, dangling and unreachable objects, then the
    /// commit-graph. This is the checker `rgit fsck` runs.
    ///
    /// Not checked here: a reftable stack (its `HEAD`s are), and objects
    /// replaced by replace refs are read as stored but the commit-graph is
    /// verified through them.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::FsckFinding;
    /// let repo = rgit::Repository::open(".")?;
    /// repo.fsck_each(&rgit::FsckOptions::new(), |finding| match finding {
    ///     FsckFinding::Dangling { id, kind } => println!("dangling {kind} {id}"),
    ///     other => println!("{other:?}"),
    /// })?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::fsck`].
    pub fn fsck_each(
        &self,
        options: &FsckOptions,
        mut found: impl FnMut(FsckFinding<'_>),
    ) -> Result<FsckReport> {
        use rgit_porcelain::fsck::{self as pf, Event};
        let cancel = options.cancel.as_ref();
        check(cancel)?;
        let opts = pf::Options {
            unreachable: true,
            dangling: false,
            tags: options.tags,
            root: options.root,
            reflogs: !options.no_reflogs,
            full: !options.local_only,
            connectivity_only: options.connectivity_only,
            strict: options.strict,
            lost_found: options.lost_found,
            references: !options.no_references,
            meters: options.meters.clone(),
            cancel: options.cancel.clone(),
            ..pf::Options::default()
        };
        let hash = self.object_format();
        let read_index = |path: &Path| {
            rgit_index::Index::read_file(path, hash, &rgit_index::ReadOptions::verified())
        };
        let mut report = FsckReport::default();
        let mut text = String::new();
        let mut emit = |ev: Event<'_>| {
            use std::fmt::Write as _;
            text.clear();
            let finding = match ev {
                Event::Object {
                    id,
                    kind,
                    msg_id,
                    severity,
                    detail,
                    ..
                } => FsckFinding::Object {
                    id: *id,
                    kind: object_kind(kind),
                    message_id: msg_id.name(),
                    level: level(severity),
                    detail,
                },
                Event::Reference {
                    name,
                    id,
                    severity,
                    detail,
                } => FsckFinding::Reference {
                    name,
                    message_id: id.name(),
                    level: level(severity),
                    detail,
                },
                Event::CorruptLoose { id, error, .. } => match error {
                    rgit_odb::Error::HashMismatch { actual, .. } => FsckFinding::HashMismatch {
                        id: *id,
                        actual: *actual,
                    },
                    e => {
                        let _ = write!(text, "{e}");
                        FsckFinding::Unreadable {
                            id: *id,
                            message: &text,
                        }
                    }
                },
                Event::PackedHashMismatch {
                    id,
                    actual: Some(actual),
                    ..
                } => FsckFinding::HashMismatch { id: *id, actual },
                Event::PackedHashMismatch { id, .. } => FsckFinding::Unreadable {
                    id: *id,
                    message: "hash mismatch",
                },
                Event::PackedUnreadable { id, error } => {
                    let _ = write!(text, "{error}");
                    FsckFinding::Unreadable {
                        id: *id,
                        message: &text,
                    }
                }
                Event::BrokenLinks { id, kind } => FsckFinding::BrokenLinks {
                    id: *id,
                    kind: object_kind(kind),
                },
                Event::TypeMismatch { id, is, expected } => FsckFinding::TypeMismatch {
                    id: *id,
                    kind: object_kind(is),
                    expected: object_kind(expected),
                },
                Event::BrokenLink {
                    from, to, to_kind, ..
                } => FsckFinding::BrokenLink {
                    from: *from,
                    id: *to,
                    kind: object_kind(to_kind),
                },
                Event::Missing {
                    id,
                    kind: Some(kind),
                    ..
                } => FsckFinding::Missing {
                    id: *id,
                    kind: object_kind(kind),
                },
                Event::InvalidPointer { name, id } => {
                    let _ = write!(text, "invalid sha1 pointer {id}");
                    FsckFinding::BadReference {
                        name,
                        message: &text,
                    }
                }
                Event::NotACommit { name } => FsckFinding::BadReference {
                    name,
                    message: "not a commit",
                },
                Event::InvalidReflogEntry { name, id } => {
                    let _ = write!(text, "invalid reflog entry {id}");
                    FsckFinding::BadReference {
                        name,
                        message: &text,
                    }
                }
                Event::IndexUnreadable { path, error } => {
                    let _ = write!(text, "{error}");
                    FsckFinding::Index {
                        path,
                        message: &text,
                    }
                }
                Event::InvalidCacheTree { id, index } => {
                    let _ = write!(text, "invalid sha1 pointer {id} in cache-tree");
                    FsckFinding::Index {
                        path: Path::new(index),
                        message: &text,
                    }
                }
                Event::BadPack { pack, error } => {
                    let _ = write!(text, "{error}");
                    FsckFinding::Pack {
                        path: pack,
                        message: &text,
                    }
                }
                Event::Midx(rgit_pack::Notice::Error(message)) => FsckFinding::Pack {
                    path: Path::new("multi-pack-index"),
                    message,
                },
                Event::MidxUnreadable { error } => {
                    let _ = write!(text, "{error}");
                    FsckFinding::Pack {
                        path: Path::new("multi-pack-index"),
                        message: &text,
                    }
                }
                Event::RevIndexInvalid { pack, problems } => {
                    text.push_str(&problems.join("; "));
                    FsckFinding::Pack {
                        path: pack,
                        message: &text,
                    }
                }
                Event::RevIndexUnreadable { pack, error } => FsckFinding::Pack {
                    path: pack,
                    message: error,
                },
                Event::BitmapChecksum { path } => FsckFinding::Pack {
                    path,
                    message: "invalid checksum",
                },
                Event::CommitGraph { line } => FsckFinding::CommitGraph { message: line },
                Event::Root { id } => FsckFinding::Root { id: *id },
                Event::Tagged {
                    tag,
                    target,
                    kind,
                    name,
                } => FsckFinding::Tagged {
                    tag: *tag,
                    id: *target,
                    kind: object_kind(kind),
                    name,
                },
                Event::Unreachable { id, kind, dangling } => {
                    let kind = object_kind(kind);
                    if dangling {
                        report.dangling += 1;
                        if !options.no_dangling {
                            found(FsckFinding::Dangling { id: *id, kind });
                        }
                    } else {
                        report.unreachable += 1;
                        if options.unreachable {
                            found(FsckFinding::Unreachable { id: *id, kind });
                        }
                    }
                    return;
                }
                _ => return,
            };
            match finding {
                FsckFinding::Object { level, .. } | FsckFinding::Reference { level, .. } => {
                    if level == Level::Error {
                        report.errors += 1;
                    } else {
                        report.warnings += 1;
                    }
                }
                FsckFinding::Root { .. } | FsckFinding::Tagged { .. } => {}
                _ => report.errors += 1,
            }
            found(finding);
        };
        let summary = pf::run(&self.repo, opts, &read_index, &mut emit).map_err(porcelain_error)?;
        check(cancel)?;
        report.objects = summary.objects;
        report.exit_code = summary.exit_code;
        Ok(report)
    }
}

// The code of the guide is compiled with the doc tests.
#[cfg(doctest)]
#[doc = include_str!("../../../docs/library/maintenance.md")]
struct MaintenanceGuide;
