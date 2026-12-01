// SPDX-License-Identifier: MIT
//! Where a submodule's repository lives.
//!
//! A submodule checked out by `git submodule` has a `.git` file in its work
//! tree (`gitdir: <path>`) pointing to `$GIT_COMMON_DIR/modules/<name>`, an
//! "absorbed" git directory. Old-form submodules and nested repositories
//! added with `git add` have a `.git` directory of their own.

use std::path::{Path, PathBuf};

/// `$GIT_COMMON_DIR/modules/<name>`: the absorbed git directory of the
/// submodule `name` (which must have passed [`crate::check_name`]).
pub fn modules_dir(common_dir: &Path, name: &[u8]) -> PathBuf {
    common_dir.join("modules").join(bytes_to_path(name))
}

fn bytes_to_path(b: &[u8]) -> PathBuf {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(b))
    }
    #[cfg(not(unix))]
    {
        PathBuf::from(String::from_utf8_lossy(b).into_owned())
    }
}

/// The git directory of the work tree at `worktree`: `worktree/.git` if it
/// is a directory, or the target of a `gitdir:` file there (relative
/// targets are resolved against `worktree`). `None` if there is neither or
/// the file is malformed. The result is not checked to be a repository.
pub fn git_dir_of(worktree: &Path) -> Option<PathBuf> {
    let dot_git = worktree.join(".git");
    let meta = std::fs::metadata(&dot_git).ok()?;
    if meta.is_dir() {
        return Some(dot_git);
    }
    if !meta.is_file() {
        return None;
    }
    let data = std::fs::read(&dot_git).ok()?;
    let rest = data.strip_prefix(b"gitdir:")?;
    let target = rest.trim_ascii();
    if target.is_empty() {
        return None;
    }
    let target = bytes_to_path(target);
    Some(if rgit_fs::path::is_absolute(&target) {
        target
    } else {
        worktree.join(target)
    })
}

/// Whether the submodule work tree at `worktree` is populated: it has a
/// `.git` that leads to a directory containing `HEAD`.
pub fn is_populated(worktree: &Path) -> bool {
    git_dir_of(worktree).is_some_and(|d| d.join("HEAD").exists())
}

/// Whether `worktree` has an absorbed git directory (a `.git` file rather
/// than a directory).
pub fn is_absorbed(worktree: &Path) -> bool {
    std::fs::symlink_metadata(worktree.join(".git")).is_ok_and(|m| m.is_file())
}

/// `submodule.<name>.gitdir` (`extensions.submodulePathConfig`): a
/// relative value is taken from `top`, the superproject's work tree.
pub fn resolve_configured(top: &Path, value: &[u8]) -> PathBuf {
    let p = bytes_to_path(value);
    if rgit_fs::path::is_absolute(&p) {
        p
    } else {
        top.join(p)
    }
}

/// The names below `modules/` tried, in order, for the git directory of a
/// new submodule `name` with `extensions.submodulePathConfig`: the name
/// itself (unless it has a `/`), the name with everything but letters,
/// digits and `-._~` written as `%xx`, that with upper case letters
/// encoded too, then those two with a digit appended. The last resort, the
/// name's object id, is not included.
pub fn candidates(name: &[u8]) -> Vec<Vec<u8>> {
    let encode = |upper: bool| -> Vec<u8> {
        let mut out = Vec::with_capacity(name.len());
        for &b in name {
            let keep = b.is_ascii_lowercase()
                || b.is_ascii_digit()
                || matches!(b, b'-' | b'.' | b'_' | b'~')
                || (!upper && b.is_ascii_uppercase());
            if keep {
                out.push(b);
            } else {
                out.extend_from_slice(format!("%{b:02x}").as_bytes());
            }
        }
        out
    };
    let url = encode(false);
    let upper = encode(true);
    let mut out: Vec<Vec<u8>> = Vec::new();
    let mut push = |c: Vec<u8>| {
        if !out.contains(&c) {
            out.push(c);
        }
    };
    if !name.contains(&b'/') {
        push(name.to_vec());
    }
    push(url.clone());
    push(upper.clone());
    for base in [&url, &upper] {
        for d in b'0'..=b'9' {
            let mut c = base.clone();
            c.push(d);
            push(c);
        }
    }
    out
}
