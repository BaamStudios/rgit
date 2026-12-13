// SPDX-License-Identifier: MIT
//! `git repack --geometric=<factor>` (git-repack(1)): the packs that break
//! a geometric progression of object counts are rolled up into one, shared
//! by `rgit repack` and the facade.
//!
//! ```
//! // 3 + 3 objects outgrow nothing: the two small packs are rolled up.
//! assert_eq!(rgit_porcelain::maintenance::geometric::geometric_split(&[3, 3, 12, 24], 2), 2);
//! ```

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use rgit_hash::ObjectId;

use super::store;
use crate::Error;

/// `--geometric=<factor>`.
#[derive(Debug, Clone, Default)]
pub struct Geometric {
    /// The factor of the progression.
    pub factor: u64,
    /// `-l`: packs of alternates do not take part.
    pub local: bool,
    /// Objects of kept packs are packed too.
    pub pack_kept: bool,
    /// `-d`: delete the rolled-up local packs.
    pub delete: bool,
    /// The object directories of the alternates (their packs take part
    /// unless [`Geometric::local`]).
    pub alternates: Vec<PathBuf>,
    /// `--max-pack-size` (`pack.packSizeLimit`).
    pub size_limit: Option<u64>,
    /// Packs (`.pack` names) that do not take part although local: those
    /// of the incremental MIDX layers that stay as they are. Their objects
    /// stay where they are.
    pub fixed: HashSet<String>,
    /// The MIDX is rewritten layer by layer afterwards
    /// (`--write-midx=incremental`): deleting packs leaves it alone.
    pub keep_midx: bool,
}

/// What [`Geometric::run`] did.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GeometricOutcome {
    /// The preferred pack of a multi-pack index: the largest local pack
    /// left of the progression, else the pack rolled up.
    pub preferred: Option<String>,
    /// The `.idx` names of the rolled-up local packs (not in a new
    /// multi-pack index).
    pub redundant: Vec<String>,
    /// Whether a pack was written (else git says "Nothing new to pack.").
    pub wrote: bool,
}

impl Geometric {
    /// Roll up the packs that break the geometric progression (by object
    /// count; promisor packs form their own) and the loose objects into
    /// a new pack. `rescue` are reachable objects only cruft packs have.
    ///
    /// # Errors
    /// An object that cannot be read or a pack that cannot be written.
    pub fn run(
        &self,
        odb: &rgit_odb::ObjectDatabase,
        pack_dir: &Path,
        objects_dir: &Path,
        keep_names: &[String],
        opts: &store::PackOptions,
        rescue: &[ObjectId],
    ) -> Result<GeometricOutcome, Error> {
        let kind = odb.hash_kind();
        let local_packs = store::local_packs(odb, keep_names);
        // The packs taking part, with whether they are local.
        let mut candidates: Vec<(std::sync::Arc<rgit_pack::Pack>, bool)> = local_packs
            .iter()
            .filter(|p| (self.pack_kept || !p.keep) && !p.pack.is_cruft())
            .filter(|p| !self.fixed.contains(&p.file_name))
            .map(|p| (p.pack.clone(), true))
            .collect();
        if !self.local {
            let local_names: HashSet<String> =
                local_packs.iter().map(|p| p.file_name.clone()).collect();
            for alt in &self.alternates {
                let set = rgit_pack::PackSet::open(alt.join("pack"), kind);
                for p in set.packs() {
                    let name = p
                        .path()
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    // The same pack in both places counts once.
                    if p.is_keep() || p.is_cruft() || local_names.contains(&name) {
                        continue;
                    }
                    candidates.push((p, false));
                }
            }
        }
        candidates.sort_by_key(|(p, _)| p.index().len());
        let file_name = |p: &rgit_pack::Pack| {
            p.path()
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        };
        let kept_names: HashSet<String> = local_packs
            .iter()
            .filter(|p| p.keep)
            .map(|p| p.file_name.clone())
            .collect();

        // Promisor packs form their own progression (and their roll-up is
        // a promisor pack again); loose objects join the other one.
        let mut groups = Vec::new();
        for promisor in [false, true] {
            let packs: Vec<(std::sync::Arc<rgit_pack::Pack>, bool)> = candidates
                .iter()
                .filter(|(p, _)| p.is_promisor() == promisor)
                .cloned()
                .collect();
            let counts: Vec<u64> = packs
                .iter()
                .map(|(p, _)| u64::from(p.index().len()))
                .collect();
            let split = geometric_split(&counts, self.factor);
            groups.push((promisor, packs, split));
        }
        let staying: Vec<&std::sync::Arc<rgit_pack::Pack>> = groups
            .iter()
            .flat_map(|(_, packs, split)| packs[*split..].iter().map(|(p, _)| p))
            .collect();
        // Objects of the packs that stay, and of kept packs, are left out.
        let excluded = |id: &ObjectId| {
            staying.iter().any(|p| p.contains(id))
                || (!self.pack_kept && local_packs.iter().any(|p| p.keep && p.pack.contains(id)))
                || local_packs
                    .iter()
                    .any(|p| self.fixed.contains(&p.file_name) && p.pack.contains(id))
        };

        let mut wrote = false;
        let mut removed = false;
        let mut rolled_up: Option<String> = None;
        let mut redundant: Vec<String> = Vec::new();
        for (promisor, packs, split) in &groups {
            let rolled = &packs[..*split];
            let mut ids: Vec<ObjectId> = Vec::new();
            let mut seen: HashSet<ObjectId> = HashSet::new();
            // `pack-objects --stdin-packs` takes the packs newest first.
            let mut in_order: Vec<std::sync::Arc<rgit_pack::Pack>> =
                rolled.iter().map(|(p, _)| p.clone()).collect();
            store::newest_first(&mut in_order);
            for p in &in_order {
                let index = p.index();
                let mut by_offset: Vec<(u64, u32)> = (0..index.len())
                    .filter_map(|pos| index.offset_at(pos).ok().map(|off| (off, pos)))
                    .collect();
                by_offset.sort_unstable();
                for (_, pos) in by_offset {
                    let id = index.id_at(pos);
                    if !excluded(&id) && seen.insert(id) {
                        ids.push(id);
                    }
                }
            }
            if !promisor {
                // Loose objects go in as well; a copy in a cruft pack does
                // not count as packed.
                let mut loose = store::loose_objects(objects_dir, kind);
                loose.sort_by_key(|a| a.0);
                for (id, _, _) in loose {
                    let packed = local_packs.iter().any(|p| {
                        !p.pack.is_cruft()
                            && p.pack.contains(&id)
                            && !rolled.iter().any(|(r, _)| r.contains(&id))
                    });
                    if !packed && !excluded(&id) && seen.insert(id) {
                        ids.push(id);
                    }
                }
                // Reachable objects only cruft packs have.
                for id in rescue {
                    if !excluded(id) && seen.insert(*id) {
                        ids.push(*id);
                    }
                }
            }
            let described = rgit_pack::write::describe(odb, kind, &ids)
                .map_err(|e| Error::fatal(e.to_string()))?;
            let mut described = described;
            super::reach::name_by_walk(odb, &mut described);
            let ordered = super::reach::git_pack_order(odb, &described);
            let opts =
                opts.with_source_packs(in_order.iter().map(|p| p.path().to_path_buf()).collect());
            let written = store::write_packs(odb, pack_dir, &ordered, &opts, self.size_limit)?;
            if written.is_empty() {
                continue;
            }
            wrote = true;
            let new_names: Vec<String> = written
                .iter()
                .map(|c| format!("pack-{}.pack", c.to_hex()))
                .collect();
            for new_name in &new_names {
                if !*promisor {
                    rolled_up.get_or_insert_with(|| new_name.clone());
                    // Rescued objects that make up a whole cruft pack give
                    // the same pack: it holds reachable objects now.
                    let mtimes = pack_dir.join(new_name).with_extension("mtimes");
                    if !rescue.is_empty() && mtimes.exists() {
                        let _ = std::fs::remove_file(&mtimes);
                    }
                }
                if *promisor {
                    let marker = pack_dir.join(new_name).with_extension("promisor");
                    if !marker.exists() {
                        let _ = std::fs::write(&marker, b"");
                    }
                }
            }
            // The rolled-up packs are redundant now: not in a MIDX, also
            // when they stay without -d.
            for (p, is_local) in rolled {
                let name = file_name(p);
                if *is_local && !new_names.contains(&name) {
                    redundant.push(
                        p.path()
                            .with_extension("idx")
                            .file_name()
                            .map(|n| n.to_string_lossy().into_owned())
                            .unwrap_or_default(),
                    );
                }
            }
            if self.delete {
                for (p, is_local) in rolled {
                    let name = file_name(p);
                    if !is_local || kept_names.contains(&name) || new_names.contains(&name) {
                        continue;
                    }
                    store::delete_pack(&p.path().with_extension(""));
                    removed = true;
                }
            }
        }
        if removed && !self.keep_midx {
            store::remove_multi_pack_index(pack_dir);
        }
        // The preferred pack of a MIDX: the largest local pack left of the
        // progression, else the pack rolled up.
        let preferred = groups
            .iter()
            .filter(|(promisor, _, _)| !promisor)
            .flat_map(|(_, packs, split)| packs[*split..].iter())
            .rfind(|(_, is_local)| *is_local)
            .map(|(p, _)| file_name(p))
            .or(rolled_up);
        Ok(GeometricOutcome {
            preferred,
            redundant,
            wrote,
        })
    }
}

/// How many of the packs (object counts in ascending order) to roll up so
/// that each remaining pack holds at least `factor` times the objects of
/// the next smaller one, and of all rolled-up ones together: the largest
/// packs that already form such a progression stay, and smaller ones are
/// added to the roll-up while it outgrows the next pack.
pub fn geometric_split(counts: &[u64], factor: u64) -> usize {
    let n = counts.len();
    let mut split = 0;
    for i in (1..n).rev() {
        if counts[i] < factor.saturating_mul(counts[i - 1]) {
            split = i;
            break;
        }
    }
    if split == 0 {
        return 0;
    }
    let mut sum: u64 = counts[..split].iter().sum();
    while split < n && counts[split] < factor.saturating_mul(sum) {
        sum += counts[split];
        split += 1;
    }
    split
}

#[cfg(test)]
mod tests {
    use super::geometric_split;

    #[test]
    fn split() {
        // Already a progression.
        assert_eq!(geometric_split(&[3, 6, 12], 2), 0);
        assert_eq!(geometric_split(&[], 2), 0);
        assert_eq!(geometric_split(&[5], 2), 0);
        // The two small packs are rolled up.
        assert_eq!(geometric_split(&[3, 3, 12, 24], 2), 2);
        // The roll-up (3 + 3) grows past the 7-object pack.
        assert_eq!(geometric_split(&[3, 3, 7, 27], 2), 3);
        assert_eq!(geometric_split(&[3, 3, 6], 2), 3);
        assert_eq!(geometric_split(&[1, 3, 3, 20, 40], 2), 3);
    }
}

/// What the `geometric-repack` maintenance task finds: whether packs need
/// merging and whether everything would end up in one pack.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Geometry {
    /// At least two packs would be rolled up.
    pub needs_merge: bool,
    /// Every pack would be (the task then writes a cruft pack instead).
    pub all_into_one: bool,
}

/// [`Geometry`] of `packs` with `factor`: packs without `.keep`, not
/// cruft and not promisor packs, by object count.
///
/// ```no_run
/// # fn demo(packs: &[rgit_porcelain::maintenance::store::LocalPack]) {
/// let g = rgit_porcelain::maintenance::geometric::geometry(packs, 2);
/// if g.needs_merge {
///     println!("roll up (all into one: {})", g.all_into_one);
/// }
/// # }
/// ```
#[must_use]
pub fn geometry(packs: &[store::LocalPack], factor: u64) -> Geometry {
    let mut counts: Vec<u64> = packs
        .iter()
        // Promisor packs are left out of the progression: a partial clone
        // with a few small lazily fetched packs needs no merge.
        .filter(|p| {
            let base = p.base();
            !p.keep
                && !base.with_extension("mtimes").exists()
                && !base.with_extension("promisor").exists()
        })
        .map(|p| u64::from(p.pack.index().len()))
        .collect();
    counts.sort_unstable();
    let mut split = 0;
    for i in (1..counts.len()).rev() {
        if counts[i - 1].saturating_mul(factor) > counts[i] {
            split = i;
            break;
        }
    }
    let mut total: u64 = counts[..split].iter().sum();
    let mut rolled = split;
    for &c in &counts[split..] {
        if c < total.saturating_mul(factor) {
            total += c;
            rolled += 1;
        } else {
            break;
        }
    }
    Geometry {
        needs_merge: rolled >= 2,
        all_into_one: rolled == counts.len(),
    }
}
