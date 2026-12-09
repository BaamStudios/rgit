// SPDX-License-Identifier: MIT
//! `core.longpaths`: Git for Windows cannot touch a path of `MAX_PATH`
//! (260) characters or more unless the setting is on. The limits differ
//! by call (observed with Git for Windows 2.56.1, the length is that of
//! the absolute path in UTF-16 units):
//!
//! | call | fails from |
//! |---|---|
//! | create or open a file | 260 |
//! | `lstat` | 261 |
//! | create a directory | 248 |
//! | read a directory | 258 (the name and `\*` must fit) |
//!
//! The failure is `ENAMETOOLONG` ("Filename too long"). Nothing happens on
//! other platforms.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

static ENABLED: AtomicBool = AtomicBool::new(false);

/// Remembers `core.longpaths` for the checks of this module.
pub fn set_long_paths(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

/// Whether `core.longpaths` is on.
#[must_use]
pub fn long_paths() -> bool {
    ENABLED.load(Ordering::Relaxed)
}

/// The system's `ERROR_FILENAME_EXCED_RANGE`.
const ERROR_FILENAME_EXCED_RANGE: i32 = 206;

/// What the path-length check applies to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Call {
    /// Creating or opening a file.
    Open,
    /// `lstat`.
    Stat,
    /// Creating a directory.
    Mkdir,
    /// Reading a directory.
    ReadDir,
}

impl Call {
    /// The shortest absolute path (in UTF-16 units) the call fails for.
    #[must_use]
    pub const fn limit(self) -> usize {
        match self {
            Call::Open => 260,
            Call::Stat => 261,
            Call::Mkdir => 248,
            Call::ReadDir => 258,
        }
    }
}

/// Whether a path of `len` UTF-16 units is too long for `call` (without
/// `core.longpaths`).
#[must_use]
pub fn exceeds(call: Call, len: usize) -> bool {
    cfg!(windows) && len >= call.limit()
}

/// The length of `path` made absolute, in UTF-16 units, without a `\\?\`
/// prefix. `0` outside Windows.
#[must_use]
pub fn absolute_len(path: &Path) -> usize {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        let units = |p: &Path| p.as_os_str().encode_wide().count();
        let raw = units(path);
        let n = if path.is_absolute() {
            raw
        } else {
            match crate::path::current_dir() {
                // A relative path joins the current directory with `\`.
                Ok(cwd) => units(&cwd) + 1 + raw,
                Err(_) => raw,
            }
        };
        // `\\?\C:\x` is `C:\x`.
        let prefixed = path.as_os_str().to_string_lossy().starts_with(r"\\?\");
        if prefixed { n.saturating_sub(4) } else { n }
    }
    #[cfg(not(windows))]
    {
        let _ = path;
        0
    }
}

/// Whether git sees the file at `path` as missing, not as a file it cannot
/// examine: its directory is too long to be read (observed: such a file
/// shows as deleted, one in a readable directory as modified).
#[must_use]
pub fn directory_unreadable(path: &Path) -> bool {
    cfg!(windows)
        && !long_paths()
        && path
            .parent()
            .is_some_and(|d| absolute_len(d) >= Call::ReadDir.limit())
}

/// `Err` with `ENAMETOOLONG` when `path` is too long for `call` and
/// `core.longpaths` is off (Windows only).
///
/// # Errors
/// The "Filename too long" error.
pub fn check(call: Call, path: &Path) -> io::Result<()> {
    if cfg!(windows) && !long_paths() && absolute_len(path) >= call.limit() {
        return Err(io::Error::from_raw_os_error(ERROR_FILENAME_EXCED_RANGE));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn limits_apply_only_on_windows() {
        assert!(!exceeds(Call::Open, 259));
        assert_eq!(exceeds(Call::Open, 260), cfg!(windows));
        assert_eq!(exceeds(Call::Mkdir, 248), cfg!(windows));
        assert!(!exceeds(Call::Mkdir, 247));
    }

    #[cfg(not(windows))]
    #[test]
    fn check_passes_everywhere_else() {
        let long = "a/".repeat(300);
        assert!(check(Call::Open, Path::new(&long)).is_ok());
    }
}
