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
use std::time::{SystemTime, UNIX_EPOCH};

use rgit_hash::ObjectId;
use rgit_porcelain::maintenance as pm;

use crate::error::{Diagnostic, Level};
use crate::{Cancel, Error, Repository, Result};

/// Progress meters: where a long operation draws its meters
/// (`Counting objects: 42% (21/50)`) as text, and the delay before they
/// appear. [`Meters::hidden`] (the default) draws nothing.
pub use rgit_progress::Meters;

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
}

impl Repository {
    /// The repository's own object directory (`objects`), absolute.
    pub(crate) fn objects_dir(&self) -> PathBuf {
        self.odb.loose().objects_dir().to_path_buf()
    }

    /// The reachability walk's starting points as the library sees them:
    /// every work tree, index files as they are, broken references fatal.
    pub(crate) fn reach_sources(&self) -> pm::reach::Sources<'static> {
        pm::reach::Sources::of_repository(&self.setup.common_dir, self.object_format())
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
                pm::pack_refs::PackRefsError::Pack(m) => m,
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
        let opts = pm::prune::PruneOptions {
            expire: options.expire.map_or(u64::MAX, seconds),
            dry_run: options.dry_run,
            heads: &options.heads,
            promisor: pm::has_promisor_remote(&self.config),
            recent: None,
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
        .map_err(|e| cancelled_or(cancel, porcelain_error(e)))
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
            pm::commit_graph::file_mode(&self.config),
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
    /// is not there, or the file cannot be written.
    pub fn multi_pack_index_write(
        &self,
        options: &MultiPackIndexOptions,
    ) -> Result<Option<ObjectId>> {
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

/// `prune` in a repository whose objects must not be deleted.
const PRUNE_PRECIOUS: &str = "cannot prune in a precious-objects repo";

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
