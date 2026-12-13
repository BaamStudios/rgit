// SPDX-License-Identifier: MIT
//! `git multi-pack-index expire` and `repack` (git-multi-pack-index(1)):
//! the steps of the `incremental-repack` maintenance task, shared by
//! `rgit multi-pack-index` and the facade.
//!
//! [`expire`] deletes the packs the multi-pack index takes no object from
//! and writes the index again without them; [`repack_selection`] picks
//! the packs whose objects `repack --batch-size` puts into one new pack.
//!
//! ```no_run
//! use rgit_porcelain::maintenance::midx;
//! let pack_dir = std::path::Path::new("/srv/repo/.git/objects/pack");
//! let kind = rgit_hash::HashKind::Sha1;
//! let mut errors = Vec::new();
//! if let Ok(Some(chain)) = rgit_pack::midx::MidxChain::open(pack_dir, kind, &mut errors) {
//!     let meters = rgit_progress::Meters::hidden();
//!     midx::expire(pack_dir, ".git/objects/pack", kind, chain.tip(), Default::default(), &meters, &mut |_| {}).unwrap();
//! }
//! ```

use std::collections::BTreeSet;
use std::collections::HashSet;
use std::path::Path;

use rgit_hash::{HashKind, ObjectId};
use rgit_pack::midx::{MultiPackIndex, write as mw};

use super::messages as msg;

/// Per pack-int-id: the number of objects the multi-pack index `m` takes
/// from that pack (with git's progress meter "Counting referenced
/// objects").
///
/// # Errors
/// A broken object-to-pack table.
pub fn referenced_counts(
    m: &MultiPackIndex,
    meters: &rgit_progress::Meters,
) -> Result<Vec<u64>, String> {
    let mut counts = vec![0u64; m.num_packs() as usize];
    let mut p = rgit_progress::Progress::start(
        msg::PROGRESS_COUNTING_REFERENCED,
        u64::from(m.len()),
        meters,
    );
    for i in 0..m.len() {
        let pack = m.pack_id(i)?;
        counts[pack as usize] += 1;
        p.inc();
    }
    p.stop();
    Ok(counts)
}

/// `multi-pack-index expire`: delete the packs (not kept, not cruft) of
/// which `m` takes no object, then write the index again without them.
/// `pack_display` is the pack directory as messages show it.
///
/// # Errors
/// A broken index, or the error of writing the new one.
pub fn expire(
    pack_dir: &Path,
    pack_display: &str,
    kind: HashKind,
    m: &MultiPackIndex,
    shared: rgit_fs::SharedRepository,
    meters: &rgit_progress::Meters,
    notice: &mut dyn FnMut(rgit_pack::Notice<'_>),
) -> Result<(), mw::WriteError> {
    let counts = referenced_counts(m, meters).map_err(mw::WriteError::Fatal)?;
    let mut dropped = BTreeSet::new();
    let mut p = rgit_progress::Progress::start(
        msg::PROGRESS_FINDING_UNREFERENCED,
        u64::from(m.num_packs()),
        meters,
    );
    for (i, name) in m.pack_names().iter().enumerate() {
        p.inc();
        if counts[i] != 0 {
            continue;
        }
        let idx = pack_dir.join(name);
        if idx.with_extension("keep").exists() || idx.with_extension("mtimes").exists() {
            continue;
        }
        if !idx.exists() {
            continue;
        }
        for f in mw::pack_files(&idx) {
            let _ = std::fs::remove_file(f);
        }
        dropped.insert(name.clone());
    }
    p.stop();
    if dropped.is_empty() {
        return Ok(());
    }
    let opts = mw::WriteOptions {
        version: m.version(),
        progress: meters.clone(),
        drop: dropped,
        ..Default::default()
    };
    mw::write(pack_dir, pack_display, kind, &opts, shared, notice).map(|_| ())
}

/// `multi-pack-index repack --batch-size=<batch>`: the objects of `m` to
/// put into one new pack, or `None` when fewer than two packs qualify.
/// Packs (not cruft; not kept unless `pack_kept`) are taken oldest first
/// while their expected size (the share of their objects `m` takes)
/// stays below `batch` and the total has not reached it; `batch` 0 takes
/// every pack.
///
/// ```no_run
/// # fn demo(m: &rgit_pack::midx::MultiPackIndex) -> Result<(), String> {
/// let pack_dir = std::path::Path::new("/srv/repo/.git/objects/pack");
/// let kind = rgit_hash::HashKind::Sha1;
/// if let Some(ids) = rgit_porcelain::maintenance::midx::repack_selection(m, pack_dir, kind, false, 1 << 20)? {
///     println!("{} objects to repack", ids.len());
/// }
/// # Ok(())
/// # }
/// ```
///
/// # Errors
/// A broken object-to-pack table.
pub fn repack_selection(
    m: &MultiPackIndex,
    pack_dir: &Path,
    kind: HashKind,
    pack_kept: bool,
    batch: u64,
) -> Result<Option<Vec<ObjectId>>, String> {
    struct Cand {
        id: u32,
        mtime: std::time::SystemTime,
        name: String,
        size: u64,
        objects: u64,
    }
    let mut cands: Vec<Cand> = Vec::new();
    let counts = {
        let mut c = vec![0u64; m.num_packs() as usize];
        for i in 0..m.len() {
            c[m.pack_id(i)? as usize] += 1;
        }
        c
    };
    for (i, name) in m.pack_names().iter().enumerate() {
        let idx = pack_dir.join(name);
        let pack = idx.with_extension("pack");
        let Ok(meta) = std::fs::metadata(&pack) else {
            continue;
        };
        if idx.with_extension("mtimes").exists() {
            continue;
        }
        if !pack_kept && idx.with_extension("keep").exists() {
            continue;
        }
        let Ok(index) = rgit_pack::PackIndex::open(&idx, kind) else {
            continue;
        };
        cands.push(Cand {
            id: i as u32,
            mtime: meta.modified().unwrap_or(std::time::SystemTime::UNIX_EPOCH),
            name: name.clone(),
            size: meta.len(),
            objects: u64::from(index.len()),
        });
    }
    let selected: Vec<u32> = if batch == 0 {
        cands.iter().map(|c| c.id).collect()
    } else {
        cands.sort_by(|a, b| a.mtime.cmp(&b.mtime).then_with(|| a.name.cmp(&b.name)));
        let mut total = 0u64;
        let mut out = Vec::new();
        for c in &cands {
            if total >= batch {
                break;
            }
            let referenced = counts[c.id as usize];
            let expected = if c.objects == 0 {
                0
            } else {
                (u128::from(c.size) * u128::from(referenced) / u128::from(c.objects)) as u64
            };
            if expected >= batch {
                continue;
            }
            total += expected;
            out.push(c.id);
        }
        out
    };
    if selected.len() <= 1 {
        return Ok(None);
    }
    let chosen: HashSet<u32> = selected.into_iter().collect();
    let mut ids: Vec<ObjectId> = Vec::new();
    for i in 0..m.len() {
        if chosen.contains(&m.pack_id(i)?) {
            ids.push(m.id_at(i));
        }
    }
    Ok(Some(ids))
}

/// Write the objects [`repack_selection`] chose into one new pack (in
/// pack order) under `pack_dir`; its checksum (`None`: nothing to
/// write).
///
/// # Errors
/// An object that cannot be read or the pack that cannot be written.
pub fn write_repack(
    odb: &rgit_odb::ObjectDatabase,
    pack_dir: &Path,
    kind: HashKind,
    ids: &[ObjectId],
    opts: &super::store::PackOptions,
) -> Result<Option<ObjectId>, crate::Error> {
    let described = rgit_pack::write::describe(odb, kind, ids)
        .map_err(|e| crate::Error::fatal(e.to_string()))?;
    let ordered =
        rgit_pack::write::pack_order(&described, &rgit_pack::write::tag_targets(odb, &described));
    super::store::write_pack(odb, pack_dir, &ordered, opts)
}

/// The `--batch-size` the `incremental-repack` maintenance task gives
/// `multi-pack-index repack`: one more than the size of the
/// second-largest pack in `pack_dir`, at most 2 GiB - 1, so that the
/// largest pack stays as it is.
///
/// ```
/// let dir = std::env::temp_dir().join("rgit-doc-batch-size-none");
/// assert_eq!(rgit_porcelain::maintenance::midx::repack_batch_size(&dir), 1);
/// ```
#[must_use]
pub fn repack_batch_size(pack_dir: &Path) -> u64 {
    let mut sizes: Vec<u64> = std::fs::read_dir(pack_dir)
        .map(|rd| {
            rd.flatten()
                .filter(|e| e.file_name().to_string_lossy().ends_with(".pack"))
                .filter_map(|e| e.metadata().ok().map(|m| m.len()))
                .collect()
        })
        .unwrap_or_default();
    sizes.sort_unstable_by(|a, b| b.cmp(a));
    let second = sizes.get(1).copied().unwrap_or(0);
    (second + 1).min((1u64 << 31) - 1)
}
