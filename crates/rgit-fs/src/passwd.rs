// SPDX-License-Identifier: MIT
//! The system's password database on macOS.
//!
//! Elsewhere rgit reads `/etc/passwd` directly (no `unsafe` FFI, see
//! ADR 0003). macOS's `/etc/passwd` only lists system accounts; people
//! are kept in Directory Services, so there the database is asked through
//! `getpwuid_r(3)` and `getpwnam_r(3)`. This is the one place that does.

use std::ffi::{CStr, CString};

/// The fields of a password database entry rgit uses.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PasswdEntry {
    /// The login name.
    pub name: Vec<u8>,
    /// The GECOS field (real name on macOS).
    pub gecos: Vec<u8>,
    /// The home directory.
    pub dir: Vec<u8>,
}

/// The entry of user id `uid`.
pub fn by_uid(uid: u32) -> Option<PasswdEntry> {
    lookup(|pwd, buf, result| {
        // SAFETY: every pointer refers to live storage of the given size.
        unsafe { libc::getpwuid_r(uid, pwd, buf.as_mut_ptr(), buf.len(), result) }
    })
}

/// The entry of login name `name`.
pub fn by_name(name: &[u8]) -> Option<PasswdEntry> {
    let name = CString::new(name).ok()?;
    lookup(|pwd, buf, result| {
        // SAFETY: `name` is NUL-terminated; every other pointer refers to
        // live storage of the given size.
        unsafe { libc::getpwnam_r(name.as_ptr(), pwd, buf.as_mut_ptr(), buf.len(), result) }
    })
}

/// Runs a `getpw*_r` call, growing the string buffer as needed.
fn lookup(
    call: impl Fn(&mut libc::passwd, &mut Vec<libc::c_char>, &mut *mut libc::passwd) -> libc::c_int,
) -> Option<PasswdEntry> {
    // SAFETY: `passwd` is plain old data; all-zero is a valid value.
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let mut buf: Vec<libc::c_char> = vec![0; 4096];
    loop {
        let rc = call(&mut pwd, &mut buf, &mut result);
        if rc == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        break;
    }
    if result.is_null() {
        return None;
    }
    let field = |p: *const libc::c_char| {
        if p.is_null() {
            Vec::new()
        } else {
            // SAFETY: on success the strings are NUL-terminated and live in
            // `buf`, which outlives this closure's use.
            unsafe { CStr::from_ptr(p) }.to_bytes().to_vec()
        }
    };
    Some(PasswdEntry {
        name: field(pwd.pw_name),
        gecos: field(pwd.pw_gecos),
        dir: field(pwd.pw_dir),
    })
}
