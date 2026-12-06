// SPDX-License-Identifier: MIT
//! Tags: listing, creating (lightweight and annotated) and deleting.

use bstr::{BStr, BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_porcelain::ref_update::ObjectInfo;
use rgit_refs::{IterItem, Peeled, RefStore, RefUpdate};

use super::Kinds;
use crate::refs::{api_name_owned, backend_name};
use crate::{Error, Repository, Result};

/// A tag, as [`Repository::tags`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TagReference {
    /// The full name (`refs/tags/v1.0`).
    pub name: BString,
    /// What the reference holds: the tag object of an annotated tag, the
    /// tagged object itself for a lightweight one.
    pub id: ObjectId,
    /// The object the tag finally points to (`v1.0^{}`); equal to `id`
    /// for a lightweight tag.
    pub target: ObjectId,
}

impl TagReference {
    /// The name without `refs/tags/` (`v1.0`).
    #[must_use]
    pub fn shorthand(&self) -> &BStr {
        self.name
            .strip_prefix(b"refs/tags/")
            .unwrap_or(&self.name)
            .as_bstr()
    }

    /// Whether this is an annotated tag (a tag object).
    #[must_use]
    pub fn is_annotated(&self) -> bool {
        self.id != self.target
    }
}

/// The tags of [`Repository::tags`], sorted by name: an iterator of
/// [`TagReference`].
pub struct Tags<'r> {
    kinds: Kinds<'r>,
    items: std::vec::IntoIter<IterItem>,
}

impl std::fmt::Debug for Tags<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tags").finish_non_exhaustive()
    }
}

impl Iterator for Tags<'_> {
    type Item = TagReference;

    fn next(&mut self) -> Option<TagReference> {
        loop {
            let IterItem::Ref(r) = self.items.next()? else {
                continue;
            };
            // A symbolic reference that leads nowhere is no tag.
            let Some(id) = r.oid else {
                continue;
            };
            // `packed-refs` often knows the peeled value; otherwise the
            // object is looked at (its header only, unless it is a tag).
            let target = match r.peeled {
                Peeled::NotTag => id,
                Peeled::Tag(target) => target,
                Peeled::Unknown => self.kinds.peel_tag(&id).unwrap_or(id),
            };
            return Some(TagReference {
                name: api_name_owned(r.name),
                id,
                target,
            });
        }
    }
}

impl std::iter::FusedIterator for Tags<'_> {}

/// How [`Repository::create_tag`] makes a tag.
#[derive(Debug, Clone, Default)]
#[must_use]
pub struct TagOptions {
    message: Option<BString>,
    force: bool,
}

impl TagOptions {
    /// A lightweight tag (`git tag <name> <target>`), not replacing an
    /// existing one.
    pub fn new() -> TagOptions {
        TagOptions::default()
    }

    /// Makes an annotated tag with this message (`git tag -a -m`): a tag
    /// object with the committer of the configuration and environment as
    /// tagger. A line feed is added at the end if missing; otherwise the
    /// message is stored as given.
    pub fn message(mut self, message: impl Into<BString>) -> TagOptions {
        self.message = Some(message.into());
        self
    }

    /// Replaces a tag of the same name (`git tag -f`).
    pub fn force(mut self, force: bool) -> TagOptions {
        self.force = force;
        self
    }
}

impl Repository {
    /// The tags, sorted by name (`git tag -l`), with the object each one
    /// finally points to.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for tag in repo.tags()? {
    ///     let kind = if tag.is_annotated() { "annotated" } else { "lightweight" };
    ///     println!("{} {} ({kind})", tag.shorthand(), tag.target);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the references cannot be listed.
    pub fn tags(&self) -> Result<Tags<'_>> {
        Ok(Tags {
            kinds: Kinds(&self.odb),
            items: self.reference_items(b"refs/tags/")?,
        })
    }

    /// Creates tag `name` (short, `v1.0`) for the object `target` names
    /// (any revision expression), lightweight or annotated as `options`
    /// say. Returns what the new reference holds (the tag object of an
    /// annotated tag).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::TagOptions;
    ///
    /// let repo = rgit::Repository::open(".")?;
    /// repo.create_tag("v1.0", "HEAD", TagOptions::new().message("Release 1.0"))?;
    /// repo.create_tag("last-good", "HEAD~3", TagOptions::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidRefName`] for a name that is not valid,
    /// [`Error::RevisionNotFound`] for a target that names nothing,
    /// [`Error::Conflict`] if the tag exists (without
    /// [`TagOptions::force`]), [`Error::Config`] if an annotated tag needs
    /// a tagger and no identity is configured, [`Error::Locked`].
    pub fn create_tag(
        &self,
        name: impl AsRef<[u8]>,
        target: impl AsRef<[u8]>,
        options: TagOptions,
    ) -> Result<ObjectId> {
        let name_bytes = name.as_ref();
        let short = &*backend_name(name_bytes);
        let full = format!("refs/tags/{short}");
        if !rgit_refs::name::is_valid_refname(
            [&b"refs/tags/"[..], name_bytes].concat().as_slice(),
            rgit_refs::name::RefNameFlags::STRICT,
        ) {
            return Err(Error::InvalidRefName {
                name: name_bytes.into(),
            });
        }
        let object = self.rev_parse(target.as_ref())?;
        let store = self.ref_store()?;
        let old = store.resolve_oid(&full).ok().flatten();
        if old.is_some() && !options.force {
            return Err(Error::Conflict {
                message: rgit_porcelain::messages::tag::already_exists(&name_bytes.to_str_lossy()),
                paths: Vec::new(),
                diagnostics: Vec::new(),
            });
        }
        let id = match &options.message {
            None => object,
            Some(message) => self.write_tag_object(name_bytes, &object, message.as_bstr())?,
        };
        let expected = old.unwrap_or_else(|| ObjectId::null(self.object_format()));
        self.run_updates(
            &store,
            vec![RefUpdate::update(full.as_str(), id, Some(expected))],
            &[],
        )?;
        Ok(id)
    }

    /// Writes an annotated tag object `name` for `object`.
    fn write_tag_object(&self, name: &[u8], object: &ObjectId, message: &BStr) -> Result<ObjectId> {
        let kind = Kinds(&self.odb)
            .kind(object)
            .ok_or(Error::ObjectNotFound { id: *object })?;
        let ident = rgit_ident::IdentConfig::from_config(&self.config)
            .map_err(|e| Error::config(e.to_string()))?;
        let tagger = rgit_ident::Resolver::new(&ident, &*self.env)
            .ident(rgit_ident::Role::Committer, rgit_ident::Strictness::Strict)
            .map_err(|e| Error::config(e.to_string()))?;
        let mut data = Vec::with_capacity(160 + message.len());
        data.extend_from_slice(b"object ");
        data.extend_from_slice(object.to_hex().as_bytes());
        data.extend_from_slice(b"\ntype ");
        data.extend_from_slice(kind.name().as_bytes());
        data.extend_from_slice(b"\ntag ");
        data.extend_from_slice(name);
        data.extend_from_slice(b"\ntagger ");
        data.extend_from_slice(&tagger.to_bstring());
        data.extend_from_slice(b"\n\n");
        data.extend_from_slice(message);
        if !message.is_empty() && !message.ends_with(b"\n") {
            data.push(b'\n');
        }
        self.odb
            .write(rgit_object::ObjectKind::Tag, &data)
            .map_err(|e| Error::io(self.common_dir().join("objects"), std::io::Error::other(e)))
    }

    /// Deletes tag `name` (short) like `git tag -d` and returns what it
    /// held.
    ///
    /// # Errors
    /// [`Error::ReferenceNotFound`] if there is no such tag,
    /// [`Error::Locked`].
    pub fn delete_tag(&self, name: impl AsRef<[u8]>) -> Result<ObjectId> {
        let name_bytes = name.as_ref();
        let full = format!("refs/tags/{}", backend_name(name_bytes));
        let store = self.ref_store()?;
        let Ok(Some(rgit_refs::Target::Object(id))) = store.read_raw(&full) else {
            return Err(Error::ReferenceNotFound {
                name: name_bytes.into(),
                message: rgit_porcelain::messages::tag::not_found(&name_bytes.to_str_lossy()),
            });
        };
        self.run_updates(
            &store,
            vec![RefUpdate::delete(full.as_str(), self.object_format(), Some(id)).no_deref(true)],
            &[],
        )?;
        Ok(id)
    }
}
