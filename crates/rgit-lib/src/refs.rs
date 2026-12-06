// SPDX-License-Identifier: MIT
//! References (ADR 0005, "Names are byte strings").
//!
//! This module is the only place of the crate that talks to `rgit-refs`.
//! Reference names are byte strings in this API, any bytes
//! `git check-ref-format` accepts (also bytes that are not UTF-8). The
//! reference backend carries such names losslessly in a `str`, with the
//! bytes that are not UTF-8 escaped as `rgit_bstr` does (#214);
//! [`backend_name`] and [`api_name`] are the two conversions. Both borrow
//! (cost nothing) for names that are UTF-8.

use std::borrow::Cow;

use bstr::{BStr, BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_refs::{IterItem, IterOptions, RefStore};

use crate::{Error, Repository, Result};

/// A name (or revision expression) of this API as the backend takes it:
/// UTF-8 borrowed as it is, other bytes escaped.
pub(crate) fn backend_name(name: &[u8]) -> Cow<'_, str> {
    rgit_bstr::from_bytes(name)
}

/// A name of the backend as this API gives it out: its raw bytes.
pub(crate) fn api_name(name: &str) -> BString {
    BString::from(rgit_bstr::to_bytes(name).into_owned())
}

/// [`api_name`] for an owned backend name (no copy for UTF-8 names).
pub(crate) fn api_name_owned(name: String) -> BString {
    if rgit_bstr::has_escapes(&name) {
        api_name(&name)
    } else {
        BString::from(name)
    }
}

fn refs_error(e: rgit_refs::Error) -> Error {
    Error::corrupt(e)
}

/// What a reference holds.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Target {
    /// An object.
    Object(ObjectId),
    /// The full name of another reference (a symbolic reference such as
    /// `HEAD`).
    Symbolic(BString),
}

/// A reference: its full name, what it holds and the object it leads to.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Reference {
    /// The full name (`refs/heads/main`, `HEAD`). A byte string: git does
    /// not require reference names to be UTF-8.
    pub name: BString,
    /// What the reference holds.
    pub target: Target,
    /// The object the reference leads to after following symbolic
    /// references; `None` when the chain ends at a reference that does not
    /// exist (an unborn branch).
    pub id: Option<ObjectId>,
}

impl Reference {
    /// The name without `refs/heads/`, `refs/tags/` or `refs/remotes/`
    /// (the full name for other references).
    #[must_use]
    pub fn shorthand(&self) -> &BStr {
        shorthand(self.name.as_bstr())
    }
}

fn shorthand(name: &BStr) -> &BStr {
    for prefix in ["refs/heads/", "refs/tags/", "refs/remotes/"] {
        if let Some(rest) = name.strip_prefix(prefix.as_bytes()) {
            return rest.as_bstr();
        }
    }
    name
}

/// Where `HEAD` points.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Head {
    /// On a branch.
    Branch {
        /// The full name of the branch (`refs/heads/main`).
        name: BString,
        /// Its commit; `None` for a branch without commits (a new
        /// repository, `git switch --orphan`).
        id: Option<ObjectId>,
    },
    /// Directly at a commit ("detached HEAD").
    Detached(ObjectId),
}

impl Head {
    /// The commit `HEAD` leads to, if there is one.
    #[must_use]
    pub fn id(&self) -> Option<ObjectId> {
        match self {
            Head::Branch { id, .. } => *id,
            Head::Detached(id) => Some(*id),
        }
    }

    /// The full name of the current branch; `None` when detached.
    #[must_use]
    pub fn branch(&self) -> Option<&BStr> {
        match self {
            Head::Branch { name, .. } => Some(name.as_bstr()),
            Head::Detached(_) => None,
        }
    }

    /// The short name of the current branch (`main`); `None` when
    /// detached.
    #[must_use]
    pub fn shorthand(&self) -> Option<&BStr> {
        self.branch().map(shorthand)
    }

    /// Whether `HEAD` is on a branch that has no commit yet.
    #[must_use]
    pub fn is_unborn(&self) -> bool {
        matches!(self, Head::Branch { id: None, .. })
    }

    /// Whether `HEAD` points at a commit instead of a branch.
    #[must_use]
    pub fn is_detached(&self) -> bool {
        matches!(self, Head::Detached(_))
    }
}

impl Repository {
    /// Where `HEAD` points.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// match repo.head()? {
    ///     rgit::Head::Branch { name, id: Some(id) } => println!("{name} at {id}"),
    ///     rgit::Head::Branch { name, id: None } => println!("{name} has no commits yet"),
    ///     rgit::Head::Detached(id) => println!("detached at {id}"),
    ///     _ => {}
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Corrupt`] if `HEAD` is missing or unreadable.
    pub fn head(&self) -> Result<Head> {
        match self.refs.read_raw("HEAD").map_err(refs_error)? {
            Some(rgit_refs::Target::Object(id)) => Ok(Head::Detached(id)),
            Some(rgit_refs::Target::Symbolic(name)) => {
                let id = self.refs.resolve_oid(&name).map_err(refs_error)?;
                Ok(Head::Branch {
                    name: api_name_owned(name),
                    id,
                })
            }
            None => Err(Error::corrupt_message(
                rgit_repo::Error::NotAGitDir(self.git_dir().to_path_buf()).to_string(),
            )),
        }
    }

    /// The reference with the full name `name` (`refs/heads/main`,
    /// `HEAD`); `None` if it does not exist. Short names are not looked
    /// up here, see [`Repository::rev_parse`] for those.
    ///
    /// # Errors
    /// [`Error::InvalidRefName`] for a name `git check-ref-format
    /// --allow-onelevel` rejects (bytes that are not UTF-8 are fine),
    /// [`Error::Corrupt`] for an unreadable reference.
    pub fn find_reference(&self, name: impl AsRef<[u8]>) -> Result<Option<Reference>> {
        let name = name.as_ref();
        if !rgit_refs::name::is_valid_refname(name, rgit_refs::name::RefNameFlags::ONELEVEL) {
            return Err(Error::InvalidRefName { name: name.into() });
        }
        let backend = backend_name(name);
        let Some(target) = self.refs.read_raw(&backend).map_err(refs_error)? else {
            return Ok(None);
        };
        let (target, id) = match target {
            rgit_refs::Target::Object(id) => (Target::Object(id), Some(id)),
            rgit_refs::Target::Symbolic(to) => {
                let id = self.refs.resolve_oid(&backend).map_err(refs_error)?;
                (Target::Symbolic(api_name_owned(to)), id)
            }
        };
        Ok(Some(Reference {
            name: name.into(),
            target,
            id,
        }))
    }

    /// The references whose full name starts with `prefix`
    /// (`refs/heads/`, `refs/tags/v1.`; `refs/` for all of them), sorted
    /// by name, as an iterator ([`References`]).
    ///
    /// The names are listed when this is called; each [`Reference`] is
    /// made only when the iterator reaches it, so stopping early or
    /// filtering costs nothing for the rest. `collect()` gives a `Vec`.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for branch in repo.references("refs/heads/")? {
    ///     println!("{} {:?}", branch.shorthand(), branch.id);
    /// }
    /// let tags: Vec<rgit::Reference> = repo.references("refs/tags/")?.collect();
    /// # let _ = tags;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the references cannot be listed.
    pub fn references(&self, prefix: impl AsRef<[u8]>) -> Result<References<'_>> {
        Ok(References {
            items: self.reference_items(prefix.as_ref())?,
        })
    }

    /// The backend's items below `prefix`, sorted by name, read as the
    /// caller goes ([`rgit_refs::files::FilesStore::refs`]).
    pub(crate) fn reference_items(&self, prefix: &[u8]) -> Result<RefItems<'_>> {
        let prefix = backend_name(prefix);
        Ok(RefItems {
            repo: self,
            inner: Some(
                self.refs
                    .refs(&IterOptions::prefix(prefix))
                    .map_err(refs_error)?,
            ),
        })
    }
}

/// The items of the reference store below a prefix, streamed. An error
/// of the store ends the iteration and goes to the diagnostics of the
/// repository ([`Repository::take_diagnostics`]).
pub(crate) struct RefItems<'r> {
    repo: &'r Repository,
    inner: Option<rgit_refs::files::RefIter<'r>>,
}

impl RefItems<'_> {
    /// Nothing at all.
    pub(crate) fn empty(repo: &Repository) -> RefItems<'_> {
        RefItems { repo, inner: None }
    }
}

impl Iterator for RefItems<'_> {
    type Item = IterItem;

    fn next(&mut self) -> Option<IterItem> {
        match self.inner.as_mut()?.next()? {
            Ok(item) => Some(item),
            Err(e) => {
                self.inner = None;
                self.repo.push_diagnostics([crate::Diagnostic {
                    level: crate::Level::Error,
                    text: e.to_string(),
                }]);
                None
            }
        }
    }
}

/// The references below a prefix, sorted by name and read as the
/// iteration goes: the iterator of [`Repository::references`].
pub struct References<'r> {
    items: RefItems<'r>,
}

impl std::fmt::Debug for References<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("References").finish_non_exhaustive()
    }
}

/// A reference of the backend as this API gives it out.
pub(crate) fn api_reference(r: rgit_refs::Reference) -> Reference {
    let target = match r.target {
        rgit_refs::Target::Object(id) => Target::Object(id),
        rgit_refs::Target::Symbolic(to) => Target::Symbolic(api_name_owned(to)),
    };
    Reference {
        name: api_name_owned(r.name),
        target,
        id: r.oid,
    }
}

impl Iterator for References<'_> {
    type Item = Reference;

    fn next(&mut self) -> Option<Reference> {
        // A reference file the backend could not read is skipped; git
        // warns and goes on.
        self.items.find_map(|item| match item {
            IterItem::Ref(r) => Some(api_reference(r)),
            _ => None,
        })
    }
}

impl std::iter::FusedIterator for References<'_> {}
