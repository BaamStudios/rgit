// SPDX-License-Identifier: MIT
//! Changing the sparse checkout (`git sparse-checkout set`, `add`,
//! `reapply`, `disable`, `list`): [`Repository::sparse_checkout_set`] and
//! its siblings. The settings, the new pattern file, the listing and the
//! cone-mode cleanup are [`rgit_porcelain::sparse_checkout`], shared with
//! the command line; the index and the work tree are brought in line with
//! the patterns here, through the conversions of the facade.

use std::io::Write as _;
use std::rc::Rc;

use bstr::BString;
use rgit_config::Environment;
use rgit_fs::{LockFile, LockOptions};
use rgit_porcelain::messages::sparse_checkout as msg;
use rgit_porcelain::sparse_checkout as ps;
use rgit_worktree::sparse::Sparse;

use super::reset::Smudge;
use crate::cancel::check;
use crate::error::{Diagnostic, Level};
use crate::{Cancel, Error, Repository, Result};

/// The options of [`Repository::sparse_checkout_set`],
/// [`Repository::sparse_checkout_add`] and
/// [`Repository::sparse_checkout_reapply`] (and the cancel token of
/// [`Repository::sparse_checkout_disable_with`]).
///
/// ```
/// // `git sparse-checkout set --no-cone --sparse-index`
/// let options = rgit::SparseCheckoutOptions::new().cone(false).sparse_index(true);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct SparseCheckoutOptions {
    cone: Option<bool>,
    sparse_index: Option<bool>,
    skip_checks: bool,
    cancel: Option<Cancel>,
}

impl SparseCheckoutOptions {
    /// The mode and `index.sparse` as they are (a new sparse checkout is
    /// in cone mode).
    pub fn new() -> SparseCheckoutOptions {
        SparseCheckoutOptions::default()
    }

    /// Cone mode (`--cone`, `--no-cone`): the patterns are directories.
    /// Not for `add`, which keeps the mode.
    pub fn cone(mut self, yes: bool) -> SparseCheckoutOptions {
        self.cone = Some(yes);
        self
    }

    /// Write the index as a sparse index, or in full (`--sparse-index`,
    /// `--no-sparse-index`): sets `index.sparse`. Not for `add`.
    pub fn sparse_index(mut self, yes: bool) -> SparseCheckoutOptions {
        self.sparse_index = Some(yes);
        self
    }

    /// `--skip-checks`: cone directories may name files of the index,
    /// and non-cone patterns get no warning about a missing leading
    /// slash.
    pub fn skip_checks(mut self, yes: bool) -> SparseCheckoutOptions {
        self.skip_checks = yes;
        self
    }

    /// Return [`Error::Cancelled`] when `cancel` is cancelled, checked at
    /// the start and once more before anything is written (the new
    /// patterns are worked out first); once writing has begun the
    /// operation completes, so the settings, the pattern file, the index
    /// and the work tree always agree.
    pub fn cancel(mut self, cancel: Cancel) -> SparseCheckoutOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// The patterns of the sparse checkout, as
/// [`Repository::sparse_checkout_list`] gives them.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum SparsePatterns {
    /// Cone mode: the directories of the cone, from the top of the work
    /// tree (`git sparse-checkout list` prints them quoted).
    Cone(Vec<BString>),
    /// Non-cone mode (or patterns that are not in cone form): the
    /// pattern lines, without comments and blank lines.
    Patterns(Vec<BString>),
}

fn refused(message: &str) -> Error {
    Error::Refused {
        message: message.to_owned(),
        diagnostics: Vec::new(),
    }
}

fn to_bstrings(v: Vec<Vec<u8>>) -> Vec<BString> {
    v.into_iter().map(BString::from).collect()
}

impl Repository {
    /// The pattern file of this worktree (`info/sparse-checkout`).
    fn sparse_file(&self) -> std::path::PathBuf {
        rgit_porcelain::sparse::file_path(&self.setup.absolute_git_dir())
    }

    fn sparse_enabled(&self) -> bool {
        rgit_porcelain::sparse::enabled(&self.config)
    }

    /// Writes `core.sparseCheckout`, `core.sparseCheckoutCone` and
    /// `index.sparse` to the worktree's configuration.
    fn write_sparse_config(&self, enabled: bool, cone: bool, si: Option<bool>) -> Result<()> {
        ps::write_config(
            &self.setup.absolute_common_dir(),
            &self.setup.absolute_git_dir(),
            &self.config,
            self.repo.shared(),
            enabled,
            cone,
            si,
        )
        .map_err(|e| Error::Config {
            message: e.fatal.unwrap_or_else(|| {
                e.diagnostics
                    .last()
                    .map(|d| d.text.clone())
                    .unwrap_or_default()
            }),
        })
    }

    fn lock_sparse_file(&self) -> Result<LockFile> {
        let path = self.sparse_file();
        if let Some(dir) = path.parent() {
            let _ = rgit_fs::create_dir_all_shared(dir, self.repo.shared());
        }
        LockFile::acquire(&path, &LockOptions::new(self.repo.shared())).map_err(|e| Error::Locked {
            path: BString::from(e.lock_path().as_os_str().as_encoded_bytes()),
            message: e.to_string(),
        })
    }

    /// Brings the index and the work tree in line with `sparse`
    /// (`sparse_index`: the new `index.sparse`, if it changes), then
    /// writes `data` as the new pattern file through `lock`.
    fn write_sparse_patterns(
        &self,
        data: &[u8],
        cone: bool,
        sparse_index: Option<bool>,
    ) -> Result<()> {
        let mut lock = self.lock_sparse_file()?;
        let mut warnings = Vec::new();
        let sparse = parse(data, cone, self.ignore_case(), &mut warnings);
        self.push_diagnostics(warnings);
        self.update_sparse(&sparse, sparse_index)?;
        let path = self.sparse_file();
        lock.write_all(data)
            .and_then(|()| lock.commit())
            .map_err(|e| Error::io(path, e))
    }

    /// `rgit_unpack::reapply_sparse` on the index and the work tree.
    /// Nothing happens without an index file (an unborn checkout).
    fn update_sparse(&self, sparse: &Sparse, sparse_index: Option<bool>) -> Result<()> {
        let top = self.require_work_dir()?.to_path_buf();
        if !self.index_file().exists() {
            return Ok(());
        }
        let (mut index, mut lock, mtime) = self.read_index_locked()?;
        // The settings may have just been turned on.
        if !rgit_porcelain::sparse::expect_files_outside(&self.config) {
            rgit_porcelain::sparse::clear_present_files(&top, &mut index);
        }
        let index = Rc::new(index);
        let work = self.work(Rc::clone(&index), mtime)?;
        let sink = self.credential_sink();
        let wt = rgit_unpack::Worktree {
            root: &top,
            checker: &work.checker,
            sink: &sink,
        };
        let plan = rgit_unpack::reapply_sparse(&*self.odb, &index, &wt, sparse).map_err(|e| {
            Error::Refused {
                message: e.to_string(),
                diagnostics: Vec::new(),
            }
        })?;
        let smudge = Smudge::new(&work.filter);
        let applied = plan.apply(&*self.odb, &wt, &smudge);
        self.push_sparse_warnings(&applied.sparse_warnings);
        self.push_diagnostics(smudge.notes.into_inner());
        if let Some(e) = smudge.failed.into_inner() {
            return Err(e);
        }
        work.filter.finish(self)?;
        // The index is written for the new patterns and setting.
        let env: &dyn Environment = &*self.env;
        let test = rgit_porcelain::sparse::test_setting(env);
        let si = test
            .or(sparse_index)
            .unwrap_or_else(|| rgit_porcelain::sparse::index_configured(&self.config, test));
        let split = rgit_porcelain::index::split_setting(&self.config, env);
        lock.sparse
            .set_patterns((si && sparse.is_cone() && split != Some(true)).then(|| sparse.clone()));
        let mut index = applied.index;
        self.write_locked_index(&mut index, mtime, lock)?;
        self.push_diagnostics(applied.errors.into_iter().map(|text| Diagnostic {
            level: Level::Error,
            text,
        }));
        if sparse.is_cone() {
            let mut ex = self.index_excludes(&top);
            let mut warnings = Vec::new();
            ps::remove_ignored_dirs(
                &top,
                &index,
                sparse,
                &mut ex,
                self.ignore_case(),
                &mut |w| {
                    warnings.push(Diagnostic::warning(w));
                },
            );
            self.push_diagnostics(warnings);
        }
        Ok(())
    }

    /// Makes this worktree a sparse checkout of the `patterns`, or
    /// changes its patterns, as `git sparse-checkout set` does: the
    /// settings go to the worktree's `config.worktree` (turning on
    /// `extensions.worktreeConfig`), the files outside the patterns leave
    /// the work tree (the index keeps them with the skip-worktree bit),
    /// the files inside are written, and the patterns go to
    /// `info/sparse-checkout`.
    ///
    /// In cone mode (the default for a new sparse checkout) each pattern
    /// is a directory from the top of the work tree; the files at the top
    /// are always in. Otherwise the patterns are lines of a
    /// `.gitignore`-style file; no patterns at all means the files at the
    /// top only.
    ///
    /// Files that could not be removed or written (local changes,
    /// conflicts) stay and are reported as warnings in
    /// [`Repository::take_diagnostics`], as are directories outside the
    /// cone that hold untracked files; directories outside the cone that
    /// only hold ignored files are removed.
    ///
    /// The configuration of this handle does not change: open the
    /// repository again for later calls to see the new settings.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::SparseCheckoutOptions;
    ///
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// // `git sparse-checkout set src docs`
    /// repo.sparse_checkout_set(["src", "docs"], SparseCheckoutOptions::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`]; [`Error::InvalidArgument`] when a cone
    /// directory names a file of the index (without
    /// [`SparseCheckoutOptions::skip_checks`]); [`Error::Config`] when the
    /// configuration cannot be written; [`Error::Locked`] when the index
    /// or the pattern file is locked; [`Error::Conversion`] if a
    /// `required` filter driver fails; [`Error::Cancelled`] when the token
    /// of [`SparseCheckoutOptions::cancel`] is cancelled before anything
    /// is written.
    pub fn sparse_checkout_set<I, S>(
        &self,
        patterns: I,
        options: SparseCheckoutOptions,
    ) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        self.require_work_dir()?;
        let cancel = options.cancel.as_ref();
        check(cancel)?;
        let cone = ps::decide_cone(&self.config, options.cone);
        let args: Vec<Vec<u8>> = patterns.into_iter().map(|p| p.as_ref().to_vec()).collect();
        let data = self.new_sparse_patterns(false, cone, options.skip_checks, &args)?;
        check(cancel)?;
        self.write_sparse_config(true, cone, options.sparse_index)?;
        self.write_sparse_patterns(&data, cone, options.sparse_index)
    }

    /// Adds `patterns` to the sparse checkout, as `git sparse-checkout
    /// add` does: directories in cone mode, pattern lines otherwise. The
    /// work tree is updated as with [`Repository::sparse_checkout_set`].
    /// [`SparseCheckoutOptions::cone`] and
    /// [`SparseCheckoutOptions::sparse_index`] do not apply.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// // `git sparse-checkout add tests`
    /// repo.sparse_checkout_add(["tests"], rgit::SparseCheckoutOptions::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Refused`] when the worktree is not a sparse checkout ("no
    /// sparse-checkout to add to") or, in cone mode, the existing
    /// patterns are not cone patterns; as
    /// [`Repository::sparse_checkout_set`].
    pub fn sparse_checkout_add<I, S>(
        &self,
        patterns: I,
        options: SparseCheckoutOptions,
    ) -> Result<()>
    where
        I: IntoIterator<Item = S>,
        S: AsRef<[u8]>,
    {
        self.require_work_dir()?;
        let cancel = options.cancel.as_ref();
        check(cancel)?;
        if !self.sparse_enabled() {
            return Err(refused(msg::NO_SPARSE_TO_ADD));
        }
        let cone = rgit_porcelain::sparse::cone_config(&self.config).unwrap_or(true);
        let args: Vec<Vec<u8>> = patterns.into_iter().map(|p| p.as_ref().to_vec()).collect();
        let data = self.new_sparse_patterns(true, cone, options.skip_checks, &args)?;
        check(cancel)?;
        self.write_sparse_patterns(&data, cone, None)
    }

    /// The pattern file of `set` or `add`.
    fn new_sparse_patterns(
        &self,
        add: bool,
        cone: bool,
        skip_checks: bool,
        args: &[Vec<u8>],
    ) -> Result<Vec<u8>> {
        let index = self.read_index()?;
        let existing = if add {
            std::fs::read(self.sparse_file()).ok()
        } else {
            None
        };
        let change = ps::Change {
            add,
            cone,
            skip_checks,
            prefix: b"",
        };
        let mut warnings = Vec::new();
        let data = ps::new_patterns(&change, &index, existing.as_deref(), args, &mut |w| {
            warnings.push(Diagnostic::warning(w));
        });
        self.push_diagnostics(warnings);
        data.map_err(|e| match e {
            ps::PatternError::NotADirectory(ref arg) => Error::InvalidArgument {
                argument: arg.clone(),
                message: e.to_string(),
            },
            _ => refused(&e.to_string()),
        })
    }

    /// Applies the patterns again (`git sparse-checkout reapply`): files
    /// that were left behind (local changes, conflicts) and have since
    /// been cleaned up leave the work tree, and files inside the patterns
    /// are written. [`SparseCheckoutOptions::cone`] and
    /// [`SparseCheckoutOptions::sparse_index`] change the settings first.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// repo.sparse_checkout_reapply(rgit::SparseCheckoutOptions::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Refused`] when the worktree is not a sparse checkout; as
    /// [`Repository::sparse_checkout_set`].
    pub fn sparse_checkout_reapply(&self, options: SparseCheckoutOptions) -> Result<()> {
        self.require_work_dir()?;
        check(options.cancel.as_ref())?;
        if !self.sparse_enabled() {
            return Err(refused(msg::MUST_BE_SPARSE_REAPPLY));
        }
        let cone = ps::decide_cone(&self.config, options.cone);
        if options.cone.is_some() || options.sparse_index.is_some() {
            self.write_sparse_config(true, cone, options.sparse_index)?;
        }
        let data = std::fs::read(self.sparse_file()).unwrap_or_default();
        let mut warnings = Vec::new();
        let sparse = parse(&data, cone, self.ignore_case(), &mut warnings);
        self.push_diagnostics(warnings);
        self.update_sparse(&sparse, options.sparse_index)
    }

    /// Turns the sparse checkout off (`git sparse-checkout disable`):
    /// every file is written to the work tree again, the index is written
    /// in full, and `core.sparseCheckout`, `core.sparseCheckoutCone` and
    /// `index.sparse` are set to false. The pattern file stays.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// repo.sparse_checkout_disable()?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::sparse_checkout_set`].
    pub fn sparse_checkout_disable(&self) -> Result<()> {
        self.sparse_checkout_disable_with(SparseCheckoutOptions::new())
    }

    /// [`Repository::sparse_checkout_disable`] with options: only
    /// [`SparseCheckoutOptions::cancel`] applies (checked before anything
    /// is written).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// let cancel = rgit::Cancel::new();
    /// repo.sparse_checkout_disable_with(rgit::SparseCheckoutOptions::new().cancel(cancel))?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::sparse_checkout_set`].
    pub fn sparse_checkout_disable_with(&self, options: SparseCheckoutOptions) -> Result<()> {
        self.require_work_dir()?;
        check(options.cancel.as_ref())?;
        let (all, _) = Sparse::parse(b"/*\n", false, false);
        let _lock = self.lock_sparse_file()?;
        self.update_sparse(&all, Some(false))?;
        self.write_sparse_config(false, false, Some(false))
    }

    /// The patterns of the sparse checkout (`git sparse-checkout list`):
    /// the cone directories in cone mode, else the pattern lines. Empty
    /// patterns, with a warning in the diagnostics, when the pattern file
    /// does not exist.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// match repo.sparse_checkout_list()? {
    ///     rgit::SparsePatterns::Cone(dirs) => {
    ///         for d in dirs {
    ///             println!("{d}");
    ///         }
    ///     }
    ///     rgit::SparsePatterns::Patterns(lines) => println!("{} patterns", lines.len()),
    ///     _ => {}
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::BareRepository`]; [`Error::Refused`] when the worktree is
    /// not a sparse checkout ("this worktree is not sparse").
    pub fn sparse_checkout_list(&self) -> Result<SparsePatterns> {
        self.require_work_dir()?;
        if !self.sparse_enabled() {
            return Err(refused(msg::NOT_SPARSE));
        }
        let Ok(data) = std::fs::read(self.sparse_file()) else {
            self.push_diagnostics([Diagnostic::warning(msg::NOT_SPARSE_NO_FILE)]);
            return Ok(SparsePatterns::Patterns(Vec::new()));
        };
        let cone = rgit_porcelain::sparse::cone_config(&self.config).unwrap_or(false);
        let mut warnings = Vec::new();
        parse(&data, cone, false, &mut warnings);
        self.push_diagnostics(warnings);
        Ok(match ps::listed(&data, cone) {
            ps::Listed::Dirs(dirs) => SparsePatterns::Cone(to_bstrings(dirs)),
            ps::Listed::Patterns(lines) => SparsePatterns::Patterns(to_bstrings(lines)),
        })
    }
}

/// The patterns of `data`, the warnings about the cone form as
/// diagnostics.
fn parse(data: &[u8], cone: bool, icase: bool, warnings: &mut Vec<Diagnostic>) -> Sparse {
    let (sparse, w) = Sparse::parse(data, cone, icase);
    warnings.extend(w.into_iter().map(Diagnostic::warning));
    sparse
}
