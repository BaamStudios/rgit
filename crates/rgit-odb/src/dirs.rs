// SPDX-License-Identifier: MIT

//! Where the objects of a repository are, beyond `<common dir>/objects`:
//! the settings git takes from `GIT_OBJECT_DIRECTORY` and
//! `GIT_ALTERNATE_OBJECT_DIRECTORIES`, as values the caller passes in.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use rgit_config::Environment;

use crate::alternates;

/// The environment variable that overrides `$GIT_DIR/objects`.
pub const OBJECT_DIRECTORY_ENV: &str = "GIT_OBJECT_DIRECTORY";

/// The environment variable listing extra object directories, separated by
/// `:` (`;` on Windows).
pub const ALTERNATE_OBJECT_DIRECTORIES_ENV: &str = "GIT_ALTERNATE_OBJECT_DIRECTORIES";

/// The object directories of a repository that do not follow from its
/// layout: an `objects` directory elsewhere and extra alternates.
///
/// The database never reads the environment; the default is "none of
/// these" (`<common dir>/objects` and the alternates listed in
/// `objects/info/alternates`). The command line builds the value from its
/// environment with [`ObjectDirs::from_env`].
///
/// ```
/// use std::path::Path;
/// use rgit_odb::ObjectDirs;
///
/// let dirs = ObjectDirs::default();
/// assert_eq!(dirs.objects_dir(Path::new(".git")), Path::new(".git").join("objects"));
///
/// let dirs = ObjectDirs { object_directory: Some("/srv/objects".into()), ..ObjectDirs::default() };
/// assert_eq!(dirs.objects_dir(Path::new(".git")), Path::new("/srv/objects"));
/// ```
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ObjectDirs {
    /// `GIT_OBJECT_DIRECTORY`: the `objects` directory to use instead of
    /// `<common dir>/objects`, taken as it is (a relative path counts from
    /// the current directory). Empty counts as unset.
    pub object_directory: Option<PathBuf>,
    /// `GIT_ALTERNATE_OBJECT_DIRECTORIES`: extra alternate object
    /// directories, separated by `:` (`;` on Windows), each optionally
    /// C-quoted. They are asked before those of `objects/info/alternates`.
    pub alternates: Option<OsString>,
    /// Where the errors git prints while reading alternates go (a
    /// directory that does not exist, nesting too deep; text without
    /// `error: `). Without a sink they are dropped: the library prints
    /// nothing.
    pub report: Option<AlternatesReport>,
}

/// A shared sink for the errors found while reading alternates
/// ([`ObjectDirs::report`]). Two sinks are equal when they are the same
/// function object.
#[derive(Clone)]
pub struct AlternatesReport(pub Arc<dyn Fn(&str) + Send + Sync>);

impl AlternatesReport {
    /// A sink calling `f` with each message.
    pub fn new(f: impl Fn(&str) + Send + Sync + 'static) -> AlternatesReport {
        AlternatesReport(Arc::new(f))
    }
}

impl std::fmt::Debug for AlternatesReport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("AlternatesReport(..)")
    }
}

impl PartialEq for AlternatesReport {
    fn eq(&self, other: &AlternatesReport) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for AlternatesReport {}

impl ObjectDirs {
    /// The values of `GIT_OBJECT_DIRECTORY` and
    /// `GIT_ALTERNATE_OBJECT_DIRECTORIES` in `env` (an empty
    /// `GIT_OBJECT_DIRECTORY` counts as unset).
    pub fn from_env(env: &dyn Environment) -> ObjectDirs {
        ObjectDirs {
            object_directory: env
                .var(OBJECT_DIRECTORY_ENV)
                .filter(|d| !d.is_empty())
                .map(PathBuf::from),
            alternates: env.var(ALTERNATE_OBJECT_DIRECTORIES_ENV),
            report: None,
        }
    }

    /// The `objects` directory of a repository with common directory
    /// `common_dir`: [`ObjectDirs::object_directory`] if set and not
    /// empty, else `<common_dir>/objects`.
    pub fn objects_dir(&self, common_dir: &Path) -> PathBuf {
        match &self.object_directory {
            Some(d) if !d.as_os_str().is_empty() => d.clone(),
            _ => rgit_fs::path::join(common_dir, "objects"),
        }
    }

    /// The alternate object directories of `objects_dir`
    /// ([`resolve_alternates`](crate::resolve_alternates)).
    pub fn resolve_alternates(&self, objects_dir: &Path) -> Vec<PathBuf> {
        alternates::resolve(objects_dir, self)
    }
}
