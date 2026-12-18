// SPDX-License-Identifier: MIT
//! The files of a repository the caller chooses instead of the layout's:
//! [`OpenOptions::index_file`], [`OpenOptions::object_dir`],
//! [`OpenOptions::alternate`], [`OpenOptions::namespace`] and
//! [`OpenOptions::work_tree`], the library's form of `GIT_INDEX_FILE`,
//! `GIT_OBJECT_DIRECTORY`, `GIT_ALTERNATE_OBJECT_DIRECTORIES`,
//! `GIT_NAMESPACE` and `GIT_WORK_TREE`.

use std::path::{Path, PathBuf};

use rgit_config::ChildEnv;
use rgit_odb::ObjectDirs;

use crate::{Error, OpenOptions, Repository, Result};

/// What [`OpenOptions`] sets instead of the repository's own layout.
#[derive(Clone, Debug, Default)]
pub(crate) struct Layout {
    index_file: Option<PathBuf>,
    object_dir: Option<PathBuf>,
    alternates: Vec<PathBuf>,
    namespace: Option<String>,
    work_tree: Option<PathBuf>,
    reftable_auto_compact: Option<bool>,
}

impl OpenOptions {
    /// Use `path` as the index file instead of `<git dir>/index`, as
    /// `GIT_INDEX_FILE` does for the `git` command. A relative path is
    /// taken from the top of the work tree (the git directory of a bare
    /// repository).
    ///
    /// Every operation of the handle reads and writes this index, and
    /// programs it starts get it as `GIT_INDEX_FILE`.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::OpenOptions::new()
    ///     .index_file("/tmp/staging-index")
    ///     .open("/srv/checkout")?;
    /// repo.add(["README"], rgit::AddOptions::new())?;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn index_file(mut self, path: impl Into<PathBuf>) -> OpenOptions {
        self.layout.index_file = Some(path.into());
        self
    }

    /// Use `dir` as the object directory instead of `<common dir>/objects`
    /// (`GIT_OBJECT_DIRECTORY`). New objects are written there; the
    /// alternates of `dir/info/alternates` apply. A relative path is taken
    /// from the top of the work tree (the git directory of a bare
    /// repository).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::OpenOptions::new()
    ///     .object_dir("/srv/quarantine/objects")
    ///     .open("/srv/git/project.git")?;
    /// # let _ = repo;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn object_dir(mut self, dir: impl Into<PathBuf>) -> OpenOptions {
        self.layout.object_dir = Some(dir.into());
        self
    }

    /// Read objects from the object directory `dir` as well
    /// (`GIT_ALTERNATE_OBJECT_DIRECTORIES`); asked before the alternates
    /// of `objects/info/alternates`. Can be given several times. A
    /// relative path is taken from the top of the work tree (the git
    /// directory of a bare repository).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::OpenOptions::new()
    ///     .alternate("/srv/git/shared/objects")
    ///     .open("/srv/checkout")?;
    /// # let _ = repo;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn alternate(mut self, dir: impl Into<PathBuf>) -> OpenOptions {
        self.layout.alternates.push(dir.into());
        self
    }

    /// The namespace of the handle (`GIT_NAMESPACE`, gitnamespaces(7)):
    /// `a/b` stands for the refs below `refs/namespaces/a/refs/namespaces/b/`.
    ///
    /// As with the `git` command, the namespace changes what a server
    /// started for the repository serves, not the references the handle
    /// reads and writes itself: programs the handle starts (hooks, the
    /// service programs of local transfers) get it as `GIT_NAMESPACE`,
    /// and [`Repository::namespace_prefix`] gives the prefix for callers
    /// that serve references themselves.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// # rgit::Repository::init(dir.path(), rgit::InitOptions::new().open_options(rgit::OpenOptions::isolated()))?;
    /// let repo = rgit::OpenOptions::isolated().namespace("team/a").open(dir.path())?;
    /// assert_eq!(repo.namespace(), Some("team/a"));
    /// assert_eq!(
    ///     repo.namespace_prefix().as_deref(),
    ///     Some("refs/namespaces/team/refs/namespaces/a/")
    /// );
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn namespace(mut self, name: impl Into<String>) -> OpenOptions {
        self.layout.namespace = Some(name.into()).filter(|n| !n.is_empty());
        self
    }

    /// Use `dir` as the work tree (`GIT_WORK_TREE`, `git --work-tree`):
    /// the repository is the one [`OpenOptions::open`] finds at its path
    /// (often a bare repository or a git directory), the files are in
    /// `dir`. A relative `dir` is taken from the path given to `open`.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let git_dir = dir.path().join("project.git");
    /// let files = dir.path().join("files");
    /// std::fs::create_dir(&files).unwrap();
    /// rgit::Repository::init(&git_dir, rgit::InitOptions::new().bare(true).open_options(rgit::OpenOptions::isolated()))?;
    /// let repo = rgit::OpenOptions::isolated().work_tree(&files).open(&git_dir)?;
    /// assert_eq!(repo.work_dir().unwrap().file_name().unwrap(), "files");
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn work_tree(mut self, dir: impl Into<PathBuf>) -> OpenOptions {
        self.layout.work_tree = Some(dir.into());
        self
    }

    /// Whether the reference tables of a repository in the reftable
    /// format are compacted after each write (on by default, as in git).
    /// Off, every write adds a table; `pack_refs` and maintenance still
    /// compact. This is the handle's form of the switch git's test suite
    /// sets with `GIT_TEST_REFTABLE_AUTOCOMPACTION=false`, which the
    /// library does not read. The `reftable.*` configuration applies on
    /// top. No effect on the files format.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// # rgit::Repository::init(dir.path(), rgit::InitOptions::new().open_options(rgit::OpenOptions::isolated()))?;
    /// let repo = rgit::OpenOptions::isolated()
    ///     .reftable_auto_compaction(false)
    ///     .open(dir.path())?;
    /// # let _ = repo;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn reftable_auto_compaction(mut self, yes: bool) -> OpenOptions {
        self.layout.reftable_auto_compact = Some(yes);
        self
    }
}

impl Layout {
    /// The work tree of [`OpenOptions::work_tree`], resolved against
    /// `start` (the path given to `open`).
    pub(crate) fn work_tree(&self, start: &Path) -> Option<PathBuf> {
        self.work_tree.as_ref().map(|w| start.join(w))
    }

    /// The object directory, resolved against `base`, to recognise a
    /// repository whose `objects` directory is elsewhere.
    pub(crate) fn object_dir(&self, base: &Path) -> Option<PathBuf> {
        self.object_dir.as_ref().map(|d| base.join(d))
    }

    /// The index file, resolved against `base` (the top of the work
    /// tree, or the git directory).
    /// This layout with the index file `path`.
    pub(crate) fn with_index_file(mut self, path: &Path) -> Layout {
        self.index_file = Some(path.to_path_buf());
        self
    }

    pub(crate) fn index_file(&self, base: &Path) -> Option<PathBuf> {
        self.index_file.as_ref().map(|f| base.join(f))
    }

    /// The `reftable.*` settings the handle's reference stores start
    /// from, before the configuration.
    pub(crate) fn reftable(&self) -> rgit_refs::reftable::stack::ReftableOptions {
        let mut o = rgit_refs::reftable::stack::ReftableOptions::default();
        if let Some(yes) = self.reftable_auto_compact {
            o.auto_compact = yes;
        }
        o
    }

    pub(crate) fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    /// The object directories, resolved against `base`; `None` when the
    /// layout's apply.
    ///
    /// # Errors
    /// An alternate whose path contains the list separator.
    pub(crate) fn object_dirs(&self, base: &Path) -> Result<Option<ObjectDirs>> {
        if self.object_dir.is_none() && self.alternates.is_empty() {
            return Ok(None);
        }
        let alternates = if self.alternates.is_empty() {
            None
        } else {
            let dirs = self.alternates.iter().map(|d| base.join(d));
            Some(
                std::env::join_paths(dirs).map_err(|e| Error::InvalidArgument {
                    argument: "alternate".to_owned(),
                    message: e.to_string(),
                })?,
            )
        };
        Ok(Some(ObjectDirs {
            object_directory: self.object_dir(base),
            alternates,
            report: None,
        }))
    }

    /// Give the programs the handle starts the variables of this layout,
    /// as the `git` command has them in its environment.
    pub(crate) fn export(&self, base: &Path, work_tree: Option<&Path>, env: &mut ChildEnv) {
        if let Some(f) = self.index_file(base) {
            env.set("GIT_INDEX_FILE", f);
        }
        if let Ok(Some(dirs)) = self.object_dirs(base) {
            if let Some(d) = dirs.object_directory {
                env.set("GIT_OBJECT_DIRECTORY", d);
            }
            if let Some(a) = dirs.alternates {
                env.set("GIT_ALTERNATE_OBJECT_DIRECTORIES", a);
            }
        }
        if let Some(n) = &self.namespace {
            env.set("GIT_NAMESPACE", n);
        }
        if let (Some(_), Some(w)) = (&self.work_tree, work_tree) {
            env.set("GIT_WORK_TREE", w);
        }
    }
}

impl Repository {
    /// The namespace the handle was opened with
    /// ([`OpenOptions::namespace`]).
    #[must_use]
    pub fn namespace(&self) -> Option<&str> {
        self.namespace.as_deref()
    }

    /// The reference prefix of [`Repository::namespace`]:
    /// `refs/namespaces/<part>/` for each `/`-separated part.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// # rgit::Repository::init(dir.path(), rgit::InitOptions::new().open_options(rgit::OpenOptions::isolated()))?;
    /// let repo = rgit::OpenOptions::isolated().open(dir.path())?;
    /// assert_eq!(repo.namespace_prefix(), None);
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn namespace_prefix(&self) -> Option<String> {
        let ns = self.namespace.as_deref()?;
        Some(
            ns.split('/')
                .filter(|c| !c.is_empty())
                .map(|c| format!("refs/namespaces/{c}/"))
                .collect(),
        )
    }

    /// The index file of the handle: [`OpenOptions::index_file`], else
    /// `<git dir>/index`. Absolute.
    #[must_use]
    pub fn index_path(&self) -> PathBuf {
        self.repo.index_path()
    }
}
