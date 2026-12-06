// SPDX-License-Identifier: MIT
//! Notes (ADR 0005, step 6, #728): text attached to objects without
//! changing them (`git notes`). [`Repository::notes`] lists the notes of
//! a notes ref, [`Repository::note`] reads one, [`Repository::add_note`],
//! [`Repository::copy_note`] and [`Repository::remove_note`] change them
//! with a new commit on the notes ref, as `git notes` does.
//!
//! The work is done by `rgit_notes` (the notes tree) and
//! `rgit_porcelain::notes` (the default ref, the notes commit), the code
//! the command line uses.

use bstr::BString;
use rgit_hash::ObjectId;
use rgit_ident::ident::Role;
use rgit_notes::{Notes, refname};
use rgit_object::ObjectKind;
use rgit_porcelain::messages::notes as msg;
use rgit_porcelain::notes as porcelain;
use rgit_refs::{RefStore, RefUpdate};

use crate::{Error, Repository, Result};

/// One note of a notes ref: the object it is attached to and the blob
/// that holds its text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Note {
    /// The annotated object.
    pub object: ObjectId,
    /// The blob with the text of the note.
    pub blob: ObjectId,
}

/// Where and how [`Repository::add_note`], [`Repository::copy_note`] and
/// [`Repository::remove_note`] work.
#[derive(Debug, Clone, Default)]
pub struct NoteOptions {
    notes_ref: Option<BString>,
    force: bool,
}

impl NoteOptions {
    /// The defaults: the default notes ref ([`Repository::notes_ref`]),
    /// no overwriting.
    #[must_use]
    pub fn new() -> NoteOptions {
        NoteOptions::default()
    }

    /// The notes ref to change (`--ref`): a full name, or a name below
    /// `refs/notes/` (`review` is `refs/notes/review`).
    #[must_use]
    pub fn notes_ref(mut self, name: impl AsRef<[u8]>) -> NoteOptions {
        self.notes_ref = Some(name.as_ref().into());
        self
    }

    /// Replace an existing note (`-f`).
    #[must_use]
    pub fn force(mut self, force: bool) -> NoteOptions {
        self.force = force;
        self
    }
}

/// A notes ref read for changing it.
struct Loaded {
    refname: String,
    commit: Option<ObjectId>,
    notes: Notes,
}

impl Repository {
    /// The notes ref used when none is given: `GIT_NOTES_REF` of the
    /// environment the repository was opened with, `core.notesRef`, else
    /// `refs/notes/commits`.
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # assert!(std::process::Command::new("git").args(["init", "-q"])
    /// #     .current_dir(dir.path()).status().unwrap().success());
    /// let repo = rgit::OpenOptions::isolated().open(dir.path())?;
    /// assert_eq!(repo.notes_ref(), "refs/notes/commits");
    /// # Ok::<(), rgit::Error>(())
    /// ```
    #[must_use]
    pub fn notes_ref(&self) -> BString {
        let env = self
            .env
            .var("GIT_NOTES_REF")
            .map(|v| v.to_string_lossy().into_owned());
        porcelain::default_ref(&self.config, env.as_deref()).into()
    }

    fn notes_refname(&self, name: Option<&[u8]>) -> Result<String> {
        match name {
            None => Ok(self.notes_ref().to_string()),
            Some(n) => {
                let n =
                    std::str::from_utf8(n).map_err(|_| Error::InvalidRefName { name: n.into() })?;
                Ok(refname::expand(n))
            }
        }
    }

    fn load_notes(&self, refname: &str) -> Result<Loaded> {
        let commit = self.refs.resolve_oid(refname).map_err(Error::corrupt)?;
        let tree = commit.and_then(|id| porcelain::notes_tree(&self.odb, &id));
        if commit.is_some() && tree.is_none() {
            return Err(Error::corrupt_message(msg::cannot_use_ref(refname)));
        }
        let notes = Notes::load(&self.odb, tree.as_ref()).map_err(Error::corrupt)?;
        Ok(Loaded {
            refname: refname.to_owned(),
            commit,
            notes,
        })
    }

    /// The notes of the notes ref `notes_ref` (`None`: the default one),
    /// sorted by the annotated object (`git notes list`). A ref that does
    /// not exist has no notes.
    ///
    /// # Errors
    /// [`Error::InvalidRefName`] for a ref name that is not UTF-8,
    /// [`Error::Corrupt`] when the ref or its tree cannot be read.
    pub fn notes(&self, notes_ref: Option<&str>) -> Result<Vec<Note>> {
        let refname = self.notes_refname(notes_ref.map(str::as_bytes))?;
        let loaded = self.load_notes(&refname)?;
        let mut list: Vec<Note> = loaded
            .notes
            .list()
            .into_iter()
            .map(|(object, blob)| Note { object, blob })
            .collect();
        list.sort_by_key(|n| n.object);
        Ok(list)
    }

    /// The text of the note of `id` in the default notes ref (`git notes
    /// show`); `None` when it has none.
    ///
    /// # Errors
    /// See [`Repository::notes`]; [`Error::ObjectNotFound`] when the
    /// note's blob is missing.
    pub fn note(&self, id: &ObjectId) -> Result<Option<BString>> {
        self.note_in(None, id)
    }

    /// The text of the note of `id` in `notes_ref` (`None`: the default
    /// notes ref).
    ///
    /// # Errors
    /// See [`Repository::note`].
    pub fn note_in(&self, notes_ref: Option<&str>, id: &ObjectId) -> Result<Option<BString>> {
        let refname = self.notes_refname(notes_ref.map(str::as_bytes))?;
        let loaded = self.load_notes(&refname)?;
        let Some(blob) = loaded.notes.get(id) else {
            return Ok(None);
        };
        Ok(Some(self.read_kind(&blob, ObjectKind::Blob)?.into()))
    }

    /// Attach `message` to `id` (`git notes add -m`): the message is
    /// cleaned up like a commit message (trailing whitespace and extra
    /// empty lines removed, ending with a newline). An empty message
    /// removes the note instead, as git does. Returns the blob of the
    /// note, `None` when it was removed.
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let run = |args: &[&str]| assert!(std::process::Command::new("git")
    /// #     .args(args).current_dir(dir.path()).env("GIT_CONFIG_NOSYSTEM", "1")
    /// #     .env("HOME", dir.path()).status().unwrap().success());
    /// # run(&["init", "-q"]);
    /// # run(&["config", "user.name", "A"]);
    /// # run(&["config", "user.email", "a@example.com"]);
    /// # run(&["commit", "-q", "--allow-empty", "-m", "one"]);
    /// let repo = rgit::OpenOptions::isolated().open(dir.path())?;
    /// let head = repo.rev_parse("HEAD")?;
    /// repo.add_note(&head, "reviewed", &rgit::NoteOptions::new())?;
    /// assert_eq!(repo.note(&head)?.unwrap(), "reviewed\n");
    /// assert!(repo.remove_note(&head, &rgit::NoteOptions::new())?);
    /// assert!(repo.note(&head)?.is_none());
    /// # Ok::<(), rgit::Error>(())
    /// ```
    ///
    /// # Errors
    /// [`Error::Refused`] when `id` has a note and
    /// [`NoteOptions::force`] is off; [`Error::ObjectNotFound`] when `id`
    /// does not exist; [`Error::Config`] when no identity for the notes
    /// commit is configured; errors of the reference update
    /// ([`Error::Locked`], [`Error::Conflict`]).
    pub fn add_note(
        &self,
        id: &ObjectId,
        message: impl AsRef<[u8]>,
        options: &NoteOptions,
    ) -> Result<Option<ObjectId>> {
        self.require_object(id)?;
        let refname = self.notes_refname(options.notes_ref.as_ref().map(|r| r.as_slice()))?;
        let mut loaded = self.load_notes(&refname)?;
        if loaded.notes.get(id).is_some() && !options.force {
            return Err(refused(msg::cannot_add(&id.to_hex())));
        }
        let text = rgit_commit::message::stripspace(message.as_ref(), None);
        if text.is_empty() {
            if loaded.notes.remove(id).is_some() {
                self.commit_notes(&mut loaded, &msg::removed_by("notes add"))?;
            }
            return Ok(None);
        }
        let blob = self
            .odb
            .write(ObjectKind::Blob, &text)
            .map_err(Error::corrupt)?;
        loaded.notes.set(*id, blob);
        self.commit_notes(&mut loaded, &msg::added_by("notes add"))?;
        Ok(Some(blob))
    }

    /// Attach the note of `from` to `to` as well (`git notes copy`).
    ///
    /// # Errors
    /// [`Error::Refused`] when `to` has a note and [`NoteOptions::force`]
    /// is off, or when `from` has none; otherwise as
    /// [`Repository::add_note`].
    pub fn copy_note(&self, from: &ObjectId, to: &ObjectId, options: &NoteOptions) -> Result<()> {
        self.require_object(to)?;
        let refname = self.notes_refname(options.notes_ref.as_ref().map(|r| r.as_slice()))?;
        let mut loaded = self.load_notes(&refname)?;
        if loaded.notes.get(to).is_some() && !options.force {
            return Err(refused(msg::cannot_copy(&to.to_hex())));
        }
        let Some(note) = loaded.notes.get(from) else {
            return Err(refused(msg::missing_source(&from.to_hex())));
        };
        loaded.notes.set(*to, note);
        self.commit_notes(&mut loaded, &msg::added_by("notes copy"))
    }

    /// Remove the note of `id` (`git notes remove`). Returns false when
    /// it has none (nothing is changed then).
    ///
    /// # Errors
    /// As [`Repository::add_note`].
    pub fn remove_note(&self, id: &ObjectId, options: &NoteOptions) -> Result<bool> {
        let refname = self.notes_refname(options.notes_ref.as_ref().map(|r| r.as_slice()))?;
        let mut loaded = self.load_notes(&refname)?;
        if loaded.notes.remove(id).is_none() {
            return Ok(false);
        }
        self.commit_notes(&mut loaded, &msg::removed_by("notes remove"))?;
        Ok(true)
    }

    fn require_object(&self, id: &ObjectId) -> Result<()> {
        if self.odb.contains(id) {
            Ok(())
        } else {
            Err(Error::ObjectNotFound { id: *id })
        }
    }

    /// A commit with the notes on top of the ref's commit, and the ref
    /// moved to it (reflog message `notes: <message>`).
    fn commit_notes(&self, loaded: &mut Loaded, message: &str) -> Result<()> {
        let author = porcelain::identity(&self.config, &*self.env, Role::Author)
            .map_err(|t| Error::config(t.trim_end()))?;
        let committer = porcelain::identity(&self.config, &*self.env, Role::Committer)
            .map_err(|t| Error::config(t.trim_end()))?;
        let parents: Vec<ObjectId> = loaded.commit.into_iter().collect();
        let mut text = message.as_bytes().to_vec();
        text.push(b'\n');
        let new = porcelain::write_commit(
            &self.odb,
            &loaded.notes,
            &parents,
            &text,
            &author,
            &committer,
        )
        .map_err(Error::corrupt_message)?;
        let update = match loaded.commit {
            Some(old) => RefUpdate::update(loaded.refname.clone(), new, Some(old)),
            None => RefUpdate::create(loaded.refname.clone(), new),
        }
        .message(format!("notes: {message}"));
        let store = self.ref_store()?;
        self.run_updates(&store, vec![update], &[])?;
        loaded.commit = Some(new);
        Ok(())
    }
}

fn refused(message: String) -> Error {
    Error::Refused {
        message,
        diagnostics: Vec::new(),
    }
}
