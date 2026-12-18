// SPDX-License-Identifier: MIT
//! The system and global configuration files, read once per process
//! (#952).
//!
//! A command used to read and parse them several times: for the trace2
//! settings, for the protected configuration of the repository setup, for
//! the early look at the configuration, for the command itself. The
//! entries of the two scopes are the same every time as long as the files
//! hold no `include` (an `includeIf` depends on the repository) and have
//! not changed, so they are kept after the first read and handed out
//! again. A file is looked at again by its size, modification time and
//! inode, which also catches a write of this process.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use rgit_config::sources::{self, RepoConfig, ScopeFilter};
use rgit_config::{
    CommandLine, ConfigSet, Entry, Environment, Error, LoadOptions, RepoFacts, SystemEnv,
};
use rgit_repo::ProtectedConfig;

/// What identifies a version of a file.
#[derive(Clone, PartialEq, Eq)]
struct Stamp {
    len: u64,
    modified: Option<SystemTime>,
    ino: u64,
    ctime: (i64, i64),
}

fn stamp(path: &std::path::Path) -> Option<Stamp> {
    let meta = std::fs::metadata(path).ok()?;
    #[cfg(unix)]
    let (ino, ctime) = {
        use std::os::unix::fs::MetadataExt;
        (meta.ino(), (meta.ctime(), meta.ctime_nsec()))
    };
    #[cfg(not(unix))]
    let (ino, ctime) = (0, (0, 0));
    Some(Stamp {
        len: meta.len(),
        modified: meta.modified().ok(),
        ino,
        ctime,
    })
}

struct Memo {
    files: Vec<(PathBuf, Option<Stamp>)>,
    /// `None`: the files have includes (or cannot be read as a whole),
    /// every load reads them on its own.
    entries: Option<Arc<Vec<Entry>>>,
}

static MEMO: Mutex<Option<Memo>> = Mutex::new(None);

fn files_of(env: &dyn Environment) -> Vec<(PathBuf, Option<Stamp>)> {
    sources::system_config_path(env)
        .into_iter()
        .chain(sources::global_config_paths(env))
        .map(|p| {
            let s = stamp(&p);
            (p, s)
        })
        .collect()
}

fn is_include(name: &[u8]) -> bool {
    let starts = |prefix: &[u8]| {
        name.len() >= prefix.len() && name[..prefix.len()].eq_ignore_ascii_case(prefix)
    };
    starts(b"include.") || starts(b"includeif.")
}

/// The entries of the system and global files, if they can be shared.
fn system_and_global(env: &dyn Environment) -> Option<Arc<Vec<Entry>>> {
    let files = files_of(env);
    let mut memo = MEMO.lock().ok()?;
    if let Some(m) = memo.as_ref() {
        if m.files == files {
            return m.entries.clone();
        }
    }
    let mut set = ConfigSet::new();
    let filter = ScopeFilter {
        local: false,
        worktree: false,
        command: false,
        ..ScopeFilter::default()
    };
    let loaded = sources::load_standard(
        LoadOptions {
            env,
            repo: None,
            includes: true,
        },
        None,
        &CommandLine::default(),
        filter,
        &mut set,
    );
    let entries = (loaded.is_ok() && !set.entries().iter().any(|e| is_include(&e.name)))
        .then(|| Arc::new(set.entries().to_vec()));
    *memo = Some(Memo {
        files,
        entries: entries.clone(),
    });
    entries
}

/// [`sources::load_standard`], with the system and global scopes taken
/// from the copy this process keeps.
pub fn load_standard(
    opts: LoadOptions<'_>,
    repo: Option<&RepoConfig>,
    command_line: &CommandLine,
    filter: ScopeFilter,
    set: &mut ConfigSet,
) -> Result<(), Error> {
    if filter.system && filter.global {
        if let Some(entries) = system_and_global(opts.env) {
            for e in entries.iter() {
                set.push(e.clone());
            }
            let rest = ScopeFilter {
                system: false,
                global: false,
                ..filter
            };
            return sources::load_standard(opts, repo, command_line, rest, set);
        }
    }
    sources::load_standard(opts, repo, command_line, filter, set)
}

/// The protected configuration (`safe.*`) of the repository setup, read
/// with the shared copy of the system and global files.
pub struct Protected {
    env: SystemEnv,
    command_line: CommandLine,
    cached: Option<ConfigSet>,
}

impl Protected {
    pub fn new(command_line: CommandLine) -> Self {
        Protected {
            env: SystemEnv::default(),
            command_line,
            cached: None,
        }
    }
}

impl ProtectedConfig for Protected {
    fn load(&mut self) -> Result<ConfigSet, rgit_repo::Error> {
        if let Some(c) = &self.cached {
            return Ok(c.clone());
        }
        let mut set = ConfigSet::new();
        let filter = ScopeFilter {
            local: false,
            worktree: false,
            ..ScopeFilter::default()
        };
        load_standard(
            LoadOptions {
                env: &self.env,
                repo: None,
                includes: true,
            },
            None,
            &self.command_line,
            filter,
            &mut set,
        )?;
        self.cached = Some(set.clone());
        Ok(set)
    }

    fn env(&self) -> &dyn Environment {
        &self.env
    }
}

/// The facts about the repository that `includeIf` conditions test, with
/// the current branch read only when a condition asks.
pub struct LazyFacts<'a> {
    git_dir: Option<PathBuf>,
    worktree: Option<PathBuf>,
    read_branch: Box<dyn Fn() -> Option<bstr::BString> + 'a>,
    branch: std::cell::OnceCell<Option<bstr::BString>>,
}

impl<'a> LazyFacts<'a> {
    /// The branch is the one `HEAD` of `git_dir` names.
    pub fn new(git_dir: PathBuf, worktree: Option<PathBuf>) -> Self {
        let dir = git_dir.clone();
        Self::with_branch(Some(git_dir), worktree, move || {
            rgit_refs::read_head_file(&dir).ok().and_then(|h| {
                h.strip_prefix(b"ref: refs/heads/")
                    .map(|r| r.trim_ascii_end().into())
            })
        })
    }

    /// The branch is what `read_branch` returns, when it is needed.
    pub fn with_branch(
        git_dir: Option<PathBuf>,
        worktree: Option<PathBuf>,
        read_branch: impl Fn() -> Option<bstr::BString> + 'a,
    ) -> Self {
        LazyFacts {
            git_dir,
            worktree,
            read_branch: Box::new(read_branch),
            branch: std::cell::OnceCell::new(),
        }
    }
}

impl RepoFacts for LazyFacts<'_> {
    fn git_dir(&self) -> Option<PathBuf> {
        self.git_dir.clone()
    }
    fn worktree(&self) -> Option<PathBuf> {
        self.worktree.clone()
    }
    fn current_branch(&self) -> Option<bstr::BString> {
        self.branch.get_or_init(|| (self.read_branch)()).clone()
    }
}
