// SPDX-License-Identifier: MIT
//! Minimum-cost assignment for `range-diff`, after the shortest augmenting
//! path method of R. Jonker and A. Volgenant, "A shortest augmenting path
//! algorithm for dense and sparse linear assignment problems", Computing
//! 38 (1987), 325-340, <https://doi.org/10.1007/BF02278710>, written from
//! the description in the paper. A permissively licensed (BSD-2-Clause)
//! implementation of the same published method is `lap`
//! (<https://github.com/gatagat/lap>); no code was taken from it or from
//! anywhere else.
//!
//! The solver keeps one dual price per column and works in four steps:
//!
//! 1. every column is priced at its cheapest entry and given to the first
//!    row holding that entry, scanning the columns from the last to the
//!    first;
//! 2. a row that got exactly one column lowers that column's price by its
//!    slack to the second best column;
//! 3. free rows take their best column in two rounds, evicting the
//!    previous owner and lowering the price by the gap to the second best;
//! 4. each row still free gets a shortest alternating path, searched like
//!    Dijkstra on the reduced costs, and the prices of the columns left
//!    behind are adjusted.
//!
//! Several assignments can be equally cheap and `range-diff` has to pick
//! the one git picks. What decides it is, besides the order in which the
//! steps scan rows and columns, that in step 3 the later of two equally
//! good columns is the best one, and that the search of step 4 takes the
//! lowest column index among the nearest columns, preferring a free
//! column. Both were fixed by observing git (see the generated-series
//! test), together with the caller handing over the transposed matrix.

/// A reduced cost no real entry reaches.
const NONE: i64 = i64::MAX;

/// The best and second best reduced cost of one row, with their columns.
struct BestTwo {
    first: (i64, usize),
    second: (i64, usize),
}

impl BestTwo {
    /// Scans the reduced costs; of equal costs the later column is better.
    fn of(reduced: impl Iterator<Item = i64>) -> BestTwo {
        let mut best = BestTwo {
            first: (NONE, 0),
            second: (NONE, 0),
        };
        for (col, cost) in reduced.enumerate() {
            if col == 0 {
                best.first = (cost, 0);
            } else if cost < best.second.0 {
                if cost > best.first.0 {
                    best.second = (cost, col);
                } else {
                    best.second = best.first;
                    best.first = (cost, col);
                }
            }
        }
        best
    }

    fn gap(&self) -> i64 {
        self.second.0 - self.first.0
    }
}

struct Solver<'a> {
    n: usize,
    cost: &'a [i64],
    /// Price of every column.
    price: Vec<i64>,
    /// The column of every row.
    col_of: Vec<Option<usize>>,
    /// The row of every column.
    row_of: Vec<Option<usize>>,
}

impl Solver<'_> {
    fn cost(&self, row: usize, col: usize) -> i64 {
        self.cost[row * self.n + col]
    }

    fn reduced(&self, row: usize, col: usize) -> i64 {
        self.cost(row, col) - self.price[col]
    }

    fn give(&mut self, row: usize, col: usize) {
        self.col_of[row] = Some(col);
        self.row_of[col] = Some(row);
    }

    /// Step 1 and 2. Returns the rows without a column.
    fn reduce_columns(&mut self) -> Vec<usize> {
        let n = self.n;
        let mut shared = vec![false; n];
        for col in (0..n).rev() {
            let (row, cheapest) = (0..n)
                .map(|row| (row, self.cost(row, col)))
                .fold((0, NONE), |best, e| if e.1 < best.1 { e } else { best });
            self.price[col] = cheapest;
            if self.col_of[row].is_none() {
                self.give(row, col);
            } else {
                shared[row] = true;
            }
        }
        let mut free = Vec::new();
        for (row, &twice) in shared.iter().enumerate() {
            match self.col_of[row] {
                None => free.push(row),
                Some(_) if twice => {}
                Some(own) => {
                    let slack = (0..n)
                        .filter(|&col| col != own)
                        .map(|col| self.reduced(row, col))
                        .min()
                        .unwrap_or(NONE);
                    self.price[own] -= slack;
                }
            }
        }
        free
    }

    /// Step 3, one round. Returns the rows that are still free.
    fn reduce_rows(&mut self, free: Vec<usize>) -> Vec<usize> {
        let mut queue: std::collections::VecDeque<usize> = free.into();
        let mut left = Vec::new();
        while let Some(row) = queue.pop_front() {
            let best = BestTwo::of((0..self.n).map(|col| self.reduced(row, col)));
            let mut col = best.first.1;
            let mut owner = self.row_of[col];
            let strict = best.first.0 < best.second.0;
            if strict {
                self.price[col] -= best.gap();
            } else if owner.is_some() {
                col = best.second.1;
                owner = self.row_of[col];
            }
            self.give(row, col);
            if let Some(owner) = owner {
                self.col_of[owner] = None;
                if strict {
                    queue.push_front(owner);
                } else {
                    left.push(owner);
                }
            }
        }
        left
    }

    /// Step 4 for one row: a shortest path to a free column, then the
    /// assignment is flipped along it.
    fn augment(&mut self, start: usize) {
        let n = self.n;
        let mut dist: Vec<i64> = (0..n).map(|col| self.reduced(start, col)).collect();
        let mut via = vec![start; n];
        let mut open: Vec<usize> = (0..n).collect();
        let mut closed: Vec<usize> = Vec::new();
        let (end, reach) = loop {
            let reach = open
                .iter()
                .map(|&col| dist[col])
                .min()
                .expect("open columns");
            let nearest = open.iter().copied().filter(|&col| dist[col] == reach);
            let pick = nearest
                .clone()
                .find(|&col| self.row_of[col].is_none())
                .or_else(|| nearest.min());
            let col = pick.expect("a nearest column");
            open.retain(|&other| other != col);
            closed.push(col);
            let Some(row) = self.row_of[col] else {
                break (col, reach);
            };
            let slack = self.reduced(row, col) - reach;
            for &other in &open {
                let through = self.reduced(row, other) - slack;
                if through < dist[other] {
                    dist[other] = through;
                    via[other] = row;
                }
            }
        };
        for &col in &closed[..closed.len() - 1] {
            self.price[col] += dist[col] - reach;
        }
        let mut col = end;
        loop {
            let row = via[col];
            let previous = self.col_of[row];
            self.give(row, col);
            if row == start {
                break;
            }
            col = previous.expect("rows on the path are assigned");
        }
    }
}

/// Solves the square assignment problem for `cost` (`n * n` entries, row
/// `i` at `cost[i * n..]`). Returns the column of every row.
pub fn assign(n: usize, cost: &[i64]) -> Vec<usize> {
    assert_eq!(cost.len(), n * n);
    if n <= 1 {
        return vec![0; n];
    }
    let mut solver = Solver {
        n,
        cost,
        price: vec![0; n],
        col_of: vec![None; n],
        row_of: vec![None; n],
    };
    let mut free = solver.reduce_columns();
    for _ in 0..2 {
        free = solver.reduce_rows(free);
    }
    for row in free {
        solver.augment(row);
    }
    solver
        .col_of
        .into_iter()
        .map(|col| col.expect("every row is assigned"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::assign;

    fn total(n: usize, cost: &[i64], x: &[usize]) -> i64 {
        (0..n).map(|i| cost[i * n + x[i]]).sum()
    }

    fn brute(n: usize, cost: &[i64]) -> i64 {
        fn go(i: usize, n: usize, cost: &[i64], used: &mut Vec<bool>) -> i64 {
            if i == n {
                return 0;
            }
            let mut best = i64::MAX;
            for j in 0..n {
                if !used[j] {
                    used[j] = true;
                    let r = go(i + 1, n, cost, used);
                    used[j] = false;
                    best = best.min(r.saturating_add(cost[i * n + j]));
                }
            }
            best
        }
        go(0, n, cost, &mut vec![false; n])
    }

    /// Reference: the O(n^3) Hungarian method with potentials.
    fn hungarian(n: usize, cost: &[i64]) -> i64 {
        let inf = i64::MAX / 4;
        let mut u = vec![0i64; n + 1];
        let mut v = vec![0i64; n + 1];
        let mut p = vec![0usize; n + 1];
        let mut way = vec![0usize; n + 1];
        for i in 1..=n {
            p[0] = i;
            let mut j0 = 0;
            let mut minv = vec![inf; n + 1];
            let mut used = vec![false; n + 1];
            loop {
                used[j0] = true;
                let i0 = p[j0];
                let mut delta = inf;
                let mut j1 = 0;
                for j in 1..=n {
                    if !used[j] {
                        let cur = cost[(i0 - 1) * n + j - 1] - u[i0] - v[j];
                        if cur < minv[j] {
                            minv[j] = cur;
                            way[j] = j0;
                        }
                        if minv[j] < delta {
                            delta = minv[j];
                            j1 = j;
                        }
                    }
                }
                for j in 0..=n {
                    if used[j] {
                        u[p[j]] += delta;
                        v[j] -= delta;
                    } else {
                        minv[j] -= delta;
                    }
                }
                j0 = j1;
                if p[j0] == 0 {
                    break;
                }
            }
            loop {
                let j1 = way[j0];
                p[j0] = p[j1];
                j0 = j1;
                if j0 == 0 {
                    break;
                }
            }
        }
        (1..=n).map(|j| cost[(p[j] - 1) * n + j - 1]).sum()
    }

    #[test]
    fn finds_minimum_large() {
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        let mut next = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % m) as i64
        };
        for n in [7, 10, 20, 50, 120] {
            for _ in 0..40 {
                let range = 1 + next(5) as u64;
                let cost: Vec<i64> = (0..n * n).map(|_| next(range)).collect();
                let x = assign(n, &cost);
                let mut seen = vec![false; n];
                for &j in &x {
                    assert!(!seen[j]);
                    seen[j] = true;
                }
                assert_eq!(total(n, &cost, &x), hungarian(n, &cost), "n={n}");
            }
        }
    }

    #[test]
    fn finds_minimum() {
        // A small deterministic generator.
        let mut seed: u64 = 0x2545_f491_4f6c_dd1d;
        let mut next = |m: u64| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % m) as i64
        };
        for n in 1..=6 {
            for _ in 0..300 {
                let range = 1 + next(20) as u64;
                let cost: Vec<i64> = (0..n * n).map(|_| next(range)).collect();
                let x = assign(n, &cost);
                let mut seen = vec![false; n];
                for &j in &x {
                    assert!(!seen[j]);
                    seen[j] = true;
                }
                assert_eq!(total(n, &cost, &x), brute(n, &cost), "{cost:?}");
            }
        }
    }
}
