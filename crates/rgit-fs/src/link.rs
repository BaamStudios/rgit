// SPDX-License-Identifier: MIT
//! Symbolic links as git stores them: the target is a `/`-separated byte
//! string on every platform.
//!
//! On Windows a link is a file link or a directory link, and its target
//! uses backslashes; Git for Windows creates the kind that fits what the
//! target is at that moment and reads the target back with `/`.

use std::io;
use std::path::Path;

/// Links made as file links because their target was not there yet:
/// the link and where it leads.
#[cfg(windows)]
static PENDING: std::sync::Mutex<Vec<(std::path::PathBuf, std::path::PathBuf)>> =
    std::sync::Mutex::new(Vec::new());

/// Makes the links of [`symlink`] whose target turned out to be a
/// directory afterwards into directory links, as Git for Windows does
/// when a checkout is done (it defers such links until then). A link
/// that is gone or was replaced is left alone. Nothing to do elsewhere.
pub fn finish_symlinks() {
    #[cfg(windows)]
    {
        use std::os::windows::fs::FileTypeExt;
        let pending = std::mem::take(&mut *PENDING.lock().unwrap_or_else(|e| e.into_inner()));
        for (link, resolved) in pending {
            let Ok(meta) = std::fs::symlink_metadata(&link) else {
                continue;
            };
            if !meta.file_type().is_symlink_file() || !resolved.is_dir() {
                continue;
            }
            let Ok(target) = std::fs::read_link(&link) else {
                continue;
            };
            if std::fs::remove_file(&link).is_ok()
                && std::os::windows::fs::symlink_dir(&target, &link).is_err()
            {
                // Keep the link, as a file link, rather than lose it.
                let _ = std::os::windows::fs::symlink_file(&target, &link);
            }
        }
    }
}

/// Creates the symbolic link `link` that leads to `target`.
///
/// On Windows `/` in `target` becomes `\`, and a directory link is made
/// when `target` (relative to the directory of `link`) is a directory,
/// otherwise a file link (a link whose target is missing is looked at
/// again by [`finish_symlinks`]). Making links needs the privilege or Developer
/// Mode there; the error is the system's.
///
/// # Errors
/// If the link cannot be created.
pub fn symlink(target: &Path, link: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(target, link)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = target
            .as_os_str()
            .encode_wide()
            .map(|c| {
                if c == u16::from(b'/') {
                    u16::from(b'\\')
                } else {
                    c
                }
            })
            .collect();
        let target = std::path::PathBuf::from(std::ffi::OsString::from_wide(&wide));
        let resolved = match link.parent() {
            Some(dir) => dir.join(&target),
            None => target.clone(),
        };
        if resolved.is_dir() {
            std::os::windows::fs::symlink_dir(&target, link)
        } else {
            std::os::windows::fs::symlink_file(&target, link)?;
            if !resolved.exists() {
                // The target may be made later (a checkout writes the
                // files in path order): `finish_symlinks` looks again.
                let mut pending = PENDING.lock().unwrap_or_else(|e| e.into_inner());
                pending.push((link.to_path_buf(), resolved));
            }
            Ok(())
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (target, link);
        Err(io::Error::from(io::ErrorKind::Unsupported))
    }
}

/// The target of the symbolic link `path` as git stores it. On Windows
/// the `\\?\` prefix is dropped and `\` becomes `/`.
///
/// # Errors
/// As [`std::fs::read_link`].
pub fn read_link_bytes(path: &Path) -> io::Result<Vec<u8>> {
    let target = std::fs::read_link(path)?;
    #[cfg(windows)]
    {
        let text = target.to_string_lossy();
        let text = text
            .strip_prefix(r"\\?\")
            .or_else(|| text.strip_prefix(r"\??\"))
            .unwrap_or(&text);
        Ok(text.replace('\\', "/").into_bytes())
    }
    #[cfg(not(windows))]
    {
        Ok(target.into_os_string().into_encoded_bytes())
    }
}

/// Whether symbolic links can be created in `dir` (the probe of
/// `git init`).
///
/// On Windows Git for Windows 2.56 (observed, also with the privilege to
/// make links) finds links usable only when `MSYS` asks for native links
/// (`winsymlinks:native` or `winsymlinks:nativestrict`); `core.symlinks`
/// stays `false` otherwise.
#[must_use]
pub fn probe_symlinks(dir: &Path) -> bool {
    #[cfg(windows)]
    if !std::env::var("MSYS").is_ok_and(|v| v.contains("winsymlinks:native")) {
        return false;
    }
    let probe = dir.join(format!("tmp-symlink-probe-{}", std::process::id()));
    let ok = symlink(Path::new("testing"), &probe).is_ok();
    let _ = crate::remove_file(&probe);
    ok
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_link_reads_back_with_slashes() {
        let dir = std::env::temp_dir().join(format!("rgit-fs-link-{}", std::process::id()));
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("sub").join("f"), "x").unwrap();
        let link = dir.join("l");
        // Where links cannot be made (no privilege on Windows) there is
        // nothing to check.
        if symlink(Path::new("sub/f"), &link).is_ok() {
            assert_eq!(read_link_bytes(&link).unwrap(), b"sub/f");
            assert_eq!(std::fs::read_to_string(&link).unwrap(), "x");
            crate::remove_file(&link).unwrap();
        }
        // A link made before its target: a directory link after the fix-up.
        let early = dir.join("early");
        if symlink(Path::new("later"), &early).is_ok() {
            std::fs::create_dir(dir.join("later")).unwrap();
            std::fs::write(dir.join("later").join("f"), "y").unwrap();
            finish_symlinks();
            assert_eq!(std::fs::read_to_string(early.join("f")).unwrap(), "y");
            #[cfg(windows)]
            {
                use std::os::windows::fs::FileTypeExt;
                let t = std::fs::symlink_metadata(&early).unwrap().file_type();
                assert!(t.is_symlink_dir());
            }
            crate::remove_file(&early).unwrap();
        }
        let dlink = dir.join("d");
        if symlink(Path::new("sub"), &dlink).is_ok() {
            assert!(dlink.join("f").exists());
            crate::remove_file(&dlink).unwrap();
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
