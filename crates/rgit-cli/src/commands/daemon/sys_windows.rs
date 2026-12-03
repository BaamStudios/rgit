// SPDX-License-Identifier: MIT
//! What `rgit daemon` needs of the system on Windows, where it serves one
//! connection on standard input and output (`--inetd`, `--serve`): the
//! time-out of the first request, standard input without a buffer, and
//! the log on standard error. There is no syslog, user or group to
//! switch to, no session to detach from and no process to signal.

use std::fs::File;
use std::mem::ManuallyDrop;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// The alarm that is pending; a thread only acts while its number is.
static PENDING: AtomicU64 = AtomicU64::new(0);

/// End this process after `seconds` (0: never), as `SIGALRM` does on
/// Unix. A new call replaces the pending alarm.
pub fn alarm(seconds: u32) {
    let id = PENDING.fetch_add(1, Ordering::SeqCst) + 1;
    if seconds == 0 {
        return;
    }
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(u64::from(seconds)));
        if PENDING.load(Ordering::SeqCst) == id {
            // 128 + SIGALRM, what a shell shows for the signal.
            std::process::exit(142);
        }
    });
}

/// Standard input without the standard library's buffer in between: what
/// is not read here stays for the service that is started afterwards.
pub fn raw_stdin() -> ManuallyDrop<File> {
    let handle = std::io::stdin().as_raw_handle();
    // SAFETY: the standard input handle stays open for the lifetime of the
    // process; `ManuallyDrop` keeps the `File` from closing it.
    ManuallyDrop::new(unsafe { File::from_raw_handle(handle) })
}

/// Priorities for [`syslog`].
#[derive(Debug, Clone, Copy)]
pub enum Priority {
    Info,
    Error,
}

/// There is no syslog: the message goes to standard error.
pub fn syslog(_priority: Priority, message: &str) {
    use std::io::Write as _;
    let line = format!("[{}] {message}\n", std::process::id());
    let _ = std::io::stderr().write_all(line.as_bytes());
}

/// The canonical name of `host`: not known without `getaddrinfo`.
pub fn canonical_name(_host: &str) -> Option<String> {
    None
}
