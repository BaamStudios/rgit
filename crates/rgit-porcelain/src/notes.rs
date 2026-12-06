// SPDX-License-Identifier: MIT
//! Notes support shared by `git notes`, the `log` family (display) and
//! the library (#728), on top of [`rgit_notes`]: which refs are shown,
//! reading notes of a ref, and writing a notes commit.
//!
//! Nothing here reads the process environment: what git takes from
//! `GIT_NOTES_REF` and `GIT_NOTES_DISPLAY_REF` is an argument.
//!
//! ```
//! use rgit_porcelain::notes::DisplayOptions;
//!
//! let mut opts = DisplayOptions::default();
//! assert!(opts.parse("--notes=review"));
//! assert_eq!(opts.extra, ["refs/notes/review"]);
//! assert!(opts.shown(false));
//! ```

use rgit_config::{ConfigSet, Entry, Environment};
use rgit_hash::ObjectId;
use rgit_ident::ident::{IdentConfig, Resolver, Role, Strictness};
use rgit_notes::{Notes, refname};
use rgit_object::{Object, ObjectKind, Signature, SignatureRef};
use rgit_odb::ObjectDatabase;
use rgit_pathspec::wildmatch::{WildmatchFlags, wildmatch};
use rgit_refs::files::FilesStore;
use rgit_refs::{IterItem, IterOptions, RefStore};

use crate::Diagnostic;
use crate::messages::notes as msg;

/// The notes ref to read and write: `env` (`GIT_NOTES_REF`),
/// `core.notesRef` or `refs/notes/commits`.
#[must_use]
pub fn default_ref(config: &ConfigSet, env: Option<&str>) -> String {
    let cfg = config
        .string("core.notesref")
        .ok()
        .flatten()
        .map(|v| v.to_string());
    refname::default_ref(env, cfg.as_deref())
}

/// The tree of the notes ref (or revision) object `id`; a commit gives
/// its tree. `None` for other objects.
#[must_use]
pub fn notes_tree(odb: &ObjectDatabase, id: &ObjectId) -> Option<ObjectId> {
    match odb.read_object(id).ok().flatten()? {
        Object::Commit(c) => c.tree().ok(),
        Object::Tree(_) => Some(*id),
        _ => None,
    }
}

/// The content of blob `id`.
#[must_use]
pub fn blob(odb: &ObjectDatabase, id: &ObjectId) -> Option<Vec<u8>> {
    match odb.read(id).ok().flatten() {
        Some(raw) if raw.kind == ObjectKind::Blob => Some(raw.data),
        _ => None,
    }
}

/// The names of the existing refs that match the glob `pattern`, sorted.
#[must_use]
pub fn glob_refs(store: &FilesStore, pattern: &str) -> Vec<String> {
    let Ok(items) = store.iter(&IterOptions::default()) else {
        return Vec::new();
    };
    let mut out: Vec<String> = items
        .iter()
        .filter_map(|i| match i {
            IterItem::Ref(r) => Some(r.name.clone()),
            _ => None,
        })
        .filter(|n| wildmatch(pattern.as_bytes(), n.as_bytes(), WildmatchFlags::NONE))
        .collect();
    out.sort();
    out
}

/// Whether `s` contains glob characters.
#[must_use]
pub fn has_glob(s: &str) -> bool {
    s.contains(['*', '?', '['])
}

/// The identity of `role` for a notes commit, from the configuration and
/// `env`.
///
/// # Errors
/// What git prints before it exits (the `fatal:` lines and hints of an
/// identity that cannot be determined), each line ending in a newline.
pub fn identity(
    config: &ConfigSet,
    env: &dyn Environment,
    role: Role,
) -> Result<Signature, String> {
    let icfg = IdentConfig::from_config(config).map_err(|p| p.stderr_text())?;
    let ident = Resolver::new(&icfg, env)
        .ident(role, Strictness::Strict)
        .map_err(|e| e.stderr_text())?;
    let raw = ident.to_bstring();
    SignatureRef::parse(&raw)
        .and_then(|s| s.to_owned())
        .ok_or_else(|| format!("fatal: {}\n", String::from_utf8_lossy(&raw)))
}

/// Writes a commit with the tree of `notes`, `parents` and `message`.
///
/// # Errors
/// The message of a failed write.
pub fn write_commit(
    odb: &ObjectDatabase,
    notes: &Notes,
    parents: &[ObjectId],
    message: &[u8],
    author: &Signature,
    committer: &Signature,
) -> Result<ObjectId, String> {
    let tree = notes.write(odb).map_err(|e| e.to_string())?;
    let new = rgit_commit::NewCommit {
        tree,
        parents,
        author,
        committer,
        encoding: None,
        message,
    };
    rgit_commit::create_commit(odb, &new).map_err(|e| e.to_string())
}

/// Which notes the `log` family shows (`--notes`, `--no-notes`,
/// `--show-notes`, `--[no-]standard-notes`, `notes.displayRef`,
/// `GIT_NOTES_DISPLAY_REF`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DisplayOptions {
    /// Notes are shown at all (`None`: the command's default).
    pub show: Option<bool>,
    /// The default and display refs are used (`None`: unless
    /// `--notes=<ref>` asked for specific refs).
    pub standard: Option<bool>,
    /// Refs given with `--notes=<ref>` / `--show-notes=<ref>` (expanded).
    pub extra: Vec<String>,
    /// `--show-notes-by-default`: the default notes are shown unless an
    /// option says otherwise, whatever the format.
    pub by_default: bool,
}

impl DisplayOptions {
    /// Handles one of the notes options; `false` when `arg` is none.
    pub fn parse(&mut self, arg: &str) -> bool {
        match arg {
            "--notes" => {
                self.show = Some(true);
                self.standard = Some(true);
            }
            "--show-notes" => self.show = Some(true),
            "--no-notes" => {
                self.show = Some(false);
                self.standard = Some(false);
                self.extra.clear();
            }
            "--show-notes-by-default" => self.by_default = true,
            "--standard-notes" => self.standard = Some(true),
            "--no-standard-notes" => self.standard = Some(false),
            _ => {
                if let Some(r) = arg.strip_prefix("--notes=") {
                    self.show = Some(true);
                    if self.standard.is_none() {
                        self.standard = Some(false);
                    }
                    self.extra.push(refname::expand(r));
                } else if let Some(r) = arg.strip_prefix("--show-notes=") {
                    self.show = Some(true);
                    self.extra.push(refname::expand(r));
                } else {
                    return false;
                }
            }
        }
        true
    }

    /// Whether notes are shown, `default` when no option said so.
    #[must_use]
    pub fn shown(&self, default: bool) -> bool {
        self.show.unwrap_or(default || self.by_default)
    }
}

/// `notes.displayRef` without a value: git prints `error: missing value
/// for 'notes.displayref'` and dies naming the entry.
#[derive(Debug)]
pub struct MissingDisplayRef<'c> {
    /// The configuration entry.
    pub entry: &'c Entry,
}

impl MissingDisplayRef<'_> {
    /// The text of the `error:` line.
    #[must_use]
    pub fn message(&self) -> String {
        crate::messages::pretty::missing_value(&String::from_utf8_lossy(self.entry.name.as_ref()))
    }
}

/// `notes.displayRef` without a value is an error (checked whenever notes
/// are to be shown).
///
/// # Errors
/// The first entry without a value.
pub fn check_display_config(config: &ConfigSet) -> Result<(), MissingDisplayRef<'_>> {
    match config
        .entries()
        .iter()
        .find(|e| e.name == "notes.displayref" && e.value.is_none())
    {
        Some(entry) => Err(MissingDisplayRef { entry }),
        None => Ok(()),
    }
}

/// The notes of the refs to show, in order.
#[derive(Debug, Default)]
pub struct Display {
    refs: Vec<(String, Notes)>,
}

/// Where [`Display::load`] finds the standard refs.
#[derive(Debug, Clone, Copy, Default)]
pub struct DisplayRefs<'a> {
    /// `GIT_NOTES_REF`.
    pub notes_ref: Option<&'a str>,
    /// `GIT_NOTES_DISPLAY_REF` (colon-separated; replaces
    /// `notes.displayRef` when set).
    pub display_ref: Option<&'a str>,
}

impl Display {
    /// Loads the notes refs `opts` select. A ref given in `opts` that does
    /// not exist is reported in `diagnostics`.
    ///
    /// # Errors
    /// `notes.displayRef` without a value.
    pub fn load<'c>(
        opts: &DisplayOptions,
        config: &'c ConfigSet,
        env: DisplayRefs<'_>,
        store: &FilesStore,
        odb: &ObjectDatabase,
        diagnostics: &mut Vec<Diagnostic>,
    ) -> Result<Display, MissingDisplayRef<'c>> {
        check_display_config(config)?;
        let mut names: Vec<(String, bool)> = Vec::new();
        if opts.standard != Some(false) {
            names.push((default_ref(config, env.notes_ref), false));
            match env.display_ref {
                Some(v) => {
                    for p in v.split(':').filter(|s| !s.is_empty()) {
                        names.push((p.to_owned(), false));
                    }
                }
                None => {
                    for e in config.entries() {
                        if e.name != "notes.displayref" {
                            continue;
                        }
                        let Some(v) = &e.value else {
                            return Err(MissingDisplayRef { entry: e });
                        };
                        names.push((String::from_utf8_lossy(v).into_owned(), false));
                    }
                }
            }
        }
        for e in &opts.extra {
            names.push((e.clone(), true));
        }
        let mut refs: Vec<(String, Notes)> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        for (name, warn) in names {
            let found = if has_glob(&name) {
                glob_refs(store, &name)
            } else {
                match store.resolve_oid(&name).ok().flatten() {
                    Some(_) => vec![name],
                    None => {
                        if warn {
                            diagnostics.push(Diagnostic::warning(msg::invalid_display_ref(&name)));
                        }
                        Vec::new()
                    }
                }
            };
            for n in found {
                if seen.contains(&n) {
                    continue;
                }
                seen.push(n.clone());
                let Some(id) = store.resolve_oid(&n).ok().flatten() else {
                    continue;
                };
                let tree = notes_tree(odb, &id);
                if let Ok(notes) = Notes::load(odb, tree.as_ref()) {
                    refs.push((n, notes));
                }
            }
        }
        Ok(Display { refs })
    }

    /// The notes of `id` as `%N` shows them: the notes of all refs, one
    /// after the other.
    #[must_use]
    pub fn raw(&self, odb: &ObjectDatabase, id: &ObjectId) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        let mut any = false;
        for (_, notes) in &self.refs {
            if let Some(note) = notes.get(id) {
                if let Some(data) = blob(odb, &note) {
                    any = true;
                    out.extend_from_slice(&data);
                }
            }
        }
        any.then_some(out)
    }

    /// The notes of `id` as the built-in formats show them: for every ref
    /// with a note `\nNotes (<ref>):\n` and the indented lines.
    #[must_use]
    pub fn formatted(&self, odb: &ObjectDatabase, id: &ObjectId) -> Vec<u8> {
        let mut out = Vec::new();
        for (name, notes) in &self.refs {
            if let Some(note) = notes.get(id) {
                if let Some(data) = blob(odb, &note) {
                    out.push(b'\n');
                    rgit_notes::display::append(&mut out, name, &data, true);
                }
            }
        }
        out
    }
}
