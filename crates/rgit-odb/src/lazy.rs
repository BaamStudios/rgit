// SPDX-License-Identifier: MIT

//! Fetching missing objects from promisor remotes on demand (partial
//! clone, `Documentation/technical/partial-clone.adoc`).
//!
//! The object database cannot run a fetch itself. The caller creates a
//! [`LazyFetch`] with a [`Fetcher`] and hands it to the databases that may
//! fetch ([`crate::ObjectDatabase::set_lazy_fetch`]); when a lookup of
//! [`crate::ObjectDatabase::read`] or [`crate::ObjectDatabase::header`]
//! finds nothing, the database asks the fetcher for the object and looks
//! again. [`crate::ObjectDatabase::prefetch`] asks for many objects in one
//! batch (what `checkout` does before writing files). A database without
//! a [`LazyFetch`] never fetches.
//!
//! Several databases may share one [`LazyFetch`] (an [`Arc`]): they then
//! share its switch ([`LazyFetch::set_enabled`]) and its memory of objects
//! asked for in vain. Commands that must not fetch (fetch itself,
//! index-pack, fsck, repack, `rev-list --missing=...`) turn it off with
//! [`LazyFetch::set_enabled`]. A fetcher is never called again from inside
//! itself on the same thread, and an object it could not deliver is not
//! asked for again through the same [`LazyFetch`].
//!
//! ```
//! use std::sync::Arc;
//! use rgit_odb::lazy::LazyFetch;
//!
//! let lazy = Arc::new(LazyFetch::new(Arc::new(|_objects: &std::path::Path, ids: &[rgit_hash::ObjectId]| {
//!     // Run `git fetch` (or anything else) for `ids` here.
//!     !ids.is_empty()
//! })));
//! assert!(lazy.enabled());
//! lazy.without(|| assert!(!lazy.enabled()));
//! ```

use std::cell::Cell;
use std::collections::HashSet;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use rgit_hash::ObjectId;

/// Fetches `ids` into the repository whose `objects` directory is the
/// first argument. Returns whether the fetch ran successfully (the caller
/// looks the objects up again either way).
pub type Fetcher = dyn Fn(&Path, &[ObjectId]) -> bool + Send + Sync;

thread_local! {
    /// Set while a fetcher runs on this thread: lookups the fetcher makes
    /// itself do not fetch again (a recursion guard, not a setting).
    static ACTIVE: Cell<bool> = const { Cell::new(false) };
}

/// The lazy-fetch hook of one or more object databases: the fetcher, an
/// on/off switch and the objects asked for in vain.
///
/// Only a lookup that finds nothing touches it, so a database pays
/// nothing for it on objects it has.
pub struct LazyFetch {
    fetcher: RwLock<Option<Arc<Fetcher>>>,
    enabled: AtomicBool,
    failed: Mutex<HashSet<ObjectId>>,
}

impl Default for LazyFetch {
    /// No fetcher (nothing is fetched until [`LazyFetch::set_fetcher`]),
    /// switched on.
    fn default() -> LazyFetch {
        LazyFetch {
            fetcher: RwLock::new(None),
            enabled: AtomicBool::new(true),
            failed: Mutex::new(HashSet::new()),
        }
    }
}

impl std::fmt::Debug for LazyFetch {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LazyFetch")
            .field("has_fetcher", &self.has_fetcher())
            .field("enabled", &self.enabled.load(Ordering::SeqCst))
            .finish_non_exhaustive()
    }
}

impl LazyFetch {
    /// A hook that runs `fetcher`, switched on.
    pub fn new(fetcher: Arc<Fetcher>) -> LazyFetch {
        let lazy = LazyFetch::default();
        lazy.set_fetcher(fetcher);
        lazy
    }

    /// Use `fetcher` from now on (replaces an earlier one).
    pub fn set_fetcher(&self, fetcher: Arc<Fetcher>) {
        *self.fetcher.write().unwrap_or_else(|p| p.into_inner()) = Some(fetcher);
    }

    /// Remove the fetcher: nothing is fetched, also not by
    /// `index-pack` for the bases of a thin pack.
    pub fn clear_fetcher(&self) {
        *self.fetcher.write().unwrap_or_else(|p| p.into_inner()) = None;
    }

    fn has_fetcher(&self) -> bool {
        self.fetcher.read().map(|f| f.is_some()).unwrap_or(false)
    }

    /// Turn fetching on or off; returns the previous setting.
    pub fn set_enabled(&self, on: bool) -> bool {
        self.enabled.swap(on, Ordering::SeqCst)
    }

    /// Whether a missing object would be fetched now (switched on and a
    /// fetcher is set).
    pub fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst) && self.has_fetcher()
    }

    /// Run `f` with fetching turned off.
    pub fn without<T>(&self, f: impl FnOnce() -> T) -> T {
        let before = self.set_enabled(false);
        let out = f();
        self.set_enabled(before);
        out
    }

    /// Ask the fetcher for `ids` (those not asked for in vain before).
    /// Returns whether a fetch ran.
    pub(crate) fn fetch(&self, objects_dir: &Path, ids: &[ObjectId]) -> bool {
        if !self.enabled.load(Ordering::SeqCst) {
            return false;
        }
        self.fetch_anyway(objects_dir, ids)
    }

    /// [`LazyFetch::fetch`] also when fetching is turned off
    /// ([`LazyFetch::set_enabled`]), as `index-pack` does for the delta
    /// bases of a thin pack; not when no fetcher is set
    /// (`GIT_NO_LAZY_FETCH`).
    pub(crate) fn fetch_anyway(&self, objects_dir: &Path, ids: &[ObjectId]) -> bool {
        if ACTIVE.with(Cell::get) {
            return false;
        }
        let Some(f) = self.fetcher.read().ok().and_then(|f| f.clone()) else {
            return false;
        };
        let wanted: Vec<ObjectId> = {
            let failed = self.failed.lock().unwrap_or_else(|p| p.into_inner());
            ids.iter()
                .filter(|id| !failed.contains(id))
                .copied()
                .collect()
        };
        if wanted.is_empty() {
            return false;
        }
        ACTIVE.with(|a| a.set(true));
        let ok = f(objects_dir, &wanted);
        ACTIVE.with(|a| a.set(false));
        ok
    }

    /// Remember that `id` could not be fetched: it is not asked for again.
    pub(crate) fn mark_failed(&self, id: &ObjectId) {
        self.failed
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(*id);
    }
}
