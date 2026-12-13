// SPDX-License-Identifier: MIT

//! Writing and opening reachability bitmaps for commands
//! (`Documentation/technical/bitmap-format.adoc`): `pack-objects
//! --write-bitmap-index`, `repack -b`, `multi-pack-index write --bitmap`
//! and the readers in `rev-list --use-bitmap-index`.

use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;

use rgit_config::ConfigSet;
use rgit_hash::ObjectId;
use rgit_odb::ObjectDatabase;
use rgit_pack::Pack;
use rgit_pack::bitmap::write::{self as bw, BuildError, Options};
use rgit_pack::bitmap::{BitmapError, BitmapIndex};

use crate::messages::bitmap as msg;
use crate::prelude::*;

/// `pack.writeBitmapHashCache`, `pack.writeBitmapLookupTable` and
/// `pack.threads`.
pub fn options(config: &ConfigSet) -> Options {
    Options {
        threads: config
            .int("pack.threads")
            .ok()
            .flatten()
            .map_or(0, |n| usize::try_from(n).unwrap_or(0)),
        hash_cache: config
            .bool("pack.writebitmaphashcache")
            .ok()
            .flatten()
            .unwrap_or(true),
        lookup_table: config
            .bool("pack.writebitmaplookuptable")
            .ok()
            .flatten()
            .unwrap_or(false),
        ..Options::default()
    }
}

/// The ref hierarchies of `pack.preferBitmapTips` (each ending in `/`).
/// A value-less entry is reported like git does and skipped.
pub fn prefer_patterns(config: &ConfigSet) -> Vec<String> {
    let mut out = Vec::new();
    for e in config.get_all("pack.preferbitmaptips") {
        match &e.value {
            None => eprintln!("error: {}", msg::missing_value("pack.preferbitmaptips")),
            Some(v) => {
                let mut p = v.to_string();
                if !p.ends_with('/') {
                    p.push('/');
                }
                out.push(p);
            }
        }
    }
    out
}

/// The commits at the tips of refs matching `pack.preferBitmapTips`.
pub fn preferred_tips(setup: &rgit_repo::Setup, config: &ConfigSet) -> HashSet<ObjectId> {
    let patterns = prefer_patterns(config);
    let mut out = HashSet::new();
    if patterns.is_empty() {
        return out;
    }
    let refs = crate::refs::Refs::new(setup);
    for (name, oid) in refs.list("refs/") {
        if patterns.iter().any(|p| name.starts_with(p.as_str())) {
            out.insert(oid);
        }
    }
    out
}

/// Write the `.bitmap` of the pack whose index is `idx` (just written by
/// `pack-objects --all --write-bitmap-index`). `walk_commits` are the
/// commits in the order the walk found them; `names` the name hashes of
/// the objects in their trees, when the walk computed them (see
/// [`bw::write_pack_bitmap`]).
pub fn write_for_pack(
    setup: &rgit_repo::Setup,
    config: &ConfigSet,
    odb: &ObjectDatabase,
    idx: &Path,
    walk_commits: &[ObjectId],
    names: Option<&mut dyn Iterator<Item = (ObjectId, u32)>>,
    progress: bool,
) -> Result<(), Die> {
    let hash = setup.format.object_format;
    let pack = Pack::open(idx, hash).map_err(|e| Die::Fatal(e.to_string()))?;
    let preferred = preferred_tips(setup, config);
    let opts = options(config);
    let previous = idx
        .parent()
        .and_then(|dir| open(&rgit_pack::PackSet::open(dir, hash)));
    let pseudo = pseudo_input(setup, config, odb, previous.as_ref())?;
    drop(previous);
    let written = match bw::write_pack_bitmap(
        &pack,
        odb,
        Some(walk_commits),
        names,
        &|id| preferred.contains(id),
        &pseudo,
        opts,
    ) {
        Ok(w) => w,
        Err(BuildError::Missing(id)) => {
            eprintln!("warning: {}", msg::no_full_closure(&id.to_hex()));
            return Err(Die::Fatal(msg::FAILED_TO_WRITE.into()));
        }
        Err(e) => return Err(Die::Fatal(e.to_string())),
    };
    if progress {
        let n = written.selected as u64;
        let mut meter = rgit_progress::Progress::start(
            msg::PROGRESS_BUILDING,
            n,
            &crate::callbacks::meters(true),
        );
        meter.set(n);
        meter.stop();
    }
    if opts.lookup_table {
        let _r = rgit_trace::trace2::region("pack-bitmap-write", "writing_lookup_table", true);
    }
    rgit_trace::trace2::data_int(
        "pack-bitmap-write",
        "num_selected_commits",
        written.selected as i64,
        true,
    );
    rgit_trace::trace2::data_int(
        "pack-bitmap-write",
        "num_maximal_commits",
        written.maximal as i64,
        true,
    );
    trace_pseudo_merges(&written);
    write_file(&idx.with_extension("bitmap"), &written.bytes)
}

/// The `bitmapPseudoMerge.<name>.*` groups with the commits their patterns
/// match among the references, and the commits of the pseudo-merges in
/// the bitmap `previous` (the one being replaced).
pub fn pseudo_input(
    setup: &rgit_repo::Setup,
    config: &ConfigSet,
    odb: &ObjectDatabase,
    previous: Option<&BitmapIndex>,
) -> Result<rgit_pack::bitmap::pseudo::Input, Die> {
    let names = config.subsections("bitmappseudomerge");
    let mut input = rgit_pack::bitmap::pseudo::Input::default();
    if names.is_empty() {
        return Ok(input);
    }
    let dctx = rgit_date::DateContext::from_env();
    let date = |key: &str, default: &str| -> u64 {
        let text = config
            .string(key)
            .ok()
            .flatten()
            .map(|v| v.to_string())
            .unwrap_or_else(|| default.to_owned());
        rgit_date::parse_expiry_date(&text, &dctx).unwrap_or(0)
    };
    let refs = crate::refs::Refs::new(setup).list("refs/");
    let mut peeled: std::collections::HashMap<ObjectId, Option<ObjectId>> = Default::default();
    for name in names {
        let name = name.to_string();
        let key = |k: &str| format!("bitmappseudomerge.{name}.{k}");
        let Some(pattern) = config.string(key("pattern")).ok().flatten() else {
            continue;
        };
        let Ok(re) = regex::Regex::new(&pattern.to_string()) else {
            continue;
        };
        let float = |k: &str, default: f64| -> f64 {
            config
                .string(key(k))
                .ok()
                .flatten()
                .and_then(|v| v.to_string().trim().parse::<f64>().ok())
                .unwrap_or(default)
        };
        let int =
            |k: &str, default: i64| -> i64 { config.int(key(k)).ok().flatten().unwrap_or(default) };
        let threshold = date(&key("threshold"), "1.week.ago");
        let stable_threshold = date(&key("stablethreshold"), "1.month.ago");
        if threshold < stable_threshold {
            return Err(Die::Fatal(msg::pseudo_merge_unstable_before_stable(&name)));
        }
        // Subgroups by the values of the capture groups.
        let mut keys: Vec<String> = Vec::new();
        let mut subgroups: Vec<Vec<ObjectId>> = Vec::new();
        for (refname, oid) in &refs {
            let Some(caps) = re.captures(refname) else {
                continue;
            };
            let sub = caps
                .iter()
                .skip(1)
                .flatten()
                .map(|m| m.as_str())
                .collect::<Vec<_>>()
                .join("-");
            let commit = *peeled
                .entry(*oid)
                .or_insert_with(|| crate::commit_graph::peel_to_commit(odb, oid));
            let Some(commit) = commit else {
                continue;
            };
            let i = match keys.iter().position(|k| *k == sub) {
                Some(i) => i,
                None => {
                    keys.push(sub);
                    subgroups.push(Vec::new());
                    keys.len() - 1
                }
            };
            subgroups[i].push(commit);
        }
        // git keeps the subgroups in a string map and visits them in the
        // order of its buckets.
        let order = rgit_pack::bitmap::pseudo::string_map_order(&keys);
        let mut slots: Vec<Option<Vec<ObjectId>>> = subgroups.into_iter().map(Some).collect();
        let subgroups: Vec<Vec<ObjectId>> =
            order.into_iter().filter_map(|i| slots[i].take()).collect();
        input.groups.push(rgit_pack::bitmap::pseudo::Group {
            decay: float("decay", 1.0).max(0.0),
            sample_rate: float("samplerate", 1.0).clamp(0.0, 1.0),
            threshold,
            max_merges: int("maxmerges", 64).max(0) as usize,
            stable_threshold,
            stable_size: int("stablesize", 512).max(1) as usize,
            subgroups,
        });
    }
    if let Some(index) = previous {
        for m in index.pseudo_merges() {
            let commits = m
                .commits
                .ones()
                .filter(|&b| b < index.num_objects())
                .map(|b| index.id_at(b))
                .collect();
            input.previous.push(commits);
        }
    }
    Ok(input)
}

/// Report the pseudo-merges written (trace2), if any.
fn trace_pseudo_merges(written: &bw::Written) {
    if written.pseudo_merges > 0 {
        rgit_trace::trace2::data_int(
            "pack-bitmap-write",
            "building_bitmaps_pseudo_merge_reused",
            written.pseudo_reused as i64,
            true,
        );
    }
}

/// Write `bytes` to `path` through a temporary file, read-only.
pub fn write_file(path: &Path, bytes: &[u8]) -> Result<(), Die> {
    let dir = path.parent().unwrap_or(Path::new("."));
    let tmp = dir.join(format!("tmp_bitmap_{}", std::process::id()));
    let fail = |e: std::io::Error| Die::Fatal(format!("unable to write '{}': {e}", path.display()));
    std::fs::write(&tmp, bytes).map_err(fail)?;
    set_read_only(&tmp);
    rgit_fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        fail(e)
    })
}

#[cfg(unix)]
fn set_read_only(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o444));
}

#[cfg(not(unix))]
fn set_read_only(path: &Path) {
    if let Ok(meta) = std::fs::metadata(path) {
        let mut p = meta.permissions();
        p.set_readonly(true);
        let _ = std::fs::set_permissions(path, p);
    }
}

/// Print the errors of a bitmap that could not be loaded.
pub fn report(e: &BitmapError) {
    for m in &e.0 {
        eprintln!("error: {m}");
    }
}

/// Open the bitmap of the repository: the MIDX's if it has one, else the
/// first pack (newest first) with a `.bitmap`. Problems are printed;
/// `None` means there is no usable bitmap.
pub fn open(set: &rgit_pack::PackSet) -> Option<BitmapIndex> {
    let packs: Vec<Arc<Pack>> = set.packs();
    if let Some(chain) = set.midx()
        && chain.is_incremental()
    {
        return match open_chain(set, chain, &packs) {
            Ok(Some(b)) => Some(b),
            Ok(None) => open_pack_bitmaps(&packs),
            Err(()) => None,
        };
    }
    if let Some(chain) = set.midx()
        && !chain.is_incremental()
    {
        let mut errors = Vec::new();
        if let Ok(Some(midx)) =
            rgit_pack::midx::MultiPackIndex::open(chain.tip().path(), set.hash_kind(), &mut errors)
        {
            let read_ridx = std::env::var("GIT_TEST_MIDX_READ_RIDX").map_or(true, |v| v != "0");
            // A MIDX listing a pack that is gone is stale: git warns once
            // for the bitmap and once for the MIDX, then uses the packs.
            let missing = midx.pack_names().iter().find(|n| {
                let idx = set.dir().join(n);
                !packs.iter().any(|p| p.index().path() == idx)
            });
            let has_bitmap =
                rgit_pack::bitmap::midx_bitmap_path(set.dir(), &midx.checksum()).exists();
            // A RIDX chunk of the wrong size (and no `.rev` file): git
            // reports it and uses no bitmap.
            if has_bitmap
                && read_ridx
                && midx.reverse_index_wrong_size()
                && !rgit_pack::bitmap::midx_rev_path(set.dir(), &midx.checksum()).exists()
            {
                eprintln!("error: {}", rgit_pack::midx::messages::RIDX_SIZE);
                eprintln!("warning: {}", msg::MIDX_BITMAP_NO_REVINDEX);
                return None;
            }
            if let Some(name) = missing {
                if has_bitmap {
                    eprintln!("warning: {}", msg::could_not_open_pack(name));
                    eprintln!("warning: {}", msg::could_not_open_pack(name));
                }
                return open_pack_bitmaps(&packs);
            }
            match BitmapIndex::open_midx(set.dir(), midx, &packs, read_ridx) {
                Ok(Some(b)) => {
                    if let Some(src) = b.revindex_source() {
                        rgit_trace::trace2::data("load_midx_revindex", "source", src, true);
                    }
                    rgit_trace::trace2::data(
                        "bitmap",
                        "opened bitmap file",
                        &b.path().display().to_string(),
                        true,
                    );
                    return Some(b);
                }
                Ok(None) => {}
                Err(e) => {
                    report(&e);
                    return None;
                }
            }
        }
    }
    open_pack_bitmaps(&packs)
}

/// The bitmap of an incremental MIDX chain: the files of all layers read
/// together. `Ok(None)`: the newest layer has no bitmap (pack bitmaps may
/// be used); `Err`: there is no usable bitmap (reported).
fn open_chain(
    set: &rgit_pack::PackSet,
    chain: &rgit_pack::midx::MidxChain,
    packs: &[Arc<Pack>],
) -> Result<Option<BitmapIndex>, ()> {
    let dir = set.dir().join(rgit_pack::midx::CHAIN_DIR);
    let tip = chain.tip().checksum();
    if !rgit_pack::bitmap::midx_bitmap_path(&dir, &tip).exists() {
        return Ok(None);
    }
    let base_missing = chain
        .layers()
        .iter()
        .any(|l| !rgit_pack::bitmap::midx_bitmap_path(&dir, &l.checksum()).exists());
    if base_missing {
        eprintln!("warning: {}", rgit_pack::bitmap::messages::NO_BASE_BITMAP);
        return Err(());
    }
    // A layer listing a pack that is gone: the packs are used instead.
    let missing = chain.layers().iter().any(|l| {
        l.pack_names().iter().any(|n| {
            let idx = set.dir().join(n);
            !packs.iter().any(|p| p.index().path() == idx)
        })
    });
    if missing {
        return Ok(None);
    }
    let mut layers = Vec::with_capacity(chain.layers().len());
    for l in chain.layers() {
        let mut errors = Vec::new();
        match rgit_pack::midx::MultiPackIndex::open(l.path(), set.hash_kind(), &mut errors) {
            Ok(Some(m)) => layers.push(m),
            _ => return Ok(None),
        }
    }
    let read_ridx = std::env::var("GIT_TEST_MIDX_READ_RIDX").map_or(true, |v| v != "0");
    match BitmapIndex::open_midx_layers(set.dir(), &dir, layers, packs, read_ridx) {
        Ok(Some(b)) => {
            if let Some(src) = b.revindex_source() {
                rgit_trace::trace2::data("load_midx_revindex", "source", src, true);
            }
            rgit_trace::trace2::data(
                "bitmap",
                "opened bitmap file",
                &b.path().display().to_string(),
                true,
            );
            Ok(Some(b))
        }
        Ok(None) => Ok(None),
        Err(e) => {
            report(&e);
            Err(())
        }
    }
}

/// The first pack (by name) with a usable `.bitmap`.
fn open_pack_bitmaps(packs: &[Arc<Pack>]) -> Option<BitmapIndex> {
    let mut found: Option<BitmapIndex> = None;
    // git looks at the packs in the order it loaded them (oldest name
    // first); the first one with a bitmap wins.
    let mut ordered = packs.to_vec();
    ordered.sort_by(|a, b| a.path().cmp(b.path()));
    for p in ordered {
        if !rgit_pack::bitmap::pack_bitmap_path(p.index().path()).exists() {
            continue;
        }
        if let Some(f) = &found {
            rgit_trace::trace2::data(
                "bitmap",
                "ignoring extra bitmap file",
                &p.path().display().to_string(),
                true,
            );
            let _ = f;
            continue;
        }
        match BitmapIndex::open_pack(p.clone()) {
            Ok(Some(b)) => {
                rgit_trace::trace2::data(
                    "bitmap",
                    "opened bitmap file",
                    &p.path().display().to_string(),
                    true,
                );
                found = Some(b);
            }
            Ok(None) => {}
            Err(e) => {
                report(&e);
                return None;
            }
        }
    }
    found
}

/// The name hashes stored in the bitmaps of `pack_dir` (pack bitmaps and
/// the MIDX bitmap), by object. A MIDX bitmap reuses them, as git does.
pub fn existing_name_hashes(
    pack_dir: &Path,
    hash: rgit_hash::HashKind,
) -> std::collections::HashMap<ObjectId, u32> {
    let mut out = std::collections::HashMap::new();
    let set = rgit_pack::PackSet::open(pack_dir, hash);
    let packs = set.packs();
    let mut add = |b: &BitmapIndex| {
        if !b.has_hash_cache() {
            return;
        }
        for bit in 0..b.num_objects() {
            if let Some(h) = b.name_hash(bit)
                && h != 0
            {
                out.entry(b.id_at(bit)).or_insert(h);
            }
        }
    };
    for p in &packs {
        if let Ok(Some(b)) = BitmapIndex::open_pack(p.clone()) {
            add(&b);
        }
    }
    let mut errors = Vec::new();
    if let Ok(Some(m)) = rgit_pack::midx::MultiPackIndex::open(
        pack_dir.join(rgit_pack::midx::FILE_NAME),
        hash,
        &mut errors,
    ) && let Ok(Some(b)) = BitmapIndex::open_midx(pack_dir, m, &packs, true)
    {
        add(&b);
    }
    out
}

/// The tips of `--refs-snapshot=<path>`: object ids, a leading `+` marks
/// a preferred tip.
pub fn read_refs_snapshot(
    path: &Path,
    hash: rgit_hash::HashKind,
) -> Result<Vec<(ObjectId, bool)>, Die> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| Die::Fatal(format!("could not open '{}': {e}", path.display())))?;
    let mut out = Vec::new();
    for line in text.lines() {
        let (pref, hex) = match line.strip_prefix('+') {
            Some(rest) => (true, rest),
            None => (false, line),
        };
        let id = ObjectId::from_hex(hash, hex.trim().as_bytes())
            .map_err(|_| Die::Fatal(format!("could not parse line: {line}")))?;
        out.push((id, pref));
    }
    Ok(out)
}

/// The MIDX layer a bitmap is written for: a new layer of an incremental
/// chain (its checksum) and the layers below it (base first).
pub struct ChainLayer<'a> {
    /// Checksum of the new layer.
    pub layer: ObjectId,
    /// Checksums of the layers below, base first.
    pub base: &'a [ObjectId],
}

/// Write the `.bitmap` of the MIDX just written to `pack_dir` (`write
/// --bitmap`), or of the new incremental layer `chain`. The candidates are
/// the commits of that MIDX (layer) reachable from the refs (or the
/// snapshot), in walk order; name hashes come from `hashes`.
///
/// A layer's bitmap continues the pseudo-pack order of the layers below
/// (`Documentation/technical/multi-pack-index.adoc`): its commit bitmaps
/// cover their objects too, its type bitmaps and name hashes only its own.
#[allow(clippy::too_many_arguments)]
pub fn write_for_midx(
    ctx: &Context,
    setup: &rgit_repo::Setup,
    config: &ConfigSet,
    pack_dir: &Path,
    hashes: &std::collections::HashMap<ObjectId, u32>,
    snapshot: Option<&[(ObjectId, bool)]>,
    chain: Option<ChainLayer<'_>>,
) -> Result<(), Die> {
    let hash = setup.format.object_format;
    let chain_dir = pack_dir.join(rgit_pack::midx::CHAIN_DIR);
    // The MIDX files, base first; the last one gets the bitmap.
    let paths: Vec<std::path::PathBuf> = match &chain {
        None => vec![pack_dir.join(rgit_pack::midx::FILE_NAME)],
        Some(c) => c
            .base
            .iter()
            .chain([&c.layer])
            .map(|h| rgit_pack::midx::layer_path(pack_dir, h))
            .collect(),
    };
    let out_dir = if chain.is_some() {
        chain_dir.as_path()
    } else {
        pack_dir
    };
    let mut layers = Vec::with_capacity(paths.len());
    for p in &paths {
        let mut errors = Vec::new();
        let Some(m) = rgit_pack::midx::MultiPackIndex::open(p, hash, &mut errors)
            .map_err(|e| Die::Fatal(e.0))?
        else {
            return Ok(());
        };
        layers.push(m);
    }
    // The pseudo-pack order of every layer (global positions).
    let mut orders = Vec::with_capacity(layers.len());
    for m in &layers {
        let order = m.reverse_index().or_else(|| {
            rgit_pack::bitmap::read_midx_rev(
                &rgit_pack::bitmap::midx_rev_path(out_dir, &m.checksum()),
                m,
            )
        });
        let Some(order) = order else {
            return Ok(());
        };
        orders.push(order);
    }
    let midx = layers.last().expect("one layer at least");
    let base: u32 = layers[..layers.len() - 1]
        .iter()
        .map(rgit_pack::midx::MultiPackIndex::len)
        .sum();
    if midx.is_empty() {
        eprintln!("warning: {}", msg::MIDX_EMPTY);
        return Ok(());
    }
    let set = rgit_pack::PackSet::open(pack_dir, hash);
    let all_packs = set.packs();
    let mut objects = Vec::new();
    let mut index_pos: Vec<u32> = Vec::new();
    let mut commits_in: HashSet<ObjectId> = HashSet::new();
    let mut layer_base = 0u32;
    let last = layers.len() - 1;
    for (li, (m, order)) in layers.iter().zip(&orders).enumerate() {
        let packs: Vec<Option<Arc<Pack>>> = m
            .pack_names()
            .iter()
            .map(|n| {
                let idx = pack_dir.join(n);
                all_packs.iter().find(|p| p.index().path() == idx).cloned()
            })
            .collect();
        for &global in order {
            let pos = global
                .checked_sub(layer_base)
                .filter(|p| *p < m.len())
                .ok_or_else(|| Die::Fatal(rgit_pack::bitmap::messages::MIDX_NO_REVINDEX.into()))?;
            let id = m.id_at(pos);
            let pid = m.pack_id(pos).map_err(Die::Fatal)?;
            let off = m.offset(pos).map_err(Die::Fatal)?;
            let pack = packs
                .get(pid as usize)
                .cloned()
                .flatten()
                .ok_or_else(|| Die::Fatal(format!("could not load pack {pid}")))?;
            let (kind, _) = pack
                .object_info(off)
                .map_err(|e| Die::Fatal(e.to_string()))?;
            if li == last && kind == rgit_object::ObjectKind::Commit {
                commits_in.insert(id);
            }
            objects.push((id, kind));
            index_pos.push(global);
        }
        layer_base += m.len();
    }
    let mut preferred = preferred_tips(setup, config);
    let args: Vec<String> = match snapshot {
        Some(tips) => {
            for (id, p) in tips {
                if *p {
                    preferred.insert(*id);
                }
            }
            let mut v: Vec<String> = tips.iter().map(|(id, _)| id.to_hex()).collect();
            v.sort();
            v.dedup();
            v
        }
        None => vec!["--all".to_owned()],
    };
    let walked = if args.is_empty() {
        Vec::new()
    } else {
        crate::history::walk_commits(ctx, &args)?
    };
    let candidates: Vec<ObjectId> = walked
        .into_iter()
        .filter(|c| commits_in.contains(c))
        .collect();
    let names: Vec<u32> = objects
        .iter()
        .map(|(id, _)| hashes.get(id).copied().unwrap_or(0))
        .collect();
    let midx_sum = midx.checksum();
    let objs = bw::Objects {
        objects: &objects,
        index_pos: &index_pos,
        checksum: midx_sum.as_bytes(),
        base: base as usize,
    };
    let store = crate::repo_objects::Repo::open(ctx, setup.clone())?;
    let opts = options(config);
    let previous = open(&rgit_pack::PackSet::open(pack_dir, hash));
    let pseudo = pseudo_input(setup, config, &store.odb, previous.as_ref())?;
    drop(previous);
    let written = match bw::write_bitmap(
        &*store.odb,
        hash,
        &objs,
        &candidates,
        &|id| preferred.contains(id),
        bw::NameHashes::Given(names),
        &pseudo,
        opts,
    ) {
        Ok(w) => w,
        Err(BuildError::Missing(id)) => {
            // Without its bitmap the new MIDX (layer) is not kept.
            eprintln!("warning: {}", msg::no_full_closure(&id.to_hex()));
            match &chain {
                None => {
                    let _ = std::fs::remove_file(pack_dir.join(rgit_pack::midx::FILE_NAME));
                }
                Some(c) => {
                    let listed = rgit_pack::midx::read_chain_file(pack_dir, hash)
                        .is_some_and(|l| l.last() == Some(&c.layer));
                    if listed && !c.base.is_empty() {
                        let _ = rgit_pack::midx::write::write_chain(pack_dir, c.base);
                    } else if listed {
                        let _ = std::fs::remove_file(chain_dir.join(rgit_pack::midx::CHAIN_FILE));
                    }
                    let _ = std::fs::remove_file(rgit_pack::midx::layer_path(pack_dir, &c.layer));
                }
            }
            let _ = std::fs::remove_file(rgit_pack::bitmap::midx_rev_path(out_dir, &midx_sum));
            return Err(Die::Error(msg::MIDX_WRITE_FAILED.into(), 255));
        }
        Err(e) => return Err(Die::Fatal(e.to_string())),
    };
    if opts.lookup_table {
        let _r = rgit_trace::trace2::region("pack-bitmap-write", "writing_lookup_table", true);
    }
    trace_pseudo_merges(&written);
    write_file(
        &rgit_pack::bitmap::midx_bitmap_path(out_dir, &midx_sum),
        &written.bytes,
    )
}

/// `pack.allowPackReuse`: which packs objects may be sent verbatim from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackReuse {
    /// No verbatim reuse.
    Off,
    /// Only the bitmapped pack, or the preferred pack of a MIDX bitmap.
    Single,
    /// Every pack of a MIDX bitmap.
    Multi,
}

impl PackReuse {
    /// From `pack.allowPackReuse`; unset is "single", or "multi" with
    /// `feature.experimental`.
    pub fn from_config(config: &ConfigSet) -> PackReuse {
        let v = config.string("pack.allowpackreuse").ok().flatten();
        match v.map(|v| v.to_string().to_ascii_lowercase()) {
            None => {
                if config
                    .bool("feature.experimental")
                    .ok()
                    .flatten()
                    .unwrap_or(false)
                {
                    PackReuse::Multi
                } else {
                    PackReuse::Single
                }
            }
            Some(v) => match v.as_str() {
                "multi" => PackReuse::Multi,
                "false" | "no" | "off" | "0" => PackReuse::Off,
                _ => PackReuse::Single,
            },
        }
    }
}

/// The objects sent verbatim from bitmapped packs, and from how many packs.
#[derive(Default)]
pub struct Reused {
    /// The objects.
    pub ids: HashSet<ObjectId>,
    /// The packs they come from.
    pub packs: usize,
    /// The objects in bitmap order (the order they are copied in), each
    /// with the uid of the pack it is copied from.
    pub order: Vec<(ObjectId, u64)>,
}

/// Which of `objects` git sends verbatim from the bitmapped packs: those
/// whose copy the bitmap selects in a reusable pack (`mode`), unless they
/// are deltas whose base is not sent verbatim from the same pack.
pub fn reusable(
    odb: &ObjectDatabase,
    objects: &[rgit_pack::write::ListedObject],
    mode: PackReuse,
) -> Reused {
    let mut out = Reused::default();
    if mode == PackReuse::Off {
        return out;
    }
    let Some(store) = odb.packs() else {
        return out;
    };
    let Some(index) = open(store.set()) else {
        return out;
    };
    let first = (index.num_objects() > 0)
        .then(|| index.location(0))
        .flatten()
        .map(|(p, _)| p.uid());
    let single = mode == PackReuse::Single || !index.is_midx();
    let wanted: HashSet<ObjectId> = objects.iter().map(|o| o.id).collect();
    // The pack and offset of a candidate: wanted, selected by the bitmap
    // in a reusable pack.
    let candidate = |id: &ObjectId| -> Option<(Arc<Pack>, u64)> {
        if !wanted.contains(id) {
            return None;
        }
        let (pack, off) = index.location(index.position(id)?)?;
        (!single || Some(pack.uid()) == first).then_some((pack, off))
    };
    let mut memo: std::collections::HashMap<ObjectId, bool> = std::collections::HashMap::new();
    let mut packs: HashSet<u64> = HashSet::new();
    for o in objects {
        // Follow the delta chain down to a decided object or a full one.
        let mut chain: Vec<ObjectId> = Vec::new();
        let mut id = o.id;
        let verdict = loop {
            if let Some(&v) = memo.get(&id) {
                break v;
            }
            let Some((pack, off)) = candidate(&id) else {
                break false;
            };
            chain.push(id);
            match pack.delta_base(off) {
                Ok(None) => break true,
                Ok(Some(base)) => {
                    // The base must be sent verbatim from the same pack.
                    let same = candidate(&base).is_some_and(|(p, _)| p.uid() == pack.uid());
                    if !same || chain.contains(&base) {
                        break false;
                    }
                    id = base;
                }
                Err(_) => break false,
            }
        };
        // Each object of the chain is a delta on the next one.
        for c in chain {
            memo.insert(c, verdict);
        }
    }
    let mut order: Vec<(usize, ObjectId, u64)> = Vec::new();
    for o in objects {
        if memo.get(&o.id) == Some(&true) {
            if let Some((p, _)) = candidate(&o.id) {
                packs.insert(p.uid());
                if let Some(bit) = index.position(&o.id) {
                    order.push((bit, o.id, p.uid()));
                }
            }
            out.ids.insert(o.id);
        }
    }
    order.sort_by_key(|o| o.0);
    out.order = order.into_iter().map(|(_, id, uid)| (id, uid)).collect();
    out.packs = packs.len();
    out
}
