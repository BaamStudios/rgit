// SPDX-License-Identifier: MIT
//! The legacy graft file (`$GIT_DIR/info/grafts`, `$GIT_GRAFT_FILE`,
//! `gitrepository-layout(5)`): one line per commit, `<commit> <parent>...`,
//! that overrides the parents the history sees. Superseded by
//! `git replace --graft`.
//!
//! Nothing here prints: malformed lines come back as [`Diagnostic`]s
//! (`error: bad graft data: <line>`), and the deprecation hint git shows
//! when it reads the file is left to the caller ([`Lazy::on_read`]).

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use rgit_config::Environment;
use rgit_hash::{HashKind, ObjectId};

use crate::error::Diagnostic;

/// Grafted parents by commit.
pub type Grafts = HashMap<ObjectId, Vec<ObjectId>>;

/// `bad graft data: <line>`.
pub fn bad_graft_data(line: &str) -> String {
    format!("bad graft data: {line}")
}

/// The graft file of the repository at `common_dir`: `GIT_GRAFT_FILE` of
/// `env` if set and not empty, else `<common dir>/info/grafts`.
pub fn file(common_dir: &Path, env: &dyn Environment) -> PathBuf {
    match env.var("GIT_GRAFT_FILE") {
        Some(f) if !f.is_empty() => PathBuf::from(f),
        _ => common_dir.join("info").join("grafts"),
    }
}

/// One line of the graft file: `None` for blank lines and comments,
/// `Some(Err(()))` for a malformed one.
#[allow(clippy::result_unit_err)]
pub fn parse_line(hash: HashKind, line: &str) -> Option<Result<(ObjectId, Vec<ObjectId>), ()>> {
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    // `<id>( <id>)*`, separated by single spaces.
    let mut ids = Vec::new();
    for word in line.split(' ') {
        if word.len() != hash.hex_len() {
            return Some(Err(()));
        }
        match ObjectId::from_hex(hash, word.as_bytes()) {
            Ok(id) => ids.push(id),
            Err(_) => return Some(Err(())),
        }
    }
    let commit = ids.remove(0);
    Some(Ok((commit, ids)))
}

/// Parse the content of a graft file: the grafts and, for every malformed
/// line, the `error: bad graft data: <line>` git reports.
pub fn parse(data: &[u8], hash: HashKind) -> (Grafts, Vec<Diagnostic>) {
    let mut grafts = Grafts::new();
    let mut bad = Vec::new();
    for line in String::from_utf8_lossy(data).lines() {
        match parse_line(hash, line.trim_end()) {
            None => {}
            Some(Ok((commit, parents))) => {
                grafts.insert(commit, parents);
            }
            Some(Err(())) => bad.push(Diagnostic::error(bad_graft_data(line))),
        }
    }
    (grafts, bad)
}

/// Called once when a [`Lazy`] reads its file, with the problems found.
pub type OnRead = Box<dyn Fn(&[Diagnostic]) + Send + Sync>;

/// The graft file as the history uses it: located when the repository is
/// opened, read when the first parents are asked for. Thread-safe.
#[derive(Default)]
pub struct Lazy {
    source: Option<(PathBuf, HashKind)>,
    on_read: Option<OnRead>,
    grafts: OnceLock<(Grafts, Vec<Diagnostic>)>,
}

impl std::fmt::Debug for Lazy {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Lazy")
            .field("source", &self.source)
            .finish_non_exhaustive()
    }
}

impl Lazy {
    /// The graft file `path`, if it exists.
    pub fn new(path: PathBuf, hash: HashKind) -> Lazy {
        Lazy {
            source: path.exists().then_some((path, hash)),
            on_read: None,
            grafts: OnceLock::new(),
        }
    }

    /// Whether the file has been read.
    pub fn is_loaded(&self) -> bool {
        self.grafts.get().is_some()
    }

    /// Whether there is a graft file at all.
    pub fn exists(&self) -> bool {
        self.source.is_some()
    }

    /// Call `f` once, when the file is read, with the malformed lines (the
    /// command line prints them and the deprecation hint).
    #[must_use]
    pub fn on_read(mut self, f: OnRead) -> Lazy {
        self.on_read = Some(f);
        self
    }

    fn loaded(&self) -> Option<&(Grafts, Vec<Diagnostic>)> {
        let (path, hash) = self.source.as_ref()?;
        Some(self.grafts.get_or_init(|| {
            let Ok(data) = std::fs::read(path) else {
                return (Grafts::new(), Vec::new());
            };
            let (grafts, bad) = parse(&data, *hash);
            if let Some(f) = &self.on_read {
                f(&bad);
            }
            (grafts, bad)
        }))
    }

    /// The grafted parents of `commit`, if it has a graft entry.
    pub fn parents(&self, commit: &ObjectId) -> Option<&[ObjectId]> {
        self.loaded()?.0.get(commit).map(Vec::as_slice)
    }

    /// The malformed lines of the file (read now if it was not yet).
    pub fn problems(&self) -> &[Diagnostic] {
        self.loaded().map_or(&[], |(_, bad)| bad.as_slice())
    }

    /// Read the file now, as git does when a command parses its first
    /// commit.
    pub fn touch(&self) {
        let _ = self.loaded();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn graft_lines() {
        let h = HashKind::Sha1;
        let a = "1".repeat(40);
        let b = "2".repeat(40);
        let id = |s: &str| ObjectId::from_hex(h, s.as_bytes()).unwrap();
        assert_eq!(parse_line(h, ""), None);
        assert_eq!(parse_line(h, "# comment"), None);
        assert_eq!(parse_line(h, &a), Some(Ok((id(&a), vec![]))));
        assert_eq!(
            parse_line(h, &format!("{a} {b}")),
            Some(Ok((id(&a), vec![id(&b)])))
        );
        assert_eq!(parse_line(h, "junk"), Some(Err(())));
        assert_eq!(parse_line(h, &format!("{a}  {b}")), Some(Err(())));
        assert_eq!(parse_line(h, &format!("{a} zz")), Some(Err(())));
    }
}
