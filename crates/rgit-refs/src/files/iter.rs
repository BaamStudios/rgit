// SPDX-License-Identifier: MIT
//! A streaming iteration of the files backend ([`FilesStore::refs`]):
//! loose references are read one directory at a time, in name order, and
//! merged with the entries of `packed-refs` as the caller asks for them.
//! Nothing is collected; the memory is the `packed-refs` snapshot (shared
//! with lookups) and one sorted listing per open directory.

use std::cmp::Ordering;
use std::path::PathBuf;
use std::sync::Arc;

use super::{FilesStore, LooseRead, is_ref_symlink, read_loose_path};
use crate::error::Error;
use crate::name::{RefNameFlags, is_valid_refname};
use crate::packed::PackedRefs;
use crate::store::{IterItem, IterOptions, RefStore};
use crate::target::{Source, Target};

/// The references of a [`FilesStore`] sorted by name (byte order), made
/// by [`FilesStore::refs`]: what [`RefStore::iter`] returns, one at a
/// time. An error (a directory or file that cannot be read) ends the
/// iteration.
pub struct RefIter<'s> {
    inner: Inner<'s>,
}

impl std::fmt::Debug for RefIter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefIter").finish_non_exhaustive()
    }
}

enum Inner<'s> {
    /// Reftable, linked worktrees and root references: listed at once.
    Listed(std::vec::IntoIter<IterItem>),
    Lazy(Box<Lazy<'s>>),
    Done,
}

struct Lazy<'s> {
    store: &'s FilesStore,
    packed: Arc<PackedRefs>,
    /// Index of the next entry of `packed` to look at.
    pos: usize,
    prefix: String,
    loose: LooseWalk,
    /// The next loose reference, read ahead for the merge.
    next_loose: Option<(String, LooseRead)>,
    loose_started: bool,
}

/// One entry of a directory listing: its name below the store (`rel`),
/// the sort key (raw bytes; a directory sorts as `<name>/`) and whether
/// it is a directory.
struct DirEntry {
    key: Vec<u8>,
    rel: String,
    path: PathBuf,
    is_dir: bool,
}

/// A depth-first walk of the loose references below one directory, in
/// name order.
struct LooseWalk {
    stack: Vec<std::vec::IntoIter<DirEntry>>,
    prefix: String,
    kind: rgit_hash::HashKind,
}

impl LooseWalk {
    /// Pushes the sorted listing of `path` (`rel` below the store).
    fn open(&mut self, path: &std::path::Path, rel: &str) -> Result<(), Error> {
        let entries = match std::fs::read_dir(path) {
            Ok(e) => e,
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    || e.kind() == std::io::ErrorKind::NotADirectory =>
            {
                return Ok(());
            }
            Err(source) => {
                return Err(Error::Io {
                    path: path.to_path_buf(),
                    source,
                });
            }
        };
        let mut list = Vec::new();
        for entry in entries {
            let entry = entry.map_err(|source| Error::Io {
                path: path.to_path_buf(),
                source,
            })?;
            let file_name = rgit_bstr::from_os_string(entry.file_name());
            let child = format!("{rel}/{file_name}");
            let file_type = entry.file_type().map_err(|source| Error::Io {
                path: entry.path(),
                source,
            })?;
            let is_dir = if file_type.is_symlink() {
                std::fs::metadata(entry.path()).is_ok_and(|m| m.is_dir())
                    && !is_ref_symlink(&entry.path())
            } else {
                file_type.is_dir()
            };
            if is_dir && !self.may_contain(&child) {
                continue;
            }
            let mut key = rgit_bstr::to_bytes(&file_name).into_owned();
            if is_dir {
                key.push(b'/');
            }
            list.push(DirEntry {
                key,
                rel: child,
                path: entry.path(),
                is_dir,
            });
        }
        list.sort_unstable_by(|a, b| a.key.cmp(&b.key));
        self.stack.push(list.into_iter());
        Ok(())
    }

    /// Whether directory `rel` can hold names with the prefix: `rel/`
    /// starts with the prefix, or the prefix goes below `rel/`.
    fn may_contain(&self, rel: &str) -> bool {
        let p = self.prefix.as_bytes();
        let r = rel.as_bytes();
        let below = |longer: &[u8], shorter: &[u8]| {
            longer.starts_with(shorter) && longer.get(shorter.len()) == Some(&b'/')
        };
        r.starts_with(p) || p == r || below(p, r)
    }

    /// The next loose reference file (name and content).
    fn next(&mut self) -> Option<Result<(String, LooseRead), Error>> {
        loop {
            let top = self.stack.last_mut()?;
            let Some(entry) = top.next() else {
                self.stack.pop();
                continue;
            };
            if entry.is_dir {
                if let Err(e) = self.open(&entry.path, &entry.rel) {
                    return Some(Err(e));
                }
                continue;
            }
            if entry.rel.ends_with(".lock") || !entry.rel.starts_with(self.prefix.as_str()) {
                continue;
            }
            match read_loose_path(&entry.path, self.kind) {
                Ok(LooseRead::Missing | LooseRead::NotAFile) => continue,
                Ok(value) => return Some(Ok((entry.rel, value))),
                Err(e) => return Some(Err(e)),
            }
        }
    }
}

impl FilesStore {
    /// The references sorted by name (byte order) as [`RefStore::iter`]
    /// lists them, read as the iterator goes: loose references directory
    /// by directory, merged with `packed-refs` (a loose reference hides a
    /// packed one of the same name). Use this instead of
    /// [`RefStore::iter`] to avoid collecting a large number of
    /// references.
    ///
    /// The reftable backend, linked worktrees and
    /// [`IterOptions::include_root_refs`] list the references at once
    /// (the iterator then walks that list).
    ///
    /// # Errors
    /// `packed-refs` cannot be read (later errors end the iteration).
    pub fn refs(&self, options: &IterOptions) -> Result<RefIter<'_>, Error> {
        if self.reftable || self.linked() || options.include_root_refs {
            return Ok(RefIter {
                inner: Inner::Listed(self.iter(options)?.into_iter()),
            });
        }
        let packed = self.packed_snapshot_below(&options.prefix)?;
        let prefix = options.prefix.clone();
        let pos = packed
            .refs()
            .partition_point(|r| rgit_bstr::cmp(&r.name, &prefix) == Ordering::Less);
        Ok(RefIter {
            inner: Inner::Lazy(Box::new(Lazy {
                store: self,
                packed,
                pos,
                loose: LooseWalk {
                    stack: Vec::new(),
                    prefix: prefix.clone(),
                    kind: self.kind,
                },
                prefix,
                next_loose: None,
                loose_started: false,
            })),
        })
    }
}

impl Lazy<'_> {
    /// Fills `next_loose` (opening the walk on first use).
    fn peek_loose(&mut self) -> Result<(), Error> {
        if !self.loose_started {
            self.loose_started = true;
            // Walk only the directory that can contain the prefix.
            let root = if self.prefix.starts_with("refs/") {
                match self.prefix.rfind('/') {
                    Some(i) => &self.prefix[..i],
                    None => "refs",
                }
            } else {
                "refs"
            };
            let root = root.to_owned();
            let path = rgit_fs::path::join(&self.store.git_dir, rgit_bstr::to_os(&root));
            self.loose.open(&path, &root)?;
        }
        if self.next_loose.is_none() {
            self.next_loose = self.loose.next().transpose()?;
        }
        Ok(())
    }

    /// The next packed entry with the prefix, if any (its index).
    fn peek_packed(&mut self) -> Option<usize> {
        let refs = self.packed.refs();
        while let Some(entry) = refs.get(self.pos) {
            if !entry.name.starts_with(self.prefix.as_str()) {
                // Sorted: past the prefix there is nothing more.
                if rgit_bstr::cmp(&entry.name, &self.prefix) == Ordering::Greater {
                    self.pos = refs.len();
                    return None;
                }
                self.pos += 1;
                continue;
            }
            if !entry.name.starts_with("refs/") || self.store.outside_common(&entry.name) {
                self.pos += 1;
                continue;
            }
            return Some(self.pos);
        }
        None
    }

    fn next_item(&mut self) -> Result<Option<IterItem>, Error> {
        self.peek_loose()?;
        let packed = self.peek_packed();
        let order = match (&self.next_loose, packed) {
            (None, None) => return Ok(None),
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some((name, _)), Some(i)) => rgit_bstr::cmp(name, &self.packed.refs()[i].name),
        };
        if order != Ordering::Greater {
            // A loose reference; it hides a packed one of the same name.
            if order == Ordering::Equal {
                self.pos += 1;
            }
            let Some((name, value)) = self.next_loose.take() else {
                return Ok(None);
            };
            let item = if !is_valid_refname(&rgit_bstr::to_bytes(&name), RefNameFlags::STRICT) {
                IterItem::BadName(name)
            } else {
                match value {
                    LooseRead::Value(t) => {
                        self.store
                            .reference_from(name, t, Source::Loose, &self.packed)
                    }
                    _ => IterItem::Broken(name),
                }
            };
            return Ok(Some(item));
        }
        let Some(i) = packed else {
            return Ok(None);
        };
        self.pos += 1;
        let entry = &self.packed.refs()[i];
        let item = if is_valid_refname(&rgit_bstr::to_bytes(&entry.name), RefNameFlags::STRICT) {
            self.store.reference_from(
                entry.name.clone(),
                Target::Object(entry.oid),
                Source::Packed,
                &self.packed,
            )
        } else {
            IterItem::BadName(entry.name.clone())
        };
        Ok(Some(item))
    }
}

impl Iterator for RefIter<'_> {
    type Item = Result<IterItem, Error>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.inner {
            Inner::Listed(items) => items.next().map(Ok),
            Inner::Lazy(lazy) => match lazy.next_item() {
                Ok(Some(item)) => Some(Ok(item)),
                Ok(None) => {
                    self.inner = Inner::Done;
                    None
                }
                Err(e) => {
                    self.inner = Inner::Done;
                    Some(Err(e))
                }
            },
            Inner::Done => None,
        }
    }
}

impl std::iter::FusedIterator for RefIter<'_> {}
