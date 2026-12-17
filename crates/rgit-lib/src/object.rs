// SPDX-License-Identifier: MIT
//! Objects: reading commits, trees, blobs and tags by name, streaming
//! large blobs, and writing blobs.
//!
//! The types here own the object's content as the object database
//! delivered it; trees and blobs hand it out by reference, so looking at
//! them copies nothing.

use std::io::{self, Read};

use bstr::{BStr, BString, ByteSlice};
use rgit_hash::{HashKind, ObjectId};
use rgit_object::{ObjectKind as RawKind, TreeIter};

use crate::{Commit, Error, Repository, Result, Signature, messages};

/// The four types of objects.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    /// A commit.
    Commit,
    /// A tree: a directory listing.
    Tree,
    /// A blob: the content of a file or the target of a symbolic link.
    Blob,
    /// An annotated tag.
    Tag,
}

impl ObjectKind {
    pub(crate) fn from_raw(kind: RawKind) -> ObjectKind {
        match kind {
            RawKind::Commit => ObjectKind::Commit,
            RawKind::Tree => ObjectKind::Tree,
            RawKind::Blob => ObjectKind::Blob,
            RawKind::Tag => ObjectKind::Tag,
        }
    }

    /// The name git uses (`commit`, `tree`, `blob`, `tag`).
    ///
    /// ```
    /// assert_eq!(rgit::ObjectKind::Blob.as_str(), "blob");
    /// ```
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            ObjectKind::Commit => "commit",
            ObjectKind::Tree => "tree",
            ObjectKind::Blob => "blob",
            ObjectKind::Tag => "tag",
        }
    }
}

impl std::fmt::Display for ObjectKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// An object of any type with its content as stored, as
/// `git cat-file <type>` prints it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Object {
    /// The name of the object.
    pub id: ObjectId,
    /// Its type.
    pub kind: ObjectKind,
    /// The content, without the `<type> <size>` header.
    pub data: Vec<u8>,
}

/// A blob: the content of a file.
#[derive(Clone, PartialEq, Eq)]
pub struct Blob {
    id: ObjectId,
    data: Vec<u8>,
}

impl std::fmt::Debug for Blob {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Blob")
            .field("id", &self.id)
            .field("size", &self.data.len())
            .finish()
    }
}

impl Blob {
    /// The name of the blob.
    #[must_use]
    pub fn id(&self) -> ObjectId {
        self.id
    }

    /// The content.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let id = repo.rev_parse("HEAD:README.md")?;
    /// let text = String::from_utf8_lossy(repo.find_blob(&id)?.data()).into_owned();
    /// # let _ = text;
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn data(&self) -> &[u8] {
        &self.data
    }

    /// The content, taken out of the blob without a copy.
    #[must_use]
    pub fn into_data(self) -> Vec<u8> {
        self.data
    }

    /// The size of the content in bytes.
    #[must_use]
    pub fn size(&self) -> usize {
        self.data.len()
    }
}

/// The content of a blob as a stream: loose objects and whole entries of
/// packs are inflated while they are read, so the memory used does not
/// depend on the size of the blob. A blob stored as a delta is rebuilt in
/// memory first.
///
/// Made by [`Repository::blob_reader`]. Damage found while reading is an
/// [`io::Error`] of kind [`io::ErrorKind::InvalidData`].
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// let repo = rgit::Repository::open(".")?;
/// let id = repo.rev_parse("HEAD:assets/video.mp4")?;
/// let mut reader = repo.blob_reader(&id)?;
/// let mut file = std::fs::File::create("/tmp/video.mp4").unwrap();
/// let copied = std::io::copy(&mut reader, &mut file).unwrap();
/// assert_eq!(copied, reader.size());
/// # Ok(())
/// # }
/// ```
pub struct BlobReader {
    inner: rgit_odb::ObjectReader,
}

impl std::fmt::Debug for BlobReader {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlobReader")
            .field("size", &self.size())
            .finish_non_exhaustive()
    }
}

impl BlobReader {
    /// The size of the whole content in bytes.
    #[must_use]
    pub fn size(&self) -> u64 {
        self.inner.size()
    }
}

impl Read for BlobReader {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.inner.read(buf)
    }
}

/// The mode of a tree entry: what kind of thing the entry is.
///
/// Trees written by old versions of git can hold modes other than the
/// five git writes today (`100664`, for example); they are kept as
/// stored, and the predicates answer for the type the mode stands for.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct EntryMode(u32);

impl EntryMode {
    /// A regular file, `100644`.
    pub const BLOB: EntryMode = EntryMode(0o100644);
    /// An executable file, `100755`.
    pub const BLOB_EXECUTABLE: EntryMode = EntryMode(0o100755);
    /// A symbolic link, `120000`.
    pub const LINK: EntryMode = EntryMode(0o120000);
    /// A subdirectory, `40000`.
    pub const TREE: EntryMode = EntryMode(0o040000);
    /// A submodule: the commit of another repository, `160000`.
    pub const COMMIT: EntryMode = EntryMode(0o160000);

    /// The mode of the number `bits`, as stored.
    pub(crate) const fn from_bits(bits: u32) -> EntryMode {
        EntryMode(bits)
    }

    /// The mode as a number.
    ///
    /// ```
    /// assert_eq!(rgit::EntryMode::BLOB.bits(), 0o100644);
    /// ```
    #[must_use]
    pub const fn bits(self) -> u32 {
        self.0
    }

    /// The type of the object the entry points to: a tree for a
    /// subdirectory, a commit for a submodule, a blob for anything else.
    ///
    /// ```
    /// assert_eq!(rgit::EntryMode::LINK.kind(), rgit::ObjectKind::Blob);
    /// assert_eq!(rgit::EntryMode::COMMIT.kind(), rgit::ObjectKind::Commit);
    /// ```
    #[must_use]
    pub fn kind(self) -> ObjectKind {
        ObjectKind::from_raw(rgit_object::EntryMode::from_bits(self.0).object_kind())
    }

    /// Whether the entry is a subdirectory.
    #[must_use]
    pub const fn is_tree(self) -> bool {
        self.0 & 0o170000 == 0o040000
    }

    /// Whether the entry is a file (regular or executable).
    #[must_use]
    pub const fn is_file(self) -> bool {
        self.0 & 0o170000 == 0o100000
    }

    /// Whether the entry is an executable file.
    #[must_use]
    pub const fn is_executable(self) -> bool {
        self.is_file() && self.0 & 0o111 != 0
    }

    /// Whether the entry is a symbolic link.
    #[must_use]
    pub const fn is_link(self) -> bool {
        self.0 & 0o170000 == 0o120000
    }

    /// Whether the entry is a submodule.
    #[must_use]
    pub const fn is_submodule(self) -> bool {
        !self.is_tree() && !self.is_file() && !self.is_link()
    }
}

impl std::fmt::Debug for EntryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "EntryMode({:06o})", self.0)
    }
}

/// The six-digit form of `git ls-tree` (`040000` for a tree).
impl std::fmt::Display for EntryMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:06o}", self.0)
    }
}

/// One entry of a [`Tree`], borrowed from it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct TreeEntry<'t> {
    /// What the entry is.
    pub mode: EntryMode,
    /// The file name: any bytes but NUL and `/`. Use
    /// [`ToOwned::to_owned`] for a [`BString`] that outlives the tree.
    pub name: &'t BStr,
    /// The object the entry points to.
    pub id: ObjectId,
}

/// A tree: the entries of one directory, in git's order.
///
/// The tree keeps its content as stored; the entries are read from it
/// as they are iterated, without copying names.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// let repo = rgit::Repository::open(".")?;
/// let tree = repo.find_tree(&repo.rev_parse("HEAD^{tree}")?)?;
/// for entry in tree.iter() {
///     println!("{} {} {}\t{}", entry.mode, entry.mode.kind(), entry.id, entry.name);
/// }
/// # Ok(())
/// # }
/// ```
#[derive(Clone, PartialEq, Eq)]
pub struct Tree {
    id: ObjectId,
    hash: HashKind,
    data: Vec<u8>,
}

impl std::fmt::Debug for Tree {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tree")
            .field("id", &self.id)
            .field("entries", &self.len())
            .finish()
    }
}

impl Tree {
    /// The name of the tree.
    #[must_use]
    pub fn id(&self) -> ObjectId {
        self.id
    }

    /// The entries in stored order (git's order: by name, a
    /// subdirectory sorted as if its name ended in `/`).
    #[must_use]
    pub fn iter(&self) -> TreeEntries<'_> {
        TreeEntries {
            inner: TreeIter::new(self.hash, &self.data),
        }
    }

    /// The number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.iter().count()
    }

    /// Whether the tree has no entries (the empty tree).
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    /// The entry called `name` (one path component, no `/`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let tree = repo.find_tree(&repo.rev_parse("HEAD^{tree}")?)?;
    /// if let Some(entry) = tree.get("Cargo.toml") {
    ///     let manifest = repo.find_blob(&entry.id)?;
    ///     # let _ = manifest;
    /// }
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn get(&self, name: impl AsRef<[u8]>) -> Option<TreeEntry<'_>> {
        let name = name.as_ref();
        self.iter().find(|e| e.name.as_bytes() == name)
    }
}

impl<'t> IntoIterator for &'t Tree {
    type Item = TreeEntry<'t>;
    type IntoIter = TreeEntries<'t>;

    fn into_iter(self) -> TreeEntries<'t> {
        self.iter()
    }
}

/// The entries of a [`Tree`]; see [`Tree::iter`].
#[derive(Debug, Clone)]
pub struct TreeEntries<'t> {
    inner: TreeIter<'t>,
}

impl<'t> Iterator for TreeEntries<'t> {
    type Item = TreeEntry<'t>;

    fn next(&mut self) -> Option<TreeEntry<'t>> {
        // The content was checked when the tree was read.
        let entry = self.inner.next()?.ok()?;
        Some(TreeEntry {
            mode: EntryMode(entry.mode_bits),
            name: entry.name.as_bstr(),
            id: entry.oid,
        })
    }
}

/// An annotated tag.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Tag {
    /// The name of the tag object.
    pub id: ObjectId,
    /// The object the tag points to.
    pub target: ObjectId,
    /// The type of [`Tag::target`] as the tag records it.
    pub target_kind: ObjectKind,
    /// The tag name as recorded in the tag (`v1.0`, without `refs/tags/`).
    pub name: BString,
    /// Who made the tag; `None` for tags of old versions of git that
    /// recorded nobody.
    pub tagger: Option<Signature>,
    /// The message as stored, including a signature at its end
    /// (`-----BEGIN PGP SIGNATURE-----` and the like).
    pub message: BString,
}

/// The tag `id` with the content `data`.
pub(crate) fn tag_from_data(hash: rgit_hash::HashKind, id: &ObjectId, data: &[u8]) -> Result<Tag> {
    let bad = |_| Error::corrupt_message(messages::bad_tag(id));
    let tag = rgit_object::Tag::parse(hash, data).map_err(bad)?;
    Ok(Tag {
        id: *id,
        target: tag.object().map_err(bad)?,
        target_kind: ObjectKind::from_raw(tag.target_kind().map_err(bad)?),
        name: tag.name().unwrap_or_default().into(),
        tagger: tag.tagger().map(|t| Signature::parse(Some(t))),
        message: tag.message().into(),
    })
}

impl Repository {
    /// Object `id` of any type, with its content.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let object = repo.find_object(&repo.rev_parse("HEAD")?)?;
    /// assert_eq!(object.kind, rgit::ObjectKind::Commit);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] if there is no such object,
    /// [`Error::Corrupt`] if it cannot be read.
    pub fn find_object(&self, id: &ObjectId) -> Result<Object> {
        match self.odb.read(id) {
            Ok(Some(raw)) => Ok(Object {
                id: *id,
                kind: ObjectKind::from_raw(raw.kind),
                data: raw.data,
            }),
            Ok(None) => Err(Error::ObjectNotFound { id: *id }),
            Err(e) => Err(Error::corrupt(e)),
        }
    }

    /// Commit `id`, parsed.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let commit = repo.find_commit(&repo.rev_parse("HEAD")?)?;
    /// println!("{} by {}", commit.summary(), commit.author.name);
    /// for parent in &commit.parents {
    ///     println!("parent {parent}");
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] if there is no such object;
    /// [`Error::Corrupt`] if it is not a commit or cannot be read or
    /// parsed.
    pub fn find_commit(&self, id: &ObjectId) -> Result<Commit> {
        self.parse_commit(id)
    }

    /// Tree `id`. Its entries are checked here, so iterating over them
    /// cannot fail.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let commit = repo.find_commit(&repo.rev_parse("HEAD")?)?;
    /// let tree = repo.find_tree(&commit.tree)?;
    /// let directories = tree.iter().filter(|e| e.mode.is_tree()).count();
    /// # let _ = directories;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] if there is no such object;
    /// [`Error::Corrupt`] if it is not a tree or its entries are damaged.
    pub fn find_tree(&self, id: &ObjectId) -> Result<Tree> {
        let data = self.read_kind(id, RawKind::Tree)?;
        let hash = self.object_format();
        let mut check = TreeIter::new(hash, &data);
        while let Some(entry) = check.skip_entry() {
            entry.map_err(|_| Error::corrupt_message(messages::bad_tree(id)))?;
        }
        Ok(Tree {
            id: *id,
            hash,
            data,
        })
    }

    /// Blob `id`, read into memory. For blobs that may be large, see
    /// [`Repository::blob_reader`].
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let blob = repo.find_blob(&repo.rev_parse("HEAD:Cargo.toml")?)?;
    /// println!("{} bytes", blob.size());
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] if there is no such object;
    /// [`Error::Corrupt`] if it is not a blob or cannot be read.
    pub fn find_blob(&self, id: &ObjectId) -> Result<Blob> {
        Ok(Blob {
            id: *id,
            data: self.read_kind(id, RawKind::Blob)?,
        })
    }

    /// Blob `id` as a stream, for content that should not be held in
    /// memory as a whole; see [`BlobReader`].
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] if there is no such object;
    /// [`Error::Corrupt`] if it is not a blob or cannot be opened.
    pub fn blob_reader(&self, id: &ObjectId) -> Result<BlobReader> {
        match self.odb.stream(id) {
            Ok(Some(inner)) if inner.kind() == RawKind::Blob => Ok(BlobReader { inner }),
            Ok(Some(_)) => Err(Error::corrupt_message(messages::not_a(id, "blob"))),
            Ok(None) => Err(Error::ObjectNotFound { id: *id }),
            Err(e) => Err(Error::corrupt(e)),
        }
    }

    /// Annotated tag `id`, parsed.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let id = repo.find_reference("refs/tags/v1.0")?.and_then(|r| r.id).unwrap();
    /// let tag = repo.find_tag(&id)?;
    /// println!("{} points to {} {}", tag.name, tag.target_kind, tag.target);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] if there is no such object;
    /// [`Error::Corrupt`] if it is not a tag or cannot be read or parsed.
    pub fn find_tag(&self, id: &ObjectId) -> Result<Tag> {
        let data = self.read_kind(id, RawKind::Tag)?;
        tag_from_data(self.object_format(), id, &data)
    }

    /// Whether object `id` is in the repository (`git cat-file -e`).
    /// Nothing is read but the indexes of the packs.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let id = repo.write_blob(b"hello\n")?;
    /// assert!(repo.exists(&id));
    /// # Ok(())
    /// # }
    /// ```
    #[must_use]
    pub fn exists(&self, id: &ObjectId) -> bool {
        self.odb.contains(id)
    }

    /// Store `data` as a blob (`git hash-object -w --stdin`, without
    /// conversions) and return its name. An object that is there already
    /// is not written again.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new()
    ///     .open_options(rgit::OpenOptions::isolated()))?;
    /// let id = repo.write_blob(b"hello\n")?;
    /// assert_eq!(id.to_string(), "ce013625030ba8dba906f756967f9e9ca394464a");
    /// assert_eq!(repo.find_blob(&id)?.data(), b"hello\n");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Io`] if the object cannot be written.
    pub fn write_blob(&self, data: &[u8]) -> Result<ObjectId> {
        self.odb
            .write(RawKind::Blob, data)
            .map_err(|e| self.write_error(e))
    }

    /// Store `size` bytes from `reader` as a blob and return its name.
    /// The content is compressed while it is read and never held in
    /// memory as a whole.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let file = std::fs::File::open("video.mp4").unwrap();
    /// let size = file.metadata().unwrap().len();
    /// let id = repo.write_blob_from(size, &mut std::io::BufReader::new(file))?;
    /// # let _ = id;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Io`] if the reader fails, delivers a different number of
    /// bytes than `size`, or the object cannot be written.
    pub fn write_blob_from(&self, size: u64, reader: &mut impl Read) -> Result<ObjectId> {
        self.odb
            .write_stream(RawKind::Blob, size, reader)
            .map_err(|e| self.write_error(e))
    }

    pub(crate) fn write_error(&self, e: rgit_odb::Error) -> Error {
        Error::io(self.setup.common_dir.join("objects"), io::Error::other(e))
    }
}
