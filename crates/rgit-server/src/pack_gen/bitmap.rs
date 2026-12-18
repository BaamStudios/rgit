// SPDX-License-Identifier: MIT
//! Reachability bitmaps for pack generation: opening the bitmap of a
//! repository, the objects reachable from some tips and not from others
//! found with it ([`walk`]), and the objects a pack may send verbatim
//! from the bitmapped pack ([`reusable`]).
//!
//! Problems with a bitmap go to the [`Env::report`] callback, the test knob
//! `GIT_TEST_MIDX_READ_RIDX` comes in as [`Env::read_ridx`]: nothing is
//! printed or read from the environment here.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_messages::Level;
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;
use rgit_pack::Pack;
use rgit_pack::bitmap::write::{BuildError, Graph};
use rgit_pack::bitmap::{Bitmap, BitmapError, BitmapIndex};

use super::messages as msg;

/// What opening a bitmap needs from the caller.
#[derive(Clone, Copy)]
pub struct Env<'a> {
    /// Reads the reverse index of a multi-pack index bitmap from the
    /// `RIDX` chunk of the index (`false`: only from a `.rev` file; the
    /// `GIT_TEST_MIDX_READ_RIDX=0` knob of the test suite).
    pub read_ridx: bool,
    /// Receives the problems with a bitmap, each line with its level.
    pub report: &'a (dyn Fn(Level, &str) + Send + Sync),
}

fn quiet(_: Level, _: &str) {}

impl Env<'static> {
    /// Reads the reverse index from the index, reports nothing.
    pub const QUIET: Env<'static> = Env {
        read_ridx: true,
        report: &quiet,
    };
}

/// Print the errors of a bitmap that could not be loaded.
fn report(e: &BitmapError, env: &Env<'_>) {
    for m in &e.0 {
        (env.report)(Level::Error, m);
    }
}

/// Open the bitmap of the repository: the MIDX's if it has one, else the
/// first pack (newest first) with a `.bitmap`. Problems are printed;
/// `None` means there is no usable bitmap.
pub fn open(set: &rgit_pack::PackSet, env: &Env<'_>) -> Option<BitmapIndex> {
    let packs: Vec<Arc<Pack>> = set.packs();
    if let Some(chain) = set.midx()
        && chain.is_incremental()
    {
        return match open_chain(set, chain, &packs, env) {
            Ok(Some(b)) => Some(b),
            Ok(None) => open_pack_bitmaps(&packs, env),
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
            let read_ridx = env.read_ridx;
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
                (env.report)(Level::Error, rgit_pack::midx::messages::RIDX_SIZE);
                (env.report)(Level::Warning, msg::MIDX_BITMAP_NO_REVINDEX);
                return None;
            }
            if let Some(name) = missing {
                if has_bitmap {
                    (env.report)(Level::Warning, &msg::could_not_open_pack(name));
                    (env.report)(Level::Warning, &msg::could_not_open_pack(name));
                }
                return open_pack_bitmaps(&packs, env);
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
                    report(&e, env);
                    return None;
                }
            }
        }
    }
    open_pack_bitmaps(&packs, env)
}

/// The bitmap of an incremental MIDX chain: the files of all layers read
/// together. `Ok(None)`: the newest layer has no bitmap (pack bitmaps may
/// be used); `Err`: there is no usable bitmap (reported).
fn open_chain(
    set: &rgit_pack::PackSet,
    chain: &rgit_pack::midx::MidxChain,
    packs: &[Arc<Pack>],
    env: &Env<'_>,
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
        (env.report)(Level::Warning, rgit_pack::bitmap::messages::NO_BASE_BITMAP);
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
    let read_ridx = env.read_ridx;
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
            report(&e, env);
            Err(())
        }
    }
}

/// The first pack (by name) with a usable `.bitmap`.
fn open_pack_bitmaps(packs: &[Arc<Pack>], env: &Env<'_>) -> Option<BitmapIndex> {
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
                report(&e, env);
                return None;
            }
        }
    }
    found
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
    pub ids: rgit_hash::OidSet,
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
    env: &Env<'_>,
) -> Reused {
    if mode == PackReuse::Off {
        return Reused::default();
    }
    let Some(store) = odb.packs() else {
        return Reused::default();
    };
    let Some(index) = open(store.set(), env) else {
        return Reused::default();
    };
    reusable_in(&index, objects, mode)
}

/// [`reusable`] with the bitmap already open.
pub fn reusable_in(
    index: &BitmapIndex,
    objects: &[rgit_pack::write::ListedObject],
    mode: PackReuse,
) -> Reused {
    let mut out = Reused::default();
    if mode == PackReuse::Off {
        return out;
    }
    let first = (index.num_objects() > 0)
        .then(|| index.location(0))
        .flatten()
        .map(|(p, _)| p.uid());
    let single = mode == PackReuse::Single || !index.is_midx();
    // What is known of each bit: wanted (it is listed), and then whether
    // it goes verbatim.
    const WANTED: u8 = 1;
    const SENT: u8 = 2;
    const NOT_SENT: u8 = 3;
    let mut state = vec![0u8; index.num_objects()];
    let bits: Vec<Option<usize>> = objects.iter().map(|o| index.position(&o.id)).collect();
    for b in bits.iter().flatten() {
        state[*b] = WANTED;
    }
    // The pack and offset of a candidate: wanted, selected by the bitmap
    // in a reusable pack.
    let candidate = |state: &[u8], bit: usize| -> Option<(Arc<Pack>, u64)> {
        if state[bit] == 0 {
            return None;
        }
        let (pack, off) = index.location(bit)?;
        (!single || Some(pack.uid()) == first).then_some((pack, off))
    };
    let mut packs: HashSet<u64> = HashSet::new();
    let mut chain: Vec<usize> = Vec::new();
    for bit in bits.iter().flatten().copied() {
        // Follow the delta chain down to a decided object or a full one.
        chain.clear();
        let mut at = bit;
        let verdict = loop {
            match state[at] {
                SENT => break true,
                NOT_SENT => break false,
                _ => {}
            }
            let Some((pack, off)) = candidate(&state, at) else {
                break false;
            };
            chain.push(at);
            match pack.delta_base(off) {
                Ok(None) => break true,
                Ok(Some(base)) => {
                    // The base must be sent verbatim from the same pack.
                    let base = index.position(&base);
                    let same = base
                        .and_then(|b| candidate(&state, b))
                        .is_some_and(|(p, _)| p.uid() == pack.uid());
                    match base {
                        Some(base) if same && !chain.contains(&base) => at = base,
                        _ => break false,
                    }
                }
                Err(_) => break false,
            }
        };
        // Each object of the chain is a delta on the next one.
        let mark = if verdict { SENT } else { NOT_SENT };
        for &c in &chain {
            state[c] = mark;
        }
    }
    let mut order: Vec<(usize, ObjectId, u64)> = Vec::new();
    out.ids.reserve(objects.len());
    for (o, bit) in objects.iter().zip(&bits) {
        let Some(bit) = *bit else { continue };
        if state[bit] == SENT {
            if let Some((p, _)) = candidate(&state, bit) {
                packs.insert(p.uid());
                order.push((bit, o.id, p.uid()));
            }
            out.ids.insert(o.id);
        }
    }
    order.sort_by_key(|o| o.0);
    out.order = order.into_iter().map(|(_, id, uid)| (id, uid)).collect();
    out.packs = packs.len();
    out
}

/// Bit positions for the objects of the bitmap plus the objects found
/// outside of it.
pub struct Positions<'a> {
    /// The bitmap.
    pub index: &'a BitmapIndex,
    /// The objects found outside the bitmap, in the order found.
    pub ext: Vec<(ObjectId, ObjectKind)>,
    /// Their bit positions.
    pub ext_pos: HashMap<ObjectId, usize>,
}

impl Positions<'_> {
    /// The bit of `id`; objects outside the bitmap get one after its objects.
    pub fn bit(&mut self, id: &ObjectId, kind: ObjectKind) -> usize {
        if let Some(b) = self.index.position(id) {
            return b;
        }
        if let Some(&b) = self.ext_pos.get(id) {
            return b;
        }
        let b = self.index.num_objects() + self.ext.len();
        self.ext.push((*id, kind));
        self.ext_pos.insert(*id, b);
        b
    }
}

/// Everything reachable from `tips`.
pub fn reach(
    graph: &mut Graph<'_, rgit_odb::ObjectDatabase>,
    index: &BitmapIndex,
    pos: &mut Positions<'_>,
    tips: &[(ObjectId, ObjectKind)],
) -> Result<Bitmap, BuildError> {
    let mut bm = Bitmap::new();
    let mut stored = |id: &ObjectId| index.commit_bitmap(id).ok().flatten();
    let mut bit_of = |id: &ObjectId, kind: ObjectKind| Some(pos.bit(id, kind));
    graph.fill(tips, &mut bm, &mut stored, &mut bit_of)?;
    Ok(bm)
}

/// What the traversal of the included tips did, for trace2.
#[derive(Default)]
pub struct WantStats {
    /// Stored commit bitmaps used.
    pub hits: i64,
    /// Pseudo-merges applied.
    pub satisfied: i64,
    /// Rounds of the first pass over the pseudo-merges that applied one.
    pub cascades: i64,
}

/// The pseudo-merges of the bitmap and which of them were applied.
struct Pseudo<'a> {
    merges: &'a [rgit_pack::bitmap::PseudoMerge],
    /// Commit bit -> the pseudo-merges listing it.
    by_commit: HashMap<usize, Vec<usize>>,
    applied: Vec<bool>,
    /// The bits of the included tips.
    roots: Bitmap,
}

impl Pseudo<'_> {
    /// Whether every commit of merge `i` is in `result` or a tip.
    fn satisfied(&self, i: usize, result: &Bitmap) -> bool {
        self.merges[i]
            .commits
            .ones()
            .all(|b| result.get(b) || self.roots.get(b))
    }

    /// Apply the pseudo-merges listing commit `bit` whose commits are all
    /// reached.
    fn apply_for(&mut self, bit: usize, result: &mut Bitmap, stats: &mut WantStats) {
        let Some(list) = self.by_commit.get(&bit) else {
            return;
        };
        for i in list.clone() {
            if !self.applied[i] && self.satisfied(i, result) {
                self.applied[i] = true;
                result.or(&self.merges[i].merge);
                stats.satisfied += 1;
            }
        }
    }
}

/// Everything reachable from the included `tips`: the pseudo-merges whose
/// commits are all tips first (again as long as one more applies), then
/// the tips in order. A tip already reached is skipped, one with a stored
/// bitmap contributes it, the others are walked; a walked commit applies
/// the pseudo-merges it completes.
pub fn reach_wants(
    graph: &mut Graph<'_, rgit_odb::ObjectDatabase>,
    index: &BitmapIndex,
    pos: &mut Positions<'_>,
    tips: &[(ObjectId, ObjectKind)],
    stats: &mut WantStats,
) -> Result<Bitmap, BuildError> {
    let mut result = Bitmap::new();
    let merges = index.pseudo_merges();
    let mut pseudo = Pseudo {
        merges,
        by_commit: HashMap::new(),
        applied: vec![false; merges.len()],
        roots: Bitmap::new(),
    };
    for (i, m) in merges.iter().enumerate() {
        for b in m.commits.ones() {
            pseudo.by_commit.entry(b).or_default().push(i);
        }
    }
    if !merges.is_empty() {
        for (id, _) in tips {
            if let Some(b) = index.position(id) {
                pseudo.roots.set(b);
            }
        }
        loop {
            let mut any = false;
            for (i, m) in merges.iter().enumerate() {
                if !pseudo.applied[i] && pseudo.satisfied(i, &result) {
                    pseudo.applied[i] = true;
                    result.or(&m.merge);
                    stats.satisfied += 1;
                    any = true;
                }
            }
            if !any {
                break;
            }
            stats.cascades += 1;
        }
    }
    for tip in tips {
        let bit = pos.bit(&tip.0, tip.1);
        if result.get(bit) {
            continue;
        }
        let mut hits = 0;
        let mut stored = |id: &ObjectId| {
            let b = index.commit_bitmap(id).ok().flatten();
            if b.is_some() {
                hits += 1;
            }
            b
        };
        let mut bit_of = |id: &ObjectId, kind: ObjectKind| Some(pos.bit(id, kind));
        let mut fill_stats = WantStats::default();
        let mut on_commit = |b: usize, bm: &mut Bitmap| {
            pseudo.apply_for(b, bm, &mut fill_stats);
        };
        graph.fill_with(
            std::slice::from_ref(tip),
            &mut result,
            &mut stored,
            &mut bit_of,
            &mut on_commit,
        )?;
        stats.hits += hits;
        stats.satisfied += fill_stats.satisfied;
    }
    Ok(result)
}

/// The objects reachable from `wants` and not from `haves`, found with
/// the reachability bitmap of the repository, in the order git lists them
/// (commits, trees, blobs and tags of the bitmapped objects by bit, then
/// the others in the order a walk finds them). Exact, unlike a walk that
/// only marks the trees of the boundary as uninteresting. `None` when
/// there is no usable bitmap or the traversal fails.
pub fn walk(
    odb: &ObjectDatabase,
    hash: HashKind,
    wants: &[ObjectId],
    haves: &[ObjectId],
    env: &Env<'_>,
) -> Option<Vec<ObjectId>> {
    let index = open(odb.packs()?.set(), env)?;
    walk_in(&index, odb, hash, wants, haves)
}

/// [`walk`] with the bitmap already open.
pub fn walk_in(
    index: &BitmapIndex,
    odb: &ObjectDatabase,
    hash: HashKind,
    wants: &[ObjectId],
    haves: &[ObjectId],
) -> Option<Vec<ObjectId>> {
    let kind_of = |id: &ObjectId| odb.header(id).ok().flatten().map(|h| (*id, h.kind));
    let wants: Vec<(ObjectId, ObjectKind)> = wants.iter().map(kind_of).collect::<Option<_>>()?;
    let haves: Vec<(ObjectId, ObjectKind)> = haves.iter().map(kind_of).collect::<Option<_>>()?;
    let mut graph = Graph::new(odb, hash);
    let mut pos = Positions {
        index,
        ext: Vec::new(),
        ext_pos: HashMap::new(),
    };
    if haves.iter().any(|(id, _)| index.position(id).is_none()) {
        return None;
    }
    let mut stats = WantStats::default();
    let mut result = reach_wants(&mut graph, index, &mut pos, &wants, &mut stats).ok()?;
    if !haves.is_empty() {
        let h = reach(&mut graph, index, &mut pos, &haves).ok()?;
        result.and_not(&h);
    }
    let reached = result.clone();
    let n = index.num_objects();
    let mut out = Vec::new();
    for k in [
        ObjectKind::Commit,
        ObjectKind::Tree,
        ObjectKind::Blob,
        ObjectKind::Tag,
    ] {
        let mut t = index.type_bitmap(k).clone();
        t.and(&result);
        out.extend(t.ones().map(|bit| index.id_at(bit)));
    }
    let commits: Vec<ObjectId> = wants
        .iter()
        .filter(|w| w.1 == ObjectKind::Commit)
        .map(|w| w.0)
        .collect();
    let pending: Vec<(ObjectId, ObjectKind)> = wants
        .iter()
        .filter(|w| w.1 != ObjectKind::Commit)
        .copied()
        .collect();
    let order = ext_order(&mut graph, &pos, &reached, &commits, &pending);
    let mut listed = vec![false; pos.ext.len()];
    for i in order.into_iter().chain(0..pos.ext.len()) {
        if std::mem::replace(&mut listed[i], true) {
            continue;
        }
        if result.get(n + i) {
            out.push(pos.ext[i].0);
        }
    }
    Some(out)
}

/// The objects [`walk`] finds, as listed objects ready to be packed, taken
/// from the bitmap alone: their types come from the type bitmaps and
/// their name hashes from the hash cache, so that no commit or tree has
/// to be read. `None` (use a walk) when the bitmap cannot answer by
/// itself: there is none, it has no hash cache (the delta search would
/// lose its path hints), a tip or an object found is outside of it, or
/// the traversal fails.
pub fn list(
    index: &BitmapIndex,
    odb: &ObjectDatabase,
    hash: HashKind,
    wants: &[ObjectId],
    haves: &[ObjectId],
) -> Option<Vec<rgit_pack::write::ListedObject>> {
    use rgit_pack::write::ListedObject;
    if !index.has_hash_cache() || wants.is_empty() {
        return None;
    }
    let kind_of = |id: &ObjectId| odb.header(id).ok().flatten().map(|h| (*id, h.kind));
    let wants: Vec<(ObjectId, ObjectKind)> = wants.iter().map(kind_of).collect::<Option<_>>()?;
    let haves: Vec<(ObjectId, ObjectKind)> = haves.iter().map(kind_of).collect::<Option<_>>()?;
    if wants
        .iter()
        .chain(&haves)
        .any(|(id, _)| index.position(id).is_none())
    {
        return None;
    }
    let mut graph = Graph::new(odb, hash);
    let mut pos = Positions {
        index,
        ext: Vec::new(),
        ext_pos: HashMap::new(),
    };
    let mut stats = WantStats::default();
    let mut result = reach_wants(&mut graph, index, &mut pos, &wants, &mut stats).ok()?;
    if !haves.is_empty() {
        let h = reach(&mut graph, index, &mut pos, &haves).ok()?;
        result.and_not(&h);
    }
    if !pos.ext.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for k in [
        ObjectKind::Commit,
        ObjectKind::Tree,
        ObjectKind::Blob,
        ObjectKind::Tag,
    ] {
        let mut t = index.type_bitmap(k).clone();
        t.and(&result);
        let named = matches!(k, ObjectKind::Tree | ObjectKind::Blob);
        out.extend(t.ones().map(|bit| {
            let mut o = ListedObject::new(index.id_at(bit), k);
            if named {
                o.name_hash = index.name_hash(bit).unwrap_or(0);
            }
            o
        }));
    }
    Some(out)
}

/// Mark in `seen` what is reachable from `start` outside the bitmap.
pub fn mark(
    graph: &mut Graph<'_, rgit_odb::ObjectDatabase>,
    pos: &mut Positions<'_>,
    reached: &Bitmap,
    seen: &mut Bitmap,
    start: (ObjectId, ObjectKind),
) {
    let n = pos.index.num_objects();
    let mut stack = vec![start];
    while let Some((id, kind)) = stack.pop() {
        let b = pos.bit(&id, kind);
        if b < n || seen.get(b) || !reached.get(b) {
            continue;
        }
        seen.set(b);
        stack.extend(graph.links(&id, kind).unwrap_or_default());
    }
}

/// The objects outside the bitmap in the order git's walk finds them:
/// the commits by date, then the trees and blobs named on the command
/// line, then the trees of the commits, each tree before what it holds.
/// Indexes into `pos.ext`; objects that cannot be read are left to the
/// caller.
pub fn ext_order(
    graph: &mut Graph<'_, rgit_odb::ObjectDatabase>,
    pos: &Positions<'_>,
    reached: &Bitmap,
    commits: &[ObjectId],
    pending: &[(ObjectId, ObjectKind)],
) -> Vec<usize> {
    let n = pos.index.num_objects();
    let ext = |id: &ObjectId| pos.ext_pos.get(id).map(|b| *b - n);
    let mut done = vec![false; pos.ext.len()];
    let mut order = Vec::new();
    let mut queue = std::collections::BinaryHeap::new();
    let mut seq = 0u64;
    let mut push = |queue: &mut std::collections::BinaryHeap<_>,
                    graph: &Graph<'_, rgit_odb::ObjectDatabase>,
                    id: ObjectId| {
        let date = graph_date(&id, pos, graph);
        queue.push((date, std::cmp::Reverse(seq), id));
        seq += 1;
    };
    for c in commits {
        push(&mut queue, graph, *c);
    }
    let mut walked = Vec::new();
    while let Some((_, _, id)) = queue.pop() {
        let Some(i) = ext(&id) else { continue };
        if !reached.get(n + i) || std::mem::replace(&mut done[i], true) {
            continue;
        }
        order.push(i);
        walked.push(id);
        for p in graph.parents(&id).unwrap_or_default() {
            if ext(&p).is_some_and(|j| !done[j]) {
                push(&mut queue, graph, p);
            }
        }
    }
    let mut roots: Vec<(ObjectId, ObjectKind)> = pending.to_vec();
    for c in &walked {
        if let Ok(t) = graph.commit_tree(c) {
            roots.push((t, ObjectKind::Tree));
        }
    }
    for root in roots {
        let mut stack = vec![root];
        while let Some((id, kind)) = stack.pop() {
            let Some(i) = ext(&id) else { continue };
            if !reached.get(n + i) || std::mem::replace(&mut done[i], true) {
                continue;
            }
            order.push(i);
            let links = graph.links(&id, kind).unwrap_or_default();
            stack.extend(links.into_iter().rev());
        }
    }
    order
}

/// The committer date of an object outside the bitmap (0 if unknown).
fn graph_date(
    id: &ObjectId,
    pos: &Positions<'_>,
    graph: &Graph<'_, rgit_odb::ObjectDatabase>,
) -> i64 {
    if pos.index.position(id).is_some() {
        return 0;
    }
    graph.commit_date(id).unwrap_or(0)
}

/// With a reachability bitmap the reader's objects are known beyond the
/// edge of the walk: a stored delta against any object reachable from a
/// bitmapped excluded commit can be sent as it is in a thin pack. Those
/// bases join `bases`.
pub fn thin_bases(
    odb: &ObjectDatabase,
    haves: &[ObjectId],
    listed: &[rgit_pack::write::ListedObject],
    bases: &mut Vec<rgit_pack::write::ListedObject>,
    env: &Env<'_>,
) {
    let Some(store) = odb.packs() else { return };
    let Some(index) = open(store.set(), env) else {
        return;
    };
    thin_bases_in(&index, haves, listed, bases);
}

/// [`thin_bases`] with the bitmap already open.
pub fn thin_bases_in(
    index: &BitmapIndex,
    haves: &[ObjectId],
    listed: &[rgit_pack::write::ListedObject],
    bases: &mut Vec<rgit_pack::write::ListedObject>,
) {
    use rgit_pack::write::ListedObject;
    let mut have = Bitmap::new();
    for id in haves {
        if let Ok(Some(b)) = index.commit_bitmap(id) {
            have.or(&b);
        }
    }
    if have.is_empty() {
        return;
    }
    let wanted: HashSet<ObjectId> = listed.iter().map(|o| o.id).collect();
    let mut known: HashSet<ObjectId> = bases.iter().map(|o| o.id).collect();
    for o in listed {
        let Some((pack, offset)) = index.position(&o.id).and_then(|bit| index.location(bit)) else {
            continue;
        };
        let Ok(Some(base)) = pack.delta_base(offset) else {
            continue;
        };
        if wanted.contains(&base) || known.contains(&base) {
            continue;
        }
        if index.position(&base).is_some_and(|bit| have.get(bit)) {
            known.insert(base);
            bases.push(ListedObject::new(base, o.kind));
        }
    }
}
