// SPDX-License-Identifier: MIT
//! Renaming over an existing file.

use std::io;
use std::path::Path;

/// `std::fs::rename`, replacing `to` when it exists.
///
/// Windows refuses to replace a file that is read-only (pack, index and
/// bitmap files are written read-only) or that another process (a virus
/// scanner, a concurrent reader) has open for a moment. Like Git for
/// Windows, a refused rename clears the read-only bit of `to` and is
/// retried for about two seconds. Elsewhere this is `std::fs::rename`.
pub fn rename(from: impl AsRef<Path>, to: impl AsRef<Path>) -> io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    let result = std::fs::rename(from, to);
    #[cfg(windows)]
    if let Err(e) = &result {
        if retryable(e) {
            return retry(from, to);
        }
    }
    result
}

#[cfg(windows)]
fn retryable(e: &io::Error) -> bool {
    // ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, ERROR_LOCK_VIOLATION,
    // ERROR_USER_MAPPED_FILE
    matches!(e.raw_os_error(), Some(5 | 32 | 33 | 1224))
}

#[cfg(windows)]
fn retry(from: &Path, to: &Path) -> io::Result<()> {
    let mut last = None;
    for attempt in 0..20 {
        if attempt > 0 {
            std::thread::sleep(std::time::Duration::from_millis(100));
        }
        // A directory in the way is not for us to fix.
        if let Ok(meta) = std::fs::symlink_metadata(to) {
            if meta.is_dir() {
                break;
            }
            let mut perms = meta.permissions();
            if perms.readonly() {
                #[allow(clippy::permissions_set_readonly_false)]
                perms.set_readonly(false);
                let _ = std::fs::set_permissions(to, perms);
            }
        }
        match std::fs::rename(from, to) {
            Ok(()) => return Ok(()),
            Err(e) if retryable(&e) => last = Some(e),
            Err(e) => return Err(e),
        }
    }
    Err(last.unwrap_or_else(|| io::Error::from_raw_os_error(5)))
}
