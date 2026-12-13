// SPDX-License-Identifier: MIT
//! Notes support shared by `git notes`, the `log` family (display) and the
//! commands that rewrite commits (`commit --amend`, `rebase`), on top of
//! [`rgit_notes`].

use rgit_config::{ConfigSet, SystemEnv};
use rgit_hash::ObjectId;
use rgit_ident::ident::Role;
use rgit_notes::Notes;
use rgit_object::{ObjectKind, Signature};
use rgit_odb::ObjectDatabase;
use rgit_refs::files::FilesStore;
use rgit_refs::{RefStore, RefUpdate, Transaction};

use crate::Die;
use crate::messages::notes as msg;
use crate::refs_support::{self, Objects, UpdateHooks};
use crate::repository::Repo;

/// The notes ref to read and write: `GIT_NOTES_REF`, `core.notesRef` or
/// `refs/notes/commits`.
pub fn default_ref(config: &ConfigSet) -> String {
    let env = crate::argv::env_string("GIT_NOTES_REF");
    rgit_porcelain::notes::default_ref(config, env.as_deref())
}

pub use rgit_porcelain::notes::{DisplayOptions, blob, notes_tree};

/// A notes ref loaded for changing it.
pub struct Loaded {
    /// The full ref name.
    pub refname: String,
    /// The commit the ref points to (the parent of the next notes commit).
    pub commit: Option<ObjectId>,
    /// The notes.
    pub notes: Notes,
    /// Whether the notes changed (a commit is due).
    pub dirty: bool,
}

/// Loads the notes of ref `name` (read through revision syntax, so
/// `refs/notes/commits^{tree}` works for reading). With `writable`, a
/// name that resolves without being a ref is refused.
pub fn load(repo: &mut Repo, name: &str, writable: bool) -> Result<Loaded, Die> {
    let store = refs_support::ref_store(&repo.setup, &repo.config);
    let as_ref = store.resolve_oid(name).ok().flatten();
    let id = match as_ref {
        Some(id) => Some(id),
        None => {
            let resolved = if rgit_refs::name::is_valid_refname(
                name.as_bytes(),
                rgit_refs::name::RefNameFlags::default(),
            ) {
                None
            } else {
                repo.resolve(name)
            };
            if resolved.is_some() && writable {
                return Err(Die::Fatal(msg::cannot_use_ref(name)));
            }
            resolved
        }
    };
    let tree = id.and_then(|id| notes_tree(repo.odb(), &id));
    let commit = id.filter(|id| matches!(repo.object_kind(id), Some(ObjectKind::Commit)));
    let notes = Notes::load(repo.odb(), tree.as_ref()).map_err(|e| Die::from_error(&e))?;
    Ok(Loaded {
        refname: name.to_owned(),
        commit,
        notes,
        dirty: false,
    })
}

/// An identity for notes commits.
pub fn signature(config: &ConfigSet, role: Role) -> Result<Signature, Die> {
    rgit_porcelain::notes::identity(config, &SystemEnv::default(), role).map_err(|text| {
        eprint!("{text}");
        Die::Exit(rgit_options::EXIT_FATAL)
    })
}

/// Writes a commit with the tree of `notes`, `parents` and message
/// `message`.
pub fn write_commit(
    odb: &ObjectDatabase,
    config: &ConfigSet,
    notes: &Notes,
    parents: &[ObjectId],
    message: &[u8],
) -> Result<ObjectId, Die> {
    write_commit_by(odb, config, notes, parents, message, None)
}

/// [`write_commit`] with the author `author` instead of the configured
/// one.
pub fn write_commit_by(
    odb: &ObjectDatabase,
    config: &ConfigSet,
    notes: &Notes,
    parents: &[ObjectId],
    message: &[u8],
    author: Option<&Signature>,
) -> Result<ObjectId, Die> {
    let author = match author {
        Some(a) => a.clone(),
        None => signature(config, Role::Author)?,
    };
    let committer = signature(config, Role::Committer)?;
    use rgit_commit::message::is_utf8;
    let conforms = is_utf8(message)
        && [&author, &committer]
            .iter()
            .all(|s| is_utf8(&s.name) && is_utf8(&s.email));
    if !conforms {
        eprintln!("{}", rgit_commit::messages::NOT_UTF8_WARNING);
    }
    rgit_porcelain::notes::write_commit(odb, notes, parents, message, &author, &committer)
        .map_err(Die::Fatal)
}

/// Points `refname` at `new` (expected to be at `old`), with the reflog
/// message `notes: <message>`.
pub fn update_ref(
    setup: &rgit_repo::Setup,
    config: &ConfigSet,
    refname: &str,
    new: ObjectId,
    old: Option<ObjectId>,
    message: &str,
) -> Result<(), Die> {
    let store = refs_support::ref_store(setup, config);
    let objects = Objects::open(setup);
    let mut hooks = UpdateHooks::new(setup, config, &objects);
    let update = RefUpdate::update(refname, new, old).message(format!("notes: {message}"));
    let mut tx = Transaction::new(&store);
    tx.push(update)
        .and_then(|()| tx.commit(&mut hooks))
        .map_err(|e| Die::Fatal(format!("update_ref failed for ref '{refname}': {e}")).noted_by(&e))
}

impl Loaded {
    /// Commits the notes when they changed: a commit on top of the
    /// current one with message `message`, and the ref moved to it.
    pub fn commit(&mut self, repo: &Repo, message: &str) -> Result<(), Die> {
        self.commit_by(repo, message, None)
    }

    /// [`Loaded::commit`] with the author `author`.
    pub fn commit_by(
        &mut self,
        repo: &Repo,
        message: &str,
        author: Option<&Signature>,
    ) -> Result<(), Die> {
        if !self.dirty {
            return Ok(());
        }
        let parents: Vec<ObjectId> = self.commit.into_iter().collect();
        let mut text = message.as_bytes().to_vec();
        text.push(b'\n');
        let new = write_commit_by(
            repo.odb(),
            &repo.config,
            &self.notes,
            &parents,
            &text,
            author,
        )?;
        update_ref(
            &repo.setup,
            &repo.config,
            &self.refname,
            new,
            self.commit,
            message,
        )?;
        self.commit = Some(new);
        self.dirty = false;
        Ok(())
    }
}

/// The command line's side of [`rgit_porcelain::notes::rewrite`]: refs
/// are loaded with [`load`], commits written with the configured
/// identity (or `author`) and the process environment.
struct RewriteSteps<'a> {
    repo: &'a mut Repo,
    author: Option<&'a Signature>,
}

impl rgit_porcelain::notes::RewriteSteps for RewriteSteps<'_> {
    type Error = Die;

    fn load(&mut self, refname: &str) -> Result<(Option<ObjectId>, Notes), Die> {
        let loaded = load(self.repo, refname, true)?;
        Ok((loaded.commit, loaded.notes))
    }

    fn notes_error(&mut self, error: rgit_notes::Error) -> Die {
        Die::Fatal(error.to_string())
    }

    fn commit(
        &mut self,
        refname: &str,
        notes: &Notes,
        parent: Option<ObjectId>,
        message: &str,
    ) -> Result<(), Die> {
        let parents: Vec<ObjectId> = parent.into_iter().collect();
        let mut text = message.as_bytes().to_vec();
        text.push(b'\n');
        let repo = &*self.repo;
        let new = write_commit_by(
            repo.odb(),
            &repo.config,
            notes,
            &parents,
            &text,
            self.author,
        )?;
        update_ref(&repo.setup, &repo.config, refname, new, parent, message)
    }
}

/// Copies the notes of `pairs` of (rewritten, rewrite) after `command`
/// (`amend`, `rebase`, `notes copy --for-rewrite=<command>`) with commit
/// message `message` ([`rgit_porcelain::notes::rewrite`]).
pub fn rewrite(
    repo: &mut Repo,
    command: &str,
    pairs: &[(ObjectId, ObjectId)],
    message: &str,
    author: Option<&Signature>,
) -> Result<(), Die> {
    let store = refs_support::ref_store(&repo.setup, &repo.config);
    let Some(settings) = rgit_porcelain::notes::rewrite_settings(
        &repo.config,
        &SystemEnv::default(),
        &store,
        command,
        &crate::callbacks::stderr_sink(),
    ) else {
        return Ok(());
    };
    let odb = std::sync::Arc::clone(&repo.odb);
    let mut steps = RewriteSteps { repo, author };
    rgit_porcelain::notes::rewrite(&mut steps, &odb, &settings, pairs, message)
}

/// Copies notes for `pairs` of (rewritten, rewrite) after `command`
/// (`amend`, `rebase`) with commit message `message`. `commit --amend`
/// passes the author of the amended commit: git writes the notes commit
/// with it (observed).
pub fn rewrite_after(
    ctx: &crate::Context,
    command: &str,
    pairs: &[(ObjectId, ObjectId)],
    message: &str,
    author: Option<&Signature>,
) -> Result<(), Die> {
    if pairs.is_empty() {
        return Ok(());
    }
    let mut repo = Repo::open(ctx, crate::repo::Mode::Required)?;
    rewrite(&mut repo, command, pairs, message, author)
}

/// [`rewrite_after`] for a rewritten list as the `post-rewrite` hook gets
/// it (`<old> <new>` lines).
pub fn rewrite_list(
    ctx: &crate::Context,
    command: &str,
    list: &[u8],
    message: &str,
) -> Result<(), Die> {
    let pairs = rgit_porcelain::notes::rewritten_pairs(list);
    rewrite_after(ctx, command, &pairs, message, None)
}

/// `notes.displayRef` without a value is an error (checked whenever notes
/// are to be shown).
pub fn check_display_config(config: &ConfigSet) -> Result<(), Die> {
    rgit_porcelain::notes::check_display_config(config)
        .map_err(|m| crate::comment::bad_entry(m.entry, &m.message()))
}

/// The notes of the refs to show ([`rgit_porcelain::notes::Display`]),
/// loaded with the process environment.
#[derive(Debug, Default)]
pub struct Display(rgit_porcelain::notes::Display);

impl std::ops::Deref for Display {
    type Target = rgit_porcelain::notes::Display;

    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl Display {
    /// Loads the notes refs `opts` select. Fails on `notes.displayRef`
    /// without value.
    pub fn load(
        opts: &DisplayOptions,
        config: &ConfigSet,
        store: &FilesStore,
        odb: &ObjectDatabase,
    ) -> Result<Display, Die> {
        let notes_ref = crate::argv::env_string("GIT_NOTES_REF");
        let display_ref = crate::argv::env_string("GIT_NOTES_DISPLAY_REF");
        let env = rgit_porcelain::notes::DisplayRefs {
            notes_ref: notes_ref.as_deref(),
            display_ref: display_ref.as_deref(),
        };
        let mut diagnostics = Vec::new();
        let display =
            rgit_porcelain::notes::Display::load(opts, config, env, store, odb, &mut diagnostics)
                .map_err(|m| crate::comment::bad_entry(m.entry, &m.message()));
        for d in diagnostics {
            eprintln!("{d}");
        }
        Ok(Display(display?))
    }
}
