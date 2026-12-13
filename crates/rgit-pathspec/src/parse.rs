// SPDX-License-Identifier: MIT

//! Parsing pathspec arguments: magic, prefix and normalisation.

use crate::attr::AttrSpec;
use crate::wildmatch::first_glob_special;
use crate::{GlobalFlags, Magic, MagicWord, PathspecError};

/// What an exclude-only pathspec (`:!foo` without any positive pathspec)
/// subtracts from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImplicitBase {
    /// Everything below the current directory (`ls-files`, `archive`).
    #[default]
    Cwd,
    /// The whole work tree (`add`, `commit`, `reset`, `stash`, ...).
    Top,
}

/// Settings for [`crate::Pathspec::parse`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseOptions {
    /// Current directory relative to the top of the work tree: empty at the
    /// top, otherwise with a trailing slash (`"sub/dir/"`).
    pub prefix: Vec<u8>,
    /// Absolute path of the work tree. Absolute pathspecs below it are made
    /// relative; it also appears in "outside repository" messages.
    pub root: Option<Vec<u8>>,
    /// Global switches (default: all off); the command line reads them
    /// with [`GlobalFlags::from_env`].
    pub globals: GlobalFlags,
    /// Magic the command supports. Anything else is
    /// [`PathspecError::UnsupportedMagic`].
    pub allowed_magic: Magic,
    /// Base for exclude-only pathspecs.
    pub implicit_base: ImplicitBase,
    /// Resolve symbolic links in the directory part of absolute pathspecs
    /// through the file system before comparing them with
    /// [`Self::root`] (which should itself be canonical), as git does.
    pub resolve_absolute: bool,
}

impl Default for ParseOptions {
    fn default() -> Self {
        Self {
            prefix: Vec::new(),
            root: None,
            globals: GlobalFlags::default(),
            allowed_magic: Magic::ALL,
            implicit_base: ImplicitBase::Cwd,
            resolve_absolute: true,
        }
    }
}

/// One parsed pathspec.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PathspecItem {
    pub(crate) original: Vec<u8>,
    pub(crate) pattern: Vec<u8>,
    pub(crate) prefix_len: usize,
    pub(crate) nowildcard_len: usize,
    pub(crate) magic: Magic,
    pub(crate) attr: Option<AttrSpec>,
    pub(crate) implicit: bool,
}

impl PathspecItem {
    /// The argument as given on the command line. Use it in messages such as
    /// [`crate::messages::did_not_match_any_files`].
    #[must_use]
    pub fn original(&self) -> &[u8] {
        &self.original
    }

    /// The pattern relative to the top of the work tree, normalised (git's
    /// "match" string). May end in `/`.
    #[must_use]
    pub fn pattern(&self) -> &[u8] {
        &self.pattern
    }

    /// Number of leading bytes of [`Self::pattern`] that came from the
    /// current directory. They are always matched literally and
    /// case-sensitively.
    #[must_use]
    pub fn prefix_len(&self) -> usize {
        self.prefix_len
    }

    /// Number of leading bytes of [`Self::pattern`] that contain no
    /// wildcard. Equal to the pattern length for literal pathspecs.
    #[must_use]
    pub fn nowildcard_len(&self) -> usize {
        self.nowildcard_len
    }

    /// The effective magic (including global settings).
    #[must_use]
    pub fn magic(&self) -> Magic {
        self.magic
    }

    /// The `attr:` requirements, if any.
    #[must_use]
    pub fn attr(&self) -> Option<&AttrSpec> {
        self.attr.as_ref()
    }

    /// Whether this is an exclude pathspec.
    #[must_use]
    pub fn is_exclude(&self) -> bool {
        self.magic.contains(Magic::EXCLUDE)
    }

    /// Whether the pattern has wildcards that are used.
    #[must_use]
    pub fn has_wildcard(&self) -> bool {
        self.nowildcard_len < self.pattern.len()
    }

    /// Whether the parser added this item for an exclude-only pathspec. Such
    /// items are never reported as unmatched.
    #[must_use]
    pub fn is_implicit(&self) -> bool {
        self.implicit
    }

    /// The long-form magic string for passing this pathspec to another git
    /// process, e.g. `:(icase,prefix:4)sub/foo`. The receiver must run at the
    /// top of the work tree.
    #[must_use]
    pub fn to_magic_string(&self) -> Vec<u8> {
        let mut out = b":(".to_vec();
        for word in self.magic.iter() {
            if word == MagicWord::Attr {
                continue;
            }
            out.extend_from_slice(word.name().as_bytes());
            out.push(b',');
        }
        if let Some(attr) = &self.attr {
            out.extend_from_slice(b"attr:");
            out.extend_from_slice(&attr.raw);
            out.push(b',');
        }
        out.extend_from_slice(format!("prefix:{})", self.prefix_len).as_bytes());
        out.extend_from_slice(&self.pattern);
        out
    }
}

/// Parses one argument.
pub(crate) fn parse_item(arg: &[u8], opts: &ParseOptions) -> Result<PathspecItem, PathspecError> {
    if arg.is_empty() {
        return Err(PathspecError::EmptyString);
    }
    let (mut magic, elt, attr, prefix_magic) = if opts.globals.literal {
        (Magic::LITERAL, arg, None, None)
    } else {
        parse_magic(arg)?
    };
    magic = opts.globals.apply(magic);
    if magic.contains(Magic::LITERAL) && magic.contains(Magic::GLOB) {
        return Err(PathspecError::LiteralAndGlob { arg: arg.to_vec() });
    }

    let (pattern, prefix_len) = if let Some(n) = prefix_magic {
        if n > elt.len() {
            return Err(PathspecError::PrefixTooLong {
                arg: arg.to_vec(),
                len: n,
            });
        }
        (elt.to_vec(), n)
    } else if magic.contains(Magic::TOP) {
        (elt.to_vec(), 0)
    } else {
        resolve(arg, elt, opts)?
    };

    let nowildcard_len = if magic.contains(Magic::LITERAL) {
        pattern.len()
    } else {
        first_glob_special(&pattern[prefix_len..]).map_or(pattern.len(), |i| prefix_len + i)
    };

    Ok(PathspecItem {
        original: arg.to_vec(),
        pattern,
        prefix_len,
        nowildcard_len,
        magic,
        attr,
        implicit: false,
    })
}

type Parsed<'a> = (Magic, &'a [u8], Option<AttrSpec>, Option<usize>);

fn parse_magic(arg: &[u8]) -> Result<Parsed<'_>, PathspecError> {
    if arg.first() != Some(&b':') {
        return Ok((Magic::NONE, arg, None, None));
    }
    if arg.get(1) == Some(&b'(') {
        parse_long_magic(arg)
    } else {
        parse_short_magic(arg)
    }
}

fn parse_long_magic(arg: &[u8]) -> Result<Parsed<'_>, PathspecError> {
    let mut magic = Magic::NONE;
    let mut attr = None;
    let mut prefix = None;
    let mut pos = 2;
    loop {
        // Find the end of this word: an unescaped ',' or ')'.
        let start = pos;
        let mut end = None;
        while pos < arg.len() {
            match arg[pos] {
                b'\\' => pos += 2,
                b',' | b')' => {
                    end = Some(pos);
                    break;
                }
                _ => pos += 1,
            }
        }
        let Some(end) = end else {
            return Err(PathspecError::MissingParen { arg: arg.to_vec() });
        };
        let word = &arg[start..end];
        if !word.is_empty() {
            if let Some(w) = MagicWord::from_name(word) {
                if w != MagicWord::Attr {
                    magic |= w.flag();
                }
            } else if let Some(n) = word.strip_prefix(b"prefix:") {
                prefix = Some(parse_prefix_len(n)?);
            } else if let Some(spec) = word.strip_prefix(b"attr:") {
                if attr.is_some() {
                    return Err(PathspecError::MultipleAttr);
                }
                attr = Some(AttrSpec::parse(spec)?);
                magic |= Magic::ATTR;
            } else {
                return Err(PathspecError::InvalidMagic {
                    word: word.to_vec(),
                    arg: arg.to_vec(),
                });
            }
        }
        pos = end + 1;
        if arg[end] == b')' {
            return Ok((magic, &arg[pos..], attr, prefix));
        }
    }
}

/// `strtol`-like: optional sign, decimal digits, nothing else.
fn parse_prefix_len(n: &[u8]) -> Result<usize, PathspecError> {
    let digits = n.strip_prefix(b"+").unwrap_or(n);
    if !digits.iter().all(u8::is_ascii_digit) {
        return Err(PathspecError::InvalidPrefixParameter);
    }
    if digits.is_empty() {
        return Ok(0);
    }
    std::str::from_utf8(digits)
        .ok()
        .and_then(|s| s.parse().ok())
        .ok_or(PathspecError::InvalidPrefixParameter)
}

/// Characters that end the short magic signature without being magic: the
/// glob and regex specials.
fn ends_short_magic(c: u8) -> bool {
    !c.is_ascii_punctuation() || b"$()*+.?[\\]{|}".contains(&c)
}

fn parse_short_magic(arg: &[u8]) -> Result<Parsed<'_>, PathspecError> {
    let mut magic = Magic::NONE;
    let mut pos = 1;
    while let Some(&c) = arg.get(pos) {
        match c {
            b':' => {
                pos += 1;
                break;
            }
            b'/' => magic |= Magic::TOP,
            b'!' | b'^' => magic |= Magic::EXCLUDE,
            _ if ends_short_magic(c) => break,
            _ => {
                return Err(PathspecError::UnimplementedMagic {
                    ch: c,
                    arg: arg.to_vec(),
                });
            }
        }
        pos += 1;
    }
    Ok((magic, &arg[pos..], None, None))
}

/// Makes `elt` relative to the top of the work tree: absolute paths are
/// stripped of the root, relative ones get the prefix, then `.`, `..` and
/// repeated slashes are resolved. Returns the pattern and how many leading
/// bytes still come from the prefix.
fn resolve(arg: &[u8], elt: &[u8], opts: &ParseOptions) -> Result<(Vec<u8>, usize), PathspecError> {
    let outside = || PathspecError::OutsideRepository {
        arg: arg.to_vec(),
        path: elt.to_vec(),
        root: opts.root.clone().unwrap_or_default(),
    };

    // On Windows git reads `\` as a directory separator like `/` (the
    // pattern is normalised as a path) and knows drive letters.
    let converted: Vec<u8>;
    let path = if cfg!(windows) && elt.contains(&b'\\') {
        converted = elt
            .iter()
            .map(|&b| if b == b'\\' { b'/' } else { b })
            .collect();
        &converted[..]
    } else {
        elt
    };
    if cfg!(windows) && path.len() >= 2 && path.iter().all(|&b| b == b'/') {
        return Err(PathspecError::EmptyPath);
    }
    let device_stripped;
    let path = match device_prefix(path) {
        Some(DevicePrefix::Drive(rest)) => {
            device_stripped = rest.to_vec();
            &device_stripped[..]
        }
        Some(DevicePrefix::Unc(host, share)) => {
            // Git for Windows takes a path on a share it can open as it
            // is, outside the work tree; on one it cannot open it fails
            // to resolve the host.
            if share.is_empty() || share_reachable(host, share) {
                return Err(outside());
            }
            return Err(PathspecError::InvalidPath {
                path: [&b"//?/UNC/"[..], host].concat(),
                reason: "No such file or directory".to_owned(),
            });
        }
        None => path,
    };
    if let Some(unc) = network_path(path) {
        // Only a repository on a drive is handled here (a network path
        // to a work tree on a share takes the generic route).
        let on_drive = opts
            .root
            .as_deref()
            .is_some_and(|r| rgit_fs::path::drive_prefix_len(r) == 2);
        if on_drive {
            // Git for Windows resolves the directories below the share and
            // names the first one it cannot open (any of them, when the
            // share itself cannot be opened); a path it can resolve, the
            // share itself, or one name below it, is outside the
            // repository.
            return Err(match unc.and_then(|_| first_missing_unc_dir(path)) {
                Some(dir) => PathspecError::InvalidPath {
                    path: dir,
                    reason: "No such file or directory".to_owned(),
                },
                None => outside(),
            });
        }
    }
    let drive = rgit_fs::path::drive_prefix_len(path);
    if path.first() == Some(&b'/') || drive == 2 {
        let (elt_drive, rest) = path.split_at(drive);
        let root_bytes = opts.root.as_deref().ok_or_else(outside)?;
        let root_drive_len = rgit_fs::path::drive_prefix_len(root_bytes);
        let (root_drive, root_rest) = root_bytes.split_at(root_drive_len);
        if !elt_drive.is_empty()
            && !root_drive.is_empty()
            && !elt_drive.eq_ignore_ascii_case(root_drive)
        {
            // Git for Windows resolves the directories first: on a drive
            // or in a directory that is not there it names that.
            if opts.resolve_absolute {
                let rooted;
                let rest = if rest.first() == Some(&b'/') {
                    rest
                } else {
                    rooted = [&b"/"[..], rest].concat();
                    &rooted
                };
                if let Err(PathspecError::InvalidPath { path, reason }) =
                    realpath_parent(elt_drive, rest)
                {
                    return Err(PathspecError::InvalidPath {
                        path: [elt_drive, &path].concat(),
                        reason,
                    });
                }
            }
            return Err(outside());
        }
        // A path without a drive is on the drive of the work tree.
        let drive_text = if elt_drive.is_empty() {
            root_drive
        } else {
            elt_drive
        };
        let rooted;
        let rest = if rest.first() == Some(&b'/') {
            rest
        } else {
            rooted = [&b"/"[..], rest].concat();
            &rooted
        };
        let real;
        let abs = if opts.resolve_absolute {
            real = realpath_parent(drive_text, rest).map_err(|e| match e {
                // Git for Windows names the directory with the drive that
                // was typed.
                PathspecError::InvalidPath { path, reason } if !elt_drive.is_empty() => {
                    PathspecError::InvalidPath {
                        path: [elt_drive, &path].concat(),
                        reason,
                    }
                }
                e => e,
            })?;
            &real
        } else {
            rest
        };
        let (abs, _) = normalize(&[], abs).ok_or_else(outside)?;
        let (root, _) = normalize(&[], root_rest).ok_or_else(outside)?;
        let root = root.strip_suffix(b"/").unwrap_or(&root);
        let rest = abs.strip_prefix(root).ok_or_else(outside)?;
        return match rest {
            [] => Ok((Vec::new(), 0)),
            [b'/', tail @ ..] => Ok((tail.to_vec(), 0)),
            _ => Err(outside()),
        };
    }
    normalize(&opts.prefix, path).ok_or_else(outside)
}

/// What follows a `\\?\` or `\\.\` prefix (the pattern has `/` already).
enum DevicePrefix<'a> {
    /// A path with a drive letter: `//?/C:/x` is `C:/x`.
    Drive(&'a [u8]),
    /// `//?/UNC/host/share/...`; the host and the share.
    Unc(&'a [u8], &'a [u8]),
}

fn device_prefix(path: &[u8]) -> Option<DevicePrefix<'_>> {
    if !cfg!(windows) || !(path.starts_with(b"//?/") || path.starts_with(b"//./")) {
        return None;
    }
    let rest = &path[4..];
    if rest.len() >= 4 && rest[..4].eq_ignore_ascii_case(b"unc/") {
        let mut parts = rest[4..].split(|&b| b == b'/');
        let host = parts.next().unwrap_or_default();
        let share = parts.next().unwrap_or_default();
        return Some(DevicePrefix::Unc(host, share));
    }
    (rgit_fs::path::drive_prefix_len(rest) == 2).then_some(DevicePrefix::Drive(rest))
}

/// For `//host/share/a/b/.../last`: the first of `//host/share/a`,
/// `//host/share/a/b`, ... (never the full path) that cannot be opened.
fn first_missing_unc_dir(path: &[u8]) -> Option<Vec<u8>> {
    let comps: Vec<&[u8]> = path[2..]
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .collect();
    let mut dir = [&b"//"[..], comps.first()?, b"/", comps.get(1)?].concat();
    for c in comps.get(2..comps.len().saturating_sub(1)).unwrap_or(&[]) {
        dir.push(b'/');
        dir.extend_from_slice(c);
        if std::fs::metadata(bytes_to_path(&dir)).is_err() {
            return Some(dir);
        }
    }
    None
}

/// Whether the share `//host/share` can be opened.
fn share_reachable(host: &[u8], share: &[u8]) -> bool {
    if host.is_empty() || share.is_empty() {
        return false;
    }
    let path = [&b"//"[..], host, b"/", share, b"/"].concat();
    std::fs::metadata(bytes_to_path(&path)).is_ok()
}

/// For a network path `//host/share/a/b`: `Some(Some("//host/share/a"))`
/// when a name below `a` follows (the directory Git for Windows fails to
/// resolve), `Some(None)` for the share or one name below it, `None` when
/// `path` is not a network path.
fn network_path(path: &[u8]) -> Option<Option<Vec<u8>>> {
    if !cfg!(windows) || !path.starts_with(b"//") || path.get(2) == Some(&b'/') {
        return None;
    }
    let comps: Vec<&[u8]> = path[2..]
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .collect();
    if comps.len() < 4 {
        return Some(None);
    }
    Some(Some(
        [&b"//"[..], comps[0], b"/", comps[1], b"/", comps[2]].concat(),
    ))
}

/// Resolves the directory part of the absolute path `abs` component by
/// component (following symbolic links, applying `..` to the resolved
/// path) and appends the last component unchanged.
fn realpath_parent(drive: &[u8], abs: &[u8]) -> Result<Vec<u8>, PathspecError> {
    let comps: Vec<&[u8]> = abs.split(|&b| b == b'/').skip(1).collect();
    let (last, dirs) = comps
        .split_last()
        .map_or((&[][..], &[][..]), |(l, d)| (*l, d));
    let mut acc = bytes_to_path(&[drive, b"/"].concat());
    for comp in dirs.iter().filter(|c| !c.is_empty() && **c != b".") {
        if *comp == b".." {
            acc.pop();
            continue;
        }
        acc.push(bytes_to_path(comp));
        acc = rgit_fs::path::canonicalize(&acc).map_err(|e| {
            // A name the file system cannot hold (`*`, `?`, ...) is a name
            // that does not exist for git for Windows.
            let reason = if cfg!(windows) && e.raw_os_error() == Some(123) {
                "No such file or directory".to_owned()
            } else {
                rgit_fs::messages::strerror(&e)
            };
            PathspecError::InvalidPath {
                path: without_drive(path_to_bytes(&acc)),
                reason,
            }
        })?;
    }
    let mut out = without_drive(path_to_bytes(&acc));
    if out.last() != Some(&b'/') {
        out.push(b'/');
    }
    out.extend_from_slice(last);
    Ok(out)
}

/// `path` without its drive prefix (Windows).
fn without_drive(mut path: Vec<u8>) -> Vec<u8> {
    path.drain(..rgit_fs::path::drive_prefix_len(&path));
    path
}

#[cfg(unix)]
fn bytes_to_path(b: &[u8]) -> std::path::PathBuf {
    use std::os::unix::ffi::OsStrExt;
    std::ffi::OsStr::from_bytes(b).into()
}

#[cfg(not(unix))]
fn bytes_to_path(b: &[u8]) -> std::path::PathBuf {
    rgit_fs::path::path_from_bytes(b)
}

#[cfg(unix)]
fn path_to_bytes(p: &std::path::Path) -> Vec<u8> {
    use std::os::unix::ffi::OsStrExt;
    p.as_os_str().as_bytes().to_vec()
}

#[cfg(not(unix))]
fn path_to_bytes(p: &std::path::Path) -> Vec<u8> {
    p.to_string_lossy().replace('\\', "/").into_bytes()
}

/// Joins `prefix` and `path` and resolves `.`, `..` and empty components.
/// Returns `None` if `..` leaves the top. The result keeps a trailing slash
/// when `path` ends in `/`, `.` or `..` and is not empty.
fn normalize(prefix: &[u8], path: &[u8]) -> Option<(Vec<u8>, usize)> {
    let absolute = path.first() == Some(&b'/');
    // (component, from_prefix)
    let mut stack: Vec<(&[u8], bool)> = prefix
        .split(|&b| b == b'/')
        .filter(|c| !c.is_empty())
        .map(|c| (c, true))
        .collect();
    let mut trailing = false;
    for comp in path.split(|&b| b == b'/') {
        match comp {
            b"" => {
                trailing = true;
                continue;
            }
            b"." => trailing = true,
            b".." => {
                stack.pop()?;
                trailing = true;
            }
            _ => {
                stack.push((comp, false));
                trailing = false;
            }
        }
    }
    if path.is_empty() {
        trailing = true;
    }
    let mut out = Vec::new();
    if absolute {
        out.push(b'/');
    }
    let mut prefix_len = 0;
    for (i, (comp, from_prefix)) in stack.iter().enumerate() {
        if i > 0 {
            out.push(b'/');
        }
        out.extend_from_slice(comp);
        if *from_prefix {
            prefix_len = out.len() + 1;
        }
    }
    if trailing && !stack.is_empty() {
        out.push(b'/');
    }
    Some((out.clone(), prefix_len.min(out.len())))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn norm(prefix: &str, path: &str) -> Option<(String, usize)> {
        normalize(prefix.as_bytes(), path.as_bytes())
            .map(|(p, n)| (String::from_utf8(p).unwrap(), n))
    }

    #[test]
    fn normalisation() {
        assert_eq!(norm("", "."), Some((String::new(), 0)));
        assert_eq!(norm("", "a//b"), Some(("a/b".into(), 0)));
        assert_eq!(norm("", "sub/deep/.."), Some(("sub/".into(), 0)));
        assert_eq!(norm("sub/", "."), Some(("sub/".into(), 4)));
        assert_eq!(norm("sub/", "x"), Some(("sub/x".into(), 4)));
        assert_eq!(norm("fOo/", "../foo/bar"), Some(("foo/bar".into(), 0)));
        assert_eq!(norm("a/b/", "../c"), Some(("a/c".into(), 2)));
        assert_eq!(norm("sub/", "../.."), None);
        assert_eq!(norm("", ""), Some((String::new(), 0)));
        assert_eq!(norm("sub/", ""), Some(("sub/".into(), 4)));
    }

    #[cfg(windows)]
    #[test]
    fn device_prefixes() {
        let drive = |p: &str| match device_prefix(p.as_bytes()) {
            Some(DevicePrefix::Drive(rest)) => Some(String::from_utf8(rest.to_vec()).unwrap()),
            _ => None,
        };
        assert_eq!(drive("//?/C:/a/b").as_deref(), Some("C:/a/b"));
        assert_eq!(drive("//./c:/a").as_deref(), Some("c:/a"));
        assert_eq!(drive("//?/"), None);
        assert_eq!(drive("//?/Volume{1}/a"), None);
        assert_eq!(drive("C:/a"), None);
        assert!(matches!(
            device_prefix(b"//?/UNC/host/share/a"),
            Some(DevicePrefix::Unc(b"host", b"share"))
        ));
    }

    #[cfg(windows)]
    #[test]
    fn network_paths() {
        assert_eq!(network_path(b"C:/a"), None);
        assert_eq!(network_path(b"/a/b"), None);
        assert_eq!(network_path(b"///a/b"), None);
        assert_eq!(network_path(b"//host"), Some(None));
        assert_eq!(network_path(b"//host/share/a"), Some(None));
        assert_eq!(
            network_path(b"//host/share/a/b"),
            Some(Some(b"//host/share/a".to_vec()))
        );
    }
}
