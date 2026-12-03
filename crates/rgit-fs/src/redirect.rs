// SPDX-License-Identifier: MIT
//! `GIT_REDIRECT_STDIN`, `GIT_REDIRECT_STDOUT` and `GIT_REDIRECT_STDERR`:
//! the part of a shell's redirections Git for Windows gives its users
//! where no shell is at hand. A value is a file (standard input reads it,
//! standard output and error append to it, creating it), or, for standard
//! error `2>&1` and for standard output `1>&2`, the other stream.

use std::ffi::c_void;
use std::fs::OpenOptions;
use std::io::Write as _;
use std::os::windows::io::IntoRawHandle;

const STD_INPUT_HANDLE: u32 = -10i32 as u32;
const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
const STD_ERROR_HANDLE: u32 = -12i32 as u32;

unsafe extern "system" {
    fn GetStdHandle(which: u32) -> *mut c_void;
    fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
}

/// Applies the three variables; a file that cannot be opened is reported
/// and ends the process, as git does.
pub fn redirect_std_handles() {
    redirect("GIT_REDIRECT_STDIN", STD_INPUT_HANDLE, false);
    redirect("GIT_REDIRECT_STDOUT", STD_OUTPUT_HANDLE, true);
    redirect("GIT_REDIRECT_STDERR", STD_ERROR_HANDLE, true);
}

fn redirect(var: &str, which: u32, writing: bool) {
    let Some(value) = std::env::var_os(var).filter(|v| !v.is_empty()) else {
        return;
    };
    let to = match (which, value.to_str()) {
        (STD_ERROR_HANDLE, Some("2>&1")) => STD_OUTPUT_HANDLE,
        (STD_OUTPUT_HANDLE, Some("1>&2")) => STD_ERROR_HANDLE,
        _ => 0,
    };
    // SAFETY: plain Win32 calls on the standard handles of this process;
    // a file handle given to `SetStdHandle` stays open for good.
    unsafe {
        if to != 0 {
            let other = GetStdHandle(to);
            if !other.is_null() {
                SetStdHandle(which, other);
            }
            return;
        }
        let mut options = OpenOptions::new();
        if writing {
            options.append(true).create(true);
        } else {
            options.read(true);
        }
        match options.open(&value) {
            Ok(file) => {
                SetStdHandle(which, file.into_raw_handle().cast());
            }
            Err(e) => {
                let _ = writeln!(
                    std::io::stderr(),
                    "fatal: could not open '{}' for {}: {e}",
                    value.to_string_lossy(),
                    if writing { "writing" } else { "reading" }
                );
                std::process::exit(128);
            }
        }
    }
}
