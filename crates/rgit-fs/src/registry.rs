// SPDX-License-Identifier: MIT
//! Process-wide list of files to delete when the process dies.
//!
//! The list is opt-in: a library must not install signal handlers or exit
//! hooks behind its host's back, so nothing is registered (and no hook is
//! installed) until the program calls [`enable_cleanup_on_exit`]. The
//! `rgit` binary does so first thing in `main`. Without it, lock, PID and
//! temp files are still removed by `Drop` of the owning value and on every
//! error path; only a process that dies without running destructors leaves
//! them behind.
//!
//! Once enabled, lock files, PID files and temp files register their paths
//! here while they are "open". The list is removed:
//!
//! * by `Drop` of the owning value (normal path, including unwinding),
//! * at `exit(3)` (covers `std::process::exit` on Unix; on Windows, which
//!   skips the `atexit` handlers there, call [`crate::exit`]) through an
//!   `atexit` hook,
//! * when one of SIGINT, SIGTERM, SIGHUP, SIGQUIT or SIGPIPE arrives.
//!
//! The hooks are installed at the first registration after enabling, not by
//! [`enable_cleanup_on_exit`] itself, so a handler the program installs in
//! between is chained to (see `hooks::install`).
//!
//! Directories (a clone in progress) can be registered too, with
//! [`remove_dir_on_signal`]: they are removed recursively, or only emptied,
//! when one of those signals arrives, never at exit.
//!
//! The signal handler may only call async-signal-safe functions, so it can
//! neither allocate nor take a lock. Writers therefore publish an immutable
//! snapshot of NUL-terminated paths through an atomic pointer. The handler
//! announces itself in `READERS` before loading the pointer; a writer that
//! replaced the pointer waits until `READERS` is zero before it frees the
//! old snapshot. With sequentially consistent ordering a handler that starts
//! after the writer saw zero readers always loads the new snapshot.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicUsize, Ordering};

#[cfg(unix)]
use std::ffi::CString;

/// A registered file.
struct FileEntry {
    path: PathBuf,
    /// The slot in the signal-visible table that holds `c_ptr`.
    #[cfg(unix)]
    slot: SlotRef,
    /// `CString::into_raw` of the path; freed on removal, after no signal
    /// handler can still read it.
    #[cfg(unix)]
    c_ptr: *mut libc::c_char,
}

/// A registered directory (removed on a signal).
struct DirEntry {
    id: u64,
    #[cfg(unix)]
    c_path: CString,
    /// Only its contents are removed.
    #[cfg(any(unix, windows))]
    keep: bool,
    #[cfg(windows)]
    path: PathBuf,
}

struct Snapshot {
    /// Process that registered the paths. A forked child that has not yet
    /// called `exec` must not delete its parent's files.
    #[cfg(unix)]
    pid: libc::pid_t,
    /// Directories to remove on a signal (`true`: only their contents).
    #[cfg(unix)]
    dirs: Vec<(CString, bool)>,
}

/// A slot of the table of file paths that the signal handler walks. Locked
/// files are registered one by one (a fetch locks tens of thousands of
/// refs), so registering and unregistering must not copy the whole list:
/// a slot is a single atomic pointer that the handler reads in place.
#[cfg(unix)]
#[derive(Clone, Copy)]
struct SlotRef(*const AtomicPtr<libc::c_char>);
// SAFETY: points into a leaked `Chunk` that lives for the whole process.
#[cfg(unix)]
unsafe impl Send for SlotRef {}

#[cfg(unix)]
const CHUNK_SLOTS: usize = 256;

/// A block of slots; blocks are linked and never freed.
#[cfg(unix)]
struct Chunk {
    slots: [AtomicPtr<libc::c_char>; CHUNK_SLOTS],
    next: AtomicPtr<Chunk>,
}

struct Inner {
    next_id: u64,
    /// Created on first use (a `HashMap` cannot be built in a static).
    files: Option<HashMap<u64, FileEntry>>,
    dirs: Vec<DirEntry>,
    hooks_installed: bool,
    /// Unused slots.
    #[cfg(unix)]
    free_slots: Vec<SlotRef>,
    /// The last block of the table (null before the first).
    #[cfg(unix)]
    tail: *mut Chunk,
}

// SAFETY: `tail` points to a leaked `Chunk`, only touched under the mutex.
#[cfg(unix)]
unsafe impl Send for Inner {}

static INNER: Mutex<Inner> = Mutex::new(Inner {
    next_id: 1,
    files: None,
    dirs: Vec::new(),
    hooks_installed: false,
    #[cfg(unix)]
    free_slots: Vec::new(),
    #[cfg(unix)]
    tail: std::ptr::null_mut(),
});
/// The directories (see [`Snapshot`]).
static CURRENT: AtomicPtr<Snapshot> = AtomicPtr::new(std::ptr::null_mut());
/// The first block of the file table.
#[cfg(unix)]
static FILE_CHUNKS: AtomicPtr<Chunk> = AtomicPtr::new(std::ptr::null_mut());
/// Process that registered the files last.
#[cfg(unix)]
static FILE_PID: std::sync::atomic::AtomicI32 = std::sync::atomic::AtomicI32::new(0);
static READERS: AtomicUsize = AtomicUsize::new(0);
/// Set by [`enable_cleanup_on_exit`]; while false nothing is registered.
static ENABLED: AtomicBool = AtomicBool::new(false);

/// Id of a registration made while the registry was disabled (real ids
/// start at 1).
const NOT_REGISTERED: u64 = 0;

/// Proof of registration; pass it back to [`unregister`].
#[derive(Debug)]
pub(crate) struct Registration(u64);

/// Switches on the process-wide cleanup of lock, PID and temp files at
/// `exit(3)` and on SIGINT, SIGTERM, SIGHUP, SIGQUIT and SIGPIPE (Unix),
/// and of the directories passed to [`remove_dir_on_signal`].
///
/// This is for programs that own the process, such as the `rgit` command
/// line; call it once at start, before the first lock is taken. A library
/// host that does not call it gets no signal handlers and no `atexit`
/// hook: lock and temp files are then removed only when their owning
/// value is dropped (or rolled back), and [`remove_dir_on_signal`] and
/// [`remove_registered_files`] do nothing.
///
/// The signal handlers and the `atexit` hook are installed lazily, at the
/// first registration after this call. A signal the process ignores at
/// that moment stays ignored; a handler that was installed before is
/// called after the cleanup. Calling it more than once is harmless; there
/// is no way to switch the cleanup off again.
///
/// Cost while disabled: one relaxed atomic load per lock or temp file.
///
/// ```
/// // First thing in the program's `main`:
/// rgit_fs::enable_cleanup_on_exit();
/// // Locks taken from now on are removed by a Ctrl-C before the process dies.
/// ```
pub fn enable_cleanup_on_exit() {
    ENABLED.store(true, Ordering::SeqCst);
}

/// Adds `path` to the list of files removed on exit or fatal signal.
pub(crate) fn register(path: &Path) -> Registration {
    add(path, None)
}

/// Removes the directory `path` (with everything in it; with `keep`, only
/// what is in it) when the process is killed by SIGINT, SIGTERM, SIGHUP,
/// SIGQUIT or SIGPIPE while the returned guard lives. `path` should be
/// absolute.
///
/// Does nothing (the guard is inert) unless the program called
/// [`enable_cleanup_on_exit`].
pub fn remove_dir_on_signal(path: &Path, keep: bool) -> DirGuard {
    DirGuard(Some(add(path, Some(keep))))
}

/// Keeps a directory registered with [`remove_dir_on_signal`]; dropping it
/// (or calling [`DirGuard::disarm`]) unregisters the directory.
#[derive(Debug)]
pub struct DirGuard(Option<Registration>);

impl DirGuard {
    /// Stop watching the directory.
    pub fn disarm(&mut self) {
        if let Some(r) = self.0.take() {
            unregister(r);
        }
    }
}

impl Drop for DirGuard {
    fn drop(&mut self) {
        self.disarm();
    }
}

fn add(path: &Path, dir: Option<bool>) -> Registration {
    if !ENABLED.load(Ordering::Relaxed) {
        return Registration(NOT_REGISTERED);
    }
    let mut inner = lock_inner();
    if !inner.hooks_installed {
        inner.hooks_installed = true;
        install_hooks();
    }
    let id = inner.next_id;
    inner.next_id += 1;
    match dir {
        #[cfg_attr(not(unix), allow(unused_variables))]
        Some(keep) => {
            inner.dirs.push(DirEntry {
                id,
                #[cfg(unix)]
                c_path: to_cstring(path),
                #[cfg(any(unix, windows))]
                keep,
                #[cfg(windows)]
                path: path.to_owned(),
            });
            publish_dirs(&inner);
        }
        None => {
            #[cfg(unix)]
            let (slot, c_ptr) = {
                let c_ptr = to_cstring(path).into_raw();
                let slot = take_slot(&mut inner);
                // SAFETY: `slot` points into a live, leaked chunk.
                unsafe { (*slot.0).store(c_ptr, Ordering::SeqCst) };
                FILE_PID.store(unsafe { libc::getpid() }, Ordering::SeqCst);
                (slot, c_ptr)
            };
            inner.files.get_or_insert_with(HashMap::new).insert(
                id,
                FileEntry {
                    path: path.to_owned(),
                    #[cfg(unix)]
                    slot,
                    #[cfg(unix)]
                    c_ptr,
                },
            );
        }
    }
    Registration(id)
}

/// A free slot of the file table (a new block when all are in use).
#[cfg(unix)]
fn take_slot(inner: &mut Inner) -> SlotRef {
    if let Some(slot) = inner.free_slots.pop() {
        return slot;
    }
    let chunk = Box::into_raw(Box::new(Chunk {
        slots: std::array::from_fn(|_| AtomicPtr::new(std::ptr::null_mut())),
        next: AtomicPtr::new(std::ptr::null_mut()),
    }));
    if inner.tail.is_null() {
        FILE_CHUNKS.store(chunk, Ordering::SeqCst);
    } else {
        // SAFETY: `tail` is a live chunk.
        unsafe { (*inner.tail).next.store(chunk, Ordering::SeqCst) };
    }
    inner.tail = chunk;
    // SAFETY: just allocated.
    let slots = unsafe { &(*chunk).slots };
    for slot in slots[1..].iter().rev() {
        inner.free_slots.push(SlotRef(slot));
    }
    SlotRef(&slots[0])
}

/// Empties the slot of a removed file and frees its path once no signal
/// handler can still be reading it.
#[cfg(unix)]
fn release_slot(inner: &mut Inner, entry: &FileEntry) {
    // SAFETY: the slot points into a live, leaked chunk.
    unsafe { (*entry.slot.0).store(std::ptr::null_mut(), Ordering::SeqCst) };
    inner.free_slots.push(entry.slot);
}

/// Frees the paths of removed files (after [`release_slot`]).
#[cfg(unix)]
fn free_paths(ptrs: Vec<*mut libc::c_char>) {
    while READERS.load(Ordering::SeqCst) != 0 {
        std::thread::yield_now();
    }
    for p in ptrs {
        // SAFETY: from `CString::into_raw`, no longer reachable by a handler.
        drop(unsafe { CString::from_raw(p) });
    }
}

/// Removes a path from the list without touching the file.
pub(crate) fn unregister(reg: Registration) {
    if reg.0 == NOT_REGISTERED {
        return;
    }
    let mut inner = lock_inner();
    if let Some(entry) = inner.files.as_mut().and_then(|f| f.remove(&reg.0)) {
        #[cfg(unix)]
        {
            release_slot(&mut inner, &entry);
            free_paths(vec![entry.c_ptr]);
        }
        #[cfg(not(unix))]
        drop(entry);
        return;
    }
    inner.dirs.retain(|d| d.id != reg.0);
    publish_dirs(&inner);
}

/// Deletes every registered file now and empties the list.
///
/// Files are only registered after [`enable_cleanup_on_exit`]; before,
/// this does nothing.
///
/// Meant for a command-line front end that terminates the process in a way
/// that skips destructors and `atexit` handlers. Values that still own a
/// removed file notice nothing; their later rollback ignores the missing
/// file.
pub fn remove_registered_files() {
    let mut inner = lock_inner();
    let files: Vec<FileEntry> = inner
        .files
        .as_mut()
        .map(|f| f.drain().map(|(_, e)| e).collect())
        .unwrap_or_default();
    #[cfg(unix)]
    let mut ptrs = Vec::with_capacity(files.len());
    for e in files {
        let _ = std::fs::remove_file(&e.path);
        #[cfg(unix)]
        {
            release_slot(&mut inner, &e);
            ptrs.push(e.c_ptr);
        }
    }
    #[cfg(unix)]
    free_paths(ptrs);
}

/// Ends the process with `code`, after the registered lock and temp files
/// are removed: `std::process::exit` on Unix, where the `atexit` hook does
/// that. On Windows `std::process::exit` calls `ExitProcess`, which skips
/// the C runtime's `atexit` handlers, so the files are removed first.
pub fn exit(code: i32) -> ! {
    #[cfg(windows)]
    remove_registered_files();
    std::process::exit(code)
}

fn lock_inner() -> std::sync::MutexGuard<'static, Inner> {
    INNER.lock().unwrap_or_else(|p| p.into_inner())
}

#[cfg_attr(not(unix), allow(unused_variables))]
fn publish_dirs(inner: &Inner) {
    let snapshot = Box::new(Snapshot {
        #[cfg(unix)]
        pid: unsafe { libc::getpid() },
        #[cfg(unix)]
        dirs: inner
            .dirs
            .iter()
            .map(|d| (d.c_path.clone(), d.keep))
            .collect(),
    });
    let old = CURRENT.swap(Box::into_raw(snapshot), Ordering::SeqCst);
    while READERS.load(Ordering::SeqCst) != 0 {
        std::thread::yield_now();
    }
    if !old.is_null() {
        // SAFETY: `old` came from `Box::into_raw` in an earlier `publish_dirs`,
        // is no longer reachable through CURRENT and no reader holds it.
        drop(unsafe { Box::from_raw(old) });
    }
}

/// Removal of the registered directories from a signal handler.
#[cfg(unix)]
fn remove_dirs_from_snapshot() {
    READERS.fetch_add(1, Ordering::SeqCst);
    let snap = CURRENT.load(Ordering::SeqCst);
    if !snap.is_null() {
        // SAFETY: the snapshot stays alive while READERS is non-zero.
        let snap = unsafe { &*snap };
        if unsafe { libc::getpid() } == snap.pid {
            for (p, keep) in &snap.dirs {
                // SAFETY: `p` is a NUL-terminated path.
                unsafe { tree::remove(p.as_ptr(), *keep) };
            }
        }
    }
    READERS.fetch_sub(1, Ordering::SeqCst);
}

/// Recursive removal with file descriptors only (no allocation on Linux,
/// where the directory is read with `getdents64`).
#[cfg(unix)]
mod tree {
    use libc::{c_char, c_int};

    const FLAGS: c_int = libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC;

    /// Remove what is in `path`, and `path` itself unless `keep`.
    pub(super) unsafe fn remove(path: *const c_char, keep: bool) {
        unsafe {
            let fd = libc::open(path, FLAGS);
            if fd < 0 {
                return;
            }
            clear(fd, 0);
            libc::close(fd);
            if !keep {
                libc::rmdir(path);
            }
        }
    }

    /// Remove everything in the open directory `fd`.
    unsafe fn clear(fd: c_int, depth: u32) {
        if depth > 256 {
            return;
        }
        // Read again from the start until a pass removes nothing: entries
        // may be skipped while the directory changes.
        for _ in 0..64 {
            let mut removed = false;
            unsafe {
                libc::lseek(fd, 0, libc::SEEK_SET);
                for_each_entry(fd, &mut |name| {
                    if libc::unlinkat(fd, name, 0) == 0 {
                        removed = true;
                        return;
                    }
                    let sub = libc::openat(fd, name, FLAGS);
                    if sub >= 0 {
                        clear(sub, depth + 1);
                        libc::close(sub);
                    }
                    if libc::unlinkat(fd, name, libc::AT_REMOVEDIR) == 0 {
                        removed = true;
                    }
                });
            }
            if !removed {
                break;
            }
        }
    }

    fn is_dot(name: *const c_char) -> bool {
        // SAFETY: `name` is a NUL-terminated entry name.
        unsafe {
            *name == b'.' as c_char
                && (*name.add(1) == 0 || (*name.add(1) == b'.' as c_char && *name.add(2) == 0))
        }
    }

    #[cfg(target_os = "linux")]
    unsafe fn for_each_entry(fd: c_int, f: &mut dyn FnMut(*const c_char)) {
        let mut buf = [0u8; 4096];
        loop {
            let n = unsafe { libc::syscall(libc::SYS_getdents64, fd, buf.as_mut_ptr(), buf.len()) };
            if n <= 0 {
                return;
            }
            let mut off = 0usize;
            while off < n as usize {
                // SAFETY: the kernel filled `buf` with `linux_dirent64`
                // records: u64 inode, i64 offset, u16 record length, u8 type,
                // then the NUL-terminated name.
                let rec = unsafe { buf.as_ptr().add(off) };
                let reclen =
                    unsafe { std::ptr::read_unaligned(rec.add(16) as *const u16) } as usize;
                let name = unsafe { rec.add(19) } as *const c_char;
                if reclen == 0 {
                    return;
                }
                off += reclen;
                if !is_dot(name) {
                    f(name);
                }
            }
        }
    }

    #[cfg(not(target_os = "linux"))]
    unsafe fn for_each_entry(fd: c_int, f: &mut dyn FnMut(*const c_char)) {
        unsafe {
            let dup = libc::dup(fd);
            if dup < 0 {
                return;
            }
            let dir = libc::fdopendir(dup);
            if dir.is_null() {
                libc::close(dup);
                return;
            }
            loop {
                let e = libc::readdir(dir);
                if e.is_null() {
                    break;
                }
                let name = (*e).d_name.as_ptr();
                if !is_dot(name) {
                    f(name);
                }
            }
            libc::closedir(dir);
        }
    }
}

/// Async-signal-safe removal of all registered files.
#[cfg_attr(not(unix), allow(dead_code))]
fn remove_from_snapshot() {
    READERS.fetch_add(1, Ordering::SeqCst);
    #[cfg(unix)]
    if unsafe { libc::getpid() } == FILE_PID.load(Ordering::SeqCst) {
        let mut chunk = FILE_CHUNKS.load(Ordering::SeqCst);
        while !chunk.is_null() {
            // SAFETY: chunks are never freed.
            let c = unsafe { &*chunk };
            for slot in &c.slots {
                let p = slot.load(Ordering::SeqCst);
                if !p.is_null() {
                    // SAFETY: a non-null slot holds a NUL-terminated path that
                    // stays alive while READERS is non-zero.
                    unsafe { libc::unlink(p) };
                }
            }
            chunk = c.next.load(Ordering::SeqCst);
        }
    }
    READERS.fetch_sub(1, Ordering::SeqCst);
}

#[cfg(unix)]
fn to_cstring(path: &Path) -> CString {
    use std::os::unix::ffi::OsStrExt;
    // Paths with interior NUL bytes cannot be opened either, so the lock
    // could never have been created; register an empty (harmless) path.
    CString::new(path.as_os_str().as_bytes()).unwrap_or_default()
}

#[cfg(unix)]
mod hooks {
    use super::remove_from_snapshot;
    use std::sync::OnceLock;

    /// Signals after which git removes its lock and temp files.
    pub(super) const SIGNALS: [libc::c_int; 5] = [
        libc::SIGINT,
        libc::SIGTERM,
        libc::SIGHUP,
        libc::SIGQUIT,
        libc::SIGPIPE,
    ];

    /// The disposition each signal had before ours was installed.
    struct Previous([Option<libc::sigaction>; 5]);
    // SAFETY: `sigaction` is plain data; it is written once before any
    // handler is installed and only read afterwards.
    unsafe impl Sync for Previous {}
    unsafe impl Send for Previous {}

    static PREVIOUS: OnceLock<Previous> = OnceLock::new();

    extern "C" fn at_exit() {
        remove_from_snapshot();
    }

    extern "C" fn on_signal(sig: libc::c_int, info: *mut libc::siginfo_t, ctx: *mut libc::c_void) {
        remove_from_snapshot();
        super::remove_dirs_from_snapshot();
        let idx = SIGNALS.iter().position(|&s| s == sig);
        let prev = idx.and_then(|i| PREVIOUS.get().and_then(|p| p.0[i]));
        match prev {
            Some(old) if old.sa_sigaction != libc::SIG_DFL && old.sa_sigaction != libc::SIG_IGN => {
                // Chain to the handler that was there before us.
                if old.sa_flags & libc::SA_SIGINFO != 0 {
                    let f: extern "C" fn(libc::c_int, *mut libc::siginfo_t, *mut libc::c_void) =
                        unsafe { std::mem::transmute(old.sa_sigaction) };
                    f(sig, info, ctx);
                } else {
                    let f: extern "C" fn(libc::c_int) =
                        unsafe { std::mem::transmute(old.sa_sigaction) };
                    f(sig);
                }
            }
            _ => unsafe {
                // Restore the default action and deliver the signal again so
                // the parent sees the usual "killed by signal" status. The
                // signal is blocked while this handler runs and is delivered
                // on return.
                let mut dfl: libc::sigaction = std::mem::zeroed();
                dfl.sa_sigaction = libc::SIG_DFL;
                libc::sigemptyset(&mut dfl.sa_mask);
                libc::sigaction(sig, &dfl, std::ptr::null_mut());
                libc::raise(sig);
            },
        }
    }

    pub(super) fn install() {
        let mut previous = [None; 5];
        for (i, &sig) in SIGNALS.iter().enumerate() {
            unsafe {
                let mut old: libc::sigaction = std::mem::zeroed();
                if libc::sigaction(sig, std::ptr::null(), &mut old) == 0 {
                    previous[i] = Some(old);
                }
            }
        }
        let previous = PREVIOUS.get_or_init(|| Previous(previous));
        for (i, &sig) in SIGNALS.iter().enumerate() {
            // A signal the process ignores (e.g. SIGPIPE in Rust programs,
            // SIGINT in background jobs) stays ignored: installing a handler
            // would turn it into a fatal one.
            match previous.0[i] {
                Some(old) if old.sa_sigaction != libc::SIG_IGN => {}
                _ => continue,
            }
            unsafe {
                let mut act: libc::sigaction = std::mem::zeroed();
                act.sa_sigaction = on_signal as *const () as usize;
                act.sa_flags = libc::SA_SIGINFO | libc::SA_RESTART;
                libc::sigemptyset(&mut act.sa_mask);
                libc::sigaction(sig, &act, std::ptr::null_mut());
            }
        }
        unsafe {
            libc::atexit(at_exit);
        }
    }
}

#[cfg(unix)]
fn install_hooks() {
    hooks::install();
}

#[cfg(windows)]
fn install_hooks() {
    console::install();
}

#[cfg(not(any(unix, windows)))]
fn install_hooks() {}

/// Windows: the console control handler removes the registered files and
/// directories when the console sends Ctrl+C, Ctrl+Break, or closes, logs off
/// or shuts down; the process then ends the usual way (the handler reports
/// the event as not handled, so the next handler or the default one runs).
/// `exit(3)` runs the same removal through an `atexit` hook.
#[cfg(windows)]
mod console {
    type Handler = unsafe extern "system" fn(u32) -> i32;

    unsafe extern "system" {
        fn SetConsoleCtrlHandler(handler: Option<Handler>, add: i32) -> i32;
    }

    unsafe extern "C" {
        fn atexit(f: extern "C" fn()) -> i32;
    }

    /// Removes the registered files, and the directories of
    /// [`super::remove_dir_on_signal`]. The handler runs on a thread of its
    /// own, so it may lock; a lock held by the interrupted thread is waited
    /// for only briefly.
    fn cleanup(dirs: bool) {
        let mut inner = None;
        for _ in 0..200 {
            match super::INNER.try_lock() {
                Ok(g) => {
                    inner = Some(g);
                    break;
                }
                Err(std::sync::TryLockError::Poisoned(p)) => {
                    inner = Some(p.into_inner());
                    break;
                }
                Err(std::sync::TryLockError::WouldBlock) => {
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
            }
        }
        let Some(inner) = inner else {
            return;
        };
        if let Some(files) = &inner.files {
            for e in files.values() {
                let _ = std::fs::remove_file(&e.path);
            }
        }
        if dirs {
            for d in &inner.dirs {
                if d.keep {
                    if let Ok(rd) = std::fs::read_dir(&d.path) {
                        for entry in rd.flatten() {
                            let p = entry.path();
                            let _ = if entry.file_type().is_ok_and(|t| t.is_dir()) {
                                std::fs::remove_dir_all(&p)
                            } else {
                                std::fs::remove_file(&p)
                            };
                        }
                    }
                } else {
                    let _ = std::fs::remove_dir_all(&d.path);
                }
            }
        }
    }

    unsafe extern "system" fn on_event(event: u32) -> i32 {
        // CTRL_C_EVENT, CTRL_BREAK_EVENT, CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT,
        // CTRL_SHUTDOWN_EVENT.
        if matches!(event, 0 | 1 | 2 | 5 | 6) {
            cleanup(true);
        }
        0
    }

    extern "C" fn at_exit() {
        cleanup(false);
    }

    pub(super) fn install() {
        // SAFETY: registers a handler that only uses the standard library.
        unsafe {
            SetConsoleCtrlHandler(Some(on_event), 1);
            atexit(at_exit);
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    /// Registering and unregistering must not cost time proportional to the
    /// number of registered files (a fetch of 50,000 refs holds that many
    /// locks at once); the old full-copy snapshot took minutes here.
    #[test]
    fn many_registrations_are_cheap() {
        enable_cleanup_on_exit();
        let start = std::time::Instant::now();
        let regs: Vec<Registration> = (0..30_000)
            .map(|i| register(Path::new(&format!("/nonexistent/registry-test/{i}.lock"))))
            .collect();
        for r in regs {
            unregister(r);
        }
        // Slots are reused after unregistering.
        let again = register(Path::new("/nonexistent/registry-test/again.lock"));
        unregister(again);
        assert!(
            start.elapsed() < std::time::Duration::from_secs(20),
            "registry too slow: {:?}",
            start.elapsed()
        );
    }
}
