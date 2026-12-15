// SPDX-License-Identifier: MIT
//! The error type of the library API (ADR 0005, "Errors").

use std::path::PathBuf;

use bstr::BString;
use rgit_hash::ObjectId;

use crate::messages;

/// The error of a lower rgit crate, kept as the source of an [`Error`].
///
/// The concrete types behind it belong to the plumbing crates and are not
/// part of the API of this crate.
pub type Source = Box<dyn std::error::Error + Send + Sync + 'static>;

/// How serious a [`Diagnostic`] is; a command line client prints the
/// matching prefix (`hint: `, `warning: `, `error: `).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Level {
    /// Advice on what to do next.
    Hint,
    /// Something the caller should know; the operation went on.
    Warning,
    /// A problem that led to the error it is attached to.
    Error,
    /// A line a hook wrote (asked for with `run_hooks`); shown as it is,
    /// without a prefix.
    HookOutput,
    /// A note git prints without a prefix (`Recorded preimage for
    /// '<path>'`, `Resolved '<path>' using previous resolution.`).
    Info,
}

impl Level {
    /// The prefix git prints, with the colon and the space.
    #[must_use]
    pub fn prefix(self) -> &'static str {
        match self {
            Level::Hint => "hint: ",
            Level::Warning => "warning: ",
            Level::Error => "error: ",
            Level::HookOutput | Level::Info => "",
        }
    }
}

/// A message the library would print if it were a program: returned to
/// the caller instead, who decides what to do with it.
///
/// [`Display`](std::fmt::Display) gives the line as git prints it, with
/// the prefix of the level:
///
/// ```
/// use rgit::{Diagnostic, Level};
///
/// let d = Diagnostic { level: Level::Warning, text: "ignoring ref with broken name refs/heads/a..b".into() };
/// assert_eq!(d.to_string(), "warning: ignoring ref with broken name refs/heads/a..b");
///
/// // A hint gets the prefix on every line.
/// let d = Diagnostic { level: Level::Hint, text: "first\n\nthird".into() };
/// assert_eq!(d.to_string(), "hint: first\nhint:\nhint: third");
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Diagnostic {
    /// How serious it is.
    pub level: Level,
    /// The text, without a prefix and without a trailing line feed.
    pub text: String,
}

impl Diagnostic {
    pub(crate) fn warning(text: impl Into<String>) -> Diagnostic {
        Diagnostic {
            level: Level::Warning,
            text: text.into(),
        }
    }
}

/// The message as git prints it, without the final line feed: the prefix
/// of the level, on every line for a hint.
impl std::fmt::Display for Diagnostic {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.level != Level::Hint {
            return write!(f, "{}{}", self.level.prefix(), self.text);
        }
        for (i, line) in self.text.split('\n').enumerate() {
            if i > 0 {
                f.write_str("\n")?;
            }
            if line.is_empty() {
                f.write_str("hint:")?;
            } else {
                write!(f, "hint: {line}")?;
            }
        }
        Ok(())
    }
}

/// What went wrong in a call of the library.
///
/// The library never prints and never ends the process. The text of an
/// error ([`std::fmt::Display`]) is the message git prints after `fatal: `
/// wherever git has one for the situation, so a command line client can
/// print [`Error::diagnostics`], then `fatal: {error}`, and exit with
/// [`Error::exit_code`].
///
/// New variants can be added in minor releases, so a `match` needs a
/// catch-all arm.
///
/// ```no_run
/// use rgit::{Error, OpenOptions};
///
/// match OpenOptions::isolated().open("/srv/git/project.git") {
///     Ok(repo) => println!("opened {}", repo.git_dir().display()),
///     Err(Error::NotARepository { path, .. }) => println!("{} is no repository", path.display()),
///     Err(e) => {
///         // What git would print, and the exit code it would use.
///         for diagnostic in e.diagnostics() {
///             eprintln!("{diagnostic}");
///         }
///         eprintln!("fatal: {e}");
///         std::process::exit(e.exit_code());
///     }
/// }
/// ```
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// There is no repository at (or, for a discovery, above) `path`.
    #[error("{message}")]
    NotARepository {
        /// The directory given to the call.
        path: PathBuf,
        /// git's message for the situation.
        message: String,
    },
    /// A repository was found but cannot be used: unknown format version
    /// or extension, a directory owned by someone else (`safe.directory`),
    /// a broken `.git` file.
    #[error("{message}")]
    Open {
        /// The directory given to the call.
        path: PathBuf,
        /// git's message for the problem.
        message: String,
        /// What git prints before the message.
        diagnostics: Vec<Diagnostic>,
    },
    /// A repository cannot be created ([`Repository::init`](crate::Repository::init)):
    /// the directory cannot be made, the options do not fit a repository
    /// that is there already, the configuration for `init` is invalid.
    #[error("{message}")]
    Create {
        /// The directory given to the call.
        path: PathBuf,
        /// git's message for the problem.
        message: String,
        /// What git prints before the message.
        diagnostics: Vec<Diagnostic>,
    },
    /// The configuration cannot be read or holds a value that is not
    /// valid for its key.
    #[error("{message}")]
    Config {
        /// git's message for the problem.
        message: String,
    },
    /// The operation needs a work tree and the repository is bare.
    #[error("{}", messages::must_be_run_in_work_tree())]
    BareRepository,
    /// A revision expression names nothing.
    #[error("{}", messages::bad_revision(.spec))]
    RevisionNotFound {
        /// The expression.
        spec: BString,
    },
    /// A revision expression cannot be resolved for a reason git reports
    /// on its own: an ambiguous short id, a reflog that is too short, a
    /// branch without upstream, an object of the wrong type.
    #[error("{message}")]
    Revision {
        /// The expression.
        spec: BString,
        /// git's message for the problem.
        message: String,
        /// What git prints before the message (the candidates of an
        /// ambiguous short id, for example).
        diagnostics: Vec<Diagnostic>,
    },
    /// A reference name that is not valid, or one the reference backend
    /// cannot represent yet (names that are not UTF-8, until the backend
    /// takes byte strings).
    #[error("{}", messages::invalid_ref_name(.name))]
    InvalidRefName {
        /// The name.
        name: BString,
    },
    /// An object a reference or another object points to is missing.
    #[error("{}", messages::unable_to_read(.id))]
    ObjectNotFound {
        /// The object.
        id: ObjectId,
    },
    /// An object, the index or a reference is damaged or cannot be read.
    #[error("{message}")]
    Corrupt {
        /// git's message for the problem.
        message: String,
        /// The error of the crate that read the data.
        #[source]
        source: Option<Source>,
    },
    /// A file system operation failed.
    #[error("{}: {source}", .path.display())]
    Io {
        /// The file or directory.
        path: PathBuf,
        /// The error of the operating system.
        #[source]
        source: std::io::Error,
    },
    /// The repository uses something this version of the library cannot
    /// do. Returned instead of an answer that could be wrong.
    #[error("{}", messages::unsupported(.feature, .detail))]
    Unsupported {
        /// The missing feature.
        feature: &'static str,
        /// What needed it (a path, a configuration key).
        detail: String,
    },
    /// The caller cancelled the operation through its
    /// [`Cancel`](crate::Cancel) token.
    #[error("{}", messages::CANCELLED)]
    Cancelled,
    /// Content could not be converted between the work tree and the
    /// repository (gitattributes(5)): a `required` filter driver failed,
    /// `working-tree-encoding` names an encoding the content is not in, or
    /// `core.safecrlf=true` refuses a line ending conversion that would
    /// not survive a round trip. Exit code 128.
    #[error("{message}")]
    Conversion {
        /// The file, relative to the top of the work tree.
        path: BString,
        /// git's message for the problem.
        message: String,
        /// What git prints before the message (a `hint:`, the messages of
        /// a failing filter).
        diagnostics: Vec<Diagnostic>,
    },
    /// A name that is not a valid attribute name (gitattributes(5): ASCII
    /// letters, digits, `-`, `_` and `.`, not starting with `-`; the
    /// `builtin_` prefix is reserved). Exit code 128.
    #[error("{}", messages::invalid_attribute(.name))]
    InvalidAttribute {
        /// The name.
        name: BString,
    },
    /// An argument given to the call is not valid: a pathspec or a
    /// regular expression of [`LogOptions`](crate::LogOptions), a line
    /// range of [`BlameOptions`](crate::BlameOptions) (git: exit code 128,
    /// like every `fatal:`).
    #[error("{message}")]
    InvalidArgument {
        /// The argument as given.
        argument: String,
        /// git's message for the problem.
        message: String,
    },
    /// [`Repository::describe`](crate::Repository::describe) found no
    /// name for the commit (git: exit code 128).
    #[error("{message}")]
    NoName {
        /// The commit.
        id: ObjectId,
        /// git's message (`No names found, cannot describe anything.`,
        /// `No tags can describe '<id>'.` ...).
        message: String,
    },
    /// The path is not in the commit
    /// ([`Repository::blame`](crate::Repository::blame); git: exit code
    /// 128).
    #[error("{message}")]
    PathNotFound {
        /// The path.
        path: BString,
        /// git's message (`no such path <path> in <rev>`).
        message: String,
    },
    /// No credential could be had: the credential helpers supplied none
    /// (the library does not prompt), the URL cannot be used, or the
    /// `credential.*` configuration is invalid. Exit code 128.
    #[error("{message}")]
    Credential {
        /// git's message, e.g. `could not read Username for
        /// 'https://example.com': terminal prompts disabled`.
        message: String,
    },
    /// A lock file another writer holds (another process, thread or
    /// handle): `index.lock`, the lock of a reference or of
    /// `packed-refs`. Nothing was changed; the call can be repeated once
    /// the other writer is done (`core.filesRefLockTimeout` and
    /// `core.packedRefsTimeout` say how long reference locks are waited
    /// for).
    #[error("{message}")]
    Locked {
        /// The lock file.
        path: BString,
        /// git's message for the situation.
        message: String,
    },
    /// The operation conflicts with the state of the repository and was
    /// refused without changing anything: local changes a switch, merge or
    /// pick would overwrite, a reference that is not at the expected value,
    /// a branch that exists already or is checked out in another worktree,
    /// unmerged paths, another operation in progress (or none, for
    /// [`Repository::continue_operation`](crate::Repository::continue_operation)),
    /// an impossible fast-forward. Conflicts of a merge itself are not an
    /// error but an outcome ([`MergeOutcome::Conflicts`](crate::MergeOutcome::Conflicts)).
    #[error("{message}")]
    Conflict {
        /// git's message for the situation.
        message: String,
        /// The paths in the way (the files a switch would overwrite);
        /// empty when the conflict is not about files.
        paths: Vec<BString>,
        /// What git prints before the message (the files a switch would
        /// overwrite, for example).
        diagnostics: Vec<Diagnostic>,
    },
    /// A reference the operation works on does not exist (a branch or tag
    /// to delete, rename or switch to).
    #[error("{message}")]
    ReferenceNotFound {
        /// The name as given to the call.
        name: BString,
        /// git's message for the situation.
        message: String,
    },
    /// A hook the operation runs (`pre-commit`, `commit-msg`) refused:
    /// it exited with a code other than 0.
    #[error("{}", messages::hook_failed(.hook, *.code))]
    HookFailed {
        /// The hook event (`pre-commit`).
        hook: String,
        /// Its exit code.
        code: i32,
        /// What the hook wrote to its standard output and standard error.
        output: BString,
    },
    /// A commit would record no change ([`CommitOptions::allow_empty`](crate::CommitOptions::allow_empty)
    /// allows it).
    #[error("{}", messages::NOTHING_TO_COMMIT)]
    NothingToCommit,
    /// The operation refuses the request as given: an empty commit
    /// message, a reset mode that does not go with paths, a work tree file
    /// that could not be written.
    #[error("{message}")]
    Refused {
        /// git's message for the problem.
        message: String,
        /// What git prints before the message.
        diagnostics: Vec<Diagnostic>,
    },
    /// The server refused the login (wrong or missing credentials; the
    /// library asks only the credential helpers or the
    /// [`credentials`](crate::FetchOptions::credentials) callback). Exit
    /// code 128.
    #[error("{message}")]
    Authentication {
        /// git's message, e.g. `Authentication failed for '<url>'`.
        message: String,
    },
    /// The other side could not be reached, or the connection broke
    /// (`the remote end hung up unexpectedly`). Exit code 128.
    #[error("{message}")]
    Network {
        /// git's message.
        message: String,
    },
    /// A fetch, push or clone failed for another reason: the protocol, the
    /// pack, a ref the remote does not have, an error the server sent.
    /// Exit code 128.
    #[error("{message}")]
    Transfer {
        /// git's message.
        message: String,
    },
    /// A maintenance operation ([`Repository::gc`](crate::Repository::gc),
    /// [`Repository::repack`](crate::Repository::repack),
    /// [`Repository::prune`](crate::Repository::prune), ...) failed: a
    /// broken reference or object made it stop before it could lose data,
    /// a file could not be written, or a setting is invalid.
    #[error("{message}")]
    Maintenance {
        /// git's message for the problem.
        message: String,
        /// What git prints before the message.
        diagnostics: Vec<Diagnostic>,
    },
    /// A path given to a [`TreeEditor`](crate::TreeEditor) cannot be in
    /// a tree. Exit code 128.
    #[error("invalid path '{path}': {problem}")]
    InvalidTreePath {
        /// The path as given.
        path: BString,
        /// What is wrong with it.
        problem: crate::TreePathProblem,
    },
    /// An edit of a [`TreeEditor`](crate::TreeEditor) does not fit the
    /// tree. Exit code 128.
    #[error("'{path}': {conflict}")]
    TreeEditConflict {
        /// The path as given.
        path: BString,
        /// What is in the way.
        conflict: crate::TreeConflict,
    },
    /// Writing the output of an operation that streams its result failed
    /// ([`Repository::archive`](crate::Repository::archive): the writer
    /// returned an error). Exit code 128.
    #[error("cannot write the output: {source}")]
    Output {
        /// The error of the writer.
        #[source]
        source: std::io::Error,
    },
    /// [`Repository::remove`](crate::Repository::remove) left paths alone
    /// because they lie outside the sparse checkout (git prints the list
    /// and exits with 1). The other paths were removed: they are in
    /// `done`. Exit code 1.
    #[error("{}", messages::outside_sparse(.paths))]
    OutsideSparse {
        /// The pathspecs and paths outside the sparse checkout.
        paths: Vec<BString>,
        /// What was removed (`rm '<path>'`).
        done: Vec<BString>,
    },
}

impl Error {
    /// The exit code a command line client uses for this error: git's 128
    /// for everything it reports with `fatal:` (also [`Error::Locked`],
    /// [`Error::Conflict`], [`Error::ReferenceNotFound`] and
    /// [`Error::Maintenance`]), 130 (interrupted) for a cancelled
    /// operation, and 1 for a failed hook, for a commit with nothing to
    /// commit (`git commit` exits with 1 there) and for
    /// [`Error::OutsideSparse`].
    #[must_use]
    pub fn exit_code(&self) -> i32 {
        match self {
            Error::Cancelled => 130,
            Error::HookFailed { .. } | Error::NothingToCommit | Error::OutsideSparse { .. } => 1,
            _ => 128,
        }
    }

    /// What git prints before the `fatal:` line. Empty for most errors.
    #[must_use]
    pub fn diagnostics(&self) -> &[Diagnostic] {
        match self {
            Error::Open { diagnostics, .. }
            | Error::Create { diagnostics, .. }
            | Error::Revision { diagnostics, .. }
            | Error::Conversion { diagnostics, .. }
            | Error::Conflict { diagnostics, .. }
            | Error::Refused { diagnostics, .. }
            | Error::Maintenance { diagnostics, .. } => diagnostics,
            _ => &[],
        }
    }

    pub(crate) fn io(path: impl Into<PathBuf>, source: std::io::Error) -> Error {
        Error::Io {
            path: path.into(),
            source,
        }
    }

    pub(crate) fn corrupt(source: impl std::error::Error + Send + Sync + 'static) -> Error {
        Error::Corrupt {
            message: source.to_string(),
            source: Some(Box::new(source)),
        }
    }

    pub(crate) fn corrupt_message(message: impl Into<String>) -> Error {
        Error::Corrupt {
            message: message.into(),
            source: None,
        }
    }

    pub(crate) fn config(e: impl std::fmt::Display) -> Error {
        Error::Config {
            message: e.to_string(),
        }
    }
}

/// The result type of the library API.
pub type Result<T, E = Error> = std::result::Result<T, E>;
