// SPDX-License-Identifier: MIT
//! The checks `index-pack --strict`, `--fsck-objects` and
//! `--check-self-contained-and-connected` run on the objects of a pack:
//! fsck of every object, the `.gitmodules` / `.gitattributes` blobs
//! trees name, and the links of every object.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Mutex;

use rgit_hash::{HashKind, ObjectId};
use rgit_object::fsck::{self, Control, MsgId, Severity};
use rgit_odb::ObjectDatabase;
use rgit_pack::ObjectKind;
use rgit_pack::index_pack::{IndexVersion, IndexedPack, ObjectHook, messages as m};

use crate::report::{Level, Report};
use crate::settings::FsckSettings;

/// Why a check of a pack failed. `Display` is git's text (without the
/// `fatal: ` prefix); the findings themselves went to the [`Report`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CheckError {
    /// An object (or a `.gitmodules` blob) failed fsck at error level.
    #[error("{}", m::FSCK_ERROR)]
    Fsck,
    /// An object links to one the pack did not bring.
    #[error("{}", m::missing_link(.0))]
    MissingLink(ObjectId),
    /// Queued checks need an object database.
    #[error("{}", m::QUEUED_OUTSIDE_REPO)]
    OutsideRepo,
    /// The pack could not be read back for the checks.
    #[error("{0}")]
    Pack(String),
}

/// The checks as an [`ObjectHook`], plus what runs after indexing.
pub struct Checks<'a> {
    hash: HashKind,
    fsck: bool,
    settings: &'a FsckSettings,
    report: &'a dyn Report,
    /// Collected links, when connectivity is checked.
    links: Option<Mutex<Vec<ObjectId>>>,
    /// `.gitmodules` / `.gitattributes` blobs named by trees, to check
    /// after indexing (with `fsck`).
    queued: Mutex<Vec<(ObjectId, fsck::SpecialFile)>>,
    /// Shallow commits: their parents are not links.
    shallow: HashSet<ObjectId>,
}

impl<'a> Checks<'a> {
    /// Checks for objects of `hash`: fsck of every object when `fsck`,
    /// links collected when `links`. `shallow` holds the repository's
    /// shallow commits.
    pub fn new(
        hash: HashKind,
        fsck: bool,
        links: bool,
        settings: &'a FsckSettings,
        shallow: HashSet<ObjectId>,
        report: &'a dyn Report,
    ) -> Checks<'a> {
        Checks {
            hash,
            fsck,
            settings,
            report,
            links: links.then(|| Mutex::new(Vec::new())),
            queued: Mutex::new(Vec::new()),
            shallow,
        }
    }

    /// Whether the checks have anything to do for an object.
    pub fn is_active(&self) -> bool {
        self.fsck || self.links.is_some()
    }

    fn severity(&self, id: MsgId) -> Severity {
        self.settings.severity(id)
    }

    fn collect_links(&self, id: &ObjectId, kind: ObjectKind, data: &[u8], out: &Mutex<Vec<ObjectId>>) {
        let mut found = Vec::new();
        match kind {
            ObjectKind::Tree => {
                for e in rgit_object::TreeIter::new(self.hash, data) {
                    let Ok(e) = e else { break };
                    // Submodule commits live in another repository.
                    if e.mode_bits & 0o170000 != 0o160000 {
                        found.push(e.oid);
                    }
                }
            }
            ObjectKind::Commit => {
                if let Ok(c) = rgit_object::Commit::parse(self.hash, data) {
                    found.extend(c.tree());
                    if let Ok(p) = c.parents() {
                        if !self.shallow.contains(id) {
                            found.extend(p);
                        }
                    }
                }
            }
            ObjectKind::Tag => {
                if let Ok(t) = rgit_object::Tag::parse(self.hash, data) {
                    found.extend(t.object());
                }
            }
            ObjectKind::Blob => {}
        }
        if !found.is_empty() {
            out.lock().unwrap_or_else(|p| p.into_inner()).extend(found);
        }
    }

    /// After indexing: the special blobs trees of the pack named. Those
    /// outside of the pack are looked up in `odb`; a missing `.gitmodules`
    /// blob is returned (git reports it to the caller after the pack
    /// name). `pack_file` is the pack as written.
    ///
    /// # Errors
    /// A blob fails its checks, or `odb` is missing.
    pub fn check_special(
        &self,
        indexed: &IndexedPack,
        pack_file: &Path,
        odb: Option<&ObjectDatabase>,
    ) -> Result<Vec<ObjectId>, CheckError> {
        let mut missing_gitmodules = Vec::new();
        let queued = std::mem::take(&mut *self.queued.lock().unwrap_or_else(|p| p.into_inner()));
        let in_pack: HashSet<ObjectId> = indexed.objects().iter().map(|o| o.id).collect();
        let mut gitmodules_in_pack = Vec::new();
        for (id, f) in queued {
            if in_pack.contains(&id) {
                if f == fsck::SpecialFile::Gitmodules && !gitmodules_in_pack.contains(&id) {
                    gitmodules_in_pack.push(id);
                }
                continue;
            }
            let Some(db) = odb else {
                return Err(CheckError::OutsideRepo);
            };
            if f == fsck::SpecialFile::Gitmodules
                && !db.contains(&id)
                && !missing_gitmodules.contains(&id)
            {
                missing_gitmodules.push(id);
            }
        }
        if !gitmodules_in_pack.is_empty() {
            self.check_gitmodules(pack_file, indexed, &gitmodules_in_pack)?;
        }
        Ok(missing_gitmodules)
    }

    /// `.gitmodules` blobs of the pack.
    fn check_gitmodules(
        &self,
        pack_file: &Path,
        indexed: &IndexedPack,
        ids: &[ObjectId],
    ) -> Result<(), CheckError> {
        let pack_err = |e: &dyn std::fmt::Display| CheckError::Pack(e.to_string());
        let idx = indexed
            .index_bytes(IndexVersion::default())
            .map_err(|e| pack_err(&e))?;
        let data = std::fs::read(pack_file)
            .map_err(|e| CheckError::Pack(m::cannot_create(pack_file, &e)))?;
        let pack = rgit_pack::Pack::from_bytes(idx, data, pack_file, self.hash)
            .map_err(|e| pack_err(&e))?;
        let mut cache = rgit_pack::DeltaBaseCache::default();
        let mut failed = false;
        for id in ids.iter().filter(|id| !self.settings.skip.contains(id)) {
            let Ok(Some(obj)) = pack.read(id, &mut cache) else {
                continue;
            };
            if obj.kind != ObjectKind::Blob {
                continue;
            }
            for (msg_id, text) in rgit_submodule::fsck::check(&obj.data) {
                let finding = format!("{}: {text}", msg_id.name());
                match self.severity(msg_id) {
                    Severity::Ignore => {}
                    Severity::Warn | Severity::Info => {
                        self.report
                            .line(Level::Warning, &m::fsck_finding(id, &finding));
                    }
                    Severity::Error | Severity::Fatal => {
                        self.report
                            .line(Level::Error, &m::fsck_finding(id, &finding));
                        failed = true;
                    }
                }
            }
        }
        if failed {
            return Err(CheckError::Fsck);
        }
        Ok(())
    }

    /// After indexing: every link of every object must be in the pack, or
    /// (unless `self_contained`) in `odb`.
    ///
    /// # Errors
    /// The first link that is neither.
    pub fn check_links(
        &self,
        indexed: &IndexedPack,
        odb: Option<&ObjectDatabase>,
        self_contained: bool,
    ) -> Result<(), CheckError> {
        let Some(links) = &self.links else {
            return Ok(());
        };
        let links = std::mem::take(&mut *links.lock().unwrap_or_else(|p| p.into_inner()));
        let have: HashSet<ObjectId> = indexed.objects().iter().map(|o| o.id).collect();
        for l in links {
            if have.contains(&l) {
                continue;
            }
            let local = !self_contained && odb.is_some_and(|o| o.contains(&l));
            if !local {
                return Err(CheckError::MissingLink(l));
            }
        }
        Ok(())
    }
}

impl ObjectHook for Checks<'_> {
    fn object(&self, id: &ObjectId, kind: ObjectKind, data: &[u8]) -> Result<(), String> {
        if let Some(links) = &self.links {
            self.collect_links(id, kind, data, links);
        }
        if !self.fsck || self.settings.skip.contains(id) {
            return Ok(());
        }
        if kind == ObjectKind::Tree {
            let mut found = Vec::new();
            for e in rgit_object::TreeIter::new(self.hash, data) {
                let Ok(e) = e else { break };
                if e.mode_bits & 0o170000 != 0o100000 {
                    continue;
                }
                if let Some(f @ (fsck::SpecialFile::Gitmodules | fsck::SpecialFile::Gitattributes)) =
                    fsck::special_file(e.name)
                {
                    found.push((e.oid, f));
                }
            }
            if !found.is_empty() {
                self.queued
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .extend(found);
            }
        }
        let mut failed = false;
        let mut lines: Vec<(Level, String)> = Vec::new();
        fsck::check_object(
            kind,
            self.hash,
            data,
            &fsck::Options::default(),
            &mut |f| {
                match self.severity(f.id) {
                    Severity::Ignore => {}
                    Severity::Warn | Severity::Info => {
                        lines.push((Level::Warning, m::fsck_finding(id, &f)));
                    }
                    Severity::Error | Severity::Fatal => {
                        if let Some(c) = &f.cause {
                            lines.push((Level::Error, c.to_string()));
                        }
                        lines.push((Level::Error, m::fsck_finding(id, &f)));
                        failed = true;
                        return Control::Stop;
                    }
                }
                Control::Continue
            },
        );
        if !lines.is_empty() {
            self.report.lines(&lines);
        }
        if failed {
            Err(m::FSCK_ERROR.to_string())
        } else {
            Ok(())
        }
    }
}

