// SPDX-License-Identifier: MIT

//! Pseudo-merge bitmaps (`Documentation/gitpacking.adoc`, "Pseudo-merge
//! bitmaps"; the file format is in
//! `Documentation/technical/bitmap-format.adoc`).
//!
//! The grouping git uses was determined from the git binary (2.56):
//!
//! - Of the commits a group's references point at (only those in the
//!   bitmapped objects), those not newer than `stableThreshold` are
//!   stable: sorted by committer date, oldest first, and cut into
//!   pseudo-merges of `stableSize` commits.
//! - Those newer than that but not newer than `threshold`, and not
//!   selected for a bitmap of their own, are unstable: sorted the same
//!   way and cut into at most `maxMerges` ranges, the `n`-th (from 1)
//!   `round(C * n^-decay)` commits long, `C` chosen so that the sizes add
//!   up to the number of commits. A range shorter than 8 commits, and the
//!   last one, take all commits that are left. Of every range only the
//!   sampled commits are kept: with `sampleRate` `r` the commit at
//!   position `i` (counted over all unstable commits) is sampled when
//!   `floor(i * r)` differs from `floor((i - 1) * r)`, and always the first.
//! - Stable pseudo-merges come before the unstable ones of a group; groups
//!   (and their capture-group subgroups) keep their order.

use std::collections::{HashMap, HashSet};

use rgit_hash::ObjectId;

use super::Bitmap;

/// A range of unstable commits shorter than this takes all the rest.
const MIN_UNSTABLE_SIZE: usize = 8;

/// One `bitmapPseudoMerge.<name>` group with the commits its pattern
/// matched.
#[derive(Debug, Clone)]
pub struct Group {
    /// `decay` (default 1).
    pub decay: f64,
    /// `sampleRate` (default 1).
    pub sample_rate: f64,
    /// `threshold` as a timestamp (default one week ago).
    pub threshold: u64,
    /// `maxMerges` (default 64).
    pub max_merges: usize,
    /// `stableThreshold` as a timestamp (default one month ago; 0 for
    /// `never`).
    pub stable_threshold: u64,
    /// `stableSize` (default 512).
    pub stable_size: usize,
    /// The commits of each subgroup (one per distinct capture-group
    /// value), in the order the references were found.
    pub subgroups: Vec<Vec<ObjectId>>,
}

/// The pseudo-merges to write: the configured groups, and the commit sets
/// of the pseudo-merges in the bitmap being replaced (their bitmaps are
/// reused when a new pseudo-merge has the same commits).
#[derive(Debug, Clone, Default)]
pub struct Input {
    /// The configured groups.
    pub groups: Vec<Group>,
    /// The commits of the existing pseudo-merges.
    pub previous: Vec<Vec<ObjectId>>,
}

/// The order git visits the keys of a string map in, which is the order
/// of its subgroups (one per distinct value of the capture groups of a
/// `bitmapPseudoMerge.<name>.pattern`): the keys are hashed with 32-bit
/// FNV-1 into a table of buckets (64 at first, four times as many once
/// more than four fifths are in use), new keys go to the front of their
/// bucket, a bigger table is filled from the old buckets in order, and the
/// buckets are visited from the first. Returns indexes into `keys`, which
/// are in insertion order.
pub fn string_map_order(keys: &[String]) -> Vec<usize> {
    fn fnv1(s: &str) -> u32 {
        let mut h: u32 = 0x811c_9dc5;
        for b in s.bytes() {
            h = h.wrapping_mul(0x0100_0193) ^ u32::from(b);
        }
        h
    }
    let mut size = 64usize;
    let mut table: Vec<Vec<usize>> = vec![Vec::new(); size];
    for (i, k) in keys.iter().enumerate() {
        table[fnv1(k) as usize & (size - 1)].insert(0, i);
        if i + 1 > size * 80 / 100 {
            let bigger = size << 2;
            let mut next: Vec<Vec<usize>> = vec![Vec::new(); bigger];
            for e in table.iter().flatten() {
                next[fnv1(&keys[*e]) as usize & (bigger - 1)].insert(0, *e);
            }
            table = next;
            size = bigger;
        }
    }
    table.into_iter().flatten().collect()
}

/// The pseudo-merges of `input`, each a list of commits. `in_bitmap`
/// tells the commits of the bitmapped objects, `selected` those that get a
/// bitmap of their own, `date` the committer date.
pub fn group_commits(
    input: &Input,
    in_bitmap: &dyn Fn(&ObjectId) -> bool,
    selected: &HashSet<ObjectId>,
    date: &mut dyn FnMut(&ObjectId) -> i64,
) -> Vec<Vec<ObjectId>> {
    let mut out = Vec::new();
    for g in &input.groups {
        for sub in &g.subgroups {
            let mut stable: Vec<(i64, ObjectId)> = Vec::new();
            let mut unstable: Vec<(i64, ObjectId)> = Vec::new();
            for c in sub {
                // A commit several references point at counts once per
                // reference.
                if !in_bitmap(c) {
                    continue;
                }
                let d = date(c);
                if not_newer(d, g.stable_threshold) {
                    stable.push((d, *c));
                } else if not_newer(d, g.threshold) && !selected.contains(c) {
                    unstable.push((d, *c));
                }
            }
            stable.sort_by_key(|e| e.0);
            unstable.sort_by_key(|e| e.0);
            for chunk in stable.chunks(g.stable_size.max(1)) {
                out.push(chunk.iter().map(|e| e.1).collect());
            }
            for range in unstable_ranges(unstable.len(), g.max_merges, g.decay) {
                let picked: Vec<ObjectId> = range
                    .filter(|&i| sampled(i, g.sample_rate))
                    .map(|i| unstable[i].1)
                    .collect();
                if !picked.is_empty() {
                    out.push(picked);
                }
            }
        }
    }
    out
}

/// Whether the date `d` is not after `threshold`.
fn not_newer(d: i64, threshold: u64) -> bool {
    i128::from(d) <= i128::from(threshold)
}

/// Whether the unstable commit at position `i` is sampled at `rate`.
fn sampled(i: usize, rate: f64) -> bool {
    i == 0 || (i as f64 * rate).floor() != ((i - 1) as f64 * rate).floor()
}

/// The ranges `n` unstable commits are cut into.
fn unstable_ranges(n: usize, max_merges: usize, decay: f64) -> Vec<std::ops::Range<usize>> {
    let mut out = Vec::new();
    if n == 0 || max_merges == 0 {
        return out;
    }
    let weight = |k: usize| (k as f64).powf(-decay);
    let total: f64 = (1..=max_merges).map(weight).sum();
    let scale = n as f64 / total;
    let mut start = 0;
    for k in 1..=max_merges {
        if start >= n {
            break;
        }
        let left = n - start;
        let mut size = (scale * weight(k)).round() as usize;
        if k == max_merges || size < MIN_UNSTABLE_SIZE {
            size = left;
        }
        let size = size.min(left);
        out.push(start..start + size);
        start += size;
    }
    out
}

/// The serialized pseudo-merge section for `merges` (commit and object
/// bitmaps), whose first byte is at file offset `at`.
///
/// The lookup table has an entry per commit and pseudo-merge listing it,
/// again for every time the pseudo-merge lists the commit (`occurrences`
/// of each merge, the bits of its commits as they were listed).
pub fn serialize(merges: &[(Bitmap, Bitmap, Vec<usize>)], at: usize) -> Vec<u8> {
    let mut out = Vec::new();
    let mut offsets = Vec::with_capacity(merges.len());
    for (commits, objects, _) in merges {
        offsets.push((at + out.len()) as u64);
        commits.encode_full(&mut out);
        objects.encode_full(&mut out);
    }
    // Commit bit -> the pseudo-merges listing it, by bit.
    let mut by_commit: std::collections::BTreeMap<usize, Vec<usize>> = Default::default();
    for (i, (_, _, occurrences)) in merges.iter().enumerate() {
        for b in occurrences {
            by_commit.entry(*b).or_default().push(i);
        }
    }
    let lookup_off = out.len();
    let lookup_len = by_commit.len() * 12;
    let mut extended: Vec<u8> = Vec::new();
    let ext_at = at + lookup_off + lookup_len;
    let mut lookup = Vec::with_capacity(lookup_len);
    for (bit, list) in &by_commit {
        lookup.extend_from_slice(&(*bit as u32).to_be_bytes());
        if let [one] = list.as_slice() {
            lookup.extend_from_slice(&offsets[*one].to_be_bytes());
        } else {
            let off = (ext_at + extended.len()) as u64 | (1u64 << 63);
            lookup.extend_from_slice(&off.to_be_bytes());
            extended.extend_from_slice(&(list.len() as u32).to_be_bytes());
            for i in list {
                extended.extend_from_slice(&offsets[*i].to_be_bytes());
            }
        }
    }
    out.extend_from_slice(&lookup);
    out.extend_from_slice(&extended);
    for o in &offsets {
        out.extend_from_slice(&o.to_be_bytes());
    }
    out.extend_from_slice(&(merges.len() as u32).to_be_bytes());
    out.extend_from_slice(&(by_commit.len() as u32).to_be_bytes());
    out.extend_from_slice(&(lookup_off as u64).to_be_bytes());
    let size = (out.len() + 8) as u64;
    out.extend_from_slice(&size.to_be_bytes());
    out
}

/// How many of `merges` have the commits of one of the `previous`
/// pseudo-merges.
pub fn count_reused(merges: &[Vec<ObjectId>], previous: &[Vec<ObjectId>]) -> usize {
    let old: Vec<HashSet<&ObjectId>> = previous.iter().map(|p| p.iter().collect()).collect();
    let mut by_len: HashMap<usize, Vec<usize>> = HashMap::new();
    for (i, s) in old.iter().enumerate() {
        by_len.entry(s.len()).or_default().push(i);
    }
    merges
        .iter()
        .filter(|m| {
            let set: HashSet<&ObjectId> = m.iter().collect();
            by_len
                .get(&set.len())
                .is_some_and(|c| c.iter().any(|&i| old[i] == set))
        })
        .count()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sizes(n: usize, max: usize, decay: f64) -> Vec<usize> {
        unstable_ranges(n, max, decay)
            .into_iter()
            .map(|r| r.len())
            .collect()
    }

    #[test]
    fn decayed_sizes() {
        // Observed with git 2.56.
        assert_eq!(sizes(403, 8, 1.0), [148, 74, 49, 37, 30, 25, 21, 19]);
        assert_eq!(sizes(193, 64, 1.0), [41, 20, 14, 10, 8, 100]);
        assert_eq!(sizes(193, 12, 1.0), [62, 31, 21, 16, 12, 10, 9, 8, 24]);
        assert_eq!(sizes(193, 5, 0.0), [39, 39, 39, 39, 37]);
        assert_eq!(sizes(193, 5, 2.0), [132, 33, 15, 8, 5]);
        assert_eq!(sizes(193, 6, 3.0), [162, 20, 11]);
        assert_eq!(sizes(193, 40, 0.0), [193]);
    }

    #[test]
    fn string_map_order_follows_the_hash_buckets() {
        // Observed with git 2.56: refs/heads/b12, b24, b36, b48, b60.
        let keys: Vec<String> = ["12", "24", "36", "48", "60"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(string_map_order(&keys), [3, 0, 1, 2, 4]);
        assert_eq!(string_map_order(&[]), Vec::<usize>::new());
    }

    #[test]
    fn sampling() {
        let n = (0..405).filter(|&i| sampled(i, 0.5)).count();
        assert_eq!(n, 203);
        let n = (0..404).filter(|&i| sampled(i, 0.25)).count();
        assert_eq!(n, 101);
    }
}
