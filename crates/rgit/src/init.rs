// SPDX-License-Identifier: MIT
//! Creating a repository: [`Repository::init`] (`git init`).

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use bstr::ByteSlice;
use rgit_config::Environment;
use rgit_hash::HashKind;
use rgit_repo::RefStorage;
use rgit_repo::init::{self as repo_init, InitError, Notice, Template};

use crate::error::{Diagnostic, Level};
use crate::repository::Env;
use crate::{Error, OpenOptions, Repository, Result, messages};

/// How a new repository stores its references (git-init(1),
/// `--ref-format`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum RefFormat {
    /// Loose files below `refs/` and `packed-refs`, the format every git
    /// reads.
    Files,
    /// The reftable format (`extensions.refStorage=reftable`).
    Reftable,
}

/// How [`Repository::init`] creates a repository.
///
/// Unlike `git init`, no template is copied unless one is asked for: the
/// new repository has no `description`, `info/exclude` or `hooks/` until
/// [`InitOptions::template_dir`] or [`InitOptions::standard_template`]
/// says otherwise. Everything not set here comes from the configuration
/// (`init.defaultBranch`, `init.defaultObjectFormat`,
/// `init.defaultRefFormat`, `core.sharedRepository`) and, with
/// [`OpenOptions::new`], from `GIT_DEFAULT_HASH` and
/// `GIT_DEFAULT_REF_FORMAT`, as for `git init`.
///
/// ```
/// let options = rgit::InitOptions::new()
///     .bare(true)
///     .initial_branch("main")
///     .object_format(rgit::HashKind::Sha256)
///     .ref_format(rgit::RefFormat::Files);
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
pub struct InitOptions {
    bare: bool,
    initial_branch: Option<bstr::BString>,
    object_format: Option<HashKind>,
    ref_format: Option<RefFormat>,
    template_dir: Option<PathBuf>,
    standard_template: bool,
    open: Option<OpenOptions>,
}

impl InitOptions {
    /// A repository with a work tree, everything else from the
    /// configuration, no template.
    #[must_use]
    pub fn new() -> InitOptions {
        InitOptions::default()
    }

    /// Create a bare repository: the directory itself is the git
    /// directory (`git init --bare`).
    #[must_use]
    pub fn bare(mut self, bare: bool) -> InitOptions {
        self.bare = bare;
        self
    }

    /// The name of the first branch (`-b`, `--initial-branch`); without
    /// it `init.defaultBranch` applies, else `master`. Ignored when the
    /// repository exists already.
    #[must_use]
    pub fn initial_branch(mut self, name: impl AsRef<[u8]>) -> InitOptions {
        self.initial_branch = Some(name.as_ref().into());
        self
    }

    /// The hash algorithm of object names (`--object-format`).
    #[must_use]
    pub fn object_format(mut self, format: HashKind) -> InitOptions {
        self.object_format = Some(format);
        self
    }

    /// How references are stored (`--ref-format`).
    #[must_use]
    pub fn ref_format(mut self, format: RefFormat) -> InitOptions {
        self.ref_format = Some(format);
        self
    }

    /// Copy the files of directory `dir` into the new git directory
    /// (`--template=<dir>`).
    #[must_use]
    pub fn template_dir(mut self, dir: impl Into<PathBuf>) -> InitOptions {
        self.template_dir = Some(dir.into());
        self
    }

    /// Copy the template `git init` would: `init.templateDir` from the
    /// configuration, else rgit's built-in template (a `description`, an
    /// `info/exclude` and an empty `hooks/`). `false` (the default) copies
    /// none. [`InitOptions::template_dir`] wins over this.
    #[must_use]
    pub fn standard_template(mut self, standard: bool) -> InitOptions {
        self.standard_template = standard;
        self
    }

    /// The environment and configuration overrides for reading the
    /// configuration while creating the repository, and for the handle
    /// that is returned. Without it, [`OpenOptions::new`] applies.
    #[must_use]
    pub fn open_options(mut self, options: OpenOptions) -> InitOptions {
        self.open = Some(options);
        self
    }
}

/// The environment of the caller without the variables that would choose
/// a repository layout for the `git` command (ADR 0005, "No
/// process-wide state"); `GIT_REFERENCE_BACKEND` is not read by
/// [`OpenOptions`] either.
struct InitEnv<'a>(&'a Env);

impl Environment for InitEnv<'_> {
    fn var(&self, name: &str) -> Option<OsString> {
        match name {
            "GIT_REFERENCE_BACKEND" | "GIT_DIR" | "GIT_WORK_TREE" | "GIT_OBJECT_DIRECTORY" => None,
            _ => self.0.var(name),
        }
    }

    fn user_home(&self, user: &str) -> Option<PathBuf> {
        self.0.user_home(user)
    }

    fn runtime_prefix(&self) -> Option<PathBuf> {
        self.0.runtime_prefix()
    }
}

/// An [`InitError`] as an [`Error::Create`]: git's last line is the
/// message, the lines before it are the diagnostics.
fn create_error(path: &Path, e: &InitError) -> Error {
    if let InitError::Config(e) = e {
        return Error::config(e);
    }
    let mut message = e.to_string();
    let mut diagnostics = Vec::new();
    let mut lines = e.report();
    if let Some((_, last)) = lines.pop() {
        message = last;
    }
    for (level, text) in lines {
        diagnostics.push(Diagnostic {
            level: match level {
                Some(rgit_config::Level::Warning) => Level::Warning,
                _ => Level::Error,
            },
            text,
        });
    }
    Error::Create {
        path: path.to_path_buf(),
        message,
        diagnostics,
    }
}

impl Repository {
    /// Create a repository in directory `path` (created with its parents
    /// if missing) and open it, as `git init <path>` does: with a work
    /// tree, `path/.git` is the git directory; with
    /// [`InitOptions::bare`], `path` itself. Running it on an existing
    /// repository is safe: it changes nothing that is there (git's
    /// "Reinitialized existing Git repository").
    ///
    /// A relative `path` is resolved against the current directory once,
    /// here.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// let dir = tempfile::tempdir().unwrap();
    /// let repo = rgit::Repository::init(
    ///     dir.path().join("project"),
    ///     rgit::InitOptions::new()
    ///         .initial_branch("main")
    ///         .open_options(rgit::OpenOptions::isolated()),
    /// )?;
    /// assert!(!repo.is_bare());
    /// assert_eq!(repo.head()?.shorthand(), Some(rgit::BStr::new("main")));
    /// assert!(repo.head()?.is_unborn());
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Warnings `git init` prints (an unknown `init.defaultObjectFormat`,
    /// for example) are on the returned handle
    /// ([`Repository::take_diagnostics`]).
    ///
    /// # Errors
    /// [`Error::Create`] with git's message when the directory or the
    /// repository cannot be created (an invalid branch name, a repository
    /// of a different object or reference format already there, a file
    /// in the way), [`Error::Config`] for unreadable configuration,
    /// [`Error::InvalidRefName`] for a branch name that is not UTF-8,
    /// and the errors of [`OpenOptions::open`].
    pub fn init(path: impl AsRef<Path>, options: InitOptions) -> Result<Repository> {
        let path = path.as_ref();
        let open = options.open.unwrap_or_default();
        let dir = std::path::absolute(path).map_err(|e| Error::io(path, e))?;
        repo_init::create_init_directory(&dir).map_err(|e| Error::Create {
            path: path.to_path_buf(),
            message: messages::cannot_mkdir(path, &repo_init::strerror(&e)),
            diagnostics: Vec::new(),
        })?;
        let dir = rgit_fs::path::canonicalize(&dir).map_err(|e| Error::io(path, e))?;
        let initial_branch = match options.initial_branch {
            Some(name) => Some(
                name.to_str()
                    .map_err(|_| Error::InvalidRefName { name: name.clone() })?
                    .to_owned(),
            ),
            None => None,
        };
        let init_options = repo_init::InitOptions {
            git_dir: if options.bare {
                dir.clone()
            } else {
                dir.join(".git")
            },
            separate_git_dir: None,
            bare: options.bare,
            work_tree: None,
            object_dir: None,
            template: match (options.template_dir, options.standard_template) {
                (Some(dir), _) => Some(Template::Dir(dir)),
                (None, true) => None,
                (None, false) => Some(Template::Empty),
            },
            shared: None,
            object_format: options.object_format,
            ref_format: options.ref_format.map(|f| match f {
                RefFormat::Files => RefStorage::Files,
                RefFormat::Reftable => RefStorage::Reftable,
            }),
            initial_branch,
        };
        let env = InitEnv(&*open.env);
        let command_line = open.command_line();
        let early = repo_init::load_config(&env, &command_line, None).map_err(Error::config)?;
        let mut warnings = Vec::new();
        repo_init::init(&init_options, &env, &command_line, early, &mut |notice| {
            // The advice on the default branch name is for the command
            // line; the library has nothing to say about it.
            if let Notice::Warning(text) = notice {
                warnings.push(Diagnostic::warning(text));
            }
        })
        .map_err(|e| create_error(path, &e))?;
        let repo = open.open(&dir)?;
        repo.push_diagnostics(warnings);
        Ok(repo)
    }
}
