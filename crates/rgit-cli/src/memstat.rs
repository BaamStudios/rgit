// SPDX-License-Identifier: MIT
//! A measuring aid for memory work (feature `alloc-stats`, never in a
//! release build): a global allocator that counts the live bytes and
//! their peak, and `mark` calls that print the peak since the previous
//! mark. Without the feature `mark` does nothing.

#[cfg(feature = "alloc-stats")]
mod on {
    use std::alloc::{GlobalAlloc, Layout};
    use std::sync::atomic::{AtomicUsize, Ordering};

    static LIVE: AtomicUsize = AtomicUsize::new(0);
    static PEAK: AtomicUsize = AtomicUsize::new(0);

    pub struct Counting<A>(pub A);

    fn add(n: usize) {
        let now = LIVE.fetch_add(n, Ordering::Relaxed) + n;
        PEAK.fetch_max(now, Ordering::Relaxed);
    }

    // SAFETY: every call is forwarded to the inner allocator unchanged;
    // the counters are only statistics.
    unsafe impl<A: GlobalAlloc> GlobalAlloc for Counting<A> {
        unsafe fn alloc(&self, l: Layout) -> *mut u8 {
            add(l.size());
            unsafe { self.0.alloc(l) }
        }
        unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
            add(l.size());
            unsafe { self.0.alloc_zeroed(l) }
        }
        unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
            LIVE.fetch_sub(l.size(), Ordering::Relaxed);
            unsafe { self.0.dealloc(p, l) }
        }
        unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
            LIVE.fetch_sub(l.size(), Ordering::Relaxed);
            add(new);
            unsafe { self.0.realloc(p, l, new) }
        }
    }

    pub fn mark(label: &str) {
        let live = LIVE.load(Ordering::Relaxed);
        let peak = PEAK.swap(live, Ordering::Relaxed);
        let rss = std::fs::read_to_string("/proc/self/statm")
            .ok()
            .and_then(|s| s.split_whitespace().nth(1)?.parse::<usize>().ok())
            .unwrap_or(0);
        if std::env::var_os("RGIT_SMAPS").is_some() {
            if let Ok(t) = std::fs::read_to_string("/proc/self/smaps") {
                let mut rows: Vec<(usize, String)> = Vec::new();
                for l in t.lines() {
                    let first = l.split_whitespace().next().unwrap_or("");
                    if first.contains('-') && !first.ends_with(':') {
                        rows.push((0, l.chars().take(120).collect()));
                    } else if let Some(v) = l.strip_prefix("Rss:") {
                        let kb = v.trim().trim_end_matches(" kB").parse().unwrap_or(0);
                        if let Some(r) = rows.last_mut() {
                            r.0 = kb;
                        }
                    }
                }
                rows.sort_by(|a, b| b.0.cmp(&a.0));
                for (kb, l) in rows.iter().take(8) {
                    eprintln!("  {kb} kB {l}");
                }
            }
        }
        eprintln!(
            "mem {label}: live {:.1} MB, peak since last mark {:.1} MB, rss {:.1} MB",
            live as f64 / 1048576.0,
            peak as f64 / 1048576.0,
            rss as f64 * 4096.0 / 1048576.0
        );
    }
}

#[cfg(feature = "alloc-stats")]
pub use on::{Counting, mark};

/// Prints the live and peak heap bytes under `label` (feature
/// `alloc-stats`); otherwise nothing.
#[cfg(not(feature = "alloc-stats"))]
#[inline(always)]
pub fn mark(_label: &str) {}
