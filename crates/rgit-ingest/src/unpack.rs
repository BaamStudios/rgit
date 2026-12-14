// SPDX-License-Identifier: MIT
//! `unpack-objects`: a pack read from a stream is stored as loose objects.
//!
//! The pack is parsed and resolved by `rgit_pack::index_pack` (into a
//! temporary file that is removed afterwards); every object is handed to a
//! hook as soon as its id is known and written unless it already exists.
//! `REF_DELTA` bases may come from the repository (thin packs).
//!
//! With `strict` every object is checked (the settings adjust severities,
//! `skiplist` leaves objects unchecked) and so are its links: an object is
//! only written when everything it refers to is in the pack (and itself
//! writable) or in the repository.
//!
//! With `recover` entries whose data does not inflate are skipped and the
//! rest goes on; deltas on a skipped entry stay unresolved.
//!
//! Blobs larger than `core.bigFileThreshold` are not held in memory: they
//! are hashed while the pack is read and then copied from the temporary
//! pack file to loose objects as a stream.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use rgit_fs::SharedRepository;
use rgit_hash::{HashKind, ObjectId};
use rgit_object::ObjectKind;
use rgit_object::fsck::{self, Control, MsgId, Severity};
use rgit_odb::ObjectDatabase;
use rgit_pack::index_pack::{
    self as ip, BadEntry, Input, ObjectDb, ObjectHook, Options, messages as m,
};
use rgit_progress::callback::Cancel;

use crate::messages;
use crate::report::{Level, Report};
use crate::settings::FsckSettings;
use crate::store::CancelReader;

/// Why unpacking failed. `Display` is git's text (without the `fatal: `
/// prefix). For [`UnpackError::Pack`] the `error:` lines git prints first
/// are [`ip::Error::errors_before`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum UnpackError {
    /// The pack is broken.
    #[error("{0}")]
    Pack(ip::Error),
    /// Storing an object failed (the first failure).
    #[error("{0}")]
    Write(String),
    /// A `.gitmodules` blob of the pack failed its checks.
    #[error("{}", messages::FSCK_ERROR_PACK)]
    FsckPack,
    /// An object links to one of the wrong type or to a bad object.
    #[error("{}", messages::UNEXPECTED_TYPE)]
    UnexpectedType,
    /// The temporary pack file could not be made or read.
    #[error("{0}")]
    Io(String),
    /// The [`Cancel`] token was cancelled.
    #[error("cancelled")]
    Cancelled,
}

impl UnpackError {
    fn io(e: &dyn std::error::Error) -> UnpackError {
        UnpackError::Io(e.to_string())
    }
}

/// What [`unpack_objects`] is to do.
pub struct UnpackParams<'a> {
    /// Where objects are written (its loose store) and looked up; thin
    /// packs take their bases from it.
    pub odb: &'a ObjectDatabase,
    /// The `objects` directory whose `pack` directory holds the temporary
    /// pack file.
    pub objects_dir: &'a Path,
    /// Severities and skip list for `strict`.
    pub settings: &'a FsckSettings,
    /// The shallow commits of the repository: their parents are not links.
    pub shallow: HashSet<ObjectId>,
    /// `--strict`.
    pub strict: bool,
    /// `-n`: check, write nothing.
    pub dry_run: bool,
    /// `-r`.
    pub recover: bool,
    /// The pack header was read already: version and object count.
    pub pack_header: Option<(u32, u32)>,
    /// `--max-input-size`.
    pub max_input_size: Option<u64>,
    /// Where diagnostics go.
    pub report: &'a dyn Report,
    /// `core.sharedRepository` of the repository: applied to the
    /// temporary pack file and its directory.
    pub shared: SharedRepository,
    /// Called now and then to give memory back to the system (the
    /// allocator's free pages); the command line sets one.
    pub release_memory: Option<fn()>,
}

/// The result of [`unpack_objects`].
#[derive(Debug)]
pub struct Unpacked {
    /// Input read past the pack; it belongs to the caller.
    pub trailing: Vec<u8>,
    /// The number of objects the pack held.
    pub objects: usize,
}

/// The objects an object refers to, with the type each must have.
fn links(hash: HashKind, kind: ObjectKind, data: &[u8]) -> Vec<(ObjectId, Option<ObjectKind>)> {
    let mut out = Vec::new();
    match kind {
        ObjectKind::Tree => {
            for e in rgit_object::TreeIter::new(hash, data) {
                let Ok(e) = e else { break };
                match e.mode_bits & 0o170000 {
                    0o160000 => {}
                    0o040000 => out.push((e.oid, Some(ObjectKind::Tree))),
                    _ => out.push((e.oid, Some(ObjectKind::Blob))),
                }
            }
        }
        ObjectKind::Commit => {
            if let Ok(c) = rgit_object::Commit::parse(hash, data) {
                if let Ok(t) = c.tree() {
                    out.push((t, Some(ObjectKind::Tree)));
                }
                if let Ok(ps) = c.parents() {
                    out.extend(ps.into_iter().map(|p| (p, Some(ObjectKind::Commit))));
                }
            }
        }
        ObjectKind::Tag => {
            if let Ok(t) = rgit_object::Tag::parse(hash, data) {
                if let Ok(o) = t.object() {
                    out.push((o, t.target_kind().ok()));
                }
            }
        }
        ObjectKind::Blob => {}
    }
    out
}

/// The objects of the repository for the pack: thin pack bases are read
/// from it. Unlike `index-pack`, `unpack-objects` does not compare an
/// object that exists already with the one in the pack (it only freshens
/// the file), which would read the directories of the repository.
struct Lookup<'a>(&'a ObjectDatabase);

impl ObjectDb for Lookup<'_> {
    fn contains(&self, id: &ObjectId) -> bool {
        ObjectDb::contains(self.0, id)
    }

    fn contains_cached(&self, _: &ObjectId) -> bool {
        false
    }

    /// An object written a moment ago is read from its file directly
    /// (the database would first list the directory of the object).
    fn read(&self, id: &ObjectId) -> Result<Option<rgit_pack::Object>, String> {
        match self.0.loose().read(id) {
            Ok(Some(o)) => Ok(Some(o)),
            _ => ObjectDb::read(self.0, id),
        }
    }

    fn stream(&self, id: &ObjectId) -> Result<Option<Box<dyn std::io::Read + '_>>, String> {
        ObjectDb::stream(self.0, id)
    }

    fn header(&self, id: &ObjectId) -> Result<Option<(rgit_pack::ObjectKind, u64)>, String> {
        ObjectDb::header(self.0, id)
    }
}

/// Objects between two gives-back of memory.
const RELEASE_EVERY: u64 = 8192;

/// Receives every object of the pack.
struct Receiver<'a> {
    p: &'a UnpackParams<'a>,
    hash: HashKind,
    cancel: Option<&'a Cancel>,
    /// `--strict`: objects kept until their links are checked.
    held: Mutex<Vec<(ObjectId, ObjectKind, Vec<u8>)>>,
    /// The first write error.
    write_error: Mutex<Option<String>>,
    /// Large blobs to copy from the pack: id, type, size, zlib stream
    /// offset.
    large: Mutex<Vec<(ObjectId, ObjectKind, u64, u64)>>,
    /// Large blobs are written as soon as they are known (the pack is read
    /// as a stream and deltas may need them as bases), from this temporary
    /// pack file.
    pack_path: Option<std::path::PathBuf>,
    /// Objects handed to the hook, to give memory back now and then.
    seen: AtomicU64,
}

impl Receiver<'_> {
    fn severity(&self, id: MsgId) -> Severity {
        self.p.settings.severity(id)
    }

    fn write(&self, id: &ObjectId, kind: ObjectKind, data: &[u8]) {
        // Freshens a copy there is already, as git does (and as it does
        // not look at the directories again for each object).
        if let Err(e) = self.p.odb.write_hashed(*id, kind, data) {
            let mut slot = self.write_error.lock().unwrap_or_else(|p| p.into_inner());
            slot.get_or_insert_with(|| e.to_string());
        }
    }
}

impl ObjectHook for Receiver<'_> {
    fn object(&self, id: &ObjectId, kind: ObjectKind, data: &[u8]) -> Result<(), String> {
        if self.cancel.is_some_and(Cancel::is_cancelled) {
            return Err("cancelled".to_string());
        }
        // Like git, a run over a large pack stays small: the allocator's
        // free pages and the code pages read once go back.
        if self.seen.fetch_add(1, Ordering::Relaxed) % RELEASE_EVERY == RELEASE_EVERY - 1 {
            if let Some(release) = self.p.release_memory {
                release();
            }
        }
        if self.p.strict {
            if self.p.settings.skip.contains(id) {
                self.held.lock().unwrap_or_else(|p| p.into_inner()).push((
                    *id,
                    kind,
                    data.to_vec(),
                ));
                return Ok(());
            }
            let mut failed = false;
            let mut lines: Vec<(Level, String)> = Vec::new();
            fsck::check_object(
                kind,
                self.hash,
                data,
                &fsck::Options::default(),
                &mut |f| match self.severity(f.id) {
                    Severity::Ignore => Control::Continue,
                    Severity::Warn | Severity::Info => {
                        lines.push((Level::Warning, m::fsck_finding(id, &f)));
                        Control::Continue
                    }
                    Severity::Error | Severity::Fatal => {
                        if let Some(c) = &f.cause {
                            lines.push((Level::Error, c.to_string()));
                        }
                        lines.push((Level::Error, m::fsck_finding(id, &f)));
                        failed = true;
                        Control::Stop
                    }
                },
            );
            if !lines.is_empty() {
                self.p.report.lines(&lines);
            }
            if failed {
                return Err(m::FSCK_ERROR.to_string());
            }
            self.held
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .push((*id, kind, data.to_vec()));
            return Ok(());
        }
        if !self.p.dry_run {
            self.write(id, kind, data);
        }
        Ok(())
    }

    fn large_object(
        &self,
        id: &ObjectId,
        kind: ObjectKind,
        size: u64,
        data_offset: u64,
    ) -> Result<(), String> {
        if let Some(path) = &self.pack_path {
            if !self.p.odb.contains(id) {
                let mut pieces = rgit_pack::EntryPieces::open(path, data_offset, size)
                    .map_err(|e| e.to_string())?;
                self.p
                    .odb
                    .loose()
                    .write_pieces(kind, size, &mut |piece| pieces.next_piece(piece))
                    .map_err(|e| e.to_string())?;
            }
            return Ok(());
        }
        if !self.p.dry_run && !self.p.odb.contains(id) {
            self.large.lock().unwrap_or_else(|p| p.into_inner()).push((
                *id,
                kind,
                size,
                data_offset,
            ));
        }
        Ok(())
    }

    fn corrupt(&self, error: &ip::Error) {
        let mut lines: Vec<(Level, String)> = error
            .errors_before()
            .into_iter()
            .map(|l| (Level::Error, l))
            .collect();
        match error {
            ip::Error::BadObject {
                what: BadEntry::UnknownType(t),
                ..
            } => lines.push((Level::Error, messages::bad_object_type(*t))),
            ip::Error::BadObject { what, .. } => lines.push((Level::Error, what.to_string())),
            _ => {}
        }
        self.p.report.lines(&lines);
    }
}

/// `--strict`: the `.gitmodules` blobs named by trees of the pack.
fn check_gitmodules(
    r: &Receiver<'_>,
    held: &[(ObjectId, ObjectKind, Vec<u8>)],
    in_pack: &HashMap<ObjectId, usize>,
) -> Result<(), UnpackError> {
    let mut seen = HashSet::new();
    let mut failed = false;
    for (_, kind, data) in held {
        if *kind != ObjectKind::Tree {
            continue;
        }
        for e in rgit_object::TreeIter::new(r.hash, data) {
            let Ok(e) = e else { break };
            if e.mode_bits & 0o170000 == 0o120000
                || fsck::special_file(e.name) != Some(fsck::SpecialFile::Gitmodules)
                || !seen.insert(e.oid)
            {
                continue;
            }
            let Some(&j) = in_pack.get(&e.oid) else {
                continue;
            };
            if held[j].1 != ObjectKind::Blob || r.p.settings.skip.contains(&e.oid) {
                continue;
            }
            for (id, text) in rgit_submodule::fsck::check(&held[j].2) {
                let finding = format!("{}: {text}", id.name());
                match r.severity(id) {
                    Severity::Ignore => {}
                    Severity::Warn | Severity::Info => {
                        r.p.report
                            .line(Level::Warning, &m::fsck_finding(&e.oid, &finding));
                    }
                    Severity::Error | Severity::Fatal => {
                        r.p.report
                            .line(Level::Error, &m::fsck_finding(&e.oid, &finding));
                        failed = true;
                    }
                }
            }
        }
    }
    if failed {
        return Err(UnpackError::FsckPack);
    }
    Ok(())
}

/// Reads a pack from `reader` and stores its objects as loose objects in
/// `params.odb`, as `git unpack-objects` does.
///
/// # Errors
/// [`UnpackError`]: the pack is broken, an object fails the `strict`
/// checks, an object cannot be written, or `cancel` was cancelled.
pub fn unpack_objects(
    reader: &mut dyn std::io::Read,
    params: &UnpackParams<'_>,
    cancel: Option<&Cancel>,
) -> Result<Unpacked, UnpackError> {
    let hash = params.odb.hash_kind();
    let mut opts = Options::new(hash);
    // One thread: objects reach the hook in a stable order.
    opts.threads = 1;
    opts.memory_limit = 8 << 20;
    opts.fix_thin = true;
    opts.keep_objects = params.strict;
    opts.pack_header = params.pack_header;
    opts.max_input_size = params.max_input_size.filter(|&n| n > 0);
    opts.allow_trailing_data = true;
    opts.recover = params.recover;
    opts.checksum_last = true;
    // A dry run keeps no blob; otherwise large blobs are streamed.
    opts.big_file_threshold = if params.dry_run && !params.strict {
        0
    } else {
        params.odb.big_file_threshold()
    };
    let stream = !params.strict && !params.dry_run && !params.recover;
    opts.stream_resolve = stream;

    let pack_dir = params.objects_dir.join("pack");
    let _ = rgit_fs::create_dir_all_shared(&pack_dir, params.shared);
    let mut tmp =
        rgit_fs::TempFile::with_mode(&pack_dir, rgit_fs::PACK_PREFIX, 0o444, params.shared)
            .map_err(|e| UnpackError::io(&e))?;
    let tmp_path = tmp.path().to_path_buf();
    let sink = Receiver {
        p: params,
        hash,
        cancel,
        held: Mutex::new(Vec::new()),
        write_error: Mutex::new(None),
        large: Mutex::new(Vec::new()),
        pack_path: stream.then(|| tmp_path.clone()),
        seen: AtomicU64::new(0),
    };
    let mut file = tmp
        .file_mut()
        .try_clone()
        .map_err(|e| UnpackError::io(&e))?;
    let mut guarded = CancelReader {
        inner: reader,
        cancel,
    };
    let indexed = ip::index_pack(
        Input::Stream {
            reader: &mut guarded,
            dest: &mut file,
            dest_path: &tmp_path,
        },
        &opts,
        Some(&Lookup(params.odb) as &dyn ObjectDb),
        Some(&sink as &dyn ObjectHook),
        None,
    );
    drop(file);
    let indexed = indexed.map_err(|e| {
        if cancel.is_some_and(Cancel::is_cancelled) {
            UnpackError::Cancelled
        } else {
            UnpackError::Pack(e)
        }
    })?;
    // Large blobs: from the pack file to loose objects, as streams.
    let large = std::mem::take(&mut *sink.large.lock().unwrap_or_else(|p| p.into_inner()));
    for (id, kind, size, offset) in large {
        if params.odb.contains(&id) {
            continue;
        }
        let mut pieces = rgit_pack::EntryPieces::open(&tmp_path, offset, size)
            .map_err(|e| UnpackError::io(&e))?;
        params
            .odb
            .loose()
            .write_pieces(kind, size, &mut |piece| pieces.next_piece(piece))
            .map_err(|e| UnpackError::io(&e))?;
    }
    drop(tmp);
    if let Some(e) = sink
        .write_error
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .take()
    {
        return Err(UnpackError::Write(e));
    }

    if params.strict {
        let held = std::mem::take(&mut *sink.held.lock().unwrap_or_else(|p| p.into_inner()));
        // Objects appended to complete a thin pack exist already.
        let local: HashSet<ObjectId> = indexed
            .objects()
            .iter()
            .rev()
            .take(indexed.local_objects() as usize)
            .map(|o| o.id)
            .collect();
        let in_pack: HashMap<ObjectId, usize> =
            held.iter().enumerate().map(|(i, o)| (o.0, i)).collect();
        check_gitmodules(&sink, &held, &in_pack)?;
        // An object is good when every link is in the repository with the
        // right type, or a good object of the pack of the right type.
        // The parents of shallow commits are not links.
        let link_lists: Vec<Vec<(ObjectId, Option<ObjectKind>)>> = held
            .iter()
            .map(|(id, k, d)| {
                let mut l = links(hash, *k, d);
                if *k == ObjectKind::Commit && params.shallow.contains(id) {
                    l.retain(|(_, want)| *want != Some(ObjectKind::Commit));
                }
                l
            })
            .collect();
        let mut good: Vec<bool> = link_lists
            .iter()
            .map(|ls| {
                ls.iter().all(|&(target, want)| match in_pack.get(&target) {
                    Some(&j) => want.is_none_or(|w| w == held[j].1),
                    None => {
                        local.contains(&target)
                            || matches!(params.odb.header(&target),
                                Ok(Some(h)) if want.is_none_or(|w| w == h.kind))
                    }
                })
            })
            .collect();
        let any_bad = good.iter().any(|g| !g);
        // A bad object makes everything that refers to it bad.
        loop {
            let mut changed = false;
            for i in 0..held.len() {
                if good[i]
                    && link_lists[i]
                        .iter()
                        .any(|(t, _)| in_pack.get(t).is_some_and(|&j| !good[j]))
                {
                    good[i] = false;
                    changed = true;
                }
            }
            if !changed {
                break;
            }
        }
        if !params.dry_run {
            for (i, (id, kind, data)) in held.iter().enumerate() {
                if good[i] {
                    sink.write(id, *kind, data);
                }
            }
            if let Some(e) = sink
                .write_error
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .take()
            {
                return Err(UnpackError::Write(e));
            }
        }
        if any_bad {
            return Err(UnpackError::UnexpectedType);
        }
    }
    Ok(Unpacked {
        trailing: indexed.trailing_data().to_vec(),
        objects: indexed.objects().len(),
    })
}
