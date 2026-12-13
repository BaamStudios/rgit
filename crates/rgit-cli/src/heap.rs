// SPDX-License-Identifier: MIT
//! The global allocator: mimalloc, or for the commands that stream their
//! input (`fast-import`, `unpack-objects`) the system allocator.
//!
//! mimalloc keeps a page per size class for every size it has handed
//! out, which for a process that holds a few MB of live data leaves
//! several times that resident (11 MB for 2.5 MB live in `fast-import`);
//! glibc's heap stays close to the live bytes. [`use_system`] is called
//! before the first allocation; a pointer from before that is still
//! freed by mimalloc (it is asked whether it owns the pointer).

use std::alloc::{GlobalAlloc, Layout, System};
use std::sync::atomic::{AtomicBool, Ordering};

static SYSTEM: AtomicBool = AtomicBool::new(false);

/// Serves all later allocations from the system allocator.
#[cfg(target_os = "linux")]
pub(crate) fn use_system() {
    SYSTEM.store(true, Ordering::Relaxed);
}

/// mimalloc with the switch to the system allocator.
pub struct Switch;

fn mimalloc_owns(p: *mut u8) -> bool {
    // SAFETY: only compares the address with mimalloc's regions.
    unsafe { libmimalloc_sys::mi_is_in_heap_region(p as *const std::ffi::c_void) }
}

// SAFETY: every call goes to the allocator that owns the pointer (or, for
// a new block, to the one selected); layouts are passed on unchanged.
unsafe impl GlobalAlloc for Switch {
    unsafe fn alloc(&self, l: Layout) -> *mut u8 {
        unsafe {
            if SYSTEM.load(Ordering::Relaxed) {
                System.alloc(l)
            } else {
                mimalloc::MiMalloc.alloc(l)
            }
        }
    }

    unsafe fn alloc_zeroed(&self, l: Layout) -> *mut u8 {
        unsafe {
            if SYSTEM.load(Ordering::Relaxed) {
                System.alloc_zeroed(l)
            } else {
                mimalloc::MiMalloc.alloc_zeroed(l)
            }
        }
    }

    unsafe fn dealloc(&self, p: *mut u8, l: Layout) {
        unsafe {
            if SYSTEM.load(Ordering::Relaxed) && !mimalloc_owns(p) {
                System.dealloc(p, l);
            } else {
                mimalloc::MiMalloc.dealloc(p, l);
            }
        }
    }

    unsafe fn realloc(&self, p: *mut u8, l: Layout, new: usize) -> *mut u8 {
        unsafe {
            if !SYSTEM.load(Ordering::Relaxed) {
                return mimalloc::MiMalloc.realloc(p, l, new);
            }
            if mimalloc_owns(p) {
                // A block from before the switch moves over.
                let q = System.alloc(Layout::from_size_align_unchecked(new, l.align()));
                if !q.is_null() {
                    std::ptr::copy_nonoverlapping(p, q, l.size().min(new));
                    mimalloc::MiMalloc.dealloc(p, l);
                }
                q
            } else {
                System.realloc(p, l, new)
            }
        }
    }
}
