// SPDX-License-Identifier: MIT
//! Progress meters as git shows them on standard error.
//!
//! Behaviour observed from git 2.56.1 and its test suite (t0500):
//!
//! * `Title: N` counts, `Title:  PP% (N/T)` with a total; the line is
//!   rewritten in place with `\r` and finished with `, done.` and a newline.
//! * With a total the line is redrawn whenever the percentage changes;
//!   otherwise (and for unchanged percentages) at most once a second.
//! * A line that got shorter is padded with spaces to cover the old one.
//! * When `Title: <counters>` would not fit the terminal width, the title is
//!   written on a line of its own and the counters follow on the next lines,
//!   indented by two spaces.
//! * Byte counts and a throughput averaged over the last eight samples can
//!   be appended (`, 1.17 MiB | 400.00 KiB/s`).
//! * Delayed meters (`GIT_PROGRESS_DELAY`, default two seconds, see
//!   [`Meters::delay`]) only appear
//!   for operations that take that long.
//! * trace2: each meter is a `progress` region labelled with its title; the
//!   total and the byte count are logged as `total_objects`/`total_bytes`.
//!
//! A meter writes its lines to the [`Sink`] of the [`Meters`] it is
//! started with; the command line hands in one that prints on standard
//! error, with the terminal width and `GIT_PROGRESS_DELAY`. The
//! callbacks a library passes to its long operations instead (progress,
//! messages, cancellation) are in [`callback`].

pub mod callback;
pub mod messages;

use std::time::Instant;

use callback::Sink;

use rgit_trace::trace2;

/// Seconds to nanoseconds.
const NS: u64 = 1_000_000_000;
/// Samples the throughput is averaged over.
const TP_SAMPLES: usize = 8;

/// Where progress meters are drawn: the receiver of their text, the
/// terminal width for line breaking and the delay of delayed meters.
///
/// The meters write their lines as [`Level::Partial`](callback::Level)
/// messages (with the `\r` that redraws a line and the final line feed) to
/// the [`Sink`]; the command line hands in one that prints on standard
/// error. A hidden meter ([`Meters::hidden`], the default) draws nothing
/// but still writes its trace2 region.
///
/// ```
/// use std::sync::{Arc, Mutex};
/// use rgit_progress::callback::{Level, Messages, Sink};
/// use rgit_progress::{Meters, Progress};
///
/// #[derive(Default)]
/// struct Screen(Mutex<String>);
/// impl Messages for Screen {
///     fn message(&self, _: Level, text: &str) {
///         self.0.lock().unwrap().push_str(text);
///     }
/// }
///
/// let screen = Arc::new(Screen::default());
/// let meters = Meters::new(Sink::new(screen.clone()), 80);
/// let mut p = Progress::start("Counting", 0, &meters);
/// p.set(3);
/// p.stop();
/// assert_eq!(*screen.0.lock().unwrap(), "Counting: 3, done.\n");
/// ```
#[derive(Debug, Clone)]
pub struct Meters {
    sink: Sink,
    columns: usize,
    delay: u64,
}

impl Default for Meters {
    fn default() -> Meters {
        Meters::hidden()
    }
}

impl Meters {
    /// Meters drawn to `sink`, broken into lines for a terminal `columns`
    /// wide, with delayed meters appearing after two seconds.
    #[must_use]
    pub fn new(sink: Sink, columns: usize) -> Meters {
        Meters {
            sink,
            columns,
            delay: 2,
        }
    }

    /// Meters that draw nothing (only trace2 sees them).
    #[must_use]
    pub const fn hidden() -> Meters {
        Meters {
            sink: Sink::discard(),
            columns: 80,
            delay: 2,
        }
    }

    /// Delayed meters ([`Progress::start_delayed`]) appear only after
    /// `seconds` (git's `GIT_PROGRESS_DELAY`).
    #[must_use]
    pub fn delay(mut self, seconds: u64) -> Meters {
        self.delay = seconds;
        self
    }

    /// Whether the meters are drawn at all.
    #[must_use]
    pub fn is_shown(&self) -> bool {
        !self.sink.is_discarded()
    }

    /// The receiver of the meters' text, for the lines an operation
    /// prints next to its meters (`Delta compression using up to N
    /// threads`).
    #[must_use]
    pub fn sink(&self) -> &Sink {
        &self.sink
    }

    /// These meters when `show`, else hidden ones.
    #[must_use]
    pub fn when(&self, show: bool) -> Meters {
        if show { self.clone() } else { Meters::hidden() }
    }
}

#[derive(Debug)]
enum Clock {
    Real(Instant),
    /// Time set by the caller (`test-tool progress`), in nanoseconds.
    Test(u64),
}

/// Transfer rate bookkeeping: the bytes so far, the last measuring point
/// and the recent intervals as (bytes, misecs).
#[derive(Debug, Default)]
struct Throughput {
    bytes: u64,
    mark_bytes: u64,
    mark_ns: u64,
    recent: std::collections::VecDeque<(u64, u64)>,
    display: String,
}

impl Throughput {
    /// KiB/s over the new interval and the remembered ones; the new one is
    /// remembered afterwards (at most [`TP_SAMPLES`]).
    fn sample(&mut self, interval: (u64, u64)) -> u64 {
        let (b, t) = self
            .recent
            .iter()
            .fold(interval, |(b, t), &(rb, rt)| (b + rb, t + rt));
        self.recent.push_back(interval);
        if self.recent.len() > TP_SAMPLES {
            self.recent.pop_front();
        }
        b / t.max(1)
    }
}

/// Nanoseconds to git's "misecs" (1/1024 s), as the meter computes rates.
fn misecs(ns: u64) -> u64 {
    ((u128::from(ns) * 4398) >> 32) as u64
}

/// One progress meter.
#[derive(Debug)]
pub struct Progress {
    title: String,
    total: u64,
    /// Where the meter is drawn (discarded: only the trace2 region is
    /// written).
    sink: Sink,
    last_value: Option<u64>,
    last_percent: Option<u64>,
    /// Earliest time (ns) a delayed meter may appear.
    delay_until: Option<u64>,
    /// A redraw is due (the once-a-second timer fired).
    update: bool,
    last_tick: u64,
    split: bool,
    last_len: usize,
    clock: Clock,
    start_ns: u64,
    throughput: Option<Throughput>,
    columns: usize,
    traced: bool,
    stopped: bool,
}

impl Progress {
    fn new(title: &str, total: u64, meters: &Meters, delayed: bool, clock: Clock) -> Progress {
        let traced = trace2::enabled();
        if traced {
            trace2::region_enter("progress", title, None, true);
        }
        let mut p = Progress {
            title: title.to_string(),
            total,
            sink: meters.sink.clone(),
            last_value: None,
            last_percent: None,
            delay_until: None,
            update: false,
            last_tick: 0,
            split: false,
            last_len: 0,
            clock,
            start_ns: 0,
            throughput: None,
            columns: meters.columns,
            traced,
            stopped: false,
        };
        p.start_ns = p.now();
        p.last_tick = p.start_ns;
        p.delay_until = delayed.then(|| p.start_ns + meters.delay * NS);
        p
    }

    /// A meter drawn at once to `meters` (`total` 0: no total).
    #[must_use]
    pub fn start(title: &str, total: u64, meters: &Meters) -> Progress {
        Progress::new(title, total, meters, false, Clock::Real(Instant::now()))
    }

    /// A meter that only appears after the delay of `meters`
    /// ([`Meters::delay`]).
    #[must_use]
    pub fn start_delayed(title: &str, total: u64, meters: &Meters) -> Progress {
        Progress::new(title, total, meters, true, Clock::Real(Instant::now()))
    }

    /// A meter on a clock set with [`Progress::set_test_time`] (for
    /// `test-tool progress`), starting at `now_ns`; no automatic redraws,
    /// no delay.
    #[must_use]
    pub fn start_for_test(title: &str, total: u64, now_ns: u64, meters: &Meters) -> Progress {
        Progress::new(title, total, meters, false, Clock::Test(now_ns))
    }

    /// Set the test clock (nanoseconds since the start).
    pub fn set_test_time(&mut self, ns: u64) {
        if let Clock::Test(t) = &mut self.clock {
            *t = ns;
        }
    }

    /// Ask for a redraw at the next update, as git's once-a-second timer
    /// does.
    pub fn request_update(&mut self) {
        self.update = true;
    }

    fn now(&self) -> u64 {
        match &self.clock {
            Clock::Real(start) => start.elapsed().as_nanos() as u64,
            Clock::Test(t) => *t,
        }
    }

    fn tick(&mut self) {
        if let Clock::Real(_) = self.clock {
            let now = self.now();
            if now.saturating_sub(self.last_tick) >= NS {
                self.last_tick = now;
                self.update = true;
            }
        }
    }

    /// `n` items are done.
    pub fn set(&mut self, n: u64) {
        self.tick();
        self.display(n, false);
    }

    /// One more item is done.
    pub fn inc(&mut self) {
        let n = self.last_value.unwrap_or(0) + 1;
        self.set(n);
    }

    /// The total changed (counted while running).
    pub fn set_total(&mut self, total: u64) {
        self.total = total;
    }

    /// `total` bytes were transferred so far.
    pub fn throughput(&mut self, total: u64) {
        let now = self.now();
        // The first report only sets the starting point.
        let tp = self.throughput.get_or_insert_with(|| Throughput {
            bytes: total,
            mark_bytes: total,
            mark_ns: now,
            ..Default::default()
        });
        tp.bytes = total;
        // Intervals shorter than half a second are merged into the next.
        let elapsed = misecs(now.saturating_sub(tp.mark_ns));
        if elapsed <= 512 {
            return;
        }
        let delta = total.saturating_sub(tp.mark_bytes);
        (tp.mark_bytes, tp.mark_ns) = (total, now);
        let rate = tp.sample((delta, elapsed));
        tp.display = format!(
            ", {} | {}",
            messages::bytes(total),
            messages::rate(rate * 1024)
        );
        self.tick();
        if self.update {
            if let Some(n) = self.last_value {
                self.display(n, false);
            }
        }
    }

    fn display(&mut self, n: u64, done: bool) {
        if !done {
            if let Some(until) = self.delay_until {
                if self.now() < until {
                    return;
                }
                self.delay_until = None;
                // A delayed meter appears with its current state.
                self.update = true;
            }
        }
        self.last_value = Some(n);
        let pct = n.saturating_mul(100).checked_div(self.total);
        if !done && !self.update && (pct.is_none() || self.last_percent == pct) {
            return;
        }
        self.last_percent = pct;
        let mut counters = self.counters(n);
        self.update = false;
        if self.sink.is_discarded() {
            return;
        }
        if let Some(tp) = &self.throughput {
            counters.push_str(&tp.display);
        }
        let eol = if done {
            format!("{}\n", messages::DONE)
        } else {
            "\r".to_string()
        };
        let pad = " ".repeat(self.last_len.saturating_sub(counters.len()));
        let title_len = self.title.chars().count();
        let line = if self.split {
            format!("  {counters}{pad}{eol}")
        } else if title_len + 2 + counters.len() > self.columns {
            self.split = true;
            let cover = " ".repeat(self.columns.saturating_sub(title_len + 1));
            format!("{}:{cover}\n  {counters}{eol}", self.title)
        } else {
            format!("{}: {counters}{pad}{eol}", self.title)
        };
        self.last_len = counters.len();
        self.sink.partial(&line);
    }

    /// Finish the meter: the last state with `, done.` (when anything was
    /// counted) and the trace2 summary.
    pub fn stop(mut self) {
        self.finish(None);
    }

    /// [`Progress::stop`] with a different final message (`, done.` is
    /// replaced by `, <msg>.`).
    pub fn stop_with(mut self, msg: &str) {
        self.finish(Some(msg));
    }

    fn finish(&mut self, msg: Option<&str>) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        if self.traced {
            trace2::data_int("progress", "total_objects", self.total as i64, true);
            if let Some(tp) = &self.throughput {
                trace2::data_int("progress", "total_bytes", tp.bytes as i64, true);
            }
            trace2::region_leave();
        }
        let Some(n) = self.last_value else {
            return;
        };
        let ms = misecs(self.now().saturating_sub(self.start_ns)).max(1);
        if let Some(tp) = &mut self.throughput {
            let rate = tp.bytes / ms;
            tp.display = format!(
                ", {} | {}",
                messages::bytes(tp.bytes),
                messages::rate(rate * 1024)
            );
        }
        match msg {
            None => self.display(n, true),
            Some(m) => self.display_final(n, m),
        }
    }

    /// `N`, or `PPP% (N/T)` with a total.
    fn counters(&self, n: u64) -> String {
        match n.saturating_mul(100).checked_div(self.total) {
            Some(pct) => format!("{pct:3}% ({n}/{})", self.total),
            None => n.to_string(),
        }
    }

    fn display_final(&mut self, n: u64, msg: &str) {
        let mut counters = self.counters(n);
        if self.sink.is_discarded() {
            return;
        }
        if let Some(tp) = &self.throughput {
            counters.push_str(&tp.display);
        }
        let pad = " ".repeat(self.last_len.saturating_sub(counters.len()));
        let line = if self.split {
            format!("  {counters}{pad}, {msg}.\n")
        } else {
            format!("{}: {counters}{pad}, {msg}.\n", self.title)
        };
        self.sink.partial(&line);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn misecs_conversion() {
        assert_eq!(misecs(NS), 1023);
        assert_eq!(misecs(3 * NS), 3071);
    }
}
