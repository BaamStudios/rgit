// SPDX-License-Identifier: MIT
//! Reflogs (ADR 0005, step 6, #728): the history of the values of a
//! reference (`git reflog`). [`Repository::reflog`] reads one,
//! [`Repository::expire_reflogs`] prunes old entries (`git reflog
//! expire`), [`Repository::delete_reflog_entry`] removes one (`git reflog
//! delete <ref>@{<n>}`).
//!
//! The rules are those of the command line (`rgit_porcelain::reflog`):
//! `gc.reflogExpire`, `gc.reflogExpireUnreachable`,
//! `gc.<pattern>.reflogExpire*`, reachability from the reference.

use bstr::{BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_porcelain::reflog::{self as porcelain, Explicit, Log, Options, Rule, StaleFix};
use rgit_refs::RefUpdate;
use rgit_refs::reflog::{Entry, FilesReflog};

use crate::branch::Kinds;
use crate::{Error, Repository, Result, Signature, Time};

/// One entry of a reflog: an update of the reference.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReflogEntry {
    /// The value before the update (all zeros when the reference was
    /// created).
    pub old: ObjectId,
    /// The value after the update.
    pub new: ObjectId,
    /// Who updated the reference, and when.
    pub committer: Signature,
    /// The reason (`commit: <subject>`, `checkout: moving from a to b`).
    pub message: BString,
}

impl ReflogEntry {
    fn from_entry(e: Entry) -> ReflogEntry {
        let ident = e.ident.as_slice();
        let (name, email) = match ident.find_byte(b'<') {
            Some(lt) => {
                let rest = &ident[lt + 1..];
                let email = rest.strip_suffix(b">").unwrap_or(rest);
                (ident[..lt].trim_ascii_end(), email)
            }
            None => (ident, &b""[..]),
        };
        let sign = if e.tz < 0 { -1 } else { 1 };
        let hhmm = e.tz.abs();
        ReflogEntry {
            old: e.old,
            new: e.new,
            committer: Signature {
                name: name.into(),
                email: email.into(),
                time: Some(Time {
                    seconds: i64::try_from(e.time).unwrap_or(i64::MAX),
                    offset_minutes: sign * (hhmm / 100 * 60 + hhmm % 100),
                }),
            },
            message: e.message.into(),
        }
    }
}

/// The entries of a reflog, newest first (`<ref>@{0}` first); made by
/// [`Repository::reflog`].
#[derive(Debug)]
pub struct Reflog {
    entries: std::iter::Rev<std::vec::IntoIter<Entry>>,
}

impl Iterator for Reflog {
    type Item = ReflogEntry;

    fn next(&mut self) -> Option<ReflogEntry> {
        self.entries.next().map(ReflogEntry::from_entry)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.entries.size_hint()
    }
}

impl ExactSizeIterator for Reflog {}

/// What [`Repository::expire_reflogs`] prunes.
#[derive(Debug, Clone, Default)]
pub struct ReflogExpireOptions {
    refs: Vec<BString>,
    all: bool,
    explicit: Explicit,
    dry_run: bool,
    rewrite: bool,
    updateref: bool,
    stale_fix: bool,
}

impl ReflogExpireOptions {
    /// Nothing selected yet: name references with
    /// [`ReflogExpireOptions::reference`] or take all with
    /// [`ReflogExpireOptions::all`].
    #[must_use]
    pub fn new() -> ReflogExpireOptions {
        ReflogExpireOptions::default()
    }

    /// The reflog of `name` (`HEAD`, `main`, `refs/heads/main`).
    #[must_use]
    pub fn reference(mut self, name: impl AsRef<[u8]>) -> ReflogExpireOptions {
        self.refs.push(name.as_ref().into());
        self
    }

    /// Every reflog of this work tree and the per-worktree reflogs of the
    /// others (`--all`).
    #[must_use]
    pub fn all(mut self, all: bool) -> ReflogExpireOptions {
        self.all = all;
        self
    }

    /// Prune entries older than `seconds` since the epoch, reachable or
    /// not (`--expire`; `0` prunes none, `u64::MAX` all).
    #[must_use]
    pub fn expire(mut self, seconds: u64) -> ReflogExpireOptions {
        self.explicit.total = Some(seconds);
        self
    }

    /// Prune unreachable entries older than `seconds` since the epoch
    /// (`--expire-unreachable`).
    #[must_use]
    pub fn expire_unreachable(mut self, seconds: u64) -> ReflogExpireOptions {
        self.explicit.unreachable = Some(seconds);
        self
    }

    /// Only count what would be pruned (`--dry-run`).
    #[must_use]
    pub fn dry_run(mut self, dry_run: bool) -> ReflogExpireOptions {
        self.dry_run = dry_run;
        self
    }

    /// Keep the chain of values intact (`--rewrite`).
    #[must_use]
    pub fn rewrite(mut self, rewrite: bool) -> ReflogExpireOptions {
        self.rewrite = rewrite;
        self
    }

    /// Point the reference at the newest remaining entry when its newest
    /// entry goes (`--updateref`).
    #[must_use]
    pub fn updateref(mut self, updateref: bool) -> ReflogExpireOptions {
        self.updateref = updateref;
        self
    }

    /// Also prune entries that point to broken commits (`--stale-fix`).
    #[must_use]
    pub fn stale_fix(mut self, stale_fix: bool) -> ReflogExpireOptions {
        self.stale_fix = stale_fix;
        self
    }

    fn options(&self) -> Options {
        Options {
            dry_run: self.dry_run,
            verbose: false,
            rewrite: self.rewrite,
            updateref: self.updateref,
        }
    }
}

/// What [`Repository::expire_reflogs`] and
/// [`Repository::delete_reflog_entry`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReflogExpireReport {
    /// Reflogs looked at.
    pub reflogs: usize,
    /// Entries pruned (or that would be, with
    /// [`ReflogExpireOptions::dry_run`]).
    pub pruned: usize,
    /// Entries kept.
    pub kept: usize,
}

impl Repository {
    fn reflogs(&self) -> FilesReflog {
        FilesReflog::new(
            &self.setup.git_dir,
            &self.setup.common_dir,
            self.object_format(),
        )
        .with_shared(self.shared())
    }

    /// The full name of the reference whose reflog `name` means, as `git
    /// reflog show <name>` finds it.
    fn reflog_name(&self, name: &[u8]) -> Result<String> {
        let name =
            std::str::from_utf8(name).map_err(|_| Error::InvalidRefName { name: name.into() })?;
        let logs = self.reflogs();
        let candidates = [
            name.to_owned(),
            format!("refs/{name}"),
            format!("refs/tags/{name}"),
            format!("refs/heads/{name}"),
            format!("refs/remotes/{name}"),
            format!("refs/remotes/{name}/HEAD"),
        ];
        Ok(candidates
            .into_iter()
            .find(|c| logs.exists(c))
            .unwrap_or_else(|| name.to_owned()))
    }

    /// The reflog of `refname` (`HEAD`, `main`, `refs/heads/main`),
    /// newest entry first, like `git reflog show`. A reference without a
    /// reflog has none (an empty iterator).
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let run = |args: &[&str]| assert!(std::process::Command::new("git")
    /// #     .args(args).current_dir(dir.path()).env("GIT_CONFIG_NOSYSTEM", "1")
    /// #     .env("HOME", dir.path()).status().unwrap().success());
    /// # run(&["init", "-q", "-b", "main"]);
    /// # run(&["-c", "user.name=A", "-c", "user.email=a@e", "commit", "-q",
    /// #       "--allow-empty", "-m", "one"]);
    /// let repo = rgit::OpenOptions::isolated().open(dir.path())?;
    /// let newest = repo.reflog("main")?.next().unwrap();
    /// assert_eq!(newest.message, "commit (initial): one");
    /// assert_eq!(newest.new, repo.rev_parse("main")?);
    /// # Ok::<(), rgit::Error>(())
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidRefName`] for a name that is not UTF-8,
    /// [`Error::Io`] when the reflog cannot be read.
    pub fn reflog(&self, refname: impl AsRef<[u8]>) -> Result<Reflog> {
        let name = self.reflog_name(refname.as_ref())?;
        let logs = self.reflogs();
        let data = logs
            .read_raw(&name)
            .map_err(|e| Error::io(logs.path(&name), e))?
            .unwrap_or_default();
        Ok(Reflog {
            entries: Entry::parse_all(&data, self.object_format())
                .into_iter()
                .rev(),
        })
    }

    /// Prune old entries of reflogs (`git reflog expire`): entries older
    /// than the `expire` limit, and unreachable entries older than the
    /// `expire-unreachable` limit (from [`ReflogExpireOptions`], else the
    /// configuration, else 90 and 30 days).
    ///
    /// # Errors
    /// [`Error::Config`] for a `gc.*reflogExpire*` value that is not a
    /// date, [`Error::InvalidRefName`] for a name that is not UTF-8.
    pub fn expire_reflogs(&self, options: &ReflogExpireOptions) -> Result<ReflogExpireReport> {
        let dates = rgit_date::DateContext::from_vars(|name| self.env.var(name));
        let settings = porcelain::Config::load(&self.config, options.explicit, &dates)
            .map_err(|b| Error::Config { message: b.message })?;
        let mut logs = Vec::new();
        if options.all {
            logs = porcelain::all_logs(
                &self.setup.git_dir,
                &self.setup.common_dir,
                self.object_format(),
                false,
            );
        }
        for name in &options.refs {
            let name = self.reflog_name(name)?;
            if self.reflogs().exists(&name) {
                logs.push(Log {
                    git_dir: self.setup.git_dir.clone(),
                    name,
                    listed: false,
                });
            }
        }
        let mut stale = options.stale_fix.then(|| StaleFix::new(&self.repo));
        let mut report = ReflogExpireReport::default();
        for log in &logs {
            let rule = Rule::Age(settings.cutoffs(&log.name));
            self.prune_reflog(log, rule, options.options(), stale.as_mut(), &mut report)?;
        }
        Ok(report)
    }

    /// Remove entry `n` of the reflog of `refname` (`git reflog delete
    /// <ref>@{<n>}`, `0` being the newest). Of the options only `rewrite`,
    /// `updateref` and `dry_run` apply. A reflog without entry `n` stays
    /// as it is ([`ReflogExpireReport::pruned`] is 0), as in git.
    ///
    /// # Errors
    /// [`Error::InvalidRefName`] for a name that is not UTF-8; errors of
    /// moving the reference (`updateref`).
    pub fn delete_reflog_entry(
        &self,
        refname: impl AsRef<[u8]>,
        n: usize,
        options: &ReflogExpireOptions,
    ) -> Result<ReflogExpireReport> {
        let name = self.reflog_name(refname.as_ref())?;
        let log = Log {
            git_dir: self.setup.git_dir.clone(),
            name,
            listed: false,
        };
        let mut report = ReflogExpireReport::default();
        self.prune_reflog(&log, Rule::Nth(n), options.options(), None, &mut report)?;
        Ok(report)
    }

    fn prune_reflog(
        &self,
        log: &Log,
        rule: Rule,
        options: Options,
        stale: Option<&mut StaleFix>,
        report: &mut ReflogExpireReport,
    ) -> Result<()> {
        let pruned = porcelain::prune(
            &self.repo,
            &self.setup.common_dir,
            log,
            rule,
            options,
            stale,
            &mut |_| {},
        );
        report.reflogs += 1;
        report.pruned += pruned.pruned;
        report.kept += pruned.kept;
        if let Some(new) = pruned.update_ref {
            // `--updateref` moves the reference without a reflog entry.
            let store = porcelain::log_store(&self.repo, log);
            let kinds = Kinds(&self.odb);
            let mut hooks = self.update_hooks(&kinds, None)?.without_reflogs();
            let mut tx = rgit_refs::Transaction::new(&store);
            tx.push(RefUpdate::update(log.name.as_str(), new, None).no_deref(true))
                .and_then(|()| tx.commit(&mut hooks))
                .map_err(crate::branch::transaction_error)?;
        }
        Ok(())
    }
}
