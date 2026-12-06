// SPDX-License-Identifier: MIT
//! Names of commits relative to references (ADR 0005, step 6, #728):
//! what `git name-rev` prints, such as `main~2` or `tags/v1.0^2~1`.
//! [`Repository::name_rev`] names one object, [`Repository::name_revs`]
//! several in one walk; the naming is that of the command line
//! (`rgit_porcelain::name_rev`, `rgit_revwalk::name_rev`).

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_porcelain::history::Commits;
use rgit_porcelain::name_rev::{self as porcelain, Options};
use rgit_revwalk::name_rev::Namer;
use rgit_revwalk::revision::ObjectLookup;

use crate::{Error, Repository, Result};

/// Which references [`Repository::name_revs`] names from.
#[derive(Debug, Clone, Default)]
pub struct NameRevOptions {
    options: Options,
}

impl NameRevOptions {
    /// All references.
    #[must_use]
    pub fn new() -> NameRevOptions {
        NameRevOptions::default()
    }

    /// Only tags (`--tags`).
    #[must_use]
    pub fn tags(mut self, tags: bool) -> NameRevOptions {
        self.options.tags = tags;
        self
    }

    /// Only references matching the glob `pattern` (`--refs`), matched
    /// against the full name or a tail after a `/`.
    #[must_use]
    pub fn refs(mut self, pattern: impl Into<String>) -> NameRevOptions {
        self.options.refs.push(pattern.into());
        self
    }

    /// No references matching the glob `pattern` (`--exclude`).
    #[must_use]
    pub fn exclude(mut self, pattern: impl Into<String>) -> NameRevOptions {
        self.options.exclude.push(pattern.into());
        self
    }

    /// Without the `tags/` prefix for tags with [`NameRevOptions::tags`]
    /// (`--name-only --tags`).
    #[must_use]
    pub fn name_only(mut self, name_only: bool) -> NameRevOptions {
        self.options.name_only = name_only;
        self
    }
}

impl Repository {
    /// The name of `id` relative to the references (`git name-rev`), such
    /// as `main~2`; `None` when no reference leads to it.
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let run = |args: &[&str]| assert!(std::process::Command::new("git")
    /// #     .args(args).current_dir(dir.path()).env("GIT_CONFIG_NOSYSTEM", "1")
    /// #     .env("HOME", dir.path()).status().unwrap().success());
    /// # run(&["init", "-q", "-b", "main"]);
    /// # for m in ["one", "two"] {
    /// #     run(&["-c", "user.name=A", "-c", "user.email=a@e", "commit", "-q",
    /// #           "--allow-empty", "-m", m]);
    /// # }
    /// let repo = rgit::OpenOptions::isolated().open(dir.path())?;
    /// let first = repo.rev_parse("HEAD~1")?;
    /// assert_eq!(repo.name_rev(&first)?.unwrap(), "main~1");
    /// # Ok::<(), rgit::Error>(())
    /// ```
    ///
    /// # Errors
    /// See [`Repository::name_revs`].
    pub fn name_rev(&self, id: &ObjectId) -> Result<Option<BString>> {
        Ok(self
            .name_revs(std::slice::from_ref(id), &NameRevOptions::new())?
            .pop()
            .flatten())
    }

    /// The names of `ids` (see [`Repository::name_rev`]), in order, from
    /// the references `options` selects.
    ///
    /// The walk stops at commits well older than the oldest of `ids` by
    /// commit date (a day of slack), as git does without a commit-graph;
    /// with one, git compares generation numbers, which can name commits
    /// with skewed dates differently.
    ///
    /// # Errors
    /// [`Error::Corrupt`] when the references cannot be listed or a
    /// commit cannot be read.
    pub fn name_revs(
        &self,
        ids: &[ObjectId],
        options: &NameRevOptions,
    ) -> Result<Vec<Option<BString>>> {
        let opts = &options.options;
        let objects = self.objects();
        let objects: &dyn ObjectLookup = &objects;
        let store = self.ref_store()?;
        let oldest = ids
            .iter()
            .filter(|id| objects.kind(id).ok().flatten() == Some(ObjectKind::Commit))
            .map(|id| porcelain::commit_date(objects, id))
            .min();
        let cutoff = porcelain::cutoff(oldest, false, false);
        let names =
            porcelain::collect_tips(objects, &store, opts).map_err(Error::corrupt_message)?;
        let mut source = Commits { objects };
        let mut namer = Namer::new(&mut source, cutoff);
        porcelain::name_tips(objects, &names, &mut namer)
            .map_err(|id| Error::corrupt_message(format!("bad object {id}")))?;
        Ok(ids
            .iter()
            .map(|id| {
                namer
                    .get(id)
                    .or_else(|| names.objects.get(id))
                    .map(|n| porcelain::shown(opts, n).into())
            })
            .collect())
    }
}
