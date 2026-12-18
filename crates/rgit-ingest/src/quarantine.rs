// SPDX-License-Identifier: MIT
//! The quarantine directory of a push: a temporary object directory
//! inside `objects/` where the received objects stay until the checks and
//! the `pre-receive` hook accepted them. Other readers of the repository
//! do not see them; the push reads them through an object database whose
//! primary directory is the quarantine and whose alternate is the
//! repository's own object directory.

use std::ffi::OsString;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rgit_hash::HashKind;
use rgit_odb::{LooseOptions, ObjectDatabase, ObjectDirs};

use crate::messages;

/// A quarantine directory. It is removed when the value is dropped,
/// unless [`Quarantine::migrate`] moved its objects.
#[derive(Debug)]
pub struct Quarantine {
    dir: PathBuf,
    objects_dir: PathBuf,
    hash: HashKind,
    options: LooseOptions,
}

impl Quarantine {
    /// Makes `tmp_objdir-incoming-<random>` (with a `pack` directory)
    /// below `objects_dir`, the repository's object directory.
    ///
    /// # Errors
    /// The text of git's message when no directory could be made.
    pub fn create(
        objects_dir: &Path,
        hash: HashKind,
        options: LooseOptions,
    ) -> Result<Quarantine, String> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos() ^ (d.as_secs() as u32));
        for i in 0..100u32 {
            let name = format!(
                "tmp_objdir-incoming-{:06x}",
                (std::process::id() ^ nanos.wrapping_mul(2_654_435_761) ^ i) & 0x00ff_ffff
            );
            let dir = objects_dir.join(name);
            if std::fs::create_dir(&dir).is_ok() {
                let _ = std::fs::create_dir(dir.join("pack"));
                return Ok(Quarantine {
                    dir,
                    objects_dir: objects_dir.to_path_buf(),
                    hash,
                    options,
                });
            }
        }
        Err(messages::CANNOT_CREATE_QUARANTINE.to_string())
    }

    /// The quarantine directory.
    pub fn path(&self) -> &Path {
        &self.dir
    }

    /// The repository's object directory the objects move to.
    pub fn objects_dir(&self) -> &Path {
        &self.objects_dir
    }

    /// The `GIT_ALTERNATE_OBJECT_DIRECTORIES` value that makes the
    /// repository's own directory (and `inherited`) the alternates of the
    /// quarantine: the separator in a path is C-quoted.
    pub fn alternates_value(&self, inherited: Option<OsString>) -> OsString {
        let own = self.objects_dir.to_string_lossy().into_owned();
        let own = if own.contains(':') || own.starts_with('"') {
            let mut q = String::from("\"");
            for ch in own.chars() {
                if ch == '"' || ch == '\\' {
                    q.push('\\');
                }
                q.push(ch);
            }
            q.push('"');
            q
        } else {
            own
        };
        let mut alternates = OsString::from(own);
        if let Some(old) = inherited.filter(|o| !o.is_empty()) {
            alternates.push(":");
            alternates.push(old);
        }
        alternates
    }

    /// An object database that writes into the quarantine and reads the
    /// quarantine and the repository (with its alternates).
    pub fn open(&self) -> ObjectDatabase {
        self.open_with(None)
    }

    /// [`Quarantine::open`] with more alternates after the repository's own
    /// (`GIT_ALTERNATE_OBJECT_DIRECTORIES` of the caller).
    pub fn open_with(&self, inherited: Option<OsString>) -> ObjectDatabase {
        let dirs = ObjectDirs {
            object_directory: Some(self.dir.clone()),
            alternates: Some(self.alternates_value(inherited)),
            report: None,
        };
        ObjectDatabase::open_with_packs(&self.dir, self.hash, self.options.clone(), &dirs)
    }

    /// Moves everything into the repository's object directory, the
    /// `.idx` files of packs last so that a pack is never seen without its
    /// objects; existing files are kept. The quarantine is removed.
    ///
    /// # Errors
    /// The text of git's message when files could not be moved.
    pub fn migrate(mut self) -> Result<(), String> {
        let dir = std::mem::take(&mut self.dir);
        let result = migrate(&dir, &self.objects_dir);
        let _ = std::fs::remove_dir_all(&dir);
        result.map_err(|_| messages::CANNOT_MIGRATE.to_string())
    }

    /// Removes the quarantine and what it holds.
    pub fn discard(self) {
        drop(self);
    }
}

impl Drop for Quarantine {
    fn drop(&mut self) {
        if !self.dir.as_os_str().is_empty() {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }
}

/// Moves everything below `from` into `to`, packs' `.idx` files last;
/// existing files are kept.
pub fn migrate(from: &Path, to: &Path) -> io::Result<()> {
    let mut files: Vec<(PathBuf, PathBuf)> = Vec::new();
    fn walk(from: &Path, to: &Path, files: &mut Vec<(PathBuf, PathBuf)>) -> io::Result<()> {
        for e in std::fs::read_dir(from)? {
            let e = e?;
            let src = e.path();
            let dst = to.join(e.file_name());
            if e.file_type()?.is_dir() {
                if !dst.is_dir() {
                    std::fs::create_dir_all(&dst)?;
                }
                walk(&src, &dst, files)?;
            } else {
                files.push((src, dst));
            }
        }
        Ok(())
    }
    walk(from, to, &mut files)?;
    files.sort_by_key(|(s, _)| s.extension().is_some_and(|e| e == "idx"));
    for (src, dst) in files {
        if dst.exists() {
            continue;
        }
        if std::fs::hard_link(&src, &dst).is_err() {
            std::fs::rename(&src, &dst)?;
        }
    }
    Ok(())
}
