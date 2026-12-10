// SPDX-License-Identifier: MIT
//! The assignment solver of `range-diff`: the shortest augmenting path
//! algorithm of R. Jonker and A. Volgenant, "A shortest augmenting path
//! algorithm for dense and sparse linear assignment problems", Computing
//! 38 (1987), 325-340, <https://doi.org/10.1007/BF02278710>, written from
//! the description and pseudocode in the paper. A permissively licensed
//! (BSD-2-Clause) implementation of the same published method is
//! `lap` (<https://github.com/gatagat/lap>); no code was taken from it or
//! from anywhere else.
//!
//! The method works in four phases:
//!
//! 1. Column reduction: every column's dual value `v[j]` becomes the cost
//!    of its cheapest row, and the column is assigned to that row if the
//!    row is still free.
//! 2. Reduction transfer: a row that got exactly one column lowers that
//!    column's dual value by the reduced cost of its second best column.
//! 3. Augmenting row reduction (two rounds): a free row takes its best
//!    column, evicting the previous owner, and lowers that column's dual
//!    value by the gap between its best and second best reduced cost.
//! 4. Augmentation: each remaining free row is assigned along a shortest
//!    alternating path (a Dijkstra-like search on reduced costs), and the
//!    dual values are updated so the reduced costs stay non-negative.
//!
//! `git range-diff` pairs commits with this method too, but its result is
//! not always the cheapest assignment, and which of several equally cheap
//! ones it picks depends on the order in which the phases look at rows and
//! columns. What `range-diff` has to reproduce was determined from the
//! output of the `git` binary on thousands of generated series with many
//! equal costs (`tests/range_diff_ties.rs`):
//!
//! * the columns are the left commits (then one dummy per right commit),
//!   the rows the right commits (then one dummy per left commit), that is
//!   the cost matrix is read transposed;
//! * the column reduction goes from the last column to the first and the
//!   first cheapest row wins; reduction transfer and the two rounds of
//!   augmenting row reduction follow the paper, with a column that ties
//!   the best one taking the place of the second best only when it is
//!   strictly cheaper than the best at the time it is looked at;
//! * in the augmentation, a search step whose first set of cheapest
//!   columns already contains a free column ends the path not at that
//!   column but at the last column the scan looked at, unless that
//!   column's reduced cost involves a forbidden pairing. The result is then
//!   sometimes a worse assignment than the cheapest one; that is what git
//!   returns, and `range-diff` has to as well.
//!
//! Known gap: in roughly one of a thousand generated tie-heavy series
//! (matrices of size 4 to 10 with several free rows during augmenting row
//! reduction) git still picks another pairing than this model.

/// Reduced costs from this value on involve a forbidden pairing (see
/// `range_diff::FORBIDDEN`).
const FORBIDDEN_FLOOR: i64 = 1 << 39;

/// Solves the square assignment problem for `cost` (`n * n` entries, row
/// `i` at `cost[i * n..]`). Every row `i` is a column of the solver and
/// every column `j` a row of it (see the module documentation); the result
/// is, for each `i`, the `j` it was assigned to, or `None` when the
/// quirks of the method left it without.
///
/// The scans over `col[up..]` keep the bounds they started with while
/// `up` grows, as in the paper; rows and columns are indices into
/// several arrays at once.
#[allow(clippy::mut_range_bound, clippy::needless_range_loop)]
pub fn assign(n: usize, cost: &[i64]) -> Vec<Option<usize>> {
    assert_eq!(cost.len(), n * n);
    if n == 0 {
        return Vec::new();
    }
    if n == 1 {
        return vec![Some(0)];
    }
    // `c(col, row)`; columns are the rows of the matrix as laid out.
    let c = |col: usize, row: usize| cost[col * n + row];
    // `col2row[j]`: the row of column `j` (-1: none); `row2col[i]`: the
    // column of row `i` (-1: none; below -1: taken twice in the column
    // reduction, as `-2 - column`).
    let mut col2row: Vec<i64> = vec![-1; n];
    let mut row2col: Vec<i64> = vec![-1; n];
    let mut v = vec![0i64; n];

    // Column reduction, last column first: every column goes to its
    // cheapest row (the first one on ties) unless that row has one.
    for j in (0..n).rev() {
        let mut i1 = 0;
        for i in 1..n {
            if c(j, i1) > c(j, i) {
                i1 = i;
            }
        }
        v[j] = c(j, i1);
        if row2col[i1] == -1 {
            row2col[i1] = j as i64;
            col2row[j] = i1 as i64;
        } else {
            if row2col[i1] >= 0 {
                row2col[i1] = -2 - row2col[i1];
            }
            col2row[j] = -1;
        }
    }

    // Reduction transfer: rows with exactly one column pass the slack to
    // their second best column on to the price of their column.
    let mut free: Vec<usize> = Vec::with_capacity(n);
    for i in 0..n {
        let j1 = row2col[i];
        if j1 == -1 {
            free.push(i);
        } else if j1 < -1 {
            row2col[i] = -2 - j1;
        } else {
            let j1 = j1 as usize;
            let mut min = i64::MAX;
            for j in 0..n {
                if j != j1 && c(j, i) - v[j] < min {
                    min = c(j, i) - v[j];
                }
            }
            v[j1] -= min;
        }
    }

    // Augmenting row reduction, two rounds.
    for _ in 0..2 {
        let mut queue = std::mem::take(&mut free);
        let mut k = 0;
        while k < queue.len() {
            let i = queue[k];
            k += 1;
            let mut u1 = c(0, i) - v[0];
            let mut j1 = 0usize;
            let mut u2 = i64::MAX;
            let mut j2 = 0usize;
            for j in 1..n {
                let h = c(j, i) - v[j];
                if h < u2 {
                    if h > u1 {
                        u2 = h;
                        j2 = j;
                    } else {
                        u2 = u1;
                        u1 = h;
                        j2 = j1;
                        j1 = j;
                    }
                }
            }
            let mut i0 = col2row[j1];
            if u1 < u2 {
                v[j1] -= u2 - u1;
            } else if i0 >= 0 {
                j1 = j2;
                i0 = col2row[j1];
            }
            if i0 >= 0 {
                if u1 < u2 {
                    // The displaced row is reduced right away.
                    k -= 1;
                    queue[k] = i0 as usize;
                } else {
                    free.push(i0 as usize);
                }
            }
            row2col[i] = j1 as i64;
            col2row[j1] = i as i64;
        }
    }

    // Augmentation: a shortest path from every free row to a free column.
    let mut d = vec![0i64; n];
    let mut pred = vec![0usize; n];
    let mut col: Vec<usize> = (0..n).collect();
    for &free_row in &free {
        for j in 0..n {
            d[j] = c(j, free_row) - v[j];
            pred[j] = free_row;
            col[j] = j;
        }
        // `col[..low]`: done; `col[low..up]`: at the current minimum,
        // still to scan; `col[up..]`: the others.
        let mut low = 0;
        let mut up = 0;
        let mut last = 0;
        let mut min = 0i64;
        // The column the scan looked at last.
        let mut seen = n - 1;
        let end = 'search: loop {
            if up == low {
                last = low;
                min = d[col[up]];
                up += 1;
                for k in up..n {
                    let j = col[k];
                    seen = j;
                    let h = d[j];
                    if h <= min {
                        if h < min {
                            up = low;
                            min = h;
                        }
                        col[k] = col[up];
                        col[up] = j;
                        up += 1;
                    }
                }
                for q in low..up {
                    if col2row[col[q]] < 0 {
                        break 'search if d[seen] >= FORBIDDEN_FLOOR {
                            col[q]
                        } else {
                            seen
                        };
                    }
                }
            }
            let j1 = col[low];
            low += 1;
            let Ok(i) = usize::try_from(col2row[j1]) else {
                break 'search j1;
            };
            let u1 = c(j1, i) - v[j1] - min;
            for k in up..n {
                let j = col[k];
                seen = j;
                let h = c(j, i) - v[j] - u1;
                if h < d[j] {
                    d[j] = h;
                    pred[j] = i;
                    if h == min {
                        if col2row[j] < 0 {
                            break 'search j;
                        }
                        col[k] = col[up];
                        col[up] = j;
                        up += 1;
                    }
                }
            }
        };
        // Update the prices of the finished columns.
        for &j in &col[..last] {
            v[j] += d[j] - min;
        }
        // Flip the path.
        let mut j = end;
        for _ in 0..=n {
            let i = pred[j];
            col2row[j] = i as i64;
            let next = row2col[i];
            row2col[i] = j as i64;
            if i == free_row {
                break;
            }
            match usize::try_from(next) {
                Ok(next) => j = next,
                Err(_) => break,
            }
        }
    }
    col2row
        .into_iter()
        .map(|r| usize::try_from(r).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::assign;

    #[test]
    fn small_sizes() {
        assert_eq!(assign(0, &[]), Vec::<Option<usize>>::new());
        assert_eq!(assign(1, &[5]), vec![Some(0)]);
    }

    #[test]
    fn cheap_diagonal() {
        let cost = [0, 9, 9, 9, 0, 9, 9, 9, 0];
        assert_eq!(assign(3, &cost), vec![Some(0), Some(1), Some(2)]);
    }

    /// Matrices from the output of `git range-diff` on generated series
    /// (2 left and 2 right commits, then 3 left and 1 right commit, cost
    /// matrices in the layout of `range_diff::pair`), for which git's
    /// result is not the cheapest assignment. Left commits are the first
    /// rows, a result of 2 or more is a dummy column.
    #[test]
    fn git_result_is_not_always_the_cheapest() {
        // Pairing both left commits costs 35 here; git pairs only the
        // second left commit with the second right one.
        let cost = [
            17, 18, 19, 19, //
            17, 18, 19, 19, //
            16, 0, 0, 0, //
            16, 0, 0, 0,
        ];
        let x = assign(4, &cost);
        assert_eq!(x[0].filter(|&j| j < 2), None);
        assert_eq!(x[1], Some(1));
        // Pairing the second left commit costs 71, pairing none 97; git
        // pairs none.
        let cost = [
            29, 30, 30, 30, //
            25, 27, 27, 27, //
            19, 16, 16, 16, //
            24, 0, 0, 0,
        ];
        let x = assign(4, &cost);
        assert!(x[..3].iter().all(|j| j.is_none_or(|j| j >= 1)));
    }
}
