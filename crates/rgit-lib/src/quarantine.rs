// SPDX-License-Identifier: MIT
//! A look at the objects of a push that is still in quarantine
//! ([`QuarantineView`]): what a `pre_receive` or `update` callback of
//! [`ReceiveHooks`](crate::serve::ReceiveHooks) needs to judge the new
//! commits and tags before they are stored for good.

use rgit_hash::ObjectId;
use rgit_object::ObjectKind as RawKind;
use rgit_odb::{ObjectDatabase, ObjectStore};
use rgit_server::receive_pack::HookContext;

use crate::object::tag_from_data;
use crate::object_walk::{LfsPointers, RevListObjects};
use crate::{Commit, Error, ObjectKind, Repository, Result, SignedPayload, Tag, messages};

/// A new object of a push: it is in the quarantine, not yet in the
/// repository ([`QuarantineView::new_objects`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct NewObject {
    /// The object.
    pub id: ObjectId,
    /// Its type.
    pub kind: ObjectKind,
}

/// The new objects of a push, one by one ([`QuarantineView::new_objects`]).
#[derive(Debug)]
pub struct NewObjects<'a> {
    odb: &'a ObjectDatabase,
    ids: std::vec::IntoIter<ObjectId>,
}

impl Iterator for NewObjects<'_> {
    type Item = Result<NewObject>;

    fn next(&mut self) -> Option<Result<NewObject>> {
        let id = self.ids.next()?;
        Some(match self.odb.header(&id) {
            Ok(Some(h)) => Ok(NewObject {
                id,
                kind: ObjectKind::from_raw(h.kind),
            }),
            Ok(None) => Err(Error::ObjectNotFound { id }),
            Err(e) => Err(Error::corrupt(e)),
        })
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        self.ids.size_hint()
    }
}

/// The objects of a push while they are in quarantine: the objects of the
/// push and, behind them, those of the repository.
///
/// A [`ReceiveHooks`](crate::serve::ReceiveHooks) callback gets a
/// [`HookContext`]; [`QuarantineView::new`] makes the view from it and the
/// repository the push goes to. Everything here reads: the view changes
/// nothing. The new commits and tags are in the quarantine during
/// `pre_receive` and `update` only; afterwards they are in the
/// repository and [`QuarantineView::new_objects`] would list all of it.
///
/// ```no_run
/// use rgit::serve::{HookContext, HookUpdate, HookVerdict, QuarantineView, ReceiveHooks};
/// use rgit::Repository;
///
/// struct SignedOnly<'r>(&'r Repository);
/// impl ReceiveHooks for SignedOnly<'_> {
///     fn update(&self, ctx: &HookContext<'_>, update: &HookUpdate) -> HookVerdict {
///         let view = QuarantineView::new(self.0, ctx);
///         match view.commit_signature(&update.new) {
///             Ok(Some(_)) => HookVerdict::Accept,
///             _ => HookVerdict::Refuse,
///         }
///     }
/// }
/// ```
pub struct QuarantineView<'a> {
    repo: &'a Repository,
    odb: &'a ObjectDatabase,
}

impl std::fmt::Debug for QuarantineView<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("QuarantineView").finish_non_exhaustive()
    }
}

impl<'a> QuarantineView<'a> {
    /// The view of the push `ctx` belongs to. `repo` is the repository
    /// the push was received for (its references, configuration and
    /// commit-graph are used).
    #[must_use]
    pub fn new(repo: &'a Repository, ctx: &HookContext<'a>) -> QuarantineView<'a> {
        QuarantineView {
            repo,
            odb: ctx.objects,
        }
    }

    /// Whether object `id` is in the quarantine or the repository.
    #[must_use]
    pub fn contains(&self, id: &ObjectId) -> bool {
        self.odb.contains(id)
    }

    fn read(&self, id: &ObjectId, kind: RawKind) -> Result<Vec<u8>> {
        match self.odb.read(id) {
            Ok(Some(raw)) if raw.kind == kind => Ok(raw.data),
            Ok(Some(_)) => Err(Error::corrupt_message(messages::not_a(id, kind.as_str()))),
            Ok(None) => Err(Error::ObjectNotFound { id: *id }),
            Err(e) => Err(Error::corrupt(e)),
        }
    }

    /// Commit `id`, parsed (author and committer included).
    ///
    /// # Errors
    /// As [`Repository::find_commit`].
    pub fn commit(&self, id: &ObjectId) -> Result<Commit> {
        let data = self.read(id, RawKind::Commit)?;
        crate::log::commit_from_data(self.odb.hash_kind(), id, &data)
    }

    /// The annotated tag `id`, parsed (tagger included).
    ///
    /// # Errors
    /// As [`Repository::find_tag`].
    pub fn tag(&self, id: &ObjectId) -> Result<Tag> {
        let data = self.read(id, RawKind::Tag)?;
        tag_from_data(self.odb.hash_kind(), id, &data)
    }

    /// The signature of commit `id` and the bytes it signs, or `None` when
    /// it is not signed ([`Repository::commit_signature`]).
    ///
    /// # Errors
    /// As [`Repository::commit_signature`].
    pub fn commit_signature(&self, id: &ObjectId) -> Result<Option<SignedPayload>> {
        let data = self.read(id, RawKind::Commit)?;
        Ok(
            rgit_porcelain::signature::commit_signature(self.odb.hash_kind(), &data)
                .map(SignedPayload::new),
        )
    }

    /// The signature of the annotated tag `id` and the bytes it signs, or
    /// `None` when it is not signed ([`Repository::tag_signature`]).
    ///
    /// # Errors
    /// As [`Repository::tag_signature`].
    pub fn tag_signature(&self, id: &ObjectId) -> Result<Option<SignedPayload>> {
        let data = self.read(id, RawKind::Tag)?;
        Ok(rgit_porcelain::signature::tag_signature(&data).map(SignedPayload::new))
    }

    /// Whether `ancestor` is reachable from `descendant` (a commit is its
    /// own ancestor). A push `old -> new` is a force push when
    /// `!view.is_ancestor(&old, &new)?`. The generation numbers of
    /// the repository's commit-graph cut the walk where it has them; the
    /// new commits, which it does not know, are read from the quarantine.
    ///
    /// # Errors
    /// As [`Repository::is_ancestor`].
    pub fn is_ancestor(&self, ancestor: &ObjectId, descendant: &ObjectId) -> Result<bool> {
        self.repo.is_ancestor_on(self.odb, ancestor, descendant)
    }

    /// The best common ancestor of `a` and `b` ([`Repository::merge_base`]).
    ///
    /// # Errors
    /// As [`Repository::merge_base`].
    pub fn merge_base(&self, a: &ObjectId, b: &ObjectId) -> Result<Option<ObjectId>> {
        Ok(self
            .repo
            .merge_bases_on(self.odb, a, std::slice::from_ref(b))?
            .into_iter()
            .next())
    }

    /// All best common ancestors ([`Repository::merge_bases`]).
    ///
    /// # Errors
    /// As [`Repository::merge_bases`].
    pub fn merge_bases(&self, one: &ObjectId, others: &[ObjectId]) -> Result<Vec<ObjectId>> {
        self.repo.merge_bases_on(self.odb, one, others)
    }

    /// The objects the push brought: those in the quarantine, in no
    /// particular order, each once. Objects the client sent that the
    /// repository had already are not in it (they are not stored again).
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the quarantine cannot be listed; the items
    /// fail for an object that cannot be read.
    pub fn new_objects(&self) -> Result<NewObjects<'a>> {
        let mut ids = Vec::new();
        self.odb
            .loose()
            .for_each_object(&mut |id| ids.push(id))
            .map_err(Error::corrupt)?;
        if let Some(packs) = self.odb.packs() {
            packs
                .for_each_object(&mut |id| ids.push(id))
                .map_err(Error::corrupt)?;
        }
        ids.sort_unstable();
        ids.dedup();
        Ok(NewObjects {
            odb: self.odb,
            ids: ids.into_iter(),
        })
    }

    /// The objects of a commit range read through the quarantine
    /// ([`Repository::rev_list_objects`]): for a push `old -> new` the
    /// range `[new]` without `[old]`.
    ///
    /// # Errors
    /// As [`Repository::rev_list_objects`].
    pub fn rev_list_objects(
        &self,
        include: &[ObjectId],
        exclude: &[ObjectId],
    ) -> Result<RevListObjects<'a>> {
        RevListObjects::new(self.repo, self.odb, include, exclude)
    }

    /// The LFS pointer files of a commit range read through the
    /// quarantine ([`Repository::lfs_pointers`]).
    ///
    /// # Errors
    /// As [`Repository::rev_list_objects`].
    pub fn lfs_pointers(
        &self,
        include: &[ObjectId],
        exclude: &[ObjectId],
    ) -> Result<LfsPointers<'a>> {
        crate::object_walk::lfs_pointers(self.repo, self.odb, include, exclude)
    }
}
