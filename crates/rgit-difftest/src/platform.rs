// SPDX-License-Identifier: MIT
//! Facts about the file system that tests need to branch on: the number of
//! hard links of a file and whether this process may create symbolic links.

use std::path::Path;

/// The number of hard links of `path` (the file it names, links followed).
/// `None` when the file cannot be inspected.
#[must_use]
pub fn link_count(path: &Path) -> Option<u64> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        std::fs::metadata(path).ok().map(|m| m.nlink())
    }
    #[cfg(windows)]
    {
        use std::ffi::c_void;
        use std::os::windows::io::AsRawHandle as _;

        #[repr(C)]
        struct Filetime {
            low: u32,
            high: u32,
        }
        #[repr(C)]
        struct ByHandleFileInformation {
            attributes: u32,
            created: Filetime,
            accessed: Filetime,
            written: Filetime,
            volume: u32,
            size_high: u32,
            size_low: u32,
            links: u32,
            index_high: u32,
            index_low: u32,
        }
        unsafe extern "system" {
            fn GetFileInformationByHandle(
                file: *mut c_void,
                info: *mut ByHandleFileInformation,
            ) -> i32;
        }
        let file = std::fs::File::open(path).ok()?;
        // SAFETY: `file` is an open handle and `info` is a plain struct
        // that the call fills.
        unsafe {
            let mut info = std::mem::zeroed::<ByHandleFileInformation>();
            (GetFileInformationByHandle(file.as_raw_handle(), &mut info) != 0)
                .then_some(u64::from(info.links))
        }
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = path;
        None
    }
}

/// Whether this process can create symbolic links (always on Unix; on
/// Windows with the privilege or Developer Mode). Tests that need links
/// return early when it is false.
#[must_use]
pub fn symlinks_supported() -> bool {
    #[cfg(unix)]
    {
        true
    }
    #[cfg(not(unix))]
    {
        static CAN: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        *CAN.get_or_init(|| {
            let Ok(dir) = tempfile::tempdir() else {
                return false;
            };
            let target = dir.path().join("target");
            let link = dir.path().join("link");
            let _ = std::fs::write(&target, "x");
            #[cfg(windows)]
            let made = std::os::windows::fs::symlink_file(&target, &link);
            #[cfg(not(windows))]
            let made: std::io::Result<()> =
                Err(std::io::Error::from(std::io::ErrorKind::Unsupported));
            made.is_ok()
        })
    }
}
