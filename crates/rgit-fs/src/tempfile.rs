// SPDX-License-Identifier: MIT
//! Temporary files that are removed unless they are persisted.
//!
//! Create the temp file in the directory of its final destination, so that
//! the final rename stays on one filesystem and is atomic.

use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::perm::SharedRepository;
use crate::registry::{self, Registration};

/// Prefix of temporary loose objects in `objects/` (`tmp_obj_XXXXXX`).
pub const OBJECT_PREFIX: &str = "tmp_obj_";
/// Prefix of temporary pack files in `objects/pack/` (`tmp_pack_XXXXXX`).
pub const PACK_PREFIX: &str = "tmp_pack_";

const SUFFIX_LEN: usize = 6;
const ATTEMPTS: usize = 100;
const ALPHABET: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

/// Creates the directory `path` for the current user only (mode 0700, like
/// mkdtemp(3)); fails when something is already there, also a symbolic
/// link. For directories below a temporary directory shared with other
/// users: what is put there (blobs, work tree copies, a program that goes
/// in front of `PATH`) is not theirs to read or replace, whatever the
/// umask is.
///
/// # Errors
/// As [`std::fs::create_dir`].
pub fn create_private_dir(path: impl AsRef<Path>) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        std::fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::DirBuilder::new().create(path)
    }
}

/// A file named `<prefix>XXXXXX` (six random characters), deleted when
/// dropped, on `exit` and on fatal signals, unless it was persisted.
#[derive(Debug)]
pub struct TempFile {
    path: PathBuf,
    file: Option<File>,
    reg: Option<Registration>,
    /// Created with a mode without write bits (objects, packs): on Windows
    /// the read-only attribute is set when the file is persisted.
    #[cfg_attr(not(windows), allow(dead_code))]
    read_only: bool,
}

impl TempFile {
    /// Creates `dir/<prefix>XXXXXX` with mode 0600 (like mkstemp(3)).
    /// `shared` is the `core.sharedRepository` setting of the repository the
    /// file belongs to; the file gets those permissions right away. Outside
    /// a repository pass [`SharedRepository::Umask`].
    pub fn new_in(
        dir: impl AsRef<Path>,
        prefix: &str,
        shared: SharedRepository,
    ) -> io::Result<Self> {
        Self::with_mode(dir, prefix, 0o600, shared)
    }

    /// A temporary file that does not belong to a repository (the system's
    /// temporary directory, a work tree): [`new_in`](Self::new_in) with the
    /// permissions the umask gives.
    pub fn new_outside_repository(dir: impl AsRef<Path>, prefix: &str) -> io::Result<Self> {
        Self::new_in(dir, prefix, SharedRepository::Umask)
    }

    /// Like [`new_in`](Self::new_in) with an explicit creation mode (reduced
    /// by the umask). Without write bits the file is read-only once persisted
    /// (on Windows the read-only attribute); `shared` never adds write bits
    /// to such a file.
    pub fn with_mode(
        dir: impl AsRef<Path>,
        prefix: &str,
        mode: u32,
        shared: SharedRepository,
    ) -> io::Result<Self> {
        let dir = dir.as_ref();
        let mut seed = seed();
        let mut last_err = None;
        for _ in 0..ATTEMPTS {
            let mut name = String::with_capacity(prefix.len() + SUFFIX_LEN);
            name.push_str(prefix);
            for _ in 0..SUFFIX_LEN {
                seed = seed
                    .wrapping_mul(6364136223846793005)
                    .wrapping_add(1442695040888963407);
                name.push(ALPHABET[((seed >> 33) % ALPHABET.len() as u64) as usize] as char);
            }
            let path = dir.join(name);
            let mut opts = OpenOptions::new();
            opts.read(true).write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(mode);
            }
            match opts.open(&path) {
                Ok(file) => {
                    let reg = registry::register(&path);
                    let tmp = Self {
                        path,
                        file: Some(file),
                        reg: Some(reg),
                        read_only: mode & 0o222 == 0,
                    };
                    // On error `tmp` is dropped: the file is removed again.
                    tmp.adjust(shared)?;
                    return Ok(tmp);
                }
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => last_err = Some(e),
                Err(e) => return Err(e),
            }
        }
        Err(last_err.unwrap_or_else(|| io::Error::from(io::ErrorKind::AlreadyExists)))
    }

    /// Gives the file the permissions of `shared` (never write bits to a
    /// read-only file).
    #[cfg(unix)]
    fn adjust(&self, shared: SharedRepository) -> io::Result<()> {
        use std::os::unix::fs::PermissionsExt;
        if shared == SharedRepository::Umask {
            return Ok(());
        }
        let file = self.file.as_ref().expect("temp file is open");
        let current = file.metadata()?.permissions().mode() & 0o7777;
        let mut wanted = shared.adjust_file_mode(current);
        if self.read_only {
            wanted &= !0o222;
        }
        if wanted != current {
            file.set_permissions(std::fs::Permissions::from_mode(wanted))?;
        }
        Ok(())
    }

    #[cfg(not(unix))]
    fn adjust(&self, _shared: SharedRepository) -> io::Result<()> {
        Ok(())
    }

    /// Current location of the temp file.
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The open file.
    pub fn file_mut(&mut self) -> &mut File {
        self.file
            .as_mut()
            .expect("temp file is open until persisted")
    }

    /// Closes the file and renames it to `dest`, replacing `dest` if it
    /// exists. On failure the temp file is deleted.
    pub fn persist(mut self, dest: impl AsRef<Path>) -> io::Result<()> {
        self.file = None;
        #[cfg(windows)]
        if self.read_only {
            set_read_only(&self.path);
        }
        let result = crate::rename(&self.path, dest.as_ref());
        if result.is_ok() {
            if let Some(reg) = self.reg.take() {
                registry::unregister(reg);
            }
        }
        // On error Drop deletes the temp file.
        result
    }

    /// Stops tracking the file: it is neither deleted on drop nor on exit.
    /// Returns the open file and its path.
    pub fn keep(mut self) -> (File, PathBuf) {
        if let Some(reg) = self.reg.take() {
            registry::unregister(reg);
        }
        let file = self.file.take().expect("temp file is open until persisted");
        (file, std::mem::take(&mut self.path))
    }
}

impl Write for TempFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file_mut().write(buf)
    }
    fn write_all(&mut self, buf: &[u8]) -> io::Result<()> {
        self.file_mut().write_all(buf)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.file_mut().flush()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        self.file = None;
        if let Some(reg) = self.reg.take() {
            let _ = crate::remove_file(&self.path);
            registry::unregister(reg);
        }
    }
}

/// Sets the read-only attribute of `path`: what the mode 0444 of objects
/// and packs is on Windows. A failure is of no consequence.
#[cfg(windows)]
fn set_read_only(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut perms = meta.permissions();
        perms.set_readonly(true);
        let _ = std::fs::set_permissions(path, perms);
    }
}

fn seed() -> u64 {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u32(std::process::id());
    if let Ok(t) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
        h.write_u128(t.as_nanos());
    }
    h.finish()
}

#[cfg(all(test, unix))]
mod private_dir_tests {
    use std::os::unix::fs::PermissionsExt;

    use super::create_private_dir;

    #[test]
    fn only_the_user_gets_in() {
        let base = std::env::temp_dir().join(format!("rgit-fs-private-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        create_private_dir(&base).unwrap();
        let mode = std::fs::metadata(&base).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
        // Something there already, also a symbolic link, is not taken over.
        assert!(create_private_dir(&base).is_err());
        let link = base.join("link");
        std::os::unix::fs::symlink(&base, &link).unwrap();
        assert!(create_private_dir(&link).is_err());
        std::fs::remove_dir_all(&base).unwrap();
    }
}
