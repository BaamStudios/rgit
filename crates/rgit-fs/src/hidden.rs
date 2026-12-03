// SPDX-License-Identifier: MIT
//! `core.hideDotFiles`: on Windows the `.git` directory (and with `true`
//! every file or directory whose name starts with a dot that git creates
//! in the work tree) carries the "hidden" attribute. Nothing happens on
//! other platforms.

use std::path::Path;
use std::sync::atomic::{AtomicU8, Ordering};

/// The values of `core.hideDotFiles`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HideDotFiles {
    /// `false`: nothing is hidden.
    False,
    /// `dotGitOnly` (the default): the `.git` directory of a work tree.
    DotGitOnly,
    /// `true`: all names starting with a dot, `.git` included.
    True,
}

impl HideDotFiles {
    /// The setting `value` names (`true`/`false` in any boolean spelling,
    /// or `dotGitOnly`); `None` for anything else.
    #[must_use]
    pub fn parse(value: &str) -> Option<Self> {
        match value.to_ascii_lowercase().as_str() {
            "dotgitonly" => Some(Self::DotGitOnly),
            "true" | "yes" | "on" | "1" => Some(Self::True),
            "false" | "no" | "off" | "0" => Some(Self::False),
            _ => None,
        }
    }
}

static MODE: AtomicU8 = AtomicU8::new(1);

/// Remembers `core.hideDotFiles` for [`hide_if_dot_file`].
pub fn set_hide_dot_files(mode: HideDotFiles) {
    MODE.store(mode as u8, Ordering::Relaxed);
}

/// Whether `.git` itself is hidden (`dotGitOnly` or `true`).
#[must_use]
pub fn hides_dot_git(mode: HideDotFiles) -> bool {
    mode != HideDotFiles::False
}

/// Sets the hidden attribute of `path` (Windows only; an error is of no
/// consequence to the caller).
pub fn set_hidden(path: &Path) {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 2;
        unsafe extern "system" {
            fn GetFileAttributesW(name: *const u16) -> u32;
            fn SetFileAttributesW(name: *const u16, attributes: u32) -> i32;
        }
        let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
        // SAFETY: `wide` is a NUL-terminated wide string that outlives the
        // calls.
        unsafe {
            let attributes = GetFileAttributesW(wide.as_ptr());
            if attributes != u32::MAX {
                SetFileAttributesW(wide.as_ptr(), attributes | FILE_ATTRIBUTE_HIDDEN);
            }
        }
    }
    #[cfg(not(windows))]
    let _ = path;
}

/// With `core.hideDotFiles=true`: hides `path` when the last component of
/// `rel` (what git created there) starts with a dot.
pub fn hide_if_dot_file(path: &Path, rel: &[u8]) {
    if !cfg!(windows) || MODE.load(Ordering::Relaxed) != HideDotFiles::True as u8 {
        return;
    }
    let name = rel.rsplit(|&b| b == b'/').next().unwrap_or(rel);
    if name.first() == Some(&b'.') {
        set_hidden(path);
    }
}
