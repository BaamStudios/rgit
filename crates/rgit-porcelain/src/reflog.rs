// SPDX-License-Identifier: MIT
//! Pruning reflogs: `git reflog expire` and `git reflog delete`
//! (Documentation/git-reflog.adoc, `gc.reflogExpire*` in
//! Documentation/config/gc.adoc), shared by the command, automatic
//! maintenance and the library (#728). Reading reflogs is
//! [`rgit_refs::reflog::FilesReflog`].
//!
//! An entry is pruned when it is older than the `expire` limit, or older
//! than the `expire-unreachable` limit and not reachable from the current
//! value of its reference. Behaviour of git v2.56.1 the documentation does
//! not spell out (determined with the reference binary):
//!
//! - Without options or configuration, entries older than 30 days are
//!   pruned, reachable or not, and the unreachable limit is 90 days.
//! - An entry is unreachable when its old or its new commit is not
//!   reachable from the reference; for `HEAD` from any reference. The
//!   entries are judged in order, with `--rewrite` after the old value
//!   was replaced.
//! - The first `gc.<pattern>.*` (in configuration order) whose pattern
//!   matches decides both limits, an unset one being `never`; the plain
//!   `gc.reflogExpire*` and the defaults do not mix in.
//! - `refs/stash` is pruned only by `--expire`, `--expire-unreachable` and
//!   `gc.<pattern>.reflogExpire*` settings matching it, never by the plain
//!   `gc.reflogExpire*` or the defaults.
//! - `--dry-run --verbose` says "would prune" for the logs of `--all`,
//!   "prune" for the ones named on the command line.
//! - The log is rewritten only when an entry goes; a log whose entries all
//!   go stays as an empty file.
//!
//! Nothing here prints: `--verbose` lines go to a callback, and moving
//! the reference for `--updateref` is left to the caller ([`Pruned`]).

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use bstr::ByteSlice;
use rgit_config::{ConfigSet, Entry as ConfigEntry};
use rgit_date::DateContext;
use rgit_hash::{HashKind, ObjectId};
use rgit_object::Object;
use rgit_pathspec::wildmatch::{WildmatchFlags, wildmatch};
use rgit_refs::files::FilesStore;
use rgit_refs::name::is_per_worktree;
use rgit_refs::reflog::{Entry, FilesReflog};
use rgit_refs::{RefStore, Target};

use crate::Repo;
use crate::messages::reflog as msg;

const DAY: u64 = 24 * 60 * 60;
const STASH: &str = "refs/stash";

/// The limits for one reflog as timestamps: entries older than the value
/// qualify. `0` prunes nothing (`never`), `u64::MAX` everything (`now`,
/// `all`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Cutoffs {
    /// Entries older than this go.
    pub total: u64,
    /// Unreachable entries older than this go.
    pub unreachable: u64,
}

/// The settings of one `gc.<pattern>.*`; an unset limit is `never`.
#[derive(Debug, Clone)]
struct Pattern {
    pattern: Vec<u8>,
    total: Option<u64>,
    unreachable: Option<u64>,
}

/// Limits given on the command line (`--expire`, `--expire-unreachable`);
/// they win over the configuration for every reference.
#[derive(Clone, Copy, Debug, Default)]
pub struct Explicit {
    /// `--expire`.
    pub total: Option<u64>,
    /// `--expire-unreachable`.
    pub unreachable: Option<u64>,
}

/// A `gc.*reflogExpire*` value that is not a timestamp: git prints
/// `error: <message>` and dies naming the entry.
#[derive(Debug)]
pub struct BadSetting<'c> {
    /// The configuration entry.
    pub entry: &'c ConfigEntry,
    /// What is wrong with it.
    pub message: String,
}

/// The `gc.reflogExpire*` settings, read once.
#[derive(Debug, Clone)]
pub struct Config {
    now: u64,
    explicit: Explicit,
    /// `gc.reflogExpire`, `gc.reflogExpireUnreachable`.
    total: Option<u64>,
    unreachable: Option<u64>,
    /// `gc.<pattern>.reflogExpire` and `...Unreachable` per pattern, in
    /// the order the patterns first appear.
    patterns: Vec<Pattern>,
}

impl Config {
    /// Reads the settings.
    ///
    /// # Errors
    /// An unparsable value (git: `error: ... is not a valid timestamp`
    /// and the source, fatal).
    pub fn load<'c>(
        config: &'c ConfigSet,
        explicit: Explicit,
        date: &DateContext,
    ) -> Result<Config, BadSetting<'c>> {
        let mut c = Config {
            now: u64::try_from(date.now).unwrap_or(0),
            explicit,
            total: None,
            unreachable: None,
            patterns: Vec::new(),
        };
        for e in config.entries() {
            let name = e.name.as_bytes();
            let Some(rest) = name.strip_prefix(b"gc.") else {
                continue;
            };
            let (sub, unreachable) = if let Some(s) = rest.strip_suffix(b"reflogexpireunreachable")
            {
                (s, true)
            } else if let Some(s) = rest.strip_suffix(b"reflogexpire") {
                (s, false)
            } else {
                continue;
            };
            if !sub.is_empty() && !sub.ends_with(b".") {
                continue;
            }
            let value = e
                .value
                .as_ref()
                .map(|v| v.to_str_lossy().into_owned())
                .unwrap_or_default();
            // `false` reads as `never` here (git v2.56.1); other boolean
            // spellings are invalid.
            let parsed = if value == "false" {
                Ok(0)
            } else {
                rgit_date::parse_expiry_date(&value, date)
            };
            let t = parsed.map_err(|_| BadSetting {
                entry: e,
                message: msg::invalid_timestamp(&value, &e.name.to_str_lossy()),
            })?;
            let slot = if sub.is_empty() {
                if unreachable {
                    &mut c.unreachable
                } else {
                    &mut c.total
                }
            } else {
                let pattern = &sub[..sub.len() - 1];
                let i = match c.patterns.iter().position(|p| p.pattern == pattern) {
                    Some(i) => i,
                    None => {
                        c.patterns.push(Pattern {
                            pattern: pattern.to_vec(),
                            total: None,
                            unreachable: None,
                        });
                        c.patterns.len() - 1
                    }
                };
                let p = &mut c.patterns[i];
                if unreachable {
                    &mut p.unreachable
                } else {
                    &mut p.total
                }
            };
            *slot = Some(t);
        }
        Ok(c)
    }

    /// The limits for the reflog of `refname`: those of the first pattern
    /// that matches it, else the plain settings.
    #[must_use]
    pub fn cutoffs(&self, refname: &str) -> Cutoffs {
        let pattern = self
            .patterns
            .iter()
            .find(|p| wildmatch(&p.pattern, refname.as_bytes(), WildmatchFlags::NONE));
        let (total, unreachable) = match pattern {
            Some(p) => (p.total.unwrap_or(0), p.unreachable.unwrap_or(0)),
            None if refname == STASH => (0, 0),
            None => (
                self.total
                    .unwrap_or_else(|| self.now.saturating_sub(30 * DAY)),
                self.unreachable
                    .unwrap_or_else(|| self.now.saturating_sub(90 * DAY)),
            ),
        };
        Cutoffs {
            total: self.explicit.total.unwrap_or(total),
            unreachable: self.explicit.unreachable.unwrap_or(unreachable),
        }
    }
}

/// How to expire.
#[derive(Clone, Copy, Debug, Default)]
pub struct Options {
    /// `-n`/`--dry-run`: only report.
    pub dry_run: bool,
    /// `--verbose`: `keep`/`prune` per entry on standard output.
    pub verbose: bool,
    /// `--rewrite`: the old value of an entry after a pruned one becomes
    /// the new value of the entry now before it.
    pub rewrite: bool,
    /// `--updateref`: when the newest entry goes, the reference is set to
    /// the new value of the entry that is now the newest (not for
    /// symbolic references, nor when no entry is left).
    pub updateref: bool,
}

/// Which entries go.
#[derive(Clone, Copy, Debug)]
pub enum Rule {
    /// By age and reachability (`reflog expire`).
    Age(Cutoffs),
    /// Exactly the entry `<ref>@{<n>}` (`reflog delete`), counted from the
    /// newest one.
    Nth(usize),
}

/// One reflog of some worktree.
#[derive(Debug, Clone)]
pub struct Log {
    /// The git directory of the worktree the log belongs to.
    pub git_dir: PathBuf,
    /// The reference.
    pub name: String,
    /// Found by `--all` (not named on the command line).
    pub listed: bool,
}

/// The reflogs `--all` processes: those of the current worktree, then
/// (unless `single_worktree`) the per-worktree ones of the other worktrees.
#[must_use]
pub fn all_logs(
    git_dir: &Path,
    common_dir: &Path,
    kind: HashKind,
    single_worktree: bool,
) -> Vec<Log> {
    let mut out = Vec::new();
    for name in FilesReflog::new(git_dir, common_dir, kind)
        .list()
        .unwrap_or_default()
    {
        out.push(Log {
            git_dir: git_dir.to_path_buf(),
            name,
            listed: true,
        });
    }
    if single_worktree {
        return out;
    }
    let mut others = vec![common_dir.to_path_buf()];
    others.extend(
        crate::worktrees::linked_ids(common_dir)
            .into_iter()
            .map(|id| rgit_fs::path::join(rgit_fs::path::join(common_dir, "worktrees"), id)),
    );
    for dir in others {
        if crate::worktrees::real(&dir) == crate::worktrees::real(git_dir) {
            continue;
        }
        for name in FilesReflog::new(&dir, common_dir, kind)
            .list()
            .unwrap_or_default()
        {
            if is_per_worktree(&name) {
                out.push(Log {
                    git_dir: dir.clone(),
                    name,
                    listed: true,
                });
            }
        }
    }
    out
}

/// The commit a reference points to in the worktree of `git_dir`.
#[must_use]
pub fn tip(git_dir: &Path, common_dir: &Path, kind: HashKind, name: &str) -> Option<ObjectId> {
    let store = FilesStore::new(common_dir, kind).with_worktree(git_dir);
    let mut current = name.to_owned();
    for _ in 0..=rgit_refs::MAX_SYMREF_DEPTH {
        match store.read_raw(&current).ok().flatten()? {
            Target::Object(id) => return Some(id),
            Target::Symbolic(next) => current = next,
        }
    }
    None
}

/// The commits reachable from some tips, computed on first use.
struct Reachable<'a> {
    repo: &'a Repo,
    tips: Vec<ObjectId>,
    set: Option<HashSet<ObjectId>>,
}

impl Reachable<'_> {
    fn contains(&mut self, id: &ObjectId) -> bool {
        if self.set.is_none() {
            let mut set = HashSet::new();
            let mut todo = std::mem::take(&mut self.tips);
            while let Some(id) = todo.pop() {
                if !set.insert(id) {
                    continue;
                }
                match self.repo.read_object(&id) {
                    Some(Object::Commit(c)) => todo.extend(c.parents().unwrap_or_default()),
                    Some(Object::Tag(t)) => todo.extend(t.object().ok()),
                    _ => {}
                }
            }
            self.set = Some(set);
        }
        self.set.as_ref().is_some_and(|s| s.contains(id))
    }

    /// Whether `id` is set and not reachable.
    fn misses(&mut self, id: &ObjectId) -> bool {
        !id.is_null() && !self.contains(id)
    }
}

/// `--stale-fix`: finds commits that are not reachable from any reference
/// and lead, through their parents and trees, to a missing object.
pub struct StaleFix {
    reachable: HashSet<ObjectId>,
    /// Verdicts so far: `true` for a broken commit or an incomplete tree.
    known: std::collections::HashMap<ObjectId, bool>,
}

impl StaleFix {
    /// Marks everything reachable from the references and `HEAD` of `repo`.
    #[must_use]
    pub fn new(repo: &Repo) -> StaleFix {
        let mut todo: Vec<ObjectId> = repo
            .refs
            .list("refs/")
            .into_iter()
            .map(|(_, id)| id)
            .collect();
        todo.extend(repo.refs.resolve("HEAD"));
        let mut reachable = HashSet::new();
        while let Some(id) = todo.pop() {
            if !reachable.insert(id) {
                continue;
            }
            match repo.read_object(&id) {
                Some(Object::Commit(c)) => todo.extend(c.parents().unwrap_or_default()),
                Some(Object::Tag(t)) => todo.extend(t.object().ok()),
                _ => {}
            }
        }
        StaleFix {
            reachable,
            known: Default::default(),
        }
    }

    /// Whether `id` is a broken commit: not reachable, and a commit, tree
    /// or blob it refers to is missing.
    pub fn broken(&mut self, repo: &Repo, id: &ObjectId) -> bool {
        if id.is_null() || self.reachable.contains(id) {
            return false;
        }
        if let Some(&b) = self.known.get(id) {
            return b;
        }
        // Depth-first over the unreachable commits; a commit is decided
        // once all its parents are.
        let mut stack = vec![(*id, false)];
        while let Some((c, expanded)) = stack.pop() {
            if self.known.contains_key(&c) {
                continue;
            }
            let Some(Object::Commit(commit)) = repo.read_object(&c) else {
                self.known.insert(c, true);
                continue;
            };
            let parents: Vec<ObjectId> = commit
                .parents()
                .unwrap_or_default()
                .into_iter()
                .filter(|p| !self.reachable.contains(p))
                .collect();
            if !expanded {
                stack.push((c, true));
                stack.extend(
                    parents
                        .iter()
                        .filter(|p| !self.known.contains_key(*p))
                        .map(|p| (*p, false)),
                );
                continue;
            }
            let bad = parents
                .iter()
                .any(|p| self.known.get(p).copied().unwrap_or(false))
                || commit.tree().map_or(true, |t| self.tree_broken(repo, &t));
            self.known.insert(c, bad);
        }
        self.known.get(id).copied().unwrap_or(true)
    }

    fn tree_broken(&mut self, repo: &Repo, id: &ObjectId) -> bool {
        if let Some(&b) = self.known.get(id) {
            return b;
        }
        let bad = match repo.read_object(id) {
            Some(Object::Tree(tree)) => tree.entries.iter().any(|e| {
                if e.mode.is_tree() {
                    self.tree_broken(repo, &e.oid)
                } else if e.mode == rgit_object::EntryMode::COMMIT {
                    false
                } else {
                    !repo.odb().contains(&e.oid)
                }
            }),
            _ => true,
        };
        self.known.insert(*id, bad);
        bad
    }
}

/// What [`prune`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct Pruned {
    /// The lock of the reference could not be taken (what git prints after
    /// `error: cannot lock ref '<name>': `); nothing was pruned.
    pub lock_error: Option<String>,
    /// With `lock_error`: the lock files whose permission bits could not
    /// be fixed (`core.sharedRepository`).
    pub lock_notes: Vec<std::path::PathBuf>,
    /// Entries that went (or would go, with `dry_run`).
    pub pruned: usize,
    /// Entries that stay.
    pub kept: usize,
    /// With [`Options::updateref`]: the newest entry went, and the
    /// reference is to point at this new value (the caller moves it,
    /// without a reflog entry, unless it is symbolic: see
    /// [`is_symbolic`]).
    pub update_ref: Option<ObjectId>,
}

/// Prunes the entries of the reflog `log.name` (worktree `log.git_dir`)
/// that `rule` selects, and with `stale` those that point to broken
/// commits. Nothing happens if the reference has no log or the log is
/// locked. With [`Options::verbose`], `report` gets each line git prints
/// (`keep <message>`, `prune <message>`, `would prune <message>`, with
/// the newline).
pub fn prune(
    repo: &Repo,
    common_dir: &Path,
    log: &Log,
    rule: Rule,
    o: Options,
    mut stale: Option<&mut StaleFix>,
    report: &mut dyn FnMut(&[u8]),
) -> Pruned {
    let mut result = Pruned::default();
    let kind = repo.hash;
    let logs = FilesReflog::new(&log.git_dir, common_dir, kind);
    let Ok(Some(data)) = logs.read_raw(&log.name) else {
        return result;
    };
    // git takes the lock of the reference first, which leaves the (empty)
    // directories above a hierarchical name behind, also after a dry run.
    let per_worktree = ["refs/bisect/", "refs/worktree/", "refs/rewritten/"]
        .iter()
        .any(|p| log.name.starts_with(p));
    let ref_dir = if per_worktree {
        &log.git_dir
    } else {
        common_dir
    };
    let _lock = if !repo.refs.store().is_reftable()
        && (log.name.starts_with("refs/") || log.name == "HEAD")
    {
        let path = if log.name == "HEAD" {
            log.git_dir.join("HEAD")
        } else {
            ref_dir.join(&log.name)
        };
        if let Some(parent) = path.parent() {
            let _ = rgit_fs::create_dir_all_shared(parent, repo.shared());
        }
        match rgit_fs::LockFile::acquire(&path, &rgit_fs::LockOptions::new(repo.shared())) {
            Ok(lock) => Some(lock),
            Err(e) => {
                result.lock_error = Some(e.to_string());
                result.lock_notes = rgit_fs::permission_failures(&e);
                return result;
            }
        }
    } else {
        None
    };
    let entries = Entry::parse_all(&data, kind);
    let mut tips: Vec<ObjectId> = tip(&log.git_dir, common_dir, kind, &log.name)
        .into_iter()
        .collect();
    if log.name == "HEAD" {
        tips.extend(repo.refs.list("refs/").into_iter().map(|(_, id)| id));
    }
    let mut reach = Reachable {
        repo,
        tips,
        set: None,
    };
    let mut kept: Vec<Entry> = Vec::with_capacity(entries.len());
    let mut changed = false;
    let mut after_pruned = false;
    let count = entries.len();
    for (i, e) in entries.iter().enumerate() {
        let mut e = e.clone();
        if o.rewrite && after_pruned {
            e.old = kept.last().map_or_else(|| kind.null(), |p| p.new);
        }
        let mut prune = match rule {
            Rule::Age(cut) => {
                e.time < cut.total
                    || (e.time < cut.unreachable && (reach.misses(&e.old) || reach.misses(&e.new)))
            }
            Rule::Nth(n) => count - 1 - i == n,
        };
        if !prune {
            if let Some(s) = stale.as_deref_mut() {
                prune = s.broken(repo, &e.old) || s.broken(repo, &e.new);
            }
        }
        if o.verbose {
            let what = match (prune, o.dry_run && log.listed) {
                (true, true) => msg::WOULD_PRUNE,
                (true, false) => msg::PRUNE,
                (false, _) => msg::KEEP,
            };
            let mut line = format!("{what} ").into_bytes();
            line.extend_from_slice(&e.message);
            line.push(b'\n');
            report(&line);
        }
        if prune {
            result.pruned += 1;
            changed = true;
            after_pruned = true;
            continue;
        }
        after_pruned = false;
        kept.push(e);
    }
    result.kept = kept.len();
    if !changed || o.dry_run {
        return result;
    }
    let logs = logs.with_shared(crate::ref_update::shared_repository(&repo.config));
    if logs.write_entries(&log.name, &kept).is_err() {
        return result;
    }
    if o.updateref && after_pruned {
        if let Some(top) = kept.last() {
            if !is_symbolic(repo, log) {
                result.update_ref = Some(top.new);
            }
        }
    }
    result
}

/// Whether the reference of `log` is symbolic (or missing): `--updateref`
/// leaves it alone.
#[must_use]
pub fn is_symbolic(repo: &Repo, log: &Log) -> bool {
    !matches!(
        log_store(repo, log).read_raw(&log.name),
        Ok(Some(Target::Object(_)))
    )
}

/// The reference store of the worktree of `log`.
#[must_use]
pub fn log_store(repo: &Repo, log: &Log) -> FilesStore {
    FilesStore::new(repo.setup.absolute_common_dir(), repo.hash).with_worktree(&log.git_dir)
}

/// How many entries of the `HEAD` reflog of the worktree are old enough
/// to go, ignoring reachability (the trigger of the `reflog-expire`
/// maintenance task).
#[must_use]
pub fn expired_head_entries(repo: &Repo, config: &Config) -> usize {
    let setup = &repo.setup;
    let logs = FilesReflog::new(
        setup.absolute_git_dir(),
        setup.absolute_common_dir(),
        repo.hash,
    );
    let cut = config.cutoffs("HEAD");
    let limit = cut.total.max(cut.unreachable);
    logs.read("HEAD")
        .ok()
        .flatten()
        .unwrap_or_default()
        .iter()
        .filter(|e| e.time < limit)
        .count()
}
