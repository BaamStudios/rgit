// SPDX-License-Identifier: MIT
//! Blobs read ahead of the checkout loop on a helper thread.
//!
//! Writing the files of a checkout stays sequential and in order (as in
//! git without `checkout.workers`); only reading and inflating the blobs,
//! which costs about as much as writing them, runs ahead on another
//! thread. The window of blobs held is bounded in count and bytes.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Condvar, Mutex};

use rgit_hash::ObjectId;
use rgit_object::ObjectKind;

use crate::objects::Objects;

/// Jobs a reader may run ahead of the consumer, at most.
const WINDOW: usize = 64;
/// Bytes of read blobs held, at most (the next job is always read).
const BUDGET: usize = 8 << 20;
/// Fewer blobs than this are read in the loop itself.
const MIN_JOBS: usize = 64;

/// Blobs read ahead, by job number.
pub(crate) struct ReadAhead {
    ids: Vec<Option<ObjectId>>,
    next: AtomicUsize,
    state: Mutex<State>,
    changed: Condvar,
}

#[derive(Default)]
struct State {
    /// Read blobs (`None`: not read here, the loop reads it itself).
    ready: HashMap<usize, Option<Vec<u8>>>,
    bytes: usize,
    /// Jobs below this were taken.
    consumed: usize,
    stop: bool,
}

impl ReadAhead {
    /// Read-ahead for the blobs `ids` (`None`: nothing to read for that
    /// job), when there are enough of them.
    pub(crate) fn new(ids: Vec<Option<ObjectId>>) -> Option<ReadAhead> {
        (ids.iter().flatten().count() >= MIN_JOBS).then(|| ReadAhead {
            ids,
            next: AtomicUsize::new(0),
            state: Mutex::new(State::default()),
            changed: Condvar::new(),
        })
    }

    /// The number of reader threads worth starting: one, which keeps up
    /// with the writing (more contend for the pack's caches and cost
    /// memory without being faster), none on a single CPU.
    pub(crate) fn threads() -> usize {
        usize::from(std::thread::available_parallelism().map_or(1, |n| n.get()) > 1)
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// One reader thread: reads jobs in turn until all are taken or the
    /// consumer stops. Big blobs (streamed by the loop) and objects that
    /// cannot be read are left to the loop.
    pub(crate) fn run(&self, odb: &(dyn Objects + Sync)) {
        loop {
            let job = self.next.fetch_add(1, Ordering::Relaxed);
            let Some(slot) = self.ids.get(job) else {
                return;
            };
            let Some(id) = slot else { continue };
            {
                let mut st = self.lock();
                while !st.stop
                    && job > st.consumed
                    && (job >= st.consumed + WINDOW || st.bytes > BUDGET)
                {
                    st = self.changed.wait(st).unwrap_or_else(|p| p.into_inner());
                }
                if st.stop {
                    return;
                }
            }
            let read = || {
                if odb.stream_big_blob(id).is_some() {
                    return None;
                }
                match odb.read_raw(id) {
                    Ok(Some(raw)) if raw.kind == ObjectKind::Blob => Some(raw.data),
                    _ => None,
                }
            };
            // A reader that fails leaves the blob to the loop.
            let data = std::panic::catch_unwind(std::panic::AssertUnwindSafe(read))
                .ok()
                .flatten();
            let mut st = self.lock();
            st.bytes += data.as_ref().map_or(0, Vec::len);
            st.ready.insert(job, data);
            self.changed.notify_all();
        }
    }

    /// The blob of `job`, waiting for it: `None` when the loop reads it
    /// itself. Jobs must be taken in order, each once.
    pub(crate) fn take(&self, job: usize) -> Option<Vec<u8>> {
        let mut st = self.lock();
        st.consumed = job + 1;
        if !matches!(self.ids.get(job), Some(Some(_))) {
            self.changed.notify_all();
            return None;
        }
        loop {
            if let Some(data) = st.ready.remove(&job) {
                st.bytes -= data.as_ref().map_or(0, Vec::len);
                self.changed.notify_all();
                return data;
            }
            st = self.changed.wait(st).unwrap_or_else(|p| p.into_inner());
        }
    }

    /// Stops the readers (the loop is done, or left early).
    pub(crate) fn stop(&self) {
        self.lock().stop = true;
        self.changed.notify_all();
    }
}
