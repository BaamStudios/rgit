// SPDX-License-Identifier: MIT
//! What a blame needs before the computation, shared by `git blame` and
//! the library: the final version from the work tree (a pseudo commit on
//! top of `HEAD`), the history turned around for `--reverse`, the commits
//! of `blame.ignoreRevsFile` and the textconv filter of each version.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;

use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_index::{Index, Stage};
use rgit_object::Object;

use super::{Blob, Error, Scoreboard, TextConv};
use crate::Repo;

/// Why the work tree version cannot be blamed.
#[derive(Debug)]
pub enum WorkTreeError<E> {
    /// The path is neither in the index nor in a parent
    /// (`no such path '<path>' in HEAD`).
    NoSuchPath,
    /// An object could not be read.
    Missing(ObjectId),
    /// The file could not be read (the caller's error).
    Read(E),
}

impl<E> From<Error> for WorkTreeError<E> {
    fn from(e: Error) -> Self {
        match e {
            Error::Missing(id) => WorkTreeError::Missing(id),
        }
    }
}

/// The final version of `path` as a pseudo commit (`git blame` without a
/// revision, or `--contents`): its parents are `parents` (`HEAD`, or the
/// given commit), plus the commits of `MERGE_HEAD` for the work tree. The
/// other files of the pseudo commit are the stage-0 entries of `index`.
///
/// For the work tree (`contents` is `None`) a path that is in neither the
/// index nor a parent is refused before `read` is called; `read` gives
/// the file in blob form (converted as `git add` would). The content goes
/// through the scoreboard's textconv filter. Returns the pseudo commit's
/// node and the origin to start the blame from.
///
/// # Errors
/// [`WorkTreeError`].
#[allow(clippy::too_many_arguments)]
pub fn work_tree_origin<E>(
    sb: &mut Scoreboard<'_>,
    repo: &Repo,
    index: Option<&Index>,
    path: &[u8],
    mut parents: Vec<ObjectId>,
    contents: Option<Vec<u8>>,
    read: impl FnOnce() -> Result<Vec<u8>, E>,
    now: i64,
) -> Result<(usize, usize), WorkTreeError<E>> {
    let work_tree = contents.is_none();
    if work_tree {
        parents.extend(merge_heads(repo));
    }
    let (tracked, in_index) = index.map(|i| index_paths(i, path)).unwrap_or_default();
    if work_tree && !in_index {
        let mut found = false;
        for p in &parents {
            let n = sb.commit(p)?;
            found |= sb.has_path(n, path)?;
        }
        if !found {
            return Err(WorkTreeError::NoSuchPath);
        }
    }
    let data = match contents {
        Some(data) => data,
        None => read().map_err(WorkTreeError::Read)?,
    };
    let blob = rgit_hash::hash_object(repo.hash, "blob", &data)
        .unwrap_or_else(|_| ObjectId::null(repo.hash));
    let mut flat = tracked;
    flat.insert(path.to_vec(), (0o100644, blob));
    let n = sb.fake_commit(parents, now, flat);
    let data = match &sb.textconv {
        Some(conv) => conv(path, data),
        None => data,
    };
    Ok((n, sb.origin_with(n, path, blob, Rc::new(Blob::new(data)))))
}

/// The commits in `MERGE_HEAD`.
#[must_use]
pub fn merge_heads(repo: &Repo) -> Vec<ObjectId> {
    std::fs::read_to_string(repo.setup.git_dir.join("MERGE_HEAD"))
        .unwrap_or_default()
        .lines()
        .filter_map(|l| ObjectId::from_hex(repo.hash, l.trim().as_bytes()).ok())
        .collect()
}

/// The stage 0 entries of the index, and whether `path` is in it at any
/// stage.
#[must_use]
pub fn index_paths(index: &Index, path: &[u8]) -> (BTreeMap<Vec<u8>, (u32, ObjectId)>, bool) {
    let mut out = BTreeMap::new();
    let mut found = false;
    for e in index.entries() {
        found |= e.path() == path;
        if e.stage() == Stage::MERGED {
            out.insert(e.path().to_vec(), (e.mode.0, e.id));
        }
    }
    (out, found)
}

/// The parents of commit `id` (none when it cannot be read).
#[must_use]
pub fn commit_parents(repo: &Repo, id: &ObjectId) -> Vec<ObjectId> {
    match repo.read_object(id) {
        Some(Object::Commit(c)) => c.parents().unwrap_or_default(),
        _ => Vec::new(),
    }
}

/// For `--reverse`: the children of the commits between `start` and `end`
/// (reachable from `end`, and `start` itself), towards `end`, older
/// children first ([`Scoreboard::reverse`] takes them).
#[must_use]
pub fn children_towards(
    repo: &Repo,
    start: &ObjectId,
    end: &ObjectId,
    first_parent: bool,
) -> HashMap<ObjectId, Vec<ObjectId>> {
    let parents = |id: &ObjectId| -> Vec<ObjectId> {
        let mut p = commit_parents(repo, id);
        if first_parent {
            p.truncate(1);
        }
        p
    };
    // Everything reachable from `start` is outside the range.
    let mut below = HashSet::new();
    let mut todo = vec![*start];
    while let Some(id) = todo.pop() {
        if below.insert(id) {
            todo.extend(parents(&id));
        }
    }
    let mut children: HashMap<ObjectId, Vec<ObjectId>> = HashMap::new();
    let mut seen = HashSet::new();
    let mut todo = vec![*end];
    while let Some(id) = todo.pop() {
        if below.contains(&id) || !seen.insert(id) {
            continue;
        }
        for p in parents(&id) {
            children.entry(p).or_default().push(id);
            todo.push(p);
        }
    }
    // Older children first.
    let time = |id: &ObjectId| match repo.read_object(id) {
        Some(Object::Commit(c)) => c
            .committer()
            .and_then(|s| s.time())
            .map_or(0, |t| t.seconds),
        _ => 0,
    };
    for list in children.values_mut() {
        list.sort_by_cached_key(time);
    }
    children
}

/// The files of `blame.ignoreRevsFile` (relative names below `top`, the
/// top of the work tree), then `extra` (`--ignore-revs-file`, relative to
/// the current directory); an empty name forgets the files before it.
#[must_use]
pub fn ignore_revs_files<S: AsRef<str>>(
    config: &ConfigSet,
    top: Option<&Path>,
    extra: &[S],
) -> Vec<PathBuf> {
    let mut files: Vec<PathBuf> = Vec::new();
    let add = |files: &mut Vec<PathBuf>, name: &str, base: Option<&Path>| {
        if name.is_empty() {
            files.clear();
        } else {
            let path = Path::new(name);
            files.push(match base {
                Some(b) if path.is_relative() => b.join(path),
                _ => path.to_path_buf(),
            });
        }
    };
    for e in config.get_all("blame.ignorerevsfile") {
        let name = e.value.as_ref().map(|v| v.to_string()).unwrap_or_default();
        add(&mut files, &name, top);
    }
    for name in extra {
        add(&mut files, name.as_ref(), None);
    }
    files
}

/// Why an ignore-revs file cannot be used.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IgnoreRevsError {
    /// The file cannot be read.
    CannotOpen(PathBuf),
    /// A line is not a full object name (the line, trimmed).
    InvalidName(Vec<u8>),
}

impl std::fmt::Display for IgnoreRevsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        use crate::messages::blame as msg;
        f.write_str(&match self {
            IgnoreRevsError::CannotOpen(p) => msg::cannot_open_revs_file(&p.to_string_lossy()),
            IgnoreRevsError::InvalidName(l) => {
                msg::invalid_object_name(&String::from_utf8_lossy(l))
            }
        })
    }
}

/// Add the commits listed in `files` (full object names, one per line,
/// `#` starts a comment) to `out`.
///
/// # Errors
/// The first file that cannot be read, the first line that is not an
/// object name.
pub fn read_ignore_revs(
    files: &[PathBuf],
    hash: HashKind,
    out: &mut HashSet<ObjectId>,
) -> Result<(), IgnoreRevsError> {
    for f in files {
        let data = std::fs::read(f).map_err(|_| IgnoreRevsError::CannotOpen(f.clone()))?;
        for line in data.split(|&b| b == b'\n') {
            let line = match line.iter().position(|&b| b == b'#') {
                Some(i) => &line[..i],
                None => line,
            };
            let line = line.trim_ascii();
            if line.is_empty() {
                continue;
            }
            let id = ObjectId::from_hex(hash, line)
                .map_err(|_| IgnoreRevsError::InvalidName(line.to_vec()))?;
            out.insert(id);
        }
    }
    Ok(())
}

/// The textconv filter of a blame: every version of a file goes through
/// the textconv program `lookup` gives for its path (each path looked up
/// once; `None`: no filter), run with its temporary file in `tmp_dir` and
/// the environment `env` (a library passes [`crate::Repo::child_env`]). A
/// failing program leaves the content as it is.
#[must_use]
pub fn textconv_filter<'r>(
    lookup: impl Fn(&[u8]) -> Option<String> + 'r,
    tmp_dir: PathBuf,
    env: rgit_config::ChildEnv,
) -> TextConv<'r> {
    let commands: std::cell::RefCell<HashMap<Vec<u8>, Option<String>>> =
        std::cell::RefCell::new(HashMap::new());
    Box::new(move |p: &[u8], data: Vec<u8>| {
        let cmd = commands
            .borrow_mut()
            .entry(p.to_vec())
            .or_insert_with(|| lookup(p))
            .clone();
        match cmd {
            Some(cmd) => {
                crate::diff::driver::run_textconv_with(&cmd, &data, &tmp_dir, &env).unwrap_or(data)
            }
            None => data,
        }
    })
}
