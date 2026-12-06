// SPDX-License-Identifier: MIT
//! Commits grouped by who made them (ADR 0005, step 6, #728): what `git
//! shortlog` counts. [`Repository::shortlog`] walks a [`LogOptions`]
//! history and groups the subjects of its commits by author, committer,
//! trailer or user format, with the mailmap applied, by the rules of
//! `rgit_porcelain::shortlog` (the code of the command line).

use bstr::BString;
use rgit_porcelain::shortlog::{self as porcelain, CommitText, Group, Groups};

use crate::{LogOptions, Repository, Result};

/// What [`Repository::shortlog`] groups commits by (`--group`).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ShortlogGroup {
    /// The author (the default).
    Author,
    /// The committer (`-c`).
    Committer,
    /// The identities (or values) of a trailer, such as `Co-authored-by`
    /// (`--group=trailer:<key>`); a commit may count more than once.
    Trailer(String),
    /// The expansion of a user format such as `%an <%ae>`
    /// (`--group=format:<format>`).
    Format(String),
}

/// How [`Repository::shortlog`] groups and sorts.
#[derive(Debug, Clone, Default)]
pub struct ShortlogOptions {
    groups: Vec<ShortlogGroup>,
    email: bool,
    numbered: bool,
}

impl ShortlogOptions {
    /// Group by author, sorted by name.
    #[must_use]
    pub fn new() -> ShortlogOptions {
        ShortlogOptions::default()
    }

    /// Group by `group` as well; without any, by author.
    #[must_use]
    pub fn group(mut self, group: ShortlogGroup) -> ShortlogOptions {
        self.groups.push(group);
        self
    }

    /// Identities with their email, `Name <email>` (`-e`).
    #[must_use]
    pub fn email(mut self, email: bool) -> ShortlogOptions {
        self.email = email;
        self
    }

    /// Largest groups first (`-n`), else by name.
    #[must_use]
    pub fn numbered(mut self, numbered: bool) -> ShortlogOptions {
        self.numbered = numbered;
        self
    }
}

/// One group of [`Repository::shortlog`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ShortlogEntry {
    /// The name of the group (the identity, trailer value or expansion).
    pub name: BString,
    /// The subjects of the commits, oldest first as `git shortlog` lists
    /// them (`[PATCH...]` removed, `<none>` for an empty one).
    pub subjects: Vec<BString>,
}

impl Repository {
    /// The commits of `log` grouped like `git shortlog` groups them.
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let run = |args: &[&str]| assert!(std::process::Command::new("git")
    /// #     .args(args).current_dir(dir.path()).env("GIT_CONFIG_NOSYSTEM", "1")
    /// #     .env("HOME", dir.path()).status().unwrap().success());
    /// # run(&["init", "-q"]);
    /// # run(&["-c", "user.name=Ada", "-c", "user.email=a@e", "commit", "-q",
    /// #       "--allow-empty", "-m", "one"]);
    /// # run(&["-c", "user.name=Ada", "-c", "user.email=a@e", "commit", "-q",
    /// #       "--allow-empty", "-m", "two"]);
    /// use rgit::{LogOptions, ShortlogOptions};
    /// let repo = rgit::OpenOptions::isolated().open(dir.path())?;
    /// let groups = repo.shortlog(LogOptions::new(), &ShortlogOptions::new())?;
    /// assert_eq!(groups[0].name, "Ada");
    /// assert_eq!(groups[0].subjects, ["one", "two"]);
    /// # Ok::<(), rgit::Error>(())
    /// ```
    ///
    /// # Errors
    /// See [`Repository::log`]; [`crate::Error::InvalidArgument`] for a
    /// bad user format of [`ShortlogGroup::Format`].
    pub fn shortlog(
        &self,
        log: LogOptions,
        options: &ShortlogOptions,
    ) -> Result<Vec<ShortlogEntry>> {
        let mut groups: Vec<Group> = options
            .groups
            .iter()
            .map(|g| match g {
                ShortlogGroup::Author => Group::Author,
                ShortlogGroup::Committer => Group::Committer,
                ShortlogGroup::Trailer(k) => Group::Trailer(k.clone()),
                ShortlogGroup::Format(f) => Group::Format(f.clone()),
            })
            .collect();
        if groups.is_empty() {
            groups.push(Group::Author);
        }
        let formats = groups
            .iter()
            .filter_map(|g| match g {
                Group::Format(f) => Some(self.commit_format(&format!("format:{f}"))),
                _ => None,
            })
            .collect::<Result<Vec<_>>>()?;
        let mailmap = self.mailmap();
        let mut collected = Groups::default();
        let mut formatted = Vec::with_capacity(formats.len());
        for commit in self.log(log)? {
            let commit = commit?;
            formatted.clear();
            for f in &formats {
                formatted.push(f.format(&commit.id)?.into());
            }
            let text = CommitText {
                author: Some((&commit.author.name, &commit.author.email)),
                committer: Some((&commit.committer.name, &commit.committer.email)),
                message: &commit.message,
            };
            let desc = porcelain::description(&commit.message, None);
            for key in porcelain::keys(text, &groups, &formatted, &mailmap, options.email) {
                collected.add(key, desc.clone());
            }
        }
        Ok(collected
            .sorted(options.numbered)
            .into_iter()
            .map(|(name, subjects)| ShortlogEntry {
                name: name.into(),
                subjects: subjects.iter().rev().map(|s| s.as_slice().into()).collect(),
            })
            .collect())
    }
}
