// SPDX-License-Identifier: MIT
//! Counting the objects of a repository (`git count-objects`,
//! Documentation/git-count-objects.adoc): loose objects and their disk
//! usage; in the detailed form also packs, objects that are both loose and
//! packed, and garbage files.
//!
//! Loose sizes are disk usage (allocated blocks), pack and garbage sizes
//! are file sizes, as git reports them. Files in `objects/pack/` are
//! grouped by base name: a group with both `.idx` and `.pack` is a pack,
//! other groups and unknown names are garbage.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use rgit_hash::{HashKind, ObjectId};
use rgit_pack::PackIndex;
use rgit_progress::callback::Sink;

use super::messages as msg;

/// Extensions that belong to a pack.
const PACK_EXTS: &[&str] = &["idx", "pack", "keep", "rev", "bitmap", "mtimes", "promisor"];

/// What [`count_objects`] found. Sizes are in bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ObjectCounts {
    /// Loose objects.
    pub count: u64,
    /// Disk space the loose objects take.
    pub size: u64,
    /// Objects in packs (detailed count only).
    pub in_pack: u64,
    /// Packs (detailed count only).
    pub packs: u64,
    /// Size of the packs and their indexes (detailed count only).
    pub size_pack: u64,
    /// Loose objects that a pack holds as well (detailed count only).
    pub prune_packable: u64,
    /// Files in the object directory that do not belong there (detailed
    /// count only).
    pub garbage: u64,
    /// Size of those files (detailed count only).
    pub size_garbage: u64,
}

#[derive(Default)]
struct Garbage<'a> {
    count: u64,
    size: u64,
    sink: Option<&'a Sink>,
}

impl Garbage<'_> {
    fn add(&mut self, path: &Path, warning: &str) {
        self.count += 1;
        self.size += std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        if let Some(sink) = self.sink {
            sink.warning(warning);
        }
    }
}

fn disk_usage(meta: &std::fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        meta.blocks() * 512
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

fn sorted_entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(Result::ok)
            .map(|e| {
                (
                    e.file_name().to_string_lossy().into_owned(),
                    rgit_fs::path::to_slash(e.path()),
                )
            })
            .collect(),
        Err(_) => Vec::new(),
    };
    out.sort();
    out
}

#[derive(Default)]
struct PackScan {
    in_pack: u64,
    packs: u64,
    size_pack: u64,
    indexes: Vec<PackIndex>,
}

/// Look at `objects/pack/`: count the packs and report garbage. git does
/// this when it first needs the packs, so the warnings come at that point.
fn scan_packs(objects: &Path, hash: HashKind, garbage: &mut Garbage<'_>) -> PackScan {
    let mut scan = PackScan::default();
    let pack_dir = rgit_fs::path::join(objects, "pack");
    let mut groups: BTreeMap<String, Vec<(String, PathBuf)>> = BTreeMap::new();
    let mut late = Vec::new();
    let mut index_errors = Vec::new();
    for (name, path) in sorted_entries(&pack_dir) {
        if name.starts_with("multi-pack-index") {
            continue;
        }
        match name.rsplit_once('.') {
            Some((base, ext)) if PACK_EXTS.contains(&ext) => {
                groups
                    .entry(base.to_string())
                    .or_default()
                    .push((ext.to_string(), path));
            }
            _ => garbage.add(&path, &msg::garbage(&path.display().to_string())),
        }
    }
    for files in groups.values() {
        let find = |e: &str| files.iter().find(|(x, _)| x == e).map(|(_, p)| p);
        let (idx, pack) = (find("idx"), find("pack"));
        if let (Some(idx_path), Some(pack_path)) = (idx, pack) {
            match PackIndex::open(idx_path, hash) {
                Ok(index) => {
                    scan.packs += 1;
                    scan.in_pack += u64::from(index.len());
                    scan.size_pack += std::fs::metadata(idx_path).map(|m| m.len()).unwrap_or(0)
                        + std::fs::metadata(pack_path).map(|m| m.len()).unwrap_or(0);
                    scan.indexes.push(index);
                }
                Err(e) => index_errors.push(e.to_string()),
            }
            continue;
        }
        let what = if idx.is_some() {
            msg::NO_PACK
        } else if pack.is_some() {
            msg::NO_IDX
        } else {
            msg::NO_IDX_OR_PACK
        };
        for (_, path) in files {
            late.push((path.clone(), format!("{what}: {}", path.display())));
        }
    }
    for (path, w) in late {
        garbage.add(&path, &w);
    }
    if let Some(sink) = garbage.sink {
        for e in index_errors {
            sink.error(&e);
        }
    }
    scan
}

/// Count the objects of the object directory `objects`.
///
/// Without `detailed` only [`ObjectCounts::count`] and
/// [`ObjectCounts::size`] are filled in. With it the packs are looked at
/// as well, and every garbage file is reported to `sink` as a warning
/// (`garbage found: <path>`) when it is found, as git does; an index that
/// cannot be read is reported as an error.
pub fn count_objects(objects: &Path, hash: HashKind, detailed: bool, sink: &Sink) -> ObjectCounts {
    let hex_len = hash.hex_len();
    let mut garbage = Garbage {
        sink: (!sink.is_discarded()).then_some(sink),
        ..Garbage::default()
    };
    let mut counts = ObjectCounts::default();
    let mut scan: Option<PackScan> = None;
    let is_hex = |s: &str| s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
    for (dir_name, dir) in sorted_entries(objects) {
        if dir_name.len() != 2 || !is_hex(&dir_name) || !dir.is_dir() {
            continue;
        }
        for (name, path) in sorted_entries(&dir) {
            let id = (name.len() == hex_len - 2 && is_hex(&name))
                .then(|| ObjectId::from_hex(hash, format!("{dir_name}{name}").as_bytes()).ok())
                .flatten();
            match id {
                Some(id) => {
                    let Ok(meta) = std::fs::symlink_metadata(&path) else {
                        continue;
                    };
                    counts.count += 1;
                    counts.size += disk_usage(&meta);
                    if detailed {
                        let s = scan.get_or_insert_with(|| scan_packs(objects, hash, &mut garbage));
                        if s.indexes.iter().any(|i| i.lookup(&id).is_some()) {
                            counts.prune_packable += 1;
                        }
                    }
                }
                None => {
                    if detailed {
                        garbage.add(&path, &msg::garbage(&path.display().to_string()));
                    }
                }
            }
        }
    }
    if detailed {
        let scan = match scan {
            Some(s) => s,
            None => scan_packs(objects, hash, &mut garbage),
        };
        counts.in_pack = scan.in_pack;
        counts.packs = scan.packs;
        counts.size_pack = scan.size_pack;
        counts.garbage = garbage.count;
        counts.size_garbage = garbage.size;
    }
    counts
}
