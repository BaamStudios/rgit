// SPDX-License-Identifier: MIT
//! Notes support shared by `git notes`, the `log` family (display) and the
//! commands that rewrite commits (`commit --amend`, `rebase`), on top of
//! [`rgit_notes`].

use rgit_config::{ConfigSet, SystemEnv};
use rgit_hash::ObjectId;
use rgit_ident::ident::Role;
use rgit_notes::{Combine, Notes, refname};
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
    let env = std::env::var("GIT_NOTES_REF").ok();
    rgit_porcelain::notes::default_ref(config, env.as_deref())
}

pub use rgit_porcelain::notes::{DisplayOptions, blob, glob_refs, has_glob, notes_tree};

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
    let notes = Notes::load(repo.odb(), tree.as_ref()).map_err(|e| Die::Fatal(e.to_string()))?;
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
        .map_err(|e| Die::Fatal(format!("update_ref failed for ref '{refname}': {e}")))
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

/// Copying notes from rewritten commits to their rewrites
/// (`notes.rewrite.<command>`, `notes.rewriteRef`, `notes.rewriteMode`,
/// `GIT_NOTES_REWRITE_REF`, `GIT_NOTES_REWRITE_MODE`).
pub struct Rewrite {
    refs: Vec<Loaded>,
    /// `None` after an invalid mode: nothing is copied, but the refs
    /// still get a commit (observed).
    combine: Option<Combine>,
}

impl Rewrite {
    /// The rewriting set up for `command` (`amend`, `rebase`, or what
    /// `notes copy --for-rewrite` names); `None` when nothing is to be
    /// copied.
    pub fn init(repo: &mut Repo, command: &str) -> Result<Option<Rewrite>, Die> {
        let config = repo.config.clone();
        let env_refs = std::env::var("GIT_NOTES_REWRITE_REF").ok();
        if env_refs.is_none() {
            let key = format!("notes.rewrite.{command}");
            if let Ok(Some(false)) = config.bool(key.as_str()) {
                return Ok(None);
            }
        }
        let combine = match std::env::var("GIT_NOTES_REWRITE_MODE") {
            Ok(v) => {
                let c = Combine::from_rewrite_mode(&v);
                if c.is_none() {
                    eprintln!("error: {}", msg::bad_value("GIT_NOTES_REWRITE_MODE", &v));
                }
                c
            }
            Err(_) => match config.string("notes.rewritemode").ok().flatten() {
                Some(v) => {
                    let v = v.to_string();
                    let c = Combine::from_rewrite_mode(&v);
                    if c.is_none() {
                        eprintln!("error: {}", msg::bad_value("notes.rewriteMode", &v));
                    }
                    c
                }
                None => Some(Combine::Concatenate),
            },
        };
        let patterns: Vec<String> = match &env_refs {
            Some(v) => v
                .split(':')
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect(),
            None => config
                .entries()
                .iter()
                .filter(|e| e.name == "notes.rewriteref")
                .filter_map(|e| {
                    e.value
                        .as_ref()
                        .map(|v| String::from_utf8_lossy(v).into_owned())
                })
                .collect(),
        };
        let store = refs_support::ref_store(&repo.setup, &repo.config);
        let mut names: Vec<String> = Vec::new();
        for p in patterns {
            if !p.starts_with(refname::PREFIX) {
                eprintln!("warning: {}", msg::refusing_rewrite(&p));
                continue;
            }
            let found = if has_glob(&p) {
                glob_refs(&store, &p)
            } else {
                vec![p]
            };
            for n in found {
                if !names.contains(&n) {
                    names.push(n);
                }
            }
        }
        if names.is_empty() {
            return Ok(None);
        }
        let mut refs = Vec::new();
        for n in names {
            refs.push(load(repo, &n, true)?);
        }
        Ok(Some(Rewrite { refs, combine }))
    }

    /// Copies the notes of `from` onto `to` in every ref.
    pub fn copy(
        &mut self,
        odb: &ObjectDatabase,
        from: &ObjectId,
        to: &ObjectId,
    ) -> Result<(), Die> {
        for r in &mut self.refs {
            if let (Some(note), Some(combine)) = (r.notes.get(from), self.combine) {
                r.notes
                    .add(odb, *to, note, combine)
                    .map_err(|e| Die::Fatal(e.to_string()))?;
            }
            r.dirty = true;
        }
        Ok(())
    }

    /// Commits every ref with message `message` (and the author
    /// `author` instead of the configured one).
    pub fn finish(
        mut self,
        repo: &Repo,
        message: &str,
        author: Option<&Signature>,
    ) -> Result<(), Die> {
        for r in &mut self.refs {
            r.commit_by(repo, message, author)?;
        }
        Ok(())
    }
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
    let Some(mut rw) = Rewrite::init(&mut repo, command)? else {
        return Ok(());
    };
    for (from, to) in pairs {
        rw.copy(repo.odb(), from, to)?;
    }
    rw.finish(&repo, message, author)
}

/// [`rewrite_after`] for a rewritten list as the `post-rewrite` hook gets
/// it (`<old> <new>` lines).
pub fn rewrite_list(
    ctx: &crate::Context,
    command: &str,
    list: &[u8],
    message: &str,
) -> Result<(), Die> {
    let mut pairs = Vec::new();
    for line in list.split(|&b| b == b'\n') {
        let mut words = line.split(|&b| b == b' ');
        let (Some(a), Some(b)) = (words.next(), words.next()) else {
            continue;
        };
        if let (Ok(a), Ok(b)) = (ObjectId::from_hex_any(a), ObjectId::from_hex_any(b)) {
            pairs.push((a, b));
        }
    }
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
        let notes_ref = std::env::var("GIT_NOTES_REF").ok();
        let display_ref = std::env::var("GIT_NOTES_DISPLAY_REF").ok();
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
