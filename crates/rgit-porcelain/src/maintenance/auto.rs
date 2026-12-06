// SPDX-License-Identifier: MIT
//! Which tasks `git maintenance run` runs (git-maintenance(1),
//! `config/maintenance.adoc`), and with `--auto` which of them are due:
//! shared by `rgit maintenance run` and the library's automatic
//! maintenance after a commit.
//!
//! Which tasks run comes from `--task`, else from
//! `maintenance.<task>.enabled` and `maintenance.<task>.schedule` falling
//! back to `maintenance.strategy`. Without `--schedule`, an unset
//! strategy means `geometric`; with it, an unset strategy runs nothing.
//! As observed with the reference git (which rejects `none` like any
//! unknown strategy):
//!
//! | strategy | without `--schedule` | scheduled |
//! |---|---|---|
//! | `gc` | `gc` | `gc` daily |
//! | `geometric` | `pack-refs`, `reflog-expire`, `geometric-repack`, `commit-graph`, `worktree-prune`, `rerere-gc` | `commit-graph` hourly; `pack-refs`, `geometric-repack` daily; `reflog-expire`, `worktree-prune`, `rerere-gc` weekly |
//! | `incremental` | `gc` | `prefetch`, `commit-graph` hourly; `loose-objects`, `incremental-repack` daily; `pack-refs` weekly |

use std::collections::HashSet;
use std::path::Path;
use std::time::SystemTime;

use bstr::ByteSlice;
use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};

use super::messages as msg;
use crate::Repo;

/// What [`condition`] looks at.
pub struct Probe<'a> {
    /// The repository.
    pub repo: &'a Repo,
    /// Its object directory, absolute.
    pub objects: &'a Path,
    /// Where reachability starts (`commit-graph`).
    pub sources: &'a super::reach::Sources<'a>,
    /// "Now" and the time zone for expiry dates.
    pub date: &'a rgit_date::DateContext,
    /// The local packs ([`super::store::local_packs`] of an object
    /// database that lists them), for `geometric-repack`.
    pub local_packs: &'a dyn Fn() -> Vec<super::store::LocalPack>,
}

/// A setting [`condition`] cannot use.
#[derive(Debug)]
pub enum ConditionError<'c> {
    /// A setting that does not parse (git's message).
    Config(String),
    /// A `gc.reflogExpire*` setting that does not parse.
    Reflog(crate::reflog::BadSetting<'c>),
}

impl From<String> for ConditionError<'_> {
    fn from(m: String) -> Self {
        ConditionError::Config(m)
    }
}

impl std::fmt::Display for ConditionError<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ConditionError::Config(m) => f.write_str(m),
            ConditionError::Reflog(b) => f.write_str(&b.message),
        }
    }
}

fn config_bool(config: &ConfigSet, key: &str) -> Result<Option<bool>, String> {
    config.bool(key).map_err(|e| e.to_string())
}

fn config_int(config: &ConfigSet, key: &str) -> Result<Option<i64>, String> {
    config.int(key).map_err(|e| e.to_string())
}

fn config_string(config: &ConfigSet, key: &str) -> Option<String> {
    config
        .get(key)
        .and_then(|e| e.value.as_ref())
        .map(|v| v.to_str_lossy().into_owned())
}

/// A task of `git maintenance run`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Task {
    Prefetch,
    LooseObjects,
    IncrementalRepack,
    GeometricRepack,
    Gc,
    CommitGraph,
    PackRefs,
    ReflogExpire,
    WorktreePrune,
    RerereGc,
}

/// All tasks in the order a run without `--task` handles them.
pub const ALL: [Task; 10] = [
    Task::Prefetch,
    Task::LooseObjects,
    Task::IncrementalRepack,
    Task::GeometricRepack,
    Task::Gc,
    Task::CommitGraph,
    Task::PackRefs,
    Task::ReflogExpire,
    Task::WorktreePrune,
    Task::RerereGc,
];

impl Task {
    /// The name of the task (`--task=<name>`, `maintenance.<name>.*`).
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Task::Prefetch => "prefetch",
            Task::LooseObjects => "loose-objects",
            Task::IncrementalRepack => "incremental-repack",
            Task::GeometricRepack => "geometric-repack",
            Task::Gc => "gc",
            Task::CommitGraph => "commit-graph",
            Task::PackRefs => "pack-refs",
            Task::ReflogExpire => "reflog-expire",
            Task::WorktreePrune => "worktree-prune",
            Task::RerereGc => "rerere-gc",
        }
    }

    /// The task named `name`.
    #[must_use]
    pub fn from_name(name: &str) -> Option<Task> {
        ALL.into_iter().find(|t| t.name() == name)
    }

    /// Whether the task has a part that runs before a detached run
    /// goes to the background (`gc`, `pack-refs`, `reflog-expire`).
    #[must_use]
    pub fn has_foreground(self) -> bool {
        matches!(self, Task::Gc | Task::PackRefs | Task::ReflogExpire)
    }

    /// Whether the task has a part that runs after that.
    #[must_use]
    pub fn has_background(self) -> bool {
        !matches!(self, Task::PackRefs | Task::ReflogExpire)
    }
}

/// `--schedule=<frequency>`; a later frequency includes the earlier ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
#[allow(missing_docs)]
pub enum Schedule {
    Hourly,
    Daily,
    Weekly,
}

impl Schedule {
    /// The frequency named `s`.
    #[must_use]
    pub fn parse(s: &str) -> Option<Schedule> {
        match s {
            "hourly" => Some(Schedule::Hourly),
            "daily" => Some(Schedule::Daily),
            "weekly" => Some(Schedule::Weekly),
            _ => None,
        }
    }

    /// The name of the frequency.
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Schedule::Hourly => "hourly",
            Schedule::Daily => "daily",
            Schedule::Weekly => "weekly",
        }
    }

    /// Every frequency, the most frequent first.
    pub const ALL: [Schedule; 3] = [Schedule::Hourly, Schedule::Daily, Schedule::Weekly];
}

/// `maintenance.strategy`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(missing_docs)]
pub enum Strategy {
    Unset,
    Gc,
    Geometric,
    Incremental,
}

/// `maintenance.strategy` of `config`.
///
/// # Errors
/// An unknown strategy (git's message).
pub fn strategy(config: &ConfigSet) -> Result<Strategy, String> {
    let Some(v) = config.get("maintenance.strategy") else {
        return Ok(Strategy::Unset);
    };
    let v = v
        .value
        .as_ref()
        .map(|v| v.to_str_lossy().into_owned())
        .unwrap_or_default();
    match v.as_str() {
        "gc" => Ok(Strategy::Gc),
        "geometric" => Ok(Strategy::Geometric),
        "incremental" => Ok(Strategy::Incremental),
        other => Err(msg::unknown_strategy(other)),
    }
}

/// Whether `strategy` runs `task` without `--schedule`.
#[must_use]
pub fn strategy_manual(strategy: Strategy, task: Task) -> bool {
    match strategy {
        Strategy::Gc | Strategy::Incremental => task == Task::Gc,
        Strategy::Unset | Strategy::Geometric => matches!(
            task,
            Task::PackRefs
                | Task::ReflogExpire
                | Task::GeometricRepack
                | Task::CommitGraph
                | Task::WorktreePrune
                | Task::RerereGc
        ),
    }
}

/// The frequency `strategy` gives `task` for scheduled runs.
#[must_use]
pub fn strategy_schedule(strategy: Strategy, task: Task) -> Option<Schedule> {
    use Schedule::*;
    match strategy {
        Strategy::Unset => None,
        Strategy::Gc => (task == Task::Gc).then_some(Daily),
        Strategy::Geometric => match task {
            Task::CommitGraph => Some(Hourly),
            Task::PackRefs | Task::GeometricRepack => Some(Daily),
            Task::ReflogExpire | Task::WorktreePrune | Task::RerereGc => Some(Weekly),
            _ => None,
        },
        Strategy::Incremental => match task {
            Task::Prefetch | Task::CommitGraph => Some(Hourly),
            Task::LooseObjects | Task::IncrementalRepack => Some(Daily),
            Task::PackRefs => Some(Weekly),
            _ => None,
        },
    }
}

/// The tasks a run considers: `--task` in the given order, else the
/// enabled ones (for the given frequency).
///
/// ```
/// use rgit_porcelain::maintenance::auto::{select, Task};
/// let config = rgit_config::ConfigSet::new();
/// // No strategy: the `geometric` set.
/// assert!(select(&config, &[], None).unwrap().contains(&Task::GeometricRepack));
/// ```
///
/// # Errors
/// An unknown strategy or a setting that does not parse.
pub fn select(
    config: &ConfigSet,
    explicit: &[Task],
    schedule: Option<Schedule>,
) -> Result<Vec<Task>, String> {
    let strategy = strategy(config)?;
    if !explicit.is_empty() {
        return Ok(explicit.to_vec());
    }
    let mut out = Vec::new();
    for task in ALL {
        let enabled = config_bool(config, &format!("maintenance.{}.enabled", task.name()))?;
        let include = match schedule {
            None => enabled.unwrap_or_else(|| strategy_manual(strategy, task)),
            Some(freq) => {
                let default = strategy_schedule(strategy, task);
                let configured =
                    config_string(config, &format!("maintenance.{}.schedule", task.name()));
                let sched = match configured {
                    Some(v) => Schedule::parse(&v),
                    None => default,
                };
                enabled.unwrap_or(default.is_some()) && sched.is_some_and(|s| s <= freq)
            }
        };
        if include {
            out.push(task);
        }
    }
    Ok(out)
}

/// `core.multiPackIndex` (default on).
#[must_use]
pub fn multi_pack_index_enabled(config: &ConfigSet) -> bool {
    config_bool(config, "core.multipackindex")
        .ok()
        .flatten()
        .unwrap_or(true)
}

/// `maintenance.geometric-repack.splitFactor` (default 2).
#[must_use]
pub fn split_factor(config: &ConfigSet) -> i64 {
    config_int(config, "maintenance.geometric-repack.splitfactor")
        .ok()
        .flatten()
        .filter(|f| *f > 0)
        .unwrap_or(2)
}

fn auto_limit(config: &ConfigSet, task: Task, default: i64) -> Result<Option<i64>, String> {
    let n = config_int(config, &format!("maintenance.{}.auto", task.name()))?.unwrap_or(default);
    Ok((n != 0).then_some(n))
}

/// Whether `task` should run with `--auto` (git-maintenance(1), the
/// `maintenance.<task>.auto` thresholds).
///
/// ```no_run
/// # fn demo(probe: &rgit_porcelain::maintenance::auto::Probe<'_>) {
/// use rgit_porcelain::maintenance::auto::{condition, Task};
/// if condition(probe, Task::Gc).unwrap_or(false) {
///     println!("gc --auto would run");
/// }
/// # }
/// ```
///
/// # Errors
/// A setting that does not parse.
pub fn condition<'c>(probe: &Probe<'c>, task: Task) -> Result<bool, ConditionError<'c>> {
    let repo = probe.repo;
    let config = &repo.config;
    let objects = probe.objects;
    let at_least = |limit: Option<i64>, count: &dyn Fn(u64) -> u64| match limit {
        None => false,
        Some(n) if n < 0 => true,
        Some(n) => count(n as u64) >= n as u64,
    };
    Ok(match task {
        // No condition makes prefetching worthwhile.
        Task::Prefetch => false,
        Task::LooseObjects => {
            let limit = auto_limit(config, task, 100)?;
            at_least(limit, &|n| count_loose(objects, repo.hash, n))
        }
        Task::IncrementalRepack => {
            if !multi_pack_index_enabled(config) {
                return Ok(false);
            }
            let limit = auto_limit(config, task, 10)?;
            at_least(limit, &|_| packs_outside_midx(objects))
        }
        Task::GeometricRepack => match auto_limit(config, task, 6700)? {
            None => false,
            Some(n) if n < 0 => true,
            Some(n) => {
                super::geometric::geometry(&(probe.local_packs)(), split_factor(config) as u64)
                    .needs_merge
                    || loose_in_17(objects, repo.hash) > (n + 255) / 256
            }
        },
        Task::Gc => {
            let gc_auto = config_int(config, "gc.auto")?.unwrap_or(6700);
            if gc_auto <= 0 {
                return Ok(false);
            }
            let limit = config_int(config, "gc.autopacklimit")?.unwrap_or(50);
            (limit > 0 && super::gc::count_packs(objects) > limit)
                || super::gc::too_many_loose(objects, gc_auto, repo.hash)
        }
        Task::CommitGraph => {
            if config_bool(config, "core.commitgraph")? == Some(false) {
                return Ok(false);
            }
            let limit = auto_limit(config, task, 100)?;
            at_least(limit, &|n| commits_outside_graph(probe, n))
        }
        Task::PackRefs => match repo.setup.format.ref_storage {
            rgit_repo::RefStorage::Reftable => crate::ref_update::ref_store(
                &repo.setup,
                config,
                rgit_refs::reftable::stack::ReftableOptions::default(),
            )
            .is_ok_and(|s| s.needs_compaction()),
            _ => super::pack_refs::needs_packing(&repo.setup.absolute_common_dir()),
        },
        Task::ReflogExpire => {
            let limit = auto_limit(config, task, 100)?;
            match limit {
                None => false,
                Some(n) if n < 0 => true,
                Some(n) => {
                    let settings = crate::reflog::Config::load(
                        config,
                        crate::reflog::Explicit::default(),
                        probe.date,
                    )
                    .map_err(ConditionError::Reflog)?;
                    crate::reflog::expired_head_entries(repo, &settings) as i64 >= n
                }
            }
        }
        Task::WorktreePrune => {
            let limit = auto_limit(config, task, 1)?;
            at_least(limit, &|_| prunable_worktrees(probe))
        }
        Task::RerereGc => {
            let limit = auto_limit(config, task, 512)?;
            at_least(limit, &|_| stale_rerere_estimate(probe))
        }
    })
}

/// Loose objects, counting stops at `limit`.
fn count_loose(objects: &Path, hash: HashKind, limit: u64) -> u64 {
    let mut n = 0;
    for fan in 0..=255u8 {
        n += super::store::fan_entries(objects, fan, hash)
            .iter()
            .filter(|e| e.id.is_some())
            .count() as u64;
        if n >= limit {
            break;
        }
    }
    n
}

fn loose_in_17(objects: &Path, hash: HashKind) -> i64 {
    super::store::fan_entries(objects, 0x17, hash)
        .iter()
        .filter(|e| e.id.is_some())
        .count() as i64
}

/// Local packs the multi-pack-index does not list.
fn packs_outside_midx(objects: &Path) -> u64 {
    let pack_dir = objects.join("pack");
    let listed = midx_pack_names(&pack_dir);
    std::fs::read_dir(&pack_dir)
        .map(|rd| {
            rd.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.ends_with(".idx") && n.starts_with("pack-"))
                .filter(|n| !listed.contains(n))
                .count() as u64
        })
        .unwrap_or(0)
}

/// The pack index names (`pack-<hash>.idx`) listed by `multi-pack-index`
/// and by the layers of `multi-pack-index.d` (gitformat-pack(5), chunk
/// `PNAM`).
fn midx_pack_names(pack_dir: &Path) -> HashSet<String> {
    let mut files = vec![pack_dir.join("multi-pack-index")];
    let chain_dir = pack_dir.join("multi-pack-index.d");
    if let Ok(chain) = std::fs::read_to_string(chain_dir.join("multi-pack-index-chain")) {
        for line in chain.lines().filter(|l| !l.is_empty()) {
            files.push(chain_dir.join(format!("multi-pack-index-{line}.midx")));
        }
    }
    let mut out = HashSet::new();
    for f in files {
        let Ok(data) = std::fs::read(&f) else {
            continue;
        };
        if let Some(pnam) = chunk(&data, b"MIDX", b"PNAM") {
            for name in pnam.split(|&b| b == 0).filter(|n| !n.is_empty()) {
                let name = String::from_utf8_lossy(name).into_owned();
                let name = match name.strip_suffix(".pack") {
                    Some(base) => format!("{base}.idx"),
                    None => name,
                };
                out.insert(name);
            }
        }
    }
    out
}

/// The contents of chunk `id` of a chunked file whose header starts with
/// `magic` and has the chunk count at byte 6: 8 bytes for a commit-graph,
/// 12 for a multi-pack-index (gitformat-commit-graph(5), gitformat-pack(5)).
fn chunk<'a>(data: &'a [u8], magic: &[u8; 4], id: &[u8; 4]) -> Option<&'a [u8]> {
    let table = if magic == b"MIDX" { 12 } else { 8 };
    if data.len() < table || &data[..4] != magic {
        return None;
    }
    let count = data[6] as usize;
    let entry = |i: usize| -> Option<(&[u8], u64)> {
        let at = table + i * 12;
        let e = data.get(at..at + 12)?;
        Some((&e[..4], u64::from_be_bytes(e[4..12].try_into().ok()?)))
    };
    for i in 0..count {
        let (cid, start) = entry(i)?;
        let (_, end) = entry(i + 1)?;
        if cid == id {
            return data.get(start as usize..end as usize);
        }
    }
    None
}

/// The commits listed by the commit-graph (single file and split chain).
fn graph_commits(objects: &Path, hash: HashKind) -> HashSet<ObjectId> {
    let info = objects.join("info");
    let mut files = vec![info.join("commit-graph")];
    let dir = info.join("commit-graphs");
    if let Ok(chain) = std::fs::read_to_string(dir.join("commit-graph-chain")) {
        for line in chain.lines().filter(|l| !l.is_empty()) {
            files.push(dir.join(format!("graph-{line}.graph")));
        }
    }
    let len = hash.byte_len();
    let mut out = HashSet::new();
    for f in files {
        let Ok(data) = std::fs::read(&f) else {
            continue;
        };
        if let Some(oids) = chunk(&data, b"CGPH", b"OIDL") {
            for raw in oids.chunks_exact(len) {
                if let Ok(id) = ObjectId::from_bytes(hash, raw) {
                    out.insert(id);
                }
            }
        }
    }
    out
}

/// Commits reachable from the references (and `HEAD`) that the
/// commit-graph does not contain; counting stops at `limit`.
fn commits_outside_graph(probe: &Probe<'_>, limit: u64) -> u64 {
    let repo = probe.repo;
    let graph = graph_commits(probe.objects, repo.hash);
    let Ok(roots) = super::reach::roots(probe.sources, &repo.odb) else {
        return 0;
    };
    let mut seen: HashSet<ObjectId> = HashSet::new();
    let mut stack: Vec<ObjectId> = Vec::new();
    for (_, id) in roots.refs {
        let mut id = id;
        // Peel tags.
        loop {
            match repo.odb.read(&id) {
                Ok(Some(o)) if o.kind == rgit_object::ObjectKind::Tag => {
                    match rgit_object::Tag::parse(repo.hash, &o.data).and_then(|t| t.object()) {
                        Ok(target) => id = target,
                        Err(_) => break,
                    }
                }
                Ok(Some(o)) if o.kind == rgit_object::ObjectKind::Commit => {
                    stack.push(id);
                    break;
                }
                _ => break,
            }
        }
    }
    let mut n = 0;
    while let Some(id) = stack.pop() {
        if !seen.insert(id) || graph.contains(&id) {
            continue;
        }
        let Ok(Some(o)) = repo.odb.read(&id) else {
            continue;
        };
        if o.kind != rgit_object::ObjectKind::Commit {
            continue;
        }
        n += 1;
        if n >= limit {
            break;
        }
        if let Ok(c) = rgit_object::Commit::parse(repo.hash, &o.data) {
            if let Ok(parents) = c.parents() {
                stack.extend(parents);
            }
        }
    }
    n
}

/// Linked worktrees `worktree prune` would remove.
fn prunable_worktrees(probe: &Probe<'_>) -> u64 {
    let repo = probe.repo;
    let expire = config_string(&repo.config, "gc.worktreepruneexpire")
        .unwrap_or_else(|| "3.months.ago".into());
    if expire == "never" {
        return 0;
    }
    let Ok(secs) = rgit_date::parse_expiry_date(&expire, probe.date) else {
        return 0;
    };
    // `now` and the like are beyond any timestamp: everything is old enough.
    let cutoff = SystemTime::UNIX_EPOCH
        .checked_add(std::time::Duration::from_secs(secs))
        .unwrap_or_else(|| SystemTime::now() + std::time::Duration::from_secs(86400));
    let common = repo.setup.absolute_common_dir();
    crate::worktrees::linked_ids(&common)
        .into_iter()
        .filter(|id| {
            crate::worktrees::prune_reason(
                &rgit_fs::path::join(rgit_fs::path::join(&common, "worktrees"), id),
                Some(cutoff),
            )
            .is_some()
        })
        .count() as u64
}

/// git's estimate of the stale `rr-cache` entries: the stale ones whose
/// name starts with `17`, times 256. Resolved entries (with a
/// `postimage`) go stale after `gc.rerereResolved` (60 days), unresolved
/// ones after `gc.rerereUnresolved` (15 days).
fn stale_rerere_estimate(probe: &Probe<'_>) -> u64 {
    let repo = probe.repo;
    let dir = repo.setup.absolute_common_dir().join("rr-cache");
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return 0;
    };
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs());
    let cutoff = |key: &str, days: u64| -> u64 {
        let date = probe.date;
        match config_string(&repo.config, key) {
            Some(v) => match v.parse::<u64>() {
                Ok(d) => now.saturating_sub(d * 86400),
                Err(_) => rgit_date::parse_expiry_date(&v, date).unwrap_or(0),
            },
            None => now.saturating_sub(days * 86400),
        }
    };
    let resolved = cutoff("gc.rerereresolved", 60);
    let unresolved = cutoff("gc.rerereunresolved", 15);
    let mtime = |p: &Path| {
        std::fs::metadata(p)
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|d| d.as_secs())
    };
    let mut stale = 0;
    for e in rd.flatten() {
        if !e.file_name().to_string_lossy().starts_with("17") {
            continue;
        }
        let entry = e.path();
        let post = mtime(&entry.join("postimage"));
        let is_stale = match post {
            Some(t) => t < resolved,
            None => mtime(&entry.join("preimage")).is_some_and(|t| t < unresolved),
        };
        if is_stale {
            stale += 1;
        }
    }
    stale * 256
}
