// SPDX-License-Identifier: MIT
//! Who owns a path, by security identifier (Windows): what the
//! `safe.directory` check compares instead of user ids.
//!
//! A path is the current user's when its owner is the user of the process
//! token, the default owner of the token, or the Administrators group while
//! the process runs with administrator rights.

use std::ffi::c_void;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;

const TOKEN_QUERY: u32 = 8;
const TOKEN_USER: u32 = 1;
const TOKEN_OWNER: u32 = 4;
const SE_FILE_OBJECT: u32 = 1;
const OWNER_SECURITY_INFORMATION: u32 = 1;

#[link(name = "advapi32")]
unsafe extern "system" {
    fn OpenProcessToken(process: *mut c_void, access: u32, token: *mut *mut c_void) -> i32;
    fn GetTokenInformation(
        token: *mut c_void,
        class: u32,
        info: *mut c_void,
        len: u32,
        needed: *mut u32,
    ) -> i32;
    fn GetNamedSecurityInfoW(
        name: *const u16,
        object: u32,
        info: u32,
        owner: *mut *mut c_void,
        group: *mut *mut c_void,
        dacl: *mut *mut c_void,
        sacl: *mut *mut c_void,
        descriptor: *mut *mut c_void,
    ) -> u32;
    fn GetLengthSid(sid: *mut c_void) -> u32;
    fn IsValidSid(sid: *mut c_void) -> i32;
    fn ConvertSidToStringSidW(sid: *mut c_void, text: *mut *mut u16) -> i32;
    fn LookupAccountSidW(
        system: *const u16,
        sid: *mut c_void,
        name: *mut u16,
        name_len: *mut u32,
        domain: *mut u16,
        domain_len: *mut u32,
        usage: *mut u32,
    ) -> i32;
    fn CheckTokenMembership(token: *mut c_void, sid: *mut c_void, member: *mut i32) -> i32;
}

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentProcess() -> *mut c_void;
    fn CloseHandle(handle: *mut c_void) -> i32;
    fn LocalFree(mem: *mut c_void) -> *mut c_void;
}

/// S-1-5-32-544, BUILTIN\Administrators.
const ADMINISTRATORS: [u8; 16] = [1, 2, 0, 0, 0, 0, 0, 5, 32, 0, 0, 0, 32, 2, 0, 0];

/// A security identifier (its bytes).
#[derive(Clone, PartialEq, Eq)]
pub struct Sid(Vec<u8>);

impl Sid {
    /// # Safety
    /// `p` points to a valid SID.
    unsafe fn copy_from(p: *mut c_void) -> Option<Sid> {
        // SAFETY: `p` is a valid SID per the contract.
        unsafe {
            if p.is_null() || IsValidSid(p) == 0 {
                return None;
            }
            let len = GetLengthSid(p) as usize;
            Some(Sid(std::slice::from_raw_parts(p.cast::<u8>(), len).to_vec()))
        }
    }

    fn as_ptr(&self) -> *mut c_void {
        self.0.as_ptr().cast_mut().cast()
    }

    /// `S-1-5-21-...`.
    #[must_use]
    pub fn to_text(&self) -> String {
        let mut text = std::ptr::null_mut();
        // SAFETY: `self` is a valid SID; the returned string is freed.
        unsafe {
            if ConvertSidToStringSidW(self.as_ptr(), &mut text) == 0 {
                return String::new();
            }
            let mut n = 0;
            while *text.add(n) != 0 {
                n += 1;
            }
            let s = String::from_utf16_lossy(std::slice::from_raw_parts(text, n));
            LocalFree(text.cast());
            s
        }
    }

    /// `DOMAIN/name (S-1-...)`, as git writes it; only the SID when the
    /// account cannot be looked up.
    #[must_use]
    pub fn describe(&self) -> String {
        // On ERROR_INSUFFICIENT_BUFFER the lengths hold the sizes needed
        // (with the NUL), so the second round has room.
        let (mut name, mut domain) = (vec![0u16; 256], vec![0u16; 256]);
        let (mut name_len, mut domain_len, mut usage) = (256u32, 256u32, 0u32);
        let mut ok = 0;
        for _ in 0..2 {
            // SAFETY: the buffers have the sizes passed along.
            ok = unsafe {
                LookupAccountSidW(
                    std::ptr::null(),
                    self.as_ptr(),
                    name.as_mut_ptr(),
                    &mut name_len,
                    domain.as_mut_ptr(),
                    &mut domain_len,
                    &mut usage,
                )
            };
            if ok != 0 || (name_len as usize <= name.len() && domain_len as usize <= domain.len()) {
                break;
            }
            name.resize(name_len as usize, 0);
            domain.resize(domain_len as usize, 0);
        }
        let sid = self.to_text();
        if ok == 0 {
            return sid;
        }
        let name = String::from_utf16_lossy(&name[..(name_len as usize).min(name.len())]);
        let domain = String::from_utf16_lossy(&domain[..(domain_len as usize).min(domain.len())]);
        if domain.is_empty() {
            format!("{name} ({sid})")
        } else {
            format!("{domain}/{name} ({sid})")
        }
    }
}

fn token_sid(class: u32) -> Option<Sid> {
    // SAFETY: plain Win32 calls with buffers of the sizes passed; the token
    // handle is closed before returning.
    unsafe {
        let mut token = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) == 0 {
            return None;
        }
        let mut needed = 0u32;
        GetTokenInformation(token, class, std::ptr::null_mut(), 0, &mut needed);
        let mut buf = vec![0u64; (needed as usize).div_ceil(8).max(1)];
        let ok = GetTokenInformation(token, class, buf.as_mut_ptr().cast(), needed, &mut needed);
        CloseHandle(token);
        if ok == 0 {
            return None;
        }
        // TOKEN_USER and TOKEN_OWNER both start with the SID pointer.
        Sid::copy_from(*buf.as_ptr().cast::<*mut c_void>())
    }
}

/// The user of the process.
#[must_use]
pub fn current_user() -> Option<Sid> {
    token_sid(TOKEN_USER)
}

/// The owner of the file or directory `path`.
#[must_use]
pub fn owner_of(path: &Path) -> Option<Sid> {
    let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
    let mut owner = std::ptr::null_mut();
    let mut descriptor = std::ptr::null_mut();
    // SAFETY: `wide` is NUL-terminated; the descriptor owns the memory the
    // owner points to and is freed after the copy.
    unsafe {
        let rc = GetNamedSecurityInfoW(
            wide.as_ptr(),
            SE_FILE_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            &mut descriptor,
        );
        if rc != 0 {
            return None;
        }
        let sid = Sid::copy_from(owner);
        LocalFree(descriptor);
        sid
    }
}

/// Whether `path` belongs to the current user (see the module text).
#[must_use]
pub fn owned_by_current_user(path: &Path) -> bool {
    let Some(owner) = owner_of(path) else {
        return false;
    };
    if token_sid(TOKEN_USER).is_some_and(|me| me == owner)
        || token_sid(TOKEN_OWNER).is_some_and(|me| me == owner)
    {
        return true;
    }
    if owner.0 == ADMINISTRATORS {
        let mut member = 0i32;
        // SAFETY: the SID is valid; a null token means the thread's token.
        let ok = unsafe { CheckTokenMembership(std::ptr::null_mut(), owner.as_ptr(), &mut member) };
        return ok != 0 && member != 0;
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_new_directory_is_ours() {
        let dir = std::env::temp_dir().join(format!("rgit-fs-owner-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(owned_by_current_user(&dir));
        assert!(current_user().unwrap().to_text().starts_with("S-1-"));
        assert!(!owned_by_current_user(&dir.join("missing")));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `C:\Windows\Temp`, `C:\ProgramData` and `C:\Users` belong to SYSTEM
    /// on a stock installation; the test only reads, and does nothing where
    /// none of them does.
    #[test]
    fn a_path_owned_by_system_is_not_ours() {
        let root = std::env::var("SystemDrive").unwrap_or_else(|_| "C:".into());
        let system_owned = [
            std::path::PathBuf::from(format!("{root}\\Windows\\Temp")),
            std::path::PathBuf::from(format!("{root}\\ProgramData")),
            std::path::PathBuf::from(format!("{root}\\Users")),
        ]
        .into_iter()
        .find(|p| owner_of(p).is_some_and(|o| o.to_text() == "S-1-5-18"));
        let Some(path) = system_owned else {
            return;
        };
        let owner = owner_of(&path).unwrap();
        assert!(
            owner.describe().ends_with("(S-1-5-18)"),
            "{}",
            owner.describe()
        );
        let me = current_user().unwrap();
        assert_eq!(owned_by_current_user(&path), me == owner);
    }

    #[test]
    fn describe_names_the_account() {
        let me = current_user().unwrap();
        let text = me.describe();
        assert!(text.ends_with(&format!("({})", me.to_text())), "{text}");
    }
}
