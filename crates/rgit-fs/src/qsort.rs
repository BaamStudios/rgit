// SPDX-License-Identifier: MIT
// Ported from Apple libc (FreeBSD) `stdlib/FreeBSD/qsort.c` and
// `stdlib/FreeBSD/heapsort.c`, BSD-3-Clause, Copyright (c) 1991, 1992, 1993
// The Regents of the University of California; notice in
// THIRD-PARTY-NOTICES.md.
//! The order of the C library's `qsort` for elements that compare equal.
//!
//! git sorts several tables with the system `qsort` and comparison
//! functions that are not a total order (commits of the same date, refs
//! of the same kind and date). Which of the equal elements comes first is
//! then decided by the C library:
//!
//! * glibc's `qsort` is a merge sort (stable) whenever the temporary
//!   buffer fits, which it does for git's tables: Rust's stable
//!   [`slice::sort_by`] gives the same order.
//! * macOS (and FreeBSD) use the quicksort of Bentley and McIlroy,
//!   "Engineering a Sort Function" (1993), which is not stable.
//!   [`bsd_qsort_by`] follows Apple's libc version of it step by step:
//!   insertion sort below 8 elements, the median of three (of nine above
//!   40 elements) moved to the front, the three-way partition that parks
//!   equal elements at both ends and swaps them into the middle, the
//!   switch to an insertion sort (abandoned after `1 + n / 4` swaps) when
//!   a partition pass swapped nothing, the recursion into the smaller part
//!   and the heapsort once the depth reaches `2 * floor(log2 n)`.
//!
//! [`system_qsort_by`] picks the one of the platform rgit runs on, so a
//! call site that stands for a `qsort` call in git gives git's order.

use std::cmp::Ordering;

/// Sort `v` like the system `qsort` of the platform: Apple's quicksort on
/// macOS, a stable sort elsewhere (glibc's merge sort).
pub fn system_qsort_by<T, F>(v: &mut [T], cmp: F)
where
    F: FnMut(&T, &T) -> Ordering,
{
    if cfg!(target_os = "macos") {
        bsd_qsort_by(v, cmp);
    } else {
        v.sort_by(cmp);
    }
}

/// Sort `v` in the order Apple's (FreeBSD's) `qsort` leaves it in, also
/// for elements that compare equal.
pub fn bsd_qsort_by<T, F>(v: &mut [T], mut cmp: F)
where
    F: FnMut(&T, &T) -> Ordering,
{
    let n = v.len();
    if n < 2 {
        return;
    }
    // Sort a permutation and apply it at the end: the swaps of the C code
    // become swaps of indices, the heapsort's copies copies of indices.
    let mut perm: Vec<usize> = (0..n).collect();
    {
        let mut s = Sorter {
            p: &mut perm,
            cmp: |a: usize, b: usize| cmp(&v[a], &v[b]),
        };
        s.qsort(0, n, depth(n));
    }
    apply_permutation(v, &mut perm);
}

/// `2 * (flsl(n) - 1)`: the recursion depth after which Apple's `qsort`
/// falls back to heapsort.
fn depth(n: usize) -> i64 {
    2 * (i64::from(usize::BITS - n.leading_zeros()) - 1)
}

/// Put the element `perm[i]` at position `i` for every `i`.
fn apply_permutation<T>(v: &mut [T], perm: &mut [usize]) {
    for i in 0..perm.len() {
        if perm[i] == usize::MAX {
            continue;
        }
        let mut j = i;
        loop {
            let k = perm[j];
            perm[j] = usize::MAX;
            if k == i {
                break;
            }
            v.swap(j, k);
            j = k;
        }
    }
}

struct Sorter<'a, C: FnMut(usize, usize) -> Ordering> {
    /// The permutation being sorted (indices into the caller's slice).
    p: &'a mut [usize],
    cmp: C,
}

impl<C: FnMut(usize, usize) -> Ordering> Sorter<'_, C> {
    /// Compare the elements at positions `x` and `y`.
    fn at(&mut self, x: usize, y: usize) -> Ordering {
        (self.cmp)(self.p[x], self.p[y])
    }

    fn med3(&mut self, a: usize, b: usize, c: usize) -> usize {
        if self.at(a, b) == Ordering::Less {
            if self.at(b, c) == Ordering::Less {
                b
            } else if self.at(a, c) == Ordering::Less {
                c
            } else {
                a
            }
        } else if self.at(b, c) == Ordering::Greater {
            b
        } else if self.at(a, c) == Ordering::Less {
            a
        } else {
            c
        }
    }

    /// Swap the `n` elements at `a` with the `n` elements at `b`.
    fn vecswap(&mut self, a: usize, b: usize, n: usize) {
        for i in 0..n {
            self.p.swap(a + i, b + i);
        }
    }

    /// Insertion sort of `n` elements at `a`; gives up (returns false)
    /// after more than `limit` swaps unless `limit` is 0.
    fn isort(&mut self, a: usize, n: usize, limit: usize) -> bool {
        let mut swaps = 0;
        for m in a + 1..a + n {
            let mut l = m;
            while l > a && self.at(l - 1, l) == Ordering::Greater {
                self.p.swap(l, l - 1);
                swaps += 1;
                if limit != 0 && swaps > limit {
                    return false;
                }
                l -= 1;
            }
        }
        true
    }

    fn qsort(&mut self, mut a: usize, mut n: usize, mut depth_limit: i64) {
        loop {
            let mut swapped = false;
            let over = depth_limit <= 0;
            depth_limit -= 1;
            if over {
                self.heapsort(a, n);
                return;
            }
            if n <= 7 {
                self.isort(a, n, 0);
                return;
            }
            // The pseudomedian: of 3 samples, of 9 above 40 elements.
            let mut pl = a;
            let mut pm = a + n / 2;
            let mut pn = a + n - 1;
            if n > 40 {
                let d = n / 8;
                pl = self.med3(pl, pl + d, pl + 2 * d);
                pm = self.med3(pm - d, pm, pm + d);
                pn = self.med3(pn - 2 * d, pn - d, pn);
            }
            let pm = self.med3(pl, pm, pn);
            self.p.swap(a, pm);
            // Positions as signed numbers: `pc` and `pd` may end one
            // below `pb`.
            let (mut pa, mut pb) = (a as isize + 1, a as isize + 1);
            let (mut pc, mut pd) = (a as isize + n as isize - 1, a as isize + n as isize - 1);
            loop {
                while pb <= pc {
                    let r = self.at(pb as usize, a);
                    if r == Ordering::Greater {
                        break;
                    }
                    if r == Ordering::Equal {
                        swapped = true;
                        self.p.swap(pa as usize, pb as usize);
                        pa += 1;
                    }
                    pb += 1;
                }
                while pb <= pc {
                    let r = self.at(pc as usize, a);
                    if r == Ordering::Less {
                        break;
                    }
                    if r == Ordering::Equal {
                        swapped = true;
                        self.p.swap(pc as usize, pd as usize);
                        pd -= 1;
                    }
                    pc -= 1;
                }
                if pb > pc {
                    break;
                }
                self.p.swap(pb as usize, pc as usize);
                swapped = true;
                pb += 1;
                pc -= 1;
            }
            let ai = a as isize;
            let pn = ai + n as isize;
            let d1 = (pa - ai).min(pb - pa);
            self.vecswap(a, (pb - d1) as usize, d1 as usize);
            let d1 = (pd - pc).min(pn - pd - 1);
            self.vecswap(pb as usize, (pn - d1) as usize, d1 as usize);

            if !swapped && self.isort(a, n, 1 + n / 4) {
                return;
            }

            let d1 = (pb - pa) as usize;
            let d2 = (pd - pc) as usize;
            let pn = pn as usize;
            if d1 <= d2 {
                // Recurse into the left part, iterate on the right one.
                if d1 > 1 {
                    self.qsort(a, d1, depth_limit);
                }
                if d2 > 1 {
                    a = pn - d2;
                    n = d2;
                    continue;
                }
            } else {
                // Recurse into the right part, iterate on the left one.
                if d2 > 1 {
                    self.qsort(pn - d2, d2, depth_limit);
                }
                if d1 > 1 {
                    n = d1;
                    continue;
                }
            }
            return;
        }
    }

    /// The BSD `heapsort` of the `n` elements at `a` (numbered from 1).
    fn heapsort(&mut self, a: usize, n: usize) {
        if n <= 1 {
            return;
        }
        // Element `i` (1-based) is at `a + i - 1`.
        let at = |i: usize| a + i - 1;
        let mut nmemb = n;
        for l in (1..=nmemb / 2).rev() {
            let mut par = l;
            loop {
                let mut child = par * 2;
                if child > nmemb {
                    break;
                }
                if child < nmemb && self.at(at(child), at(child + 1)) == Ordering::Less {
                    child += 1;
                }
                if self.at(at(child), at(par)) != Ordering::Greater {
                    break;
                }
                self.p.swap(at(par), at(child));
                par = child;
            }
        }
        while nmemb > 1 {
            let k = self.p[at(nmemb)];
            self.p[at(nmemb)] = self.p[at(1)];
            nmemb -= 1;
            let mut par = 1;
            loop {
                let mut child = par * 2;
                if child > nmemb {
                    break;
                }
                if child < nmemb && self.at(at(child), at(child + 1)) == Ordering::Less {
                    child += 1;
                }
                self.p[at(par)] = self.p[at(child)];
                par = child;
            }
            loop {
                let child = par;
                par = child / 2;
                if child == 1 || (self.cmp)(k, self.p[at(par)]) == Ordering::Less {
                    self.p[at(child)] = k;
                    break;
                }
                self.p[at(child)] = self.p[at(par)];
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sort `(key, tag)` pairs by key only and return the tags.
    fn tags(keys: &[u32]) -> Vec<usize> {
        let mut v: Vec<(u32, usize)> = keys.iter().copied().zip(0..).collect();
        bsd_qsort_by(&mut v, |a, b| a.0.cmp(&b.0));
        v.into_iter().map(|e| e.1).collect()
    }

    #[test]
    fn sorts() {
        let mut state = 7u64;
        for n in 0..300 {
            let mut v: Vec<u64> = (0..n)
                .map(|_| {
                    state = state
                        .wrapping_mul(6_364_136_223_846_793_005)
                        .wrapping_add(1);
                    (state >> 33) % 17
                })
                .collect();
            let mut want = v.clone();
            want.sort_unstable();
            bsd_qsort_by(&mut v, u64::cmp);
            assert_eq!(v, want);
        }
    }

    fn keys(n: usize) -> Vec<u32> {
        (0..n as u32).map(|i| (i * 7 + i / 3) % 5).collect()
    }

    fn heap_tags(keys: &[u32]) -> Vec<usize> {
        let mut perm: Vec<usize> = (0..keys.len()).collect();
        Sorter {
            p: &mut perm,
            cmp: |a: usize, b: usize| keys[a].cmp(&keys[b]),
        }
        .heapsort(0, keys.len());
        perm
    }

    /// Outputs of Apple libc's `qsort` and `heapsort` (built from its
    /// published sources) for the same input.
    #[test]
    fn matches_apple_libc() {
        assert_eq!(
            tags(&keys(45)),
            [
                30, 28, 11, 26, 13, 0, 15, 43, 41, 9, 20, 22, 24, 7, 39, 5, 37, 35, 44, 1, 3, 14,
                16, 18, 29, 31, 33, 27, 10, 38, 8, 40, 12, 23, 25, 42, 21, 19, 17, 4, 32, 2, 34,
                36, 6
            ]
        );
        assert_eq!(
            tags(&keys(20)),
            [
                11, 13, 15, 0, 9, 7, 5, 14, 16, 3, 18, 1, 10, 8, 12, 6, 4, 17, 2, 19
            ]
        );
        assert_eq!(
            heap_tags(&keys(45)),
            [
                28, 15, 26, 13, 43, 11, 30, 41, 0, 9, 37, 24, 5, 22, 20, 35, 39, 7, 14, 29, 16, 33,
                18, 44, 3, 31, 1, 27, 25, 12, 23, 10, 42, 40, 38, 8, 6, 2, 21, 19, 4, 36, 17, 34,
                32
            ]
        );
        assert_eq!(
            heap_tags(&keys(20)),
            [
                13, 11, 15, 0, 7, 9, 5, 3, 1, 16, 18, 14, 12, 10, 8, 6, 2, 19, 4, 17
            ]
        );
    }

    #[test]
    fn small_inputs_are_stable() {
        // Insertion sort up to 7 elements.
        assert_eq!(tags(&[1, 0, 1, 0, 1, 0, 1]), [1, 3, 5, 0, 2, 4, 6]);
    }

    #[test]
    fn all_equal_swaps_first_and_last() {
        // The pseudomedian of equal elements is the last one; it is moved
        // to the front and the partition leaves everything else alone.
        let mut want: Vec<usize> = (0..300).collect();
        want.swap(0, 299);
        assert_eq!(tags(&[5; 300]), want);
        let mut want: Vec<usize> = (0..8).collect();
        want.swap(0, 7);
        assert_eq!(tags(&[5; 8]), want);
    }
}
