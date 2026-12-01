// SPDX-License-Identifier: MIT
//! The directory the process was started in.
//!
//! git does not remove the directory it was started in (before `-C`)
//! when a change leaves it empty, and refuses changes that would have to
//! remove it (Documentation/git.adoc does not say so; observed with the
//! `git` binary): a shell standing in a deleted directory has nothing
//! left to work with. [`record`] notes the directory at start-up and
//! [`is_startup_dir`] recognizes it, by its device and inode on Unix.

use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug)]
struct Startup {
    path: PathBuf,
    #[cfg(unix)]
    id: (u64, u64),
}

static STARTUP: OnceLock<Option<Startup>> = OnceLock::new();

/// Environment variable that hands the start-up directory to a child
/// that does part of the work in another directory (`stash` runs `clean`
/// at the top of the work tree); rgit's own, not git's.
pub const ENV: &str = "RGIT_STARTUP_CWD";

fn read() -> Option<Startup> {
    let path = std::env::var_os(ENV)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .map_or_else(std::env::current_dir, Ok)
        .ok()?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let meta = std::fs::metadata(&path).ok()?;
        Some(Startup {
            path,
            id: (meta.dev(), meta.ino()),
        })
    }
    #[cfg(not(unix))]
    {
        let path = std::fs::canonicalize(&path).unwrap_or(path);
        Some(Startup { path })
    }
}

/// Notes the current directory (or the one [`ENV`] names) as the start-up
/// directory; only the first call counts. A directory that no longer
/// exists is not noted.
pub fn record() {
    STARTUP.get_or_init(read);
}

/// The start-up directory, if [`record`] noted one.
pub fn startup_dir() -> Option<&'static Path> {
    STARTUP.get()?.as_ref().map(|s| s.path.as_path())
}

/// Whether `dir` is the start-up directory. A path whose last component
/// differs is told apart without a `stat`.
pub fn is_startup_dir(dir: &Path) -> bool {
    let Some(Some(s)) = STARTUP.get() else {
        return false;
    };
    if dir.file_name().is_some() && dir.file_name() != s.path.file_name() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir() && (m.dev(), m.ino()) == s.id)
    }
    #[cfg(not(unix))]
    {
        std::fs::canonicalize(dir).is_ok_and(|p| p == s.path)
    }
}
