// SPDX-License-Identifier: MIT
//! Building trees without an index or a work tree: [`TreeEditor`].
//!
//! The editor starts from a tree (or from nothing), inserts, replaces,
//! moves and removes paths in memory and writes the trees that changed
//! when asked. Directories are created and removed as paths need them;
//! a directory that an edit empties disappears, as it does from a tree
//! built from an index. Unchanged subtrees are neither read nor written.

use std::collections::BTreeMap;

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_object::{EntryMode as RawMode, ObjectKind as RawKind, entry_cmp};

use crate::{Cancel, EntryMode, Error, Repository, Result, messages};

/// Why a path is not valid in a tree ([`Error::InvalidTreePath`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TreePathProblem {
    /// The path is empty.
    #[error("the path is empty")]
    Empty,
    /// A component is empty (`a//b`, a leading or a trailing `/`).
    #[error("the path has an empty component")]
    EmptyComponent,
    /// A component is `.`.
    #[error("a component is `.`")]
    CurrentDirectory,
    /// A component is `..`.
    #[error("a component is `..`")]
    ParentDirectory,
    /// A component is `.git`, in any capitalisation.
    #[error("a component is `.git`")]
    DotGit,
    /// The path contains a NUL byte.
    #[error("the path contains a NUL byte")]
    Nul,
}

/// Why an edit of a [`TreeEditor`] cannot be done
/// ([`Error::TreeEditConflict`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum TreeConflict {
    /// There is an entry at the path already.
    #[error("there is an entry at the path already")]
    AlreadyExists,
    /// There is no entry at the path.
    #[error("there is no entry at the path")]
    NotFound,
    /// A leading component of the path is a file, a link or a submodule.
    #[error("a leading component of the path is not a directory")]
    NotADirectory,
    /// A directory cannot move into itself.
    #[error("a directory cannot move into itself")]
    MoveIntoItself,
}

fn path_error(path: &[u8], problem: TreePathProblem) -> Error {
    Error::InvalidTreePath {
        path: path.into(),
        problem,
    }
}

fn conflict(path: &[u8], conflict: TreeConflict) -> Error {
    Error::TreeEditConflict {
        path: path.into(),
        conflict,
    }
}

/// The components of `path`, checked.
fn components(path: &[u8]) -> Result<Vec<&[u8]>> {
    if path.is_empty() {
        return Err(path_error(path, TreePathProblem::Empty));
    }
    if path.contains(&0) {
        return Err(path_error(path, TreePathProblem::Nul));
    }
    let mut out = Vec::new();
    for part in path.split(|&b| b == b'/') {
        let problem = match part {
            b"" => Some(TreePathProblem::EmptyComponent),
            b"." => Some(TreePathProblem::CurrentDirectory),
            b".." => Some(TreePathProblem::ParentDirectory),
            p if p.eq_ignore_ascii_case(b".git") => Some(TreePathProblem::DotGit),
            _ => None,
        };
        if let Some(problem) = problem {
            return Err(path_error(path, problem));
        }
        out.push(part);
    }
    Ok(out)
}

/// One edit for [`TreeEditor::apply`]; see the method of the same name
/// for what each does.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum TreeEdit {
    /// [`TreeEditor::insert`].
    Insert {
        /// The path.
        path: BString,
        /// The mode of the entry.
        mode: EntryMode,
        /// The object the entry points to.
        id: ObjectId,
    },
    /// [`TreeEditor::set`].
    Set {
        /// The path.
        path: BString,
        /// The mode of the entry.
        mode: EntryMode,
        /// The object the entry points to.
        id: ObjectId,
    },
    /// [`TreeEditor::replace`].
    Replace {
        /// The path.
        path: BString,
        /// The mode of the entry.
        mode: EntryMode,
        /// The object the entry points to.
        id: ObjectId,
    },
    /// [`TreeEditor::remove`].
    Remove {
        /// The path.
        path: BString,
    },
    /// [`TreeEditor::rename`].
    Rename {
        /// The old path.
        from: BString,
        /// The new path.
        to: BString,
    },
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Policy {
    /// The path must not exist.
    Insert,
    /// The path may exist.
    Set,
    /// The path must exist.
    Replace,
}

/// A directory in memory.
#[derive(Clone)]
struct Dir {
    entries: BTreeMap<Vec<u8>, Slot>,
    /// Whether an edit changed it (the tree must be written again).
    dirty: bool,
    /// The id it was read from, reused while it is not dirty.
    origin: Option<ObjectId>,
}

#[derive(Clone)]
enum Content {
    /// A blob, link, submodule, or a tree not read yet.
    Id(ObjectId),
    /// A tree that is read, or new.
    Dir(Box<Dir>),
}

#[derive(Clone)]
struct Slot {
    mode: RawMode,
    content: Content,
}

impl Slot {
    fn new_dir() -> Slot {
        Slot {
            mode: RawMode::TREE,
            content: Content::Dir(Box::new(Dir {
                entries: BTreeMap::new(),
                dirty: true,
                origin: None,
            })),
        }
    }
}

/// Edits trees in memory and writes them to the object database of a
/// repository: no index, no work tree, no reference is involved, so it
/// works in bare repositories, for SHA-1 and SHA-256 alike.
///
/// Create one with [`Repository::tree_editor`]. Paths are byte strings
/// with `/` between the components; a component may be anything but
/// empty, `.`, `..`, `.git` (any capitalisation) and NUL, otherwise
/// [`Error::InvalidTreePath`]. Entries have one of the five modes
/// ([`EntryMode`]) and the object they point to; the editor does not read
/// the objects, so a blob that is not in the database yet is not noticed
/// (write it with [`Repository::write_blob`] first). A subtree that is
/// inserted with [`EntryMode::TREE`] can be edited further.
///
/// ```
/// # fn main() -> rgit::Result<()> {
/// # let dir = tempfile::tempdir().unwrap();
/// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new()
///     .bare(true)
///     .open_options(rgit::OpenOptions::isolated()))?;
/// let hello = repo.write_blob(b"hello\n")?;
///
/// let mut editor = repo.tree_editor(None)?;
/// editor.insert("src/main.rs", rgit::EntryMode::BLOB, hello)?;
/// editor.insert("bin/run", rgit::EntryMode::BLOB_EXECUTABLE, hello)?;
/// let first = editor.write()?;
///
/// // Edit the tree that came out.
/// let mut editor = repo.tree_editor(Some(&first))?;
/// editor.rename("src/main.rs", "app/main.rs")?; // `src` is gone with its last file
/// editor.remove("bin/run")?;
/// let second = editor.write()?;
///
/// let tree = repo.find_tree(&second)?;
/// assert_eq!(tree.len(), 1);
/// assert!(tree.get("app").unwrap().mode.is_tree());
///
/// // Commit it, still without an index.
/// let who = rgit::Signature::new("Jo", "jo@example.com")
///     .with_time(rgit::Time { seconds: 1_700_000_000, offset_minutes: 60 });
/// let commit = repo.commit_tree(rgit::NewCommit::new(second, who.clone(), who, "first\n"))?;
/// assert_eq!(repo.find_commit(&commit)?.tree, second);
/// # Ok(())
/// # }
/// ```
///
/// A `TreeEditor` is [`Send`]; it borrows the repository, which is
/// `Sync`, so it can be used inside `spawn_blocking` with a shared
/// handle.
pub struct TreeEditor<'r> {
    repo: &'r Repository,
    root: Dir,
    cancel: Option<Cancel>,
}

impl std::fmt::Debug for TreeEditor<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TreeEditor")
            .field("origin", &self.root.origin)
            .field("dirty", &self.root.dirty)
            .finish_non_exhaustive()
    }
}

impl Repository {
    /// An editor that starts from tree `base` (`None`: the empty tree).
    /// See [`TreeEditor`].
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] if `base` is not in the repository;
    /// [`Error::Corrupt`] if it is not a tree or is damaged;
    /// [`Error::InvalidArgument`] if it is an id of the other hash.
    pub fn tree_editor(&self, base: Option<&ObjectId>) -> Result<TreeEditor<'_>> {
        let root = match base {
            Some(id) => {
                check_hash(self, id)?;
                load_dir(self, id)?
            }
            None => Dir {
                entries: BTreeMap::new(),
                dirty: true,
                origin: None,
            },
        };
        Ok(TreeEditor {
            repo: self,
            root,
            cancel: None,
        })
    }
}

fn check_hash(repo: &Repository, id: &ObjectId) -> Result<()> {
    if id.kind() == repo.object_format() {
        Ok(())
    } else {
        Err(Error::InvalidArgument {
            argument: id.to_string(),
            message: format!(
                "object id of another hash than the repository's ({})",
                repo.object_format()
            ),
        })
    }
}

/// Reads tree `id`.
fn load_dir(repo: &Repository, id: &ObjectId) -> Result<Dir> {
    let data = repo.read_kind(id, RawKind::Tree)?;
    let bad = || Error::corrupt_message(messages::bad_tree(id));
    let tree = rgit_object::Tree::parse(repo.object_format(), &data).map_err(|_| bad())?;
    let mut entries = BTreeMap::new();
    for e in tree.entries {
        let slot = Slot {
            mode: e.mode,
            content: Content::Id(e.oid),
        };
        if entries.insert(e.name, slot).is_some() {
            return Err(bad());
        }
    }
    Ok(Dir {
        entries,
        dirty: false,
        origin: Some(*id),
    })
}

/// The directory of `slot`, read if need be; `None` if it is not a tree.
fn dir_of<'s>(repo: &Repository, slot: &'s mut Slot) -> Result<Option<&'s mut Dir>> {
    if !slot.mode.is_tree() {
        return Ok(None);
    }
    if let Content::Id(id) = slot.content {
        slot.content = Content::Dir(Box::new(load_dir(repo, &id)?));
    }
    match &mut slot.content {
        Content::Dir(d) => Ok(Some(d)),
        Content::Id(_) => Ok(None),
    }
}

fn is_empty_dir(slot: &Slot) -> bool {
    matches!(&slot.content, Content::Dir(d) if d.entries.is_empty())
}

fn valid_mode(mode: EntryMode) -> Result<RawMode> {
    let known = [
        EntryMode::BLOB,
        EntryMode::BLOB_EXECUTABLE,
        EntryMode::LINK,
        EntryMode::TREE,
        EntryMode::COMMIT,
    ];
    if known.contains(&mode) {
        Ok(RawMode::from_bits(mode.bits()))
    } else {
        Err(Error::InvalidArgument {
            argument: mode.to_string(),
            message: "not a tree entry mode (100644, 100755, 120000, 040000, 160000)".into(),
        })
    }
}

fn set_in(
    repo: &Repository,
    dir: &mut Dir,
    comps: &[&[u8]],
    slot: Slot,
    policy: Policy,
    path: &[u8],
) -> Result<()> {
    let (head, rest) = comps.split_first().expect("a path has a component");
    if rest.is_empty() {
        let exists = dir.entries.contains_key(*head);
        match (policy, exists) {
            (Policy::Insert, true) => return Err(conflict(path, TreeConflict::AlreadyExists)),
            (Policy::Replace, false) => return Err(conflict(path, TreeConflict::NotFound)),
            _ => {}
        }
        dir.entries.insert(head.to_vec(), slot);
        dir.dirty = true;
        return Ok(());
    }
    let created = !dir.entries.contains_key(*head);
    if created {
        if policy == Policy::Replace {
            return Err(conflict(path, TreeConflict::NotFound));
        }
        dir.entries.insert(head.to_vec(), Slot::new_dir());
    }
    let child = dir.entries.get_mut(*head).expect("just looked up");
    let result = match dir_of(repo, child) {
        Ok(Some(sub)) => set_in(repo, sub, rest, slot, policy, path),
        Ok(None) => Err(conflict(path, TreeConflict::NotADirectory)),
        Err(e) => Err(e),
    };
    match result {
        Ok(()) => {
            dir.dirty = true;
            Ok(())
        }
        Err(e) => {
            if created {
                dir.entries.remove(*head);
            }
            Err(e)
        }
    }
}

fn take_in(repo: &Repository, dir: &mut Dir, comps: &[&[u8]]) -> Result<Option<Slot>> {
    let (head, rest) = comps.split_first().expect("a path has a component");
    if rest.is_empty() {
        let taken = dir.entries.remove(*head);
        dir.dirty |= taken.is_some();
        return Ok(taken);
    }
    let Some(child) = dir.entries.get_mut(*head) else {
        return Ok(None);
    };
    let Some(sub) = dir_of(repo, child)? else {
        return Ok(None);
    };
    let taken = take_in(repo, sub, rest)?;
    if taken.is_some() {
        dir.dirty = true;
        if dir.entries.get(*head).is_some_and(is_empty_dir) {
            dir.entries.remove(*head);
        }
    }
    Ok(taken)
}

fn mode_in(repo: &Repository, dir: &mut Dir, comps: &[&[u8]]) -> Result<Option<RawMode>> {
    let (head, rest) = comps.split_first().expect("a path has a component");
    let Some(child) = dir.entries.get_mut(*head) else {
        return Ok(None);
    };
    if rest.is_empty() {
        return Ok(Some(child.mode.clone()));
    }
    match dir_of(repo, child)? {
        Some(sub) => mode_in(repo, sub, rest),
        None => Ok(None),
    }
}

impl TreeEditor<'_> {
    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled: checked
    /// between the edits of [`TreeEditor::apply`] and between the trees
    /// of [`TreeEditor::write`].
    #[must_use]
    pub fn with_cancel(mut self, cancel: Cancel) -> Self {
        self.cancel = Some(cancel);
        self
    }

    fn put(&mut self, path: &[u8], mode: EntryMode, id: ObjectId, policy: Policy) -> Result<()> {
        let comps = components(path)?;
        let mode = valid_mode(mode)?;
        check_hash(self.repo, &id)?;
        let slot = Slot {
            mode,
            content: Content::Id(id),
        };
        set_in(self.repo, &mut self.root, &comps, slot, policy, path)
    }

    /// Add an entry at `path`, creating the directories on the way.
    ///
    /// # Errors
    /// [`Error::InvalidTreePath`]; [`Error::InvalidArgument`] for a mode
    /// that is not one of the five or an id of the other hash;
    /// [`Error::TreeEditConflict`] if there is an entry at `path`
    /// ([`TreeConflict::AlreadyExists`]) or a leading component is not a
    /// directory ([`TreeConflict::NotADirectory`]);
    /// [`Error::ObjectNotFound`] and [`Error::Corrupt`] if a tree on the
    /// way cannot be read.
    pub fn insert(&mut self, path: impl AsRef<[u8]>, mode: EntryMode, id: ObjectId) -> Result<()> {
        self.put(path.as_ref(), mode, id, Policy::Insert)
    }

    /// Put an entry at `path`, replacing what is there (a directory with
    /// all it holds, too) or creating it, like `git update-index --add
    /// --replace --cacheinfo`. Errors as [`TreeEditor::insert`], without
    /// [`TreeConflict::AlreadyExists`].
    ///
    /// # Errors
    /// As [`TreeEditor::insert`].
    pub fn set(&mut self, path: impl AsRef<[u8]>, mode: EntryMode, id: ObjectId) -> Result<()> {
        self.put(path.as_ref(), mode, id, Policy::Set)
    }

    /// Replace the entry at `path`, which must be there.
    ///
    /// # Errors
    /// As [`TreeEditor::set`], and [`Error::TreeEditConflict`] with
    /// [`TreeConflict::NotFound`] if there is no entry.
    pub fn replace(&mut self, path: impl AsRef<[u8]>, mode: EntryMode, id: ObjectId) -> Result<()> {
        self.put(path.as_ref(), mode, id, Policy::Replace)
    }

    /// Remove the entry at `path` (a directory with all it holds).
    /// Directories that this empties are removed too. Returns whether
    /// there was an entry.
    ///
    /// # Errors
    /// [`Error::InvalidTreePath`]; [`Error::ObjectNotFound`] and
    /// [`Error::Corrupt`] if a tree on the way cannot be read.
    pub fn remove(&mut self, path: impl AsRef<[u8]>) -> Result<bool> {
        let path = path.as_ref();
        let comps = components(path)?;
        Ok(take_in(self.repo, &mut self.root, &comps)?.is_some())
    }

    /// Move the entry at `from` (a directory with all it holds) to `to`,
    /// which must not exist. Directories that this empties are removed.
    /// The editor is unchanged when this fails.
    ///
    /// # Errors
    /// [`Error::InvalidTreePath`]; [`Error::TreeEditConflict`] with
    /// [`TreeConflict::NotFound`] if `from` is not there,
    /// [`TreeConflict::AlreadyExists`] if `to` is,
    /// [`TreeConflict::NotADirectory`] if a leading component of `to` is
    /// not a directory, [`TreeConflict::MoveIntoItself`] if `to` is below
    /// `from`; [`Error::ObjectNotFound`] and [`Error::Corrupt`] if a tree
    /// on the way cannot be read.
    pub fn rename(&mut self, from: impl AsRef<[u8]>, to: impl AsRef<[u8]>) -> Result<()> {
        let (from, to) = (from.as_ref(), to.as_ref());
        let from_comps = components(from)?;
        let to_comps = components(to)?;
        if to_comps.len() > from_comps.len() && to_comps.starts_with(&from_comps) {
            return Err(conflict(to, TreeConflict::MoveIntoItself));
        }
        if mode_in(self.repo, &mut self.root, &from_comps)?.is_none() {
            return Err(conflict(from, TreeConflict::NotFound));
        }
        if from_comps == to_comps {
            return Ok(());
        }
        if mode_in(self.repo, &mut self.root, &to_comps)?.is_some() {
            return Err(conflict(to, TreeConflict::AlreadyExists));
        }
        let slot = take_in(self.repo, &mut self.root, &from_comps)?
            .expect("the entry was there a moment ago");
        let back = slot.clone();
        let placed = set_in(
            self.repo,
            &mut self.root,
            &to_comps,
            slot,
            Policy::Insert,
            to,
        );
        if let Err(e) = placed {
            set_in(
                self.repo,
                &mut self.root,
                &from_comps,
                back,
                Policy::Set,
                from,
            )?;
            return Err(e);
        }
        Ok(())
    }

    /// The mode of the entry at `path`, if there is one.
    ///
    /// # Errors
    /// [`Error::InvalidTreePath`]; [`Error::ObjectNotFound`] and
    /// [`Error::Corrupt`] if a tree on the way cannot be read.
    pub fn mode(&mut self, path: impl AsRef<[u8]>) -> Result<Option<EntryMode>> {
        let comps = components(path.as_ref())?;
        Ok(mode_in(self.repo, &mut self.root, &comps)?.map(|m| EntryMode::from_bits(m.bits())))
    }

    /// Do `edits` one after the other. The first that fails stops the
    /// batch (the ones before it stay done) and so does a cancelled
    /// token ([`Error::Cancelled`], checked before each edit).
    ///
    /// # Errors
    /// Those of the edits, and [`Error::Cancelled`].
    pub fn apply(&mut self, edits: impl IntoIterator<Item = TreeEdit>) -> Result<()> {
        for edit in edits {
            crate::cancel::check(self.cancel.as_ref())?;
            match edit {
                TreeEdit::Insert { path, mode, id } => self.insert(path, mode, id)?,
                TreeEdit::Set { path, mode, id } => self.set(path, mode, id)?,
                TreeEdit::Replace { path, mode, id } => self.replace(path, mode, id)?,
                TreeEdit::Remove { path } => {
                    self.remove(path)?;
                }
                TreeEdit::Rename { from, to } => self.rename(from, to)?,
            }
        }
        Ok(())
    }

    /// Write the trees that changed to the object database and return
    /// the id of the root tree. Entries are written in git's order
    /// (a directory sorts as its name followed by `/`); subtrees that were
    /// not touched are referenced by their old ids. The editor can be
    /// edited and written again.
    ///
    /// # Errors
    /// [`Error::Io`] if an object cannot be written; [`Error::Cancelled`].
    pub fn write(&self) -> Result<ObjectId> {
        Ok(self
            .write_dir_at(&self.root, true)?
            .unwrap_or_else(|| unreachable!("the root is always written")))
    }

    /// The id of `dir`, written if need be; `None` for an empty
    /// directory that is not the root (it is left out).
    fn write_dir_at(&self, dir: &Dir, is_root: bool) -> Result<Option<ObjectId>> {
        crate::cancel::check(self.cancel.as_ref())?;
        if !dir.dirty {
            if let Some(id) = dir.origin {
                return Ok(Some(id));
            }
        }
        let mut tree = rgit_object::Tree::new();
        for (name, slot) in &dir.entries {
            let id = match &slot.content {
                Content::Id(id) => *id,
                Content::Dir(sub) => match self.write_dir_at(sub, false)? {
                    Some(id) => id,
                    None => continue,
                },
            };
            tree.entries.push(rgit_object::TreeEntry::new(
                slot.mode.clone(),
                name.clone(),
                id,
            ));
        }
        if tree.entries.is_empty() && !is_root {
            return Ok(None);
        }
        tree.entries
            .sort_by(|a, b| entry_cmp(&a.name, a.mode.is_tree(), &b.name, b.mode.is_tree()));
        self.repo
            .odb
            .write(RawKind::Tree, &tree.serialize())
            .map(Some)
            .map_err(|e| self.repo.write_error(e))
    }
}

const _: () = {
    const fn sendable<T: Send>() {}
    sendable::<TreeEditor<'static>>();
    sendable::<TreeEdit>();
};
