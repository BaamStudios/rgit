// SPDX-License-Identifier: MIT

//! Post-processing of an edit script: sliding groups of changed lines.
//!
//! A run of changed lines can often be moved up or down without changing the
//! meaning of the diff (if the line before the run equals the last line of the
//! run, the run can move up by one, and symmetrically down). Moving runs can
//! also join them with neighbouring runs. Each run is first moved as far up
//! and then as far down as possible (joining neighbours on the way), and is
//! then placed:
//!
//! * next to a change on the other side if such a position exists, so that a
//!   deletion and an insertion appear together, otherwise
//! * at the position chosen by the indent heuristic (if enabled), otherwise
//! * at the lowest position.
//!
//! With the histogram algorithm (git 2.54 and later) a group that was
//! moved and comes to rest next to a group of the other side is diffed
//! again together with that group if both have lines in common: moving
//! can join or shift groups so that a deletion and an insertion that
//! belong together share lines, which the algorithm itself would not have
//! produced. The sub-diff is Myers, with the group of the side being slid
//! as the old side; its result is kept as it is.

use crate::indent;

struct Side<'a> {
    ids: &'a [u32],
    lines: &'a [&'a [u8]],
    changed: &'a mut [bool],
}

/// A group of changed lines `[start, end)` on one side; empty groups sit
/// between two unchanged lines.
#[derive(Clone, Copy, Debug)]
struct Group {
    start: usize,
    end: usize,
}

impl Group {
    fn first(changed: &[bool]) -> Group {
        let mut end = 0;
        while end < changed.len() && changed[end] {
            end += 1;
        }
        Group { start: 0, end }
    }

    /// Moves to the next group; returns false at the end.
    fn next(&mut self, changed: &[bool]) -> bool {
        if self.end >= changed.len() {
            return false;
        }
        self.start = self.end + 1;
        self.end = self.start;
        while self.end < changed.len() && changed[self.end] {
            self.end += 1;
        }
        true
    }

    /// Moves to the previous group; returns false at the start.
    fn prev(&mut self, changed: &[bool]) -> bool {
        if self.start == 0 {
            return false;
        }
        self.end = self.start - 1;
        self.start = self.end;
        while self.start > 0 && changed[self.start - 1] {
            self.start -= 1;
        }
        true
    }
}

impl Side<'_> {
    /// Shifts `g` down by one line if possible, joining a following group.
    fn slide_down(&mut self, g: &mut Group) -> bool {
        if g.end < self.ids.len() && self.ids[g.start] == self.ids[g.end] {
            self.changed[g.start] = false;
            self.changed[g.end] = true;
            g.start += 1;
            g.end += 1;
            while g.end < self.ids.len() && self.changed[g.end] {
                g.end += 1;
            }
            true
        } else {
            false
        }
    }

    /// Shifts `g` up by one line if possible, joining a preceding group.
    fn slide_up(&mut self, g: &mut Group) -> bool {
        if g.start > 0 && self.ids[g.start - 1] == self.ids[g.end - 1] {
            self.changed[g.start - 1] = true;
            self.changed[g.end - 1] = false;
            g.start -= 1;
            g.end -= 1;
            while g.start > 0 && self.changed[g.start - 1] {
                g.start -= 1;
            }
            true
        } else {
            false
        }
    }
}

/// A re-diff of two aligned groups: the line ids of the group on the side
/// being slid (`x`, the old side of the sub-diff) and of the other side;
/// returns which lines of each are changed.
pub(crate) type Rediff<'r> = &'r dyn Fn(&[u32], &[u32]) -> (Vec<bool>, Vec<bool>);

/// Slides the changed groups of `x` (with `y` being the other side).
fn compact_side(
    x_ids: &[u32],
    x_lines: &[&[u8]],
    x_changed: &mut [bool],
    y_ids: &[u32],
    y_changed: &mut [bool],
    heuristic: bool,
    rediff: Option<Rediff<'_>>,
) {
    let mut x = Side {
        ids: x_ids,
        lines: x_lines,
        changed: x_changed,
    };
    let mut g = Group::first(x.changed);
    let mut go = Group::first(y_changed);
    loop {
        if g.end > g.start {
            let first_end = g.end;
            let mut end_matching_other;
            let mut earliest_end;
            loop {
                let size = g.end - g.start;
                while x.slide_up(&mut g) {
                    let ok = go.prev(y_changed);
                    debug_assert!(ok);
                }
                earliest_end = g.end;
                end_matching_other = if go.end > go.start { Some(g.end) } else { None };
                while x.slide_down(&mut g) {
                    let ok = go.next(y_changed);
                    debug_assert!(ok);
                    if go.end > go.start {
                        end_matching_other = Some(g.end);
                    }
                }
                if g.end - g.start == size {
                    break;
                }
            }
            let target = if g.end == earliest_end {
                None
            } else if let Some(e) = end_matching_other {
                Some(e)
            } else if heuristic {
                Some(indent::best_end(x.lines, g.start, g.end, earliest_end))
            } else {
                None
            };
            if let Some(t) = target {
                while g.end > t {
                    let ok = x.slide_up(&mut g);
                    debug_assert!(ok);
                    let ok = go.prev(y_changed);
                    debug_assert!(ok);
                }
            }
            if let Some(redo) = rediff
                && g.end != first_end
                && go.end > go.start
            {
                let xi = &x.ids[g.start..g.end];
                let yi = &y_ids[go.start..go.end];
                if xi.iter().any(|id| yi.contains(id)) {
                    let (fx, fy) = redo(xi, yi);
                    if !(fx.iter().all(|&f| f) && fy.iter().all(|&f| f)) {
                        x.changed[g.start..g.end].copy_from_slice(&fx);
                        y_changed[go.start..go.end].copy_from_slice(&fy);
                    }
                }
            }
        }
        if !g.next(x.changed) {
            break;
        }
        let ok = go.next(y_changed);
        debug_assert!(ok);
    }
}

/// Slides changed groups on both sides (see the module documentation).
/// `rediff` is the sub-diff of the histogram algorithm: given the lines of
/// a group of the old side and of the other side, in the order of the side
/// being slid.
#[allow(clippy::too_many_arguments)]
pub(crate) fn compact(
    a_ids: &[u32],
    a_lines: &[&[u8]],
    ca: &mut [bool],
    b_ids: &[u32],
    b_lines: &[&[u8]],
    cb: &mut [bool],
    heuristic: bool,
    rediff: Option<Rediff<'_>>,
) {
    compact_side(a_ids, a_lines, ca, b_ids, cb, heuristic, rediff);
    compact_side(b_ids, b_lines, cb, a_ids, ca, heuristic, rediff);
}
