// SPDX-License-Identifier: MIT
//! Access to the process environment, abstracted for tests.

use std::collections::HashMap;
use std::ffi::OsString;
use std::path::PathBuf;

use bstr::BString;

use crate::origin::path_bytes;

pub use rgit_fs::spawn::ChildEnv;

/// What configuration loading needs from the environment.
pub trait Environment {
    /// An environment variable.
    fn var(&self, name: &str) -> Option<OsString>;

    /// The home directory of `user` (for `~user/` expansion).
    fn user_home(&self, user: &str) -> Option<PathBuf>;

    /// git's runtime prefix (for `%(prefix)/` expansion).
    fn runtime_prefix(&self) -> Option<PathBuf> {
        None
    }

    /// The environment of the programs started for a repository opened
    /// with this environment (hooks, filters, helpers, signing programs):
    /// how it differs from the environment of the process. The default
    /// inherits the process environment unchanged.
    ///
    /// ```
    /// use rgit_config::{Environment, MapEnv, SystemEnv};
    ///
    /// assert!(SystemEnv::default().child_env().is_unchanged());
    /// let fixed = MapEnv::new([("PATH", "/usr/bin:/bin")]).child_env();
    /// assert!(!fixed.inherits());
    /// ```
    fn child_env(&self) -> ChildEnv {
        ChildEnv::inherit()
    }

    /// An environment variable as bytes.
    fn var_bytes(&self, name: &str) -> Option<BString> {
        self.var(name).map(|v| path_bytes(std::path::Path::new(&v)))
    }

    /// The home directory (`HOME`), `None` when unset (an empty `HOME` is a
    /// home directory too: `~/x` is `/x`, as in git). Git for
    /// Windows turns the backslashes of `HOME` into slashes when it starts,
    /// so every path built from it (`~/.gitconfig`, `~/` in values) has
    /// them.
    fn home(&self) -> Option<BString> {
        let mut home = self.var_bytes("HOME")?;
        if cfg!(windows) {
            for b in home.iter_mut().filter(|b| **b == b'\\') {
                *b = b'/';
            }
        }
        Some(home)
    }
}

/// The real process environment.
#[derive(Debug, Clone, Default)]
pub struct SystemEnv {
    /// Runtime prefix (`/usr` for a system installation).
    pub prefix: Option<PathBuf>,
}

impl Environment for SystemEnv {
    fn var(&self, name: &str) -> Option<OsString> {
        std::env::var_os(name)
    }

    fn user_home(&self, user: &str) -> Option<PathBuf> {
        // macOS keeps people in Directory Services, not /etc/passwd.
        #[cfg(target_os = "macos")]
        let home =
            rgit_fs::passwd::by_name(user.as_bytes()).map(|e| crate::value::bytes_to_path(&e.dir));
        #[cfg(not(target_os = "macos"))]
        let home = passwd_home(&std::fs::read("/etc/passwd").ok()?, user);
        home
    }

    fn runtime_prefix(&self) -> Option<PathBuf> {
        self.prefix.clone().or_else(exe_prefix)
    }
}

/// The runtime prefix of an installation that moves as a whole (Git for
/// Windows): the directory above `bin` or `libexec/git-core`, whichever the
/// running program is in. Other platforms have a fixed prefix.
fn exe_prefix() -> Option<PathBuf> {
    if !cfg!(windows) {
        return None;
    }
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    let name = dir.file_name()?.to_str()?.to_ascii_lowercase();
    let up = match name.as_str() {
        "bin" => dir.parent()?,
        "git-core" => dir.parent()?.parent()?.parent()?,
        _ => return None,
    };
    let mut up = up.to_string_lossy().replace('\\', "/");
    if let Some(stripped) = up.strip_prefix("//?/") {
        up = stripped.to_string();
    }
    Some(PathBuf::from(up))
}

/// Look up a user's home directory in `/etc/passwd` content.
///
/// This does not consult NSS (LDAP and similar); rgit avoids `unsafe` FFI to
/// `getpwnam`, see ADR 0003.
#[cfg_attr(target_os = "macos", allow(dead_code))]
fn passwd_home(passwd: &[u8], user: &str) -> Option<PathBuf> {
    for line in passwd.split(|&b| b == b'\n') {
        let fields: Vec<&[u8]> = line.split(|&b| b == b':').collect();
        if fields.len() >= 6 && fields[0] == user.as_bytes() {
            return Some(crate::value::bytes_to_path(fields[5]));
        }
    }
    None
}

/// An environment backed by a map, for tests and embedding.
#[derive(Debug, Clone, Default)]
pub struct MapEnv {
    vars: HashMap<String, OsString>,
    users: HashMap<String, PathBuf>,
    prefix: Option<PathBuf>,
}

impl MapEnv {
    /// Create from variable pairs.
    pub fn new<K: Into<String>, V: Into<OsString>>(vars: impl IntoIterator<Item = (K, V)>) -> Self {
        MapEnv {
            vars: vars
                .into_iter()
                .map(|(k, v)| (k.into(), v.into()))
                .collect(),
            ..Default::default()
        }
    }

    /// Set a variable.
    pub fn set(&mut self, name: impl Into<String>, value: impl Into<OsString>) -> &mut Self {
        self.vars.insert(name.into(), value.into());
        self
    }

    /// Add a user home directory.
    pub fn with_user(mut self, user: &str, home: impl Into<PathBuf>) -> Self {
        self.users.insert(user.into(), home.into());
        self
    }

    /// Set the runtime prefix.
    pub fn with_prefix(mut self, prefix: impl Into<PathBuf>) -> Self {
        self.prefix = Some(prefix.into());
        self
    }
}

impl Environment for MapEnv {
    fn var(&self, name: &str) -> Option<OsString> {
        self.vars.get(name).cloned()
    }

    /// A fixed set is all a started program gets: an empty environment
    /// with the variables of the map (sorted by name).
    fn child_env(&self) -> ChildEnv {
        let mut names: Vec<&String> = self.vars.keys().collect();
        names.sort();
        let mut env = ChildEnv::empty();
        for name in names {
            env.set(name, &self.vars[name]);
        }
        env
    }

    fn user_home(&self, user: &str) -> Option<PathBuf> {
        self.users.get(user).cloned()
    }

    fn runtime_prefix(&self) -> Option<PathBuf> {
        self.prefix.clone()
    }
}

/// Another environment with variables set or removed: what the
/// environment reads and what started programs get.
///
/// ```
/// use rgit_config::{Environment, MapEnv, OverlayEnv};
///
/// let mut env = OverlayEnv::new(MapEnv::new([("HOME", "/home/a"), ("LANG", "C")]));
/// env.set("HOME", "/home/b").remove("LANG");
/// assert_eq!(env.var("HOME").as_deref(), Some(std::ffi::OsStr::new("/home/b")));
/// assert_eq!(env.var("LANG"), None);
/// let child = env.child_env();
/// assert_eq!(child.lookup("LANG"), Some(None));
/// ```
#[derive(Debug, Clone, Default)]
pub struct OverlayEnv<E> {
    base: E,
    vars: Vec<(String, Option<OsString>)>,
}

impl<E: Environment> OverlayEnv<E> {
    /// `base` unchanged.
    pub fn new(base: E) -> OverlayEnv<E> {
        OverlayEnv {
            base,
            vars: Vec::new(),
        }
    }

    /// Set `name` to `value`.
    pub fn set(&mut self, name: impl Into<String>, value: impl Into<OsString>) -> &mut Self {
        self.vars.push((name.into(), Some(value.into())));
        self
    }

    /// Remove `name`.
    pub fn remove(&mut self, name: impl Into<String>) -> &mut Self {
        self.vars.push((name.into(), None));
        self
    }

    /// The environment below the changes.
    pub fn base(&self) -> &E {
        &self.base
    }
}

impl<E: Environment> Environment for OverlayEnv<E> {
    fn var(&self, name: &str) -> Option<OsString> {
        match self.vars.iter().rev().find(|(k, _)| k == name) {
            Some((_, v)) => v.clone(),
            None => self.base.var(name),
        }
    }

    fn user_home(&self, user: &str) -> Option<PathBuf> {
        self.base.user_home(user)
    }

    fn runtime_prefix(&self) -> Option<PathBuf> {
        self.base.runtime_prefix()
    }

    fn child_env(&self) -> ChildEnv {
        let mut env = self.base.child_env();
        for (k, v) in &self.vars {
            match v {
                Some(v) => env.set(k, v),
                None => env.remove(k),
            };
        }
        env
    }
}

impl<E: Environment + ?Sized> Environment for std::sync::Arc<E> {
    fn var(&self, name: &str) -> Option<OsString> {
        (**self).var(name)
    }

    fn user_home(&self, user: &str) -> Option<PathBuf> {
        (**self).user_home(user)
    }

    fn runtime_prefix(&self) -> Option<PathBuf> {
        (**self).runtime_prefix()
    }

    fn child_env(&self) -> ChildEnv {
        (**self).child_env()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn passwd() {
        let data = b"root:x:0:0:root:/root:/bin/bash\nu:x:1000:1000::/home/u:/bin/sh\n";
        assert_eq!(passwd_home(data, "u"), Some(PathBuf::from("/home/u")));
        assert_eq!(passwd_home(data, "nobody"), None);
    }
}
