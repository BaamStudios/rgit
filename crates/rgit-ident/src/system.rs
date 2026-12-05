// SPDX-License-Identifier: MIT
//! What the system says about the current user, for guessing an identity.
//!
//! The guessed name is the full name from the password database (the
//! GECOS field up to the first `,`, with `&` standing for the capitalised
//! login name). The guessed email is `<login>@<mail domain>`, where the
//! domain is the first line of `/etc/mailname`, else the host name if it
//! contains a dot, else the fully qualified name found for the host name
//! in `/etc/hosts`; failing all that it is `<host name>.(none)` and the
//! address counts as bogus.
//!
//! rgit reads `/etc/passwd` and `/etc/hosts` directly instead of calling
//! `getpwuid` and `getaddrinfo` (no `unsafe` FFI, see ADR 0003), so users
//! and host names that only NSS (LDAP, DNS) knows are not found. macOS is
//! the exception for the user: its `/etc/passwd` only lists system
//! accounts (people are kept in Directory Services), so there the
//! password database is asked through `getpwuid_r`.

use bstr::{BString, ByteSlice};

/// Everything needed to guess an identity.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UserInfo {
    /// The login name; `None` if the user is not in the password database.
    pub login: Option<BString>,
    /// The full name derived from the GECOS field (may be empty).
    pub full_name: BString,
    /// The mail domain.
    pub domain: String,
    /// The domain had to be made up (`<host>.(none)`).
    pub domain_bogus: bool,
}

impl UserInfo {
    /// Look up the current user and host.
    pub fn from_system() -> Self {
        #[cfg(windows)]
        let (login, full_name) = (
            rgit_fs::path::current_user_name().map(BString::from),
            // Git for Windows has no GECOS field: its stand-in is "unknown".
            BString::from("unknown"),
        );
        #[cfg(not(windows))]
        let (login, full_name) = {
            #[cfg(target_os = "macos")]
            let entry = system_passwd_entry(current_uid());
            #[cfg(not(target_os = "macos"))]
            let entry = {
                let passwd = std::fs::read("/etc/passwd").unwrap_or_default();
                passwd_entry(&passwd, current_uid())
            };
            match entry {
                Some((login, gecos)) => {
                    let full = full_name_from_gecos(&gecos, &login);
                    (Some(login), full)
                }
                None => (None, BString::default()),
            }
        };
        let mailname = std::fs::read("/etc/mailname").ok();
        let hosts = std::fs::read("/etc/hosts").unwrap_or_default();
        let (domain, domain_bogus) = mail_domain(mailname.as_deref(), &hostname(), &hosts);
        UserInfo {
            login,
            full_name,
            domain,
            domain_bogus,
        }
    }
}

#[cfg(unix)]
fn current_uid() -> u32 {
    rustix::process::getuid().as_raw()
}

#[cfg(not(any(unix, windows)))]
fn current_uid() -> u32 {
    u32::MAX
}

/// The (login, GECOS) of `uid` from the system's password database
/// (Directory Services on macOS).
#[cfg(target_os = "macos")]
fn system_passwd_entry(uid: u32) -> Option<(BString, BString)> {
    use std::ffi::CStr;
    // SAFETY: `passwd` is plain old data; all-zero is a valid value.
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    let mut buf: Vec<libc::c_char> = vec![0; 4096];
    loop {
        // SAFETY: every pointer refers to live storage of the given size.
        let rc =
            unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) };
        if rc == libc::ERANGE && buf.len() < 1 << 20 {
            buf.resize(buf.len() * 2, 0);
            continue;
        }
        break;
    }
    if result.is_null() || pwd.pw_name.is_null() {
        return None;
    }
    // SAFETY: on success the strings are NUL-terminated and live in `buf`.
    let login = unsafe { CStr::from_ptr(pwd.pw_name) }.to_bytes().into();
    let gecos = if pwd.pw_gecos.is_null() {
        BString::default()
    } else {
        // SAFETY: as above.
        unsafe { CStr::from_ptr(pwd.pw_gecos) }.to_bytes().into()
    };
    Some((login, gecos))
}

/// The host name (`uname -n`).
pub fn hostname() -> String {
    #[cfg(unix)]
    {
        let uts = rustix::system::uname();
        String::from_utf8_lossy(uts.nodename().to_bytes()).into_owned()
    }
    #[cfg(not(unix))]
    {
        #[cfg(windows)]
        if let Some(name) = rgit_fs::path::computer_name() {
            return name;
        }
        std::env::var("COMPUTERNAME").unwrap_or_else(|_| "localhost".into())
    }
}

/// The (login, GECOS) of `uid` in `/etc/passwd` content.
pub fn passwd_entry(passwd: &[u8], uid: u32) -> Option<(BString, BString)> {
    let uid = uid.to_string();
    for line in passwd.lines() {
        let fields: Vec<&[u8]> = line.split(|&b| b == b':').collect();
        if fields.len() >= 5 && fields[2] == uid.as_bytes() {
            return Some((fields[0].into(), fields[4].into()));
        }
    }
    None
}

/// The full name in a GECOS field: up to the first `,`, `&` replaced by
/// the login name with its first letter in upper case.
pub fn full_name_from_gecos(gecos: &[u8], login: &[u8]) -> BString {
    let field = gecos.split(|&b| b == b',').next().unwrap_or_default();
    let mut out = BString::default();
    for &b in field {
        if b == b'&' {
            if let Some((first, rest)) = login.split_first() {
                out.push(first.to_ascii_uppercase());
                out.extend_from_slice(rest);
            }
        } else {
            out.push(b);
        }
    }
    out
}

/// The mail domain and whether it is made up, from `/etc/mailname`
/// content, the host name and `/etc/hosts` content.
pub fn mail_domain(mailname: Option<&[u8]>, host: &str, hosts: &[u8]) -> (String, bool) {
    if let Some(m) = mailname {
        let first = m.lines().next().unwrap_or_default().trim_ascii();
        if !first.is_empty() {
            return (first.to_str_lossy().into_owned(), false);
        }
    }
    if host.contains('.') {
        return (host.to_owned(), false);
    }
    if let Some(fqdn) = canonical_from_hosts(hosts, host) {
        if fqdn.contains('.') {
            return (fqdn, false);
        }
    }
    (format!("{host}.(none)"), true)
}

/// The canonical (first) name of the `/etc/hosts` line that lists `host`.
fn canonical_from_hosts(hosts: &[u8], host: &str) -> Option<String> {
    for line in hosts.lines() {
        let line = match line.find_byte(b'#') {
            Some(i) => &line[..i],
            None => line,
        };
        let mut names = line.fields_with(|c| c.is_ascii_whitespace()).skip(1);
        let Some(canonical) = names.next() else {
            continue;
        };
        let matches = canonical.eq_ignore_ascii_case(host.as_bytes())
            || names.any(|n| n.eq_ignore_ascii_case(host.as_bytes()));
        if matches {
            return Some(canonical.to_str_lossy().into_owned());
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gecos() {
        assert_eq!(full_name_from_gecos(b"Pat Doe,Room 1,,", b"pat"), "Pat Doe");
        assert_eq!(full_name_from_gecos(b"& Doe", b"pat"), "Pat Doe");
        assert_eq!(full_name_from_gecos(b"", b"pat"), "");
    }

    #[test]
    fn passwd() {
        let data = b"root:x:0:0:root:/root:/bin/bash\nu:x:1000:1000:U Ser,,:/home/u:/bin/sh\n";
        assert_eq!(
            passwd_entry(data, 1000),
            Some(("u".into(), "U Ser,,".into()))
        );
        assert_eq!(passwd_entry(data, 7), None);
    }

    #[test]
    fn domain() {
        assert_eq!(
            mail_domain(Some(b"mail.example.org\n"), "desk", b""),
            ("mail.example.org".into(), false)
        );
        assert_eq!(
            mail_domain(None, "desk.example.org", b""),
            ("desk.example.org".into(), false)
        );
        let hosts = b"127.0.0.1 localhost\n10.0.0.2 desk.lan desk # me\n";
        assert_eq!(mail_domain(None, "desk", hosts), ("desk.lan".into(), false));
        assert_eq!(mail_domain(None, "box", hosts), ("box.(none)".into(), true));
        assert_eq!(
            mail_domain(Some(b"\n"), "box", b""),
            ("box.(none)".into(), true)
        );
    }
}
