// SPDX-License-Identifier: MIT
//! The decisions of `git gc` (Documentation/git-gc.adoc,
//! Documentation/config/gc.adoc): its settings ([`Settings`]), whether an
//! automatic run has work ([`too_many_loose`], [`count_packs`]), the
//! repack it runs ([`repack_plan`]) and the `gc.pid` lock that keeps two
//! runs apart ([`PidLock`]).
//!
//! The command line runs the steps as child processes, like git; the
//! facade `rgit-lib` runs them in its own process.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use rgit_config::{ConfigSet, Entry};
use rgit_date::DateContext;
use rgit_hash::HashKind;
use rgit_odb::ObjectDatabase;

use super::store;

/// The `gc.*` settings a run needs.
#[derive(Debug, Clone)]
pub struct Settings {
    /// `gc.pruneExpire` (default `2.weeks.ago`); `None` when the caller
    /// gives the expiry itself.
    pub prune_expire: Option<String>,
    /// `gc.worktreePruneExpire` (default `3.months.ago`).
    pub worktree_prune_expire: String,
    /// `gc.logExpiry` (default `1.day`).
    pub log_expiry: String,
    /// `gc.auto` (default 6700).
    pub auto: i64,
    /// `gc.autoPackLimit` (default 50).
    pub auto_pack_limit: i64,
    /// `gc.autoDetach` (default true).
    pub auto_detach: bool,
    /// `gc.packRefs` (default true; `notbare` packs only in a repository
    /// with a work tree).
    pub pack_refs: bool,
    /// The reflogs expire (not both `gc.reflogExpire` and
    /// `gc.reflogExpireUnreachable` are `never`).
    pub reflog_expire: bool,
    /// `gc.aggressiveDepth` (default 50).
    pub aggressive_depth: i64,
    /// `gc.aggressiveWindow` (default 250).
    pub aggressive_window: i64,
    /// `gc.cruftPacks` (default true).
    pub cruft_packs: bool,
    /// `gc.maxCruftSize` (unset or not positive: no limit).
    pub max_cruft_size: Option<u64>,
    /// `gc.bigPackThreshold` (0: none).
    pub big_pack_threshold: i64,
    /// `gc.repackFilter`.
    pub repack_filter: Option<String>,
    /// `gc.repackFilterTo`.
    pub repack_filter_to: Option<String>,
    /// `gc.writeCommitGraph` (default true).
    pub write_commit_graph: bool,
}

/// An expiry setting that does not parse: git reports `error: <message>`
/// and a fatal line naming the entry.
#[derive(Debug)]
pub struct BadExpiry<'a> {
    /// The configuration entry.
    pub entry: &'a Entry,
    /// `Invalid <key>: '<value>'`.
    pub message: String,
}

/// An expiry setting, checked like git.
fn expiry<'c>(
    config: &'c ConfigSet,
    key: &str,
    default: &str,
    date: &DateContext,
) -> Result<String, BadExpiry<'c>> {
    let Some(entry) = config.get(key) else {
        return Ok(default.to_string());
    };
    let value = entry.string().map(|s| s.to_string()).unwrap_or_default();
    if rgit_date::parse_expiry_date(&value, date).is_err() {
        return Err(BadExpiry {
            entry,
            message: super::messages::invalid_config(key, &value),
        });
    }
    Ok(value)
}

impl Settings {
    /// Read the settings of `config` for a repository that is `bare` or
    /// not. `gc.pruneExpire` is read (and checked) only unless
    /// `prune_given`; the expiries are checked in git's order.
    ///
    /// # Errors
    /// The first expiry setting that does not parse.
    pub fn read<'c>(
        config: &'c ConfigSet,
        bare: bool,
        prune_given: bool,
        date: &DateContext,
    ) -> Result<Settings, BadExpiry<'c>> {
        let prune_expire = if prune_given {
            None
        } else {
            Some(expiry(config, "gc.pruneexpire", "2.weeks.ago", date)?)
        };
        let worktree_prune_expire = expiry(config, "gc.worktreepruneexpire", "3.months.ago", date)?;
        let log_expiry = expiry(config, "gc.logexpiry", "1.day", date)?;
        let int = |key: &str, default: i64| config.int(key).ok().flatten().unwrap_or(default);
        let flag = |key: &str, default: bool| config.bool(key).ok().flatten().unwrap_or(default);
        let pack_refs = match config.string("gc.packrefs").ok().flatten() {
            Some(v) if v == "notbare" => !bare,
            _ => flag("gc.packrefs", true),
        };
        let never = |key: &str| {
            config
                .string(key)
                .ok()
                .flatten()
                .is_some_and(|v| v == "never")
        };
        let string = |key: &str| config.string(key).ok().flatten().map(|v| v.to_string());
        Ok(Settings {
            prune_expire,
            worktree_prune_expire,
            log_expiry,
            auto: int("gc.auto", 6700),
            auto_pack_limit: int("gc.autopacklimit", 50),
            auto_detach: flag("gc.autodetach", true),
            pack_refs,
            reflog_expire: !(never("gc.reflogexpire") && never("gc.reflogexpireunreachable")),
            aggressive_depth: int("gc.aggressivedepth", 50),
            aggressive_window: int("gc.aggressivewindow", 250),
            cruft_packs: flag("gc.cruftpacks", true),
            max_cruft_size: config
                .int64("gc.maxcruftsize")
                .ok()
                .flatten()
                .filter(|&v| v > 0)
                .map(|v| v as u64),
            big_pack_threshold: int("gc.bigpackthreshold", 0),
            repack_filter: string("gc.repackfilter"),
            repack_filter_to: string("gc.repackfilterto"),
            write_commit_graph: flag("gc.writecommitgraph", true),
        })
    }
}

/// Local packs without a `.keep` file in the object directory `objects`.
pub fn count_packs(objects: &Path) -> i64 {
    let Ok(rd) = std::fs::read_dir(objects.join("pack")) else {
        return 0;
    };
    rd.flatten()
        .filter_map(|e| e.file_name().into_string().ok())
        .filter_map(|n| n.strip_suffix(".idx").map(str::to_string))
        .filter(|base| {
            let dir = objects.join("pack");
            dir.join(format!("{base}.pack")).exists() && !dir.join(format!("{base}.keep")).exists()
        })
        .count() as i64
}

/// git's estimate: more than `(gc.auto + 255) / 256` loose objects in
/// `objects/17`.
pub fn too_many_loose(objects: &Path, gc_auto: i64, hash: HashKind) -> bool {
    let limit = (gc_auto + 255) / 256;
    let n = store::fan_entries(objects, 0x17, hash)
        .iter()
        .filter(|e| e.id.is_some())
        .count() as i64;
    n > limit
}

/// What happens to the unreachable objects in a full repack.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unreachable {
    /// They go (`-a`, for `--prune=now` without cruft packs).
    Delete,
    /// They go into a cruft pack (`--cruft`).
    Cruft {
        /// `--cruft-expiration`.
        expiration: Option<String>,
        /// `--max-cruft-size`.
        max_size: Option<u64>,
        /// `--expire-to`.
        expire_to: Option<String>,
    },
    /// They are written as loose objects (`-A`), dropping those older than
    /// the date (`--unpack-unreachable`).
    Loosen(Option<String>),
}

/// The repack a gc runs (`repack -d -l` and these).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepackPlan {
    /// `--aggressive`: `-f --depth=<n> --window=<n>`.
    pub aggressive: Option<(i64, i64)>,
    /// `-q`.
    pub quiet: bool,
    /// A full repack: what happens to the unreachable objects; `None`
    /// for the incremental repack of an automatic run
    /// (`--no-write-bitmap-index`).
    pub full: Option<Unreachable>,
    /// Packs left alone (`--keep-pack`): the largest one, or those at
    /// least `gc.bigPackThreshold` large.
    pub keep_packs: Vec<String>,
    /// `--filter` (`gc.repackFilter`).
    pub filter: Option<String>,
    /// `--filter-to` (`gc.repackFilterTo`).
    pub filter_to: Option<String>,
}

impl RepackPlan {
    /// The arguments of `git repack` for the plan, in git's order.
    pub fn args(&self) -> Vec<String> {
        let mut out: Vec<String> = vec!["repack".into(), "-d".into(), "-l".into()];
        if let Some((depth, window)) = self.aggressive {
            out.push("-f".into());
            out.push(format!("--depth={depth}"));
            out.push(format!("--window={window}"));
        }
        if self.quiet {
            out.push("-q".into());
        }
        let Some(full) = &self.full else {
            out.push("--no-write-bitmap-index".into());
            return out;
        };
        match full {
            Unreachable::Delete => out.push("-a".into()),
            Unreachable::Cruft {
                expiration,
                max_size,
                expire_to,
            } => {
                out.push("--cruft".into());
                if let Some(e) = expiration {
                    out.push(format!("--cruft-expiration={e}"));
                }
                if let Some(n) = max_size {
                    out.push(format!("--max-cruft-size={n}"));
                }
                if let Some(dir) = expire_to {
                    out.push(format!("--expire-to={dir}"));
                }
            }
            Unreachable::Loosen(Some(e)) => {
                out.push("-A".into());
                out.push(format!("--unpack-unreachable={e}"));
            }
            Unreachable::Loosen(None) => out.push("-A".into()),
        }
        for p in &self.keep_packs {
            out.push(format!("--keep-pack={p}"));
        }
        if let Some(v) = &self.filter {
            out.push(format!("--filter={v}"));
        }
        if let Some(v) = &self.filter_to {
            out.push(format!("--filter-to={v}"));
        }
        out
    }
}

/// What the caller of [`repack_plan`] asked for.
#[derive(Debug, Clone, Copy, Default)]
pub struct PlanOptions<'a> {
    /// The expiry of unreachable objects (`--prune`, else
    /// `gc.pruneExpire`); `None` for `--no-prune`.
    pub prune_expire: Option<&'a str>,
    /// `--aggressive`.
    pub aggressive: bool,
    /// `--quiet`.
    pub quiet: bool,
    /// A full repack (else the incremental one of an automatic run).
    pub full: bool,
    /// `--[no-]cruft`; `None`: `gc.cruftPacks`.
    pub cruft: Option<bool>,
    /// `--max-cruft-size`; `None`: `gc.maxCruftSize`.
    pub max_cruft_size: Option<u64>,
    /// `--expire-to`.
    pub expire_to: Option<&'a str>,
    /// `--keep-largest-pack`.
    pub keep_largest_pack: bool,
}

/// The repack of a gc run with `settings` on the packs of `odb`.
pub fn repack_plan(
    settings: &Settings,
    options: &PlanOptions<'_>,
    odb: &ObjectDatabase,
) -> RepackPlan {
    let mut plan = RepackPlan {
        aggressive: options
            .aggressive
            .then_some((settings.aggressive_depth, settings.aggressive_window)),
        quiet: options.quiet,
        full: None,
        keep_packs: Vec::new(),
        filter: None,
        filter_to: None,
    };
    if !options.full {
        return plan;
    }
    let cruft = options.cruft.unwrap_or(settings.cruft_packs);
    plan.full = Some(match options.prune_expire {
        Some("now") if !cruft => Unreachable::Delete,
        e if cruft => Unreachable::Cruft {
            expiration: e.map(str::to_string),
            max_size: options.max_cruft_size.or(settings.max_cruft_size),
            expire_to: options.expire_to.map(str::to_string),
        },
        e => Unreachable::Loosen(e.map(str::to_string)),
    });
    let packs = store::local_packs(odb, &[]);
    let size = |p: &store::LocalPack| std::fs::metadata(p.pack.path()).map_or(0, |m| m.len());
    // Cruft packs are never "the largest pack" (git-gc(1)).
    let candidate = |p: &&store::LocalPack| !p.keep && !p.pack.is_cruft();
    if options.keep_largest_pack {
        if let Some(p) = packs.iter().filter(candidate).max_by_key(|p| size(p)) {
            plan.keep_packs.push(p.file_name.clone());
        }
    } else if settings.big_pack_threshold > 0 {
        for p in packs
            .iter()
            .filter(candidate)
            .filter(|p| size(p) >= settings.big_pack_threshold as u64)
        {
            plan.keep_packs.push(p.file_name.clone());
        }
    }
    plan.filter.clone_from(&settings.repack_filter);
    plan.filter_to.clone_from(&settings.repack_filter_to);
    plan
}

/// `gc.pid`: `<pid> <hostname>` of the running gc, removed when it ends.
#[derive(Debug)]
pub struct PidLock {
    path: PathBuf,
}

/// Why `gc.pid` could not be taken.
#[derive(Debug)]
pub enum PidError {
    /// `gc.pid.lock` could not be created.
    Lock(rgit_fs::LockError),
    /// Writing it failed.
    Io(std::io::Error),
}

impl std::fmt::Display for PidError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PidError::Lock(e) => e.fmt(f),
            PidError::Io(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for PidError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            PidError::Lock(e) => Some(e),
            PidError::Io(e) => Some(e),
        }
    }
}

impl From<std::io::Error> for PidError {
    fn from(e: std::io::Error) -> Self {
        PidError::Io(e)
    }
}

/// Another gc holds `gc.pid`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Running {
    /// Its host.
    pub host: String,
    /// Its process id.
    pub pid: u32,
}

impl PidLock {
    /// Take the lock in the common directory `common`. Unless `force`, a
    /// lock younger than 12 hours of a process that still runs (or of
    /// another host, which cannot be checked) is respected.
    ///
    /// # Errors
    /// The lock file cannot be written (outer error), or another gc runs
    /// (inner error).
    pub fn take(
        common: &Path,
        force: bool,
        shared: rgit_fs::SharedRepository,
    ) -> Result<Result<PidLock, Running>, PidError> {
        let path = common.join("gc.pid");
        let host = rgit_ident::system::hostname();
        if !force && let Ok(meta) = std::fs::metadata(&path) {
            let fresh = meta
                .modified()
                .ok()
                .and_then(|m| SystemTime::now().duration_since(m).ok())
                .is_some_and(|age| age < Duration::from_secs(12 * 3600));
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            let mut parts = text.split_whitespace();
            let pid = parts.next().and_then(|p| p.parse::<u32>().ok());
            let owner = parts.next().unwrap_or("");
            if let Some(pid) = pid {
                // A gc on another host cannot be checked: assume it runs.
                let running = owner != host
                    || (pid != std::process::id() && rgit_fs::process_alive(u64::from(pid)));
                if fresh && running {
                    return Ok(Err(Running {
                        host: owner.to_string(),
                        pid,
                    }));
                }
            }
        }
        // `gc.pid.lock` is a lock file like any other (git takes it with
        // `core.sharedRepository` applied).
        let mut lock = rgit_fs::LockFile::acquire(&path, &rgit_fs::LockOptions::new(shared))
            .map_err(PidError::Lock)?;
        std::io::Write::write_all(
            lock.file_mut(),
            format!("{} {host}", std::process::id()).as_bytes(),
        )?;
        lock.commit()?;
        Ok(Ok(PidLock { path }))
    }
}

impl Drop for PidLock {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.path);
    }
}

/// The cut-offs of `git rerere gc` (seconds since the epoch, before
/// `now`): `gc.rerereResolved` (default 60 days) and
/// `gc.rerereUnresolved` (15 days), each a number of days or a date.
///
/// ```
/// let config = rgit_config::ConfigSet::new();
/// let date = rgit_date::DateContext::utc(100 * 86400);
/// let (resolved, unresolved) =
///     rgit_porcelain::maintenance::gc::rerere_cutoffs(&config, 100 * 86400, &date).unwrap();
/// assert_eq!((resolved, unresolved), (40 * 86400, 85 * 86400));
/// ```
///
/// # Errors
/// `Invalid <key>: '<value>'` for a value that is neither.
pub fn rerere_cutoffs(
    config: &ConfigSet,
    now: u64,
    date: &DateContext,
) -> Result<(u64, u64), String> {
    let cutoff = |key: &str, days: u64| -> Result<u64, String> {
        let value = config
            .string(key)
            .map_err(|e| e.to_string())?
            .map(|v| v.to_string());
        let Some(v) = value else {
            return Ok(now.saturating_sub(days * 86400));
        };
        if let Ok(n) = v.trim().parse::<i64>() {
            let secs = n.saturating_mul(86400);
            return Ok(if secs >= 0 {
                now.saturating_sub(secs.unsigned_abs())
            } else {
                now.saturating_add(secs.unsigned_abs())
            });
        }
        rgit_date::parse_expiry_date(&v, date).map_err(|_| format!("Invalid {key}: '{v}'"))
    };
    Ok((
        cutoff("gc.rerereresolved", 60)?,
        cutoff("gc.rerereunresolved", 15)?,
    ))
}

/// `git rerere gc` on the `rr-cache` of the common directory `common`
/// with the cut-offs of [`rerere_cutoffs`].
///
/// ```no_run
/// let config = rgit_config::ConfigSet::new();
/// let date = rgit_date::DateContext::utc(1_700_000_000);
/// rgit_porcelain::maintenance::gc::rerere_gc(
///     std::path::Path::new("/srv/repo/.git"),
///     &config,
///     rgit_hash::HashKind::Sha1,
///     1_700_000_000,
///     &date,
/// )
/// .unwrap();
/// ```
///
/// # Errors
/// The error of [`rerere_cutoffs`].
pub fn rerere_gc(
    common: &Path,
    config: &ConfigSet,
    hash: HashKind,
    now: u64,
    date: &DateContext,
) -> Result<(), String> {
    let (resolved, unresolved) = rerere_cutoffs(config, now, date)?;
    let cache = rgit_rerere::Cache::new(common.join("rr-cache"));
    rgit_rerere::gc(&cache, hash, resolved, unresolved);
    Ok(())
}
