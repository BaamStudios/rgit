// SPDX-License-Identifier: MIT
//! Removing files the way git does on every platform.

use std::fs;
use std::io;
use std::path::Path;

/// Removes the file or symbolic link `path`; a real directory is an error
/// (on Windows an empty one is removed, like git's `unlink` does).
///
/// On Windows a directory or a link to one is removed with `rmdir`
/// (`remove_file` is refused with "Access is denied"), and a file with the
/// read-only attribute loses it first, as `unlink` does there.
///
/// # Errors
/// If the file cannot be removed.
pub fn remove_file(path: impl AsRef<Path>) -> io::Result<()> {
    let path = path.as_ref();
    let err = match fs::remove_file(path) {
        Ok(()) => return Ok(()),
        Err(e) => e,
    };
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        if let Ok(meta) = fs::symlink_metadata(path) {
            // Git for Windows' unlink of a directory is an rmdir: it fails
            // with "Directory not empty" where Unix says "Is a directory".
            if meta.file_type().is_symlink_dir() || meta.is_dir() {
                return fs::remove_dir(path);
            }
            let mut perm = meta.permissions();
            if perm.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                perm.set_readonly(false);
                if fs::set_permissions(path, perm).is_ok() {
                    return fs::remove_file(path);
                }
            }
        }
    }
    Err(err)
}
