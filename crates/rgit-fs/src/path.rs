// SPDX-License-Identifier: MIT
//! The form of paths on the platforms rgit runs on.
//!
//! git keeps paths in one form on every platform: components are joined
//! with `/`. Git for Windows converts what the system reports (the current
//! directory, resolved paths) to that form and never shows the `\\?\`
//! prefix; strings that come from the user (environment variables,
//! configuration values, command-line arguments) stay as they were typed.
//! The helpers of this module are the single place for those rules; on
//! other platforms they do nothing beyond what `std` does.
//!
//! * [`is_absolute`], [`is_absolute_bytes`]: what git treats as an absolute
//!   path (on Windows also `/x` and `\x` without a drive, and `C:x`).
//! * [`current_dir`], [`canonicalize`]: the system's answer in git's form.
//! * [`simplified`], [`to_slash`], [`join`], [`relative`]: the conversions
//!   themselves.

use std::io;
use std::path::{Path, PathBuf};

/// `path` as the system opens it: on Windows `/dev/null` is the device
/// `NUL` (Git for Windows maps it the same way when it opens a file).
#[must_use]
pub fn native_open_path(path: &Path) -> std::borrow::Cow<'_, Path> {
    if cfg!(windows) && path == Path::new("/dev/null") {
        return std::borrow::Cow::Owned(PathBuf::from("NUL"));
    }
    std::borrow::Cow::Borrowed(path)
}

/// Whether `path` names the null device: `/dev/null`, and on Windows
/// also `nul` in any case (what MSYS turns `/dev/null` into). Windows
/// cannot `stat` the device (`Incorrect function`); it reads as empty
/// and swallows writes.
#[must_use]
pub fn is_null_device(path: impl AsRef<Path>) -> bool {
    let p = path.as_ref().as_os_str();
    p == "/dev/null" || (cfg!(windows) && p.eq_ignore_ascii_case("nul"))
}

/// Whether git treats `path` as absolute.
///
/// On Windows this differs from [`Path::is_absolute`]: a path that starts
/// with a directory separator (`/x`, `\x`) or with a drive (`C:/x`, also
/// the drive-relative `C:x`) is absolute for git. Elsewhere a path is
/// absolute when it starts with `/`.
#[must_use]
pub fn is_absolute(path: impl AsRef<Path>) -> bool {
    is_absolute_bytes(path.as_ref().as_os_str().as_encoded_bytes())
}

/// [`is_absolute`] for a path held as bytes (configuration values,
/// environment variables).
#[must_use]
pub fn is_absolute_bytes(path: &[u8]) -> bool {
    absolute_for(path, cfg!(windows))
}

/// The length of the drive prefix (`C:`) of `path`: 2 or 0. Always 0 on
/// platforms without drives.
#[must_use]
pub fn drive_prefix_len(path: &[u8]) -> usize {
    if cfg!(windows) { drive_len(path) } else { 0 }
}

/// Whether `b` separates directories in a path typed by the user (`/`, and
/// `\` on Windows).
#[must_use]
pub fn is_separator(b: u8) -> bool {
    b == b'/' || (cfg!(windows) && b == b'\\')
}

fn drive_len(path: &[u8]) -> usize {
    match path {
        [letter, b':', ..] if letter.is_ascii_alphabetic() => 2,
        _ => 0,
    }
}

fn absolute_for(path: &[u8], windows: bool) -> bool {
    match path.first() {
        Some(b'/') => true,
        Some(b'\\') => windows,
        _ => windows && drive_len(path) == 2,
    }
}

/// The current directory in git's form (see the module documentation).
/// On Windows symbolic links and junctions in it are resolved, as Git for
/// Windows' `getcwd` does (`GetFinalPathNameByHandle`): in a directory
/// reached through a link the work tree is the link's target.
///
/// # Errors
/// The error of [`std::env::current_dir`].
pub fn current_dir() -> io::Result<PathBuf> {
    let dir = std::env::current_dir()?;
    #[cfg(windows)]
    let dir = std::fs::canonicalize(&dir).unwrap_or(dir);
    Ok(to_slash(simplified(dir)))
}

/// [`std::fs::canonicalize`] without the `\\?\` prefix Windows adds to the
/// result, and with `/` as the separator. The prefix switches off the interpretation of `/` and `..`, so
/// a path joined to such a result does not name what it names in any
/// other form, and git never prints it.
///
/// # Errors
/// The error of [`std::fs::canonicalize`].
pub fn canonicalize(path: impl AsRef<Path>) -> io::Result<PathBuf> {
    std::fs::canonicalize(path).map(|p| to_slash(simplified(p)))
}

/// `path` without a leading `\\?\` (`\\?\C:\x` becomes `C:\x`,
/// `\\?\UNC\server\share` becomes `\\server\share`). Other paths, and all
/// paths outside Windows, are returned unchanged.
#[must_use]
pub fn simplified(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        match strip_verbatim(&wide) {
            Some(plain) => PathBuf::from(std::ffi::OsString::from_wide(&plain)),
            None => path,
        }
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// `path` with `/` in place of every `\` on Windows; unchanged elsewhere
/// (where `\` is an ordinary character of a name).
#[must_use]
pub fn to_slash(path: PathBuf) -> PathBuf {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::{OsStrExt, OsStringExt};
        let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
        if !wide.contains(&BACKSLASH) {
            return path;
        }
        slashes(&mut wide);
        PathBuf::from(std::ffi::OsString::from_wide(&wide))
    }
    #[cfg(not(windows))]
    {
        path
    }
}

/// `base` and `rel` joined with `/`, the separator git uses on every
/// platform ([`Path::join`] inserts `\` on Windows). An absolute `rel`
/// (in git's sense, [`is_absolute`]) replaces `base`, an empty `base`
/// yields `rel`.
#[must_use]
pub fn join(base: impl AsRef<Path>, rel: impl AsRef<Path>) -> PathBuf {
    let (base, rel) = (base.as_ref(), rel.as_ref());
    if is_absolute(rel) || base.as_os_str().is_empty() {
        return rel.to_path_buf();
    }
    let mut out = base.as_os_str().to_os_string();
    let ends_with_separator = out
        .as_encoded_bytes()
        .last()
        .is_some_and(|&b| is_separator(b));
    if !ends_with_separator {
        out.push("/");
    }
    out.push(rel.as_os_str());
    PathBuf::from(out)
}

/// [`join`] as a method, for chains like `dir.join_git("worktrees").join_git(id)`.
pub trait JoinGit {
    /// `self` and `rel` joined with `/` (see [`join`]).
    #[must_use]
    fn join_git(&self, rel: impl AsRef<Path>) -> PathBuf;
}

impl JoinGit for Path {
    fn join_git(&self, rel: impl AsRef<Path>) -> PathBuf {
        join(self, rel)
    }
}

impl JoinGit for PathBuf {
    fn join_git(&self, rel: impl AsRef<Path>) -> PathBuf {
        join(self, rel)
    }
}

/// `target` relative to the directory `base` (both absolute, normalised),
/// with `/` between the components on every platform (`../x`, `.` for the
/// same directory). When there is nothing in common that a relative path
/// could start from (different drives on Windows), `target` itself.
#[must_use]
pub fn relative(target: &Path, base: &Path) -> PathBuf {
    use std::path::Component;
    let t: Vec<Component> = target.components().collect();
    let b: Vec<Component> = base.components().collect();
    if let (Some(Component::Prefix(x)), Some(Component::Prefix(y))) = (t.first(), b.first()) {
        if x != y {
            return target.to_path_buf();
        }
    }
    let common = t.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let mut parts: Vec<&std::ffi::OsStr> = Vec::new();
    for _ in common..b.len() {
        parts.push("..".as_ref());
    }
    for c in &t[common..] {
        parts.push(c.as_os_str());
    }
    if parts.is_empty() {
        return PathBuf::from(".");
    }
    let mut out = std::ffi::OsString::new();
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            out.push("/");
        }
        out.push(part);
    }
    PathBuf::from(out)
}

#[cfg_attr(not(windows), allow(dead_code))]
const BACKSLASH: u16 = b'\\' as u16;

#[cfg_attr(not(windows), allow(dead_code))]
fn slashes(wide: &mut [u16]) {
    for unit in wide {
        if *unit == BACKSLASH {
            *unit = u16::from(b'/');
        }
    }
}

/// The plain form of a `\\?\` path (UTF-16 units), `None` when `wide` has
/// no such prefix or names something without a plain form (a device, a
/// volume GUID).
#[cfg_attr(not(windows), allow(dead_code))]
fn strip_verbatim(wide: &[u16]) -> Option<Vec<u16>> {
    const VERBATIM: [u16; 4] = [BACKSLASH, BACKSLASH, b'?' as u16, BACKSLASH];
    const UNC: [u16; 4] = [b'U' as u16, b'N' as u16, b'C' as u16, BACKSLASH];
    let rest = wide.strip_prefix(&VERBATIM)?;
    if let Some(share) = rest.strip_prefix(&UNC) {
        let mut out = vec![BACKSLASH, BACKSLASH];
        out.extend_from_slice(share);
        return Some(out);
    }
    let is_letter = |unit: u16| u8::try_from(unit).is_ok_and(|b| b.is_ascii_alphabetic());
    match rest {
        [letter, colon, ..] if is_letter(*letter) && *colon == u16::from(b':') => {
            Some(rest.to_vec())
        }
        _ => None,
    }
}

/// The name of the current user (`GetUserNameW`), as Git for Windows takes
/// it for guessing an identity.
#[cfg(windows)]
#[must_use]
pub fn current_user_name() -> Option<String> {
    #[link(name = "advapi32")]
    unsafe extern "system" {
        fn GetUserNameW(buffer: *mut u16, size: *mut u32) -> i32;
    }
    let mut buf = [0u16; 257];
    let mut len = buf.len() as u32;
    // SAFETY: the buffer is valid for `len` UTF-16 units; on success `len`
    // counts them including the terminating NUL.
    let ok = unsafe { GetUserNameW(buf.as_mut_ptr(), &mut len) };
    if ok == 0 || len == 0 {
        return None;
    }
    let name = String::from_utf16_lossy(&buf[..(len as usize - 1)]);
    (!name.is_empty()).then_some(name)
}

/// The computer name (`GetComputerNameW`), what `gethostname` returns on
/// Windows; does not depend on the environment.
#[cfg(windows)]
#[must_use]
pub fn computer_name() -> Option<String> {
    unsafe extern "system" {
        fn GetComputerNameW(buffer: *mut u16, size: *mut u32) -> i32;
    }
    let mut buf = [0u16; 64];
    let mut len = buf.len() as u32;
    // SAFETY: the buffer is valid for `len` UTF-16 units; on success `len`
    // is the number of units written, without the terminating NUL.
    let ok = unsafe { GetComputerNameW(buf.as_mut_ptr(), &mut len) };
    if ok == 0 || len == 0 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..len as usize]))
}

/// The UTF-16 name Git for Windows gives the system for the byte string
/// `bytes` (observed with Git for Windows 2.56.1): valid UTF-8 is decoded,
/// surrogates encoded in UTF-8 become lone surrogates; a byte that does not
/// belong to a valid sequence becomes the character of the same number
/// (`E9` is U+00E9), except bytes `80`..=`9F` (control characters), which
/// become their two lowercase hexadecimal digits. The system's names go
/// back the other way with lone surrogates as U+FFFD
/// ([`std::ffi::OsStr::to_string_lossy`]).
#[must_use]
pub fn windows_units(bytes: &[u8]) -> Vec<u16> {
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        let b = bytes[i];
        let (need, lo, hi) = match b {
            0x00..=0x7f => {
                out.push(u16::from(b));
                i += 1;
                continue;
            }
            0xc2..=0xdf => (1, 0x80, 0xbf),
            0xe0 => (2, 0xa0, 0xbf),
            0xe1..=0xef => (2, 0x80, 0xbf),
            0xf0 => (3, 0x90, 0xbf),
            0xf1..=0xf3 => (3, 0x80, 0xbf),
            0xf4 => (3, 0x80, 0x8f),
            _ => (0, 0, 0),
        };
        let valid = need > 0
            && i + need < bytes.len()
            && bytes[i + 1] >= lo
            && bytes[i + 1] <= hi
            && bytes[i + 2..=i + need].iter().all(|c| c & 0xc0 == 0x80);
        if !valid {
            if (0x80..=0x9f).contains(&b) {
                for d in [b >> 4, b & 15] {
                    out.push(u16::from(b"0123456789abcdef"[usize::from(d)]));
                }
            } else {
                out.push(u16::from(b));
            }
            i += 1;
            continue;
        }
        let mut cp = u32::from(b) & (0x7f >> (need + 1));
        for c in &bytes[i + 1..=i + need] {
            cp = (cp << 6) | u32::from(c & 0x3f);
        }
        i += need + 1;
        if let Some(c) = char::from_u32(cp) {
            let mut buf = [0u16; 2];
            out.extend_from_slice(c.encode_utf16(&mut buf));
        } else {
            // An encoded surrogate: a lone UTF-16 unit.
            out.push(u16::try_from(cp).unwrap_or(0xfffd));
        }
    }
    out
}

/// Windows cannot open a file or directory whose name ends in a space or a
/// dot through its ordinary interface: it strips them, and names another
/// file. Git for Windows finds nothing there (`No such file or directory`);
/// so does this check, for the last component of `path`. Never fails
/// elsewhere.
///
/// # Errors
/// `ERROR_PATH_NOT_FOUND` for such a name.
pub fn check_win32_name(path: &Path) -> io::Result<()> {
    if cfg!(windows) {
        let name = path.file_name().map_or(&[][..], |n| n.as_encoded_bytes());
        if matches!(name.last(), Some(b' ' | b'.')) && name != b"." && name != b".." {
            return Err(io::Error::from_raw_os_error(3));
        }
    }
    Ok(())
}

/// Whether `name` (one path component) is a DOS device name Windows opens
/// as a device whatever the directory: `CON`, `PRN`, `AUX`, `NUL`,
/// `COM1`..`COM9`, `LPT1`..`LPT9`, in any case, also with an extension
/// (`con.txt`). Always `false` elsewhere.
#[must_use]
pub fn is_reserved_device_name(name: &[u8]) -> bool {
    if !cfg!(windows) {
        return false;
    }
    let stem = name.split(|&b| b == b'.').next().unwrap_or(name);
    let stem = stem.strip_suffix(b" ").unwrap_or(stem);
    let upper = stem.to_ascii_uppercase();
    matches!(upper.as_slice(), b"CON" | b"PRN" | b"AUX" | b"NUL")
        || (upper.len() == 4
            && (upper.starts_with(b"COM") || upper.starts_with(b"LPT"))
            && (b'1'..=b'9').contains(&upper[3]))
}

/// Whether `path` exists under the name it has, as a directory listing
/// spells it (in any case): Git for Windows does not find a file by a name
/// Windows maps to another (`.git.`, `GIT~1`, `.git::$INDEX_ALLOCATION`).
/// `path` is checked with a plain `lstat` elsewhere.
#[must_use]
pub fn exists_as_named(path: &Path) -> bool {
    if !cfg!(windows) {
        return std::fs::symlink_metadata(path).is_ok();
    }
    // Windows strips trailing spaces and dots from the directories on the
    // way (`.git...\config` is `.git\config`); the last name must be there
    // as it is spelled.
    let mut stripped = PathBuf::new();
    let mut parts = path.components().peekable();
    let mut last = None;
    while let Some(c) = parts.next() {
        match c {
            std::path::Component::Normal(n) if parts.peek().is_some() => {
                let text = n.to_string_lossy();
                let trimmed = text.trim_end_matches([' ', '.']);
                stripped.push(if trimmed.is_empty() { &*text } else { trimmed });
            }
            std::path::Component::Normal(n) => last = Some(n.to_owned()),
            other => stripped.push(other.as_os_str()),
        }
    }
    let Some(name) = last else {
        return std::fs::symlink_metadata(path).is_ok();
    };
    if name == "." || name == ".." {
        return std::fs::symlink_metadata(stripped.join(&name)).is_ok();
    }
    let parent = if stripped.as_os_str().is_empty() {
        PathBuf::from(".")
    } else {
        stripped.clone()
    };
    let want = name.to_string_lossy().to_lowercase();
    std::fs::read_dir(parent).is_ok_and(|rd| {
        rd.flatten()
            .any(|e| e.file_name().to_string_lossy().to_lowercase() == want)
    })
}

/// The name the system reports (`name`) as the bytes git keeps. On Windows
/// a lone surrogate is U+FFFD (Git for Windows converts that way); elsewhere
/// the bytes of the name.
#[must_use]
pub fn bytes_of_os(name: &std::ffi::OsStr) -> std::borrow::Cow<'_, [u8]> {
    if cfg!(windows) {
        match name.to_string_lossy() {
            std::borrow::Cow::Borrowed(s) => std::borrow::Cow::Borrowed(s.as_bytes()),
            std::borrow::Cow::Owned(s) => std::borrow::Cow::Owned(s.into_bytes()),
        }
    } else {
        std::borrow::Cow::Borrowed(name.as_encoded_bytes())
    }
}

/// `bytes` (a path as git keeps it) as the system's name for it. On Unix
/// the bytes themselves; elsewhere what Git for Windows makes of them
/// ([`windows_units`]).
#[must_use]
pub fn os_string_from_bytes(bytes: &[u8]) -> std::ffi::OsString {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        std::ffi::OsStr::from_bytes(bytes).to_owned()
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStringExt;
        if bytes.is_ascii() {
            // ASCII is the same in every encoding.
            return std::ffi::OsString::from(String::from_utf8_lossy(bytes).into_owned());
        }
        std::ffi::OsString::from_wide(&windows_units(bytes))
    }
    #[cfg(not(any(unix, windows)))]
    {
        std::ffi::OsString::from(String::from_utf16_lossy(&windows_units(bytes)))
    }
}

/// [`os_string_from_bytes`] as a path.
#[must_use]
pub fn path_from_bytes(bytes: &[u8]) -> PathBuf {
    PathBuf::from(os_string_from_bytes(bytes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().collect()
    }

    #[test]
    fn relative_paths() {
        let r = |t: &str, b: &str| relative(Path::new(t), Path::new(b));
        assert_eq!(r("/a/b/c", "/a/b"), Path::new("c"));
        assert_eq!(r("/a/b", "/a/b/c/d"), Path::new("../.."));
        assert_eq!(r("/a/x/y", "/a/b/c"), Path::new("../../x/y"));
        assert_eq!(r("/a/b", "/a/b"), Path::new("."));
    }

    #[cfg(windows)]
    #[test]
    fn relative_paths_windows() {
        let r = |t: &str, b: &str| relative(Path::new(t), Path::new(b));
        assert_eq!(r("C:/w/main/.git", "C:/w/wt"), Path::new("../main/.git"));
        assert_eq!(r("D:/x", "C:/w"), Path::new("D:/x"));
    }

    #[test]
    fn absolute_paths() {
        for windows in [false, true] {
            assert!(absolute_for(b"/a", windows));
            assert!(!absolute_for(b"a/b", windows));
            assert!(!absolute_for(b"", windows));
            assert!(!absolute_for(b"./a", windows));
        }
        assert!(absolute_for(b"\\a", true));
        assert!(absolute_for(b"C:/a", true));
        assert!(absolute_for(b"c:\\a", true));
        assert!(absolute_for(b"C:a", true));
        assert!(absolute_for(b"\\\\server\\share", true));
        assert!(!absolute_for(b"1:/a", true));
        assert!(!absolute_for(b"\\a", false));
        assert!(!absolute_for(b"C:/a", false));
    }

    #[test]
    fn verbatim_prefixes() {
        let plain = |s: &str| strip_verbatim(&wide(s)).map(|w| String::from_utf16(&w).unwrap());
        assert_eq!(plain(r"\\?\C:\a\b").as_deref(), Some(r"C:\a\b"));
        assert_eq!(plain(r"\\?\c:\").as_deref(), Some(r"c:\"));
        assert_eq!(
            plain(r"\\?\UNC\server\share\x").as_deref(),
            Some(r"\\server\share\x")
        );
        assert_eq!(plain(r"C:\a"), None);
        assert_eq!(plain(r"\\server\share"), None);
        assert_eq!(plain(r"\\?\Volume{0a1b}\x"), None);
        assert_eq!(plain(r"\\?\"), None);
    }

    #[test]
    fn slash_form() {
        let mut w = wide(r"C:\a\b/c");
        slashes(&mut w);
        assert_eq!(String::from_utf16(&w).unwrap(), "C:/a/b/c");
    }

    #[test]
    fn joins_with_a_slash() {
        assert_eq!(join(Path::new("a"), "b"), Path::new("a/b"));
        assert_eq!(join(Path::new("a/"), "b/c"), Path::new("a/b/c"));
        assert_eq!(join(Path::new("a"), "/b"), Path::new("/b"));
        assert_eq!(join(Path::new(""), "b"), Path::new("b"));
        assert_eq!(
            join(Path::new("sub"), "../x")
                .as_os_str()
                .as_encoded_bytes(),
            b"sub/../x"
        );
    }

    #[test]
    fn current_directory_is_plain() {
        let dir = current_dir().unwrap();
        assert!(is_absolute(&dir));
        let bytes = dir.as_os_str().as_encoded_bytes();
        assert!(!bytes.starts_with(br"\\?\"));
        if cfg!(windows) {
            assert!(!bytes.contains(&b'\\'));
        }
        let real = canonicalize(&dir).unwrap();
        assert!(!real.as_os_str().as_encoded_bytes().starts_with(br"\\?\"));
    }

    fn units(b: &[u8]) -> String {
        windows_units(b)
            .iter()
            .map(|u| format!("{u:04X}"))
            .collect::<Vec<_>>()
            .join(" ")
    }

    #[test]
    fn invalid_bytes_map_as_git_for_windows_does() {
        // Observed on disk with Git for Windows 2.56.1.
        assert_eq!(units(b"a\xe9b"), "0061 00E9 0062");
        assert_eq!(units(b"a\xc3"), "0061 00C3");
        assert_eq!(units(b"a\xc3\xa9b"), "0061 00E9 0062");
        assert_eq!(units(b"a\xe2\x82b"), "0061 00E2 0038 0032 0062");
        assert_eq!(units(b"a\x80b"), "0061 0038 0030 0062");
        assert_eq!(units(b"a\x9fb"), "0061 0039 0066 0062");
        assert_eq!(units(b"a\xa9b"), "0061 00A9 0062");
        assert_eq!(units(b"a\xff\xfeb"), "0061 00FF 00FE 0062");
        assert_eq!(units(b"a\xc0\x80b"), "0061 00C0 0038 0030 0062");
        assert_eq!(units(b"a\xc1\xbfb"), "0061 00C1 00BF 0062");
        assert_eq!(
            units(b"a\xe0\x80\x80b"),
            "0061 00E0 0038 0030 0038 0030 0062"
        );
        assert_eq!(
            units(b"a\xf0\x9f\x98b"),
            "0061 00F0 0039 0066 0039 0038 0062"
        );
        assert_eq!(
            units(b"a\xf4\x90\x80\x80b"),
            "0061 00F4 0039 0030 0038 0030 0038 0030 0062"
        );
        assert_eq!(
            units(b"a\xf5\x80\x80\x80b"),
            "0061 00F5 0038 0030 0038 0030 0038 0030 0062"
        );
        assert_eq!(units(b"a\xe9\xe9b"), "0061 00E9 00E9 0062");
        assert_eq!(units(b"a\xc3\xa9\xa9b"), "0061 00E9 00A9 0062");
        assert_eq!(units(b"a\xe2\x82\xac\x80b"), "0061 20AC 0038 0030 0062");
        // Surrogates encoded in UTF-8 stay lone surrogates.
        assert_eq!(units(b"a\xed\xa0\x80b"), "0061 D800 0062");
        assert_eq!(units(b"a\xed\xbf\xbfb"), "0061 DFFF 0062");
        // Valid text, including a character outside the BMP.
        assert_eq!(units("a\u{1f600}".as_bytes()), "0061 D83D DE00");
    }
}
