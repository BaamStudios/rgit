// SPDX-License-Identifier: MIT
//! Alternate object directories (`objects/info/alternates`) and fork
//! networks that share the objects of a pool repository.
//!
//! An alternate lets a repository read the objects of another object
//! directory. The calls here edit the file of the repository's own
//! object directory; a [`Repository`] handle that was opened before the
//! change keeps the alternates it saw, so open the repository again to
//! see the new state.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use rgit_porcelain::maintenance::store;

use crate::{Error, Repository, Result};

/// What [`Repository::move_objects_to_pool`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PoolMove {
    /// Pack files (`.pack`, `.idx` and their companions) hard-linked into
    /// the pool.
    pub packs_linked: usize,
    /// Pack files that had to be copied.
    pub packs_copied: usize,
    /// Loose objects hard-linked into the pool.
    pub loose_linked: usize,
    /// Loose objects that had to be copied.
    pub loose_copied: usize,
    /// Objects and packs the pool already had.
    pub already_in_pool: usize,
}

/// Where `objects/info/alternates` of `objects` is.
fn alternates_file(objects: &Path) -> PathBuf {
    objects.join("info").join("alternates")
}

/// The entries of the file: one directory per line, `#` lines and empty
/// lines left out.
fn read_entries(file: &Path) -> Result<Vec<String>> {
    match fs::read_to_string(file) {
        Ok(text) => Ok(text
            .lines()
            .map(str::trim_end)
            .filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_owned)
            .collect()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Vec::new()),
        Err(e) => Err(Error::io(file, e)),
    }
}

/// The entry as an absolute directory (relative entries are relative to
/// `objects`).
fn entry_path(objects: &Path, entry: &str) -> PathBuf {
    let p = Path::new(entry);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        objects.join(p)
    }
}

/// Whether two paths name the same directory.
fn same_dir(a: &Path, b: &Path) -> bool {
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    }
}

fn write_entries(file: &Path, entries: &[String]) -> Result<()> {
    if entries.is_empty() {
        return match fs::remove_file(file) {
            Ok(()) => Ok(()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(e) => Err(Error::io(file, e)),
        };
    }
    let mut text = entries.join("\n");
    text.push('\n');
    if let Some(dir) = file.parent() {
        fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    }
    // Written next to the file and renamed, so readers see the old or the
    // new list.
    let tmp = file.with_extension("new");
    fs::write(&tmp, text).map_err(|e| Error::io(&tmp, e))?;
    fs::rename(&tmp, file).map_err(|e| Error::io(file, e))
}

/// Hard-link `from` to `to`, or copy it if linking is not possible.
/// `true` if it was linked. The copy is renamed into place when complete.
fn link_or_copy(from: &Path, to: &Path) -> Result<bool> {
    if let Some(dir) = to.parent() {
        fs::create_dir_all(dir).map_err(|e| Error::io(dir, e))?;
    }
    match fs::hard_link(from, to) {
        Ok(()) => Ok(true),
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(true),
        Err(_) => {
            let tmp = to.with_extension("tmp-move");
            fs::copy(from, &tmp).map_err(|e| Error::io(from, e))?;
            fs::rename(&tmp, to).map_err(|e| Error::io(to, e))?;
            Ok(false)
        }
    }
}

impl Repository {
    /// The alternate object directories this repository's own
    /// `objects/info/alternates` lists, in file order, as absolute paths
    /// (relative entries are resolved against the object directory). The
    /// alternates of the alternates and `GIT_ALTERNATE_OBJECT_DIRECTORIES`
    /// are not included.
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new()).unwrap();
    /// assert!(repo.alternates()?.is_empty());
    /// # Ok::<(), rgit::Error>(())
    /// ```
    ///
    /// # Errors
    /// [`Error::Io`] if the file cannot be read.
    pub fn alternates(&self) -> Result<Vec<PathBuf>> {
        let objects = self.objects_dir();
        Ok(read_entries(&alternates_file(&objects))?
            .iter()
            .map(|e| entry_path(&objects, e))
            .collect())
    }

    /// Let this repository read the objects of the object directory
    /// `objects_dir` (the `objects` directory of another repository) too.
    /// The directory is written as an absolute path. Returns `false` and
    /// changes nothing if it is already listed.
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] if `objects_dir` is not a directory or
    /// is this repository's own object directory, [`Error::Io`] if the
    /// file cannot be written.
    pub fn add_alternate(&self, objects_dir: impl AsRef<Path>) -> Result<bool> {
        let dir = fs::canonicalize(objects_dir.as_ref())
            .ok()
            .filter(|d| d.is_dir())
            .ok_or_else(|| Error::InvalidArgument {
                argument: objects_dir.as_ref().display().to_string(),
                message: "not an object directory".to_owned(),
            })?;
        let objects = self.objects_dir();
        if same_dir(&dir, &objects) {
            return Err(Error::InvalidArgument {
                argument: dir.display().to_string(),
                message: "the repository's own object directory".to_owned(),
            });
        }
        let file = alternates_file(&objects);
        let mut entries = read_entries(&file)?;
        if entries
            .iter()
            .any(|e| same_dir(&entry_path(&objects, e), &dir))
        {
            return Ok(false);
        }
        entries.push(dir.to_string_lossy().into_owned());
        write_entries(&file, &entries)?;
        Ok(true)
    }

    /// Stop reading the objects of `objects_dir`: remove it from
    /// `objects/info/alternates` (the file goes when it becomes empty).
    /// Objects that only the alternate has are no longer found; see
    /// [`Repository::dissociate`] to copy them first. Returns `false` if
    /// the directory was not listed.
    ///
    /// # Errors
    /// [`Error::Io`] if the file cannot be read or written.
    pub fn remove_alternate(&self, objects_dir: impl AsRef<Path>) -> Result<bool> {
        let objects = self.objects_dir();
        let file = alternates_file(&objects);
        let entries = read_entries(&file)?;
        let kept: Vec<String> = entries
            .iter()
            .filter(|e| !same_dir(&entry_path(&objects, e), objects_dir.as_ref()))
            .cloned()
            .collect();
        if kept.len() == entries.len() {
            return Ok(false);
        }
        write_entries(&file, &kept)?;
        Ok(true)
    }

    /// Make this repository independent of its alternates, as
    /// `git clone --dissociate` does: write every object reachable from
    /// the references and `HEAD` into a pack of this repository (taking
    /// the ones the alternates hold from there), drop the packs that came
    /// before (like `git repack -a -d`; packs with a `.keep` file stay)
    /// and the loose objects the new pack holds, and remove
    /// `objects/info/alternates`. Does nothing without alternates.
    ///
    /// Objects that nothing reaches are dropped with the old packs.
    /// Handles opened before still look at the old state; open the
    /// repository again.
    ///
    /// # Errors
    /// [`Error::Corrupt`] if an object is missing or the pack cannot be
    /// written, [`Error::Io`] for file system errors.
    pub fn dissociate(&self) -> Result<()> {
        let objects = self.objects_dir();
        let file = alternates_file(&objects);
        if read_entries(&file)?.is_empty() {
            return Ok(());
        }
        let borrowed = rgit_odb::resolve_alternates(&objects, &rgit_odb::ObjectDirs::default());
        let mut tips = Vec::new();
        for r in self.references("")? {
            if let Some(id) = r.id {
                tips.push(id);
            }
        }
        if let Ok(crate::Head::Detached(id)) = self.head() {
            tips.push(id);
        }
        tips.sort_unstable();
        tips.dedup();
        let config = self.fresh_config()?;
        let local = self.local_repo(config, rgit_progress::callback::Sink::discard())?;
        rgit_porcelain::clone::dissociate(&local, &tips, &borrowed, &file)
            .map_err(Error::corrupt)?;
        // A directory is left behind when the file was the only content.
        let _ = fs::remove_dir(objects.join("info"));
        Ok(())
    }

    /// Put the objects of this repository into the pool repository
    /// `pool` and read them from there: for a network of forks that
    /// share their history. Every pack (`.pack`, `.idx` and companions)
    /// and loose object of this repository is hard-linked into the
    /// pool's object directory, or copied if linking is not possible
    /// (another file system); what the pool has already is left alone.
    /// The pool is added as an alternate, and the local copies are
    /// removed (packs with a `.keep` file stay). Objects the repository
    /// reads from its own alternates stay there.
    ///
    /// The pool therefore holds every object reachable from this
    /// repository's references, and more if the repository had
    /// unreachable objects. Both repositories must use the same object
    /// format. Handles opened before still look at the old state; open
    /// the repository again.
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] for the same repository or different
    /// object formats, [`Error::Io`] for file system errors. Nothing is
    /// removed from this repository before the pool has everything.
    pub fn move_objects_to_pool(&self, pool: &Repository) -> Result<PoolMove> {
        let from = self.objects_dir();
        let to = pool.objects_dir();
        if same_dir(&from, &to) {
            return Err(Error::InvalidArgument {
                argument: to.display().to_string(),
                message: "the pool is the repository itself".to_owned(),
            });
        }
        if self.object_format() != pool.object_format() {
            return Err(Error::InvalidArgument {
                argument: to.display().to_string(),
                message: "the pool uses another object format".to_owned(),
            });
        }
        let mut report = PoolMove::default();
        let mut moved_packs: Vec<PathBuf> = Vec::new();
        let mut moved_loose: Vec<PathBuf> = Vec::new();

        // Packs: the pack before its index, so the pool never has an
        // index without its pack.
        let pack_dir = from.join("pack");
        for pack in list(&pack_dir, |n| n.ends_with(".pack")) {
            let base = pack.with_extension("");
            let kept = base.with_extension("keep").exists();
            for ext in ["pack", "rev", "mtimes", "idx"] {
                let src = base.with_extension(ext);
                if !src.exists() {
                    continue;
                }
                let dst = to.join("pack").join(src.file_name().unwrap_or_default());
                if dst.exists() {
                    report.already_in_pool += usize::from(ext == "pack");
                } else if link_or_copy(&src, &dst)? {
                    report.packs_linked += 1;
                } else {
                    report.packs_copied += 1;
                }
            }
            if !kept {
                moved_packs.push(base);
            }
        }

        // Loose objects: `xx/yyyy...`.
        let Ok(top) = fs::read_dir(&from) else {
            return Err(Error::io(&from, io::Error::from(io::ErrorKind::NotFound)));
        };
        for fan in top.flatten() {
            let name = fan.file_name();
            let name = name.to_string_lossy();
            if name.len() != 2 || !name.bytes().all(|b| b.is_ascii_hexdigit()) {
                continue;
            }
            for obj in list(&fan.path(), |_| true) {
                let dst = to.join(&*name).join(obj.file_name().unwrap_or_default());
                if dst.exists() {
                    report.already_in_pool += 1;
                } else if link_or_copy(&obj, &dst)? {
                    report.loose_linked += 1;
                } else {
                    report.loose_copied += 1;
                }
                moved_loose.push(obj);
            }
        }

        // The pool has everything: read from it, then drop the local
        // copies.
        self.add_alternate(&to)?;
        for base in &moved_packs {
            store::delete_pack(base);
        }
        if !moved_packs.is_empty() {
            store::remove_multi_pack_index(&pack_dir);
        }
        for obj in moved_loose {
            let _ = fs::remove_file(&obj);
            if let Some(dir) = obj.parent() {
                let _ = fs::remove_dir(dir);
            }
        }
        Ok(report)
    }
}

/// The paths of the files of `dir` whose names `keep` accepts.
fn list(dir: &Path, keep: impl Fn(&str) -> bool) -> Vec<PathBuf> {
    let Ok(rd) = fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut out: Vec<PathBuf> = rd
        .flatten()
        .filter(|e| keep(&e.file_name().to_string_lossy()))
        .map(|e| e.path())
        .collect();
    out.sort();
    out
}
