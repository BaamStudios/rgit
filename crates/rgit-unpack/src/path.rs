// SPDX-License-Identifier: MIT

//! Which tree paths may be checked out.
//!
//! The rules are those of the index ([`rgit_index::verify_path_with`]: no
//! empty, `.`, `..` or `.git` component in any case, no NUL), with the
//! repository's settings for the paths that a file system may treat as
//! `.git`:
//!
//! - NTFS (`core.protectNTFS`; the reference git refuses these on every
//!   platform unless the setting is false): `.git` followed only by spaces
//!   and dots, `.git` followed by an alternate data stream (`.git::$DATA`),
//!   and the 8.3 short name `git~1`.
//! - HFS+ (`core.protectHFS`, default only on macOS): `.git` with Unicode
//!   characters HFS+ ignores (zero-width joiners, direction marks, ...).
//! - A symbolic link named `.gitmodules` (or an NTFS/HFS+ equivalent) is
//!   refused in any directory.

use rgit_index::Mode;

/// The `core.protect*` switches, `index.maxPathLen` and `core.ignoreCase`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct PathOptions {
    /// `core.ignoreCase`: a work tree file is tracked if the index has its
    /// path in any case, so a file system that folds case does not make
    /// tracked files look like untracked files in the way.
    pub ignore_case: bool,
    /// `core.protectNTFS` (default true, as the reference git behaves).
    pub protect_ntfs: bool,
    /// `core.protectHFS` (default true on macOS only).
    pub protect_hfs: bool,
    /// `index.maxPathLen` (default [`rgit_index::DEFAULT_MAX_PATH_LEN`]).
    pub max_path_len: usize,
}

impl Default for PathOptions {
    fn default() -> Self {
        PathOptions {
            ignore_case: false,
            protect_ntfs: true,
            protect_hfs: cfg!(target_os = "macos"),
            max_path_len: rgit_index::DEFAULT_MAX_PATH_LEN,
        }
    }
}

/// Whether a tree entry at `path` with `mode` may enter the index and the
/// work tree.
pub fn verify_checkout_path(path: &[u8], mode: Mode, opts: PathOptions) -> bool {
    let paths = rgit_index::PathOptions {
        max_len: opts.max_path_len,
        protect_ntfs: opts.protect_ntfs,
        protect_hfs: opts.protect_hfs,
    };
    rgit_index::verify_path_mode(path, mode, &paths)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ok(p: &str, mode: Mode) -> bool {
        verify_checkout_path(
            p.as_bytes(),
            mode,
            PathOptions {
                ignore_case: false,
                protect_ntfs: true,
                protect_hfs: false,
                max_path_len: rgit_index::DEFAULT_MAX_PATH_LEN,
            },
        )
    }

    #[test]
    fn refused() {
        for p in [
            ".git/config",
            ".GIT/x",
            "a/../b",
            "GIT~1",
            ".git.",
            ".git ",
            ".git::$INDEX_ALLOCATION",
            "sub/GIT~1",
        ] {
            assert!(!ok(p, Mode::FILE), "{p}");
        }
        for p in [
            ".gitmodules",
            "sub/.GITMODULES",
            "gitmod~1",
            ".gitmodules .",
        ] {
            assert!(!ok(p, Mode::SYMLINK), "{p}");
            // On Windows a trailing dot or space makes any name invalid.
            let trailing = p.ends_with(['.', ' ']);
            assert_eq!(ok(p, Mode::FILE), !(cfg!(windows) && trailing), "{p}");
        }
        // A backslash separates directories on Windows (core.protectNTFS).
        assert_eq!(ok("a\\b", Mode::FILE), !cfg!(windows));
        assert!(ok(".gitx", Mode::FILE));
        assert!(ok("x.gitmodules", Mode::SYMLINK));
        let hfs = PathOptions {
            ignore_case: false,
            protect_ntfs: false,
            protect_hfs: true,
            max_path_len: rgit_index::DEFAULT_MAX_PATH_LEN,
        };
        assert!(!verify_checkout_path(
            ".g\u{200c}it".as_bytes(),
            Mode::FILE,
            hfs
        ));
        assert!(verify_checkout_path(
            ".g\u{200c}it".as_bytes(),
            Mode::FILE,
            PathOptions {
                ignore_case: false,
                protect_ntfs: true,
                protect_hfs: false,
                max_path_len: rgit_index::DEFAULT_MAX_PATH_LEN,
            }
        ));
    }
}
