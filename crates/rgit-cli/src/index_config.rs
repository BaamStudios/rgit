// SPDX-License-Identifier: MIT

//! How the index file is read and written, from configuration
//! (`config/index.adoc`, `config/feature.adoc`): `index.version`,
//! `GIT_INDEX_VERSION`, `feature.manyFiles`, `index.skipHash`,
//! `index.threads`, `index.recordEndOfIndexEntries` and
//! `index.recordOffsetTable`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rgit_config::{ConfigSet, SystemEnv};
use rgit_index::{AddOptions, Index, PathOptions, ReadOptions, WriteOptions};

use crate::Die;
use crate::messages::index_files as msg;

fn config_err(e: rgit_config::ValueError) -> Die {
    Die::Fatal(e.to_string())
}

fn bool_config(config: &ConfigSet, key: &str) -> Result<Option<bool>, Die> {
    config.bool(key).map_err(config_err)
}

/// The index file of the repository with git directory `git_dir`:
/// `$GIT_INDEX_FILE` if set and not empty, else `<git_dir>/index`.
pub fn index_path(git_dir: &Path) -> PathBuf {
    let file = std::env::var_os(rgit_index::INDEX_FILE_ENV).map(PathBuf::from);
    rgit_index::index_path(git_dir, file.as_deref())
}

/// The path checks of the index for this process (`index.maxPathLen`,
/// `core.protectNTFS`, `core.protectHFS` of the repository the command
/// opened, see [`apply_path_protection`] and [`apply_max_path_len`]);
/// passed to rgit-index with every check.
static MAX_PATH_LEN: AtomicUsize = AtomicUsize::new(PathOptions::DEFAULT.max_len);
static PROTECT_NTFS: AtomicBool = AtomicBool::new(PathOptions::DEFAULT.protect_ntfs);
static PROTECT_HFS: AtomicBool = AtomicBool::new(PathOptions::DEFAULT.protect_hfs);

/// The settings of the index path checks of this process.
pub fn path_options() -> PathOptions {
    PathOptions {
        max_len: MAX_PATH_LEN.load(Ordering::Relaxed),
        protect_ntfs: PROTECT_NTFS.load(Ordering::Relaxed),
        protect_hfs: PROTECT_HFS.load(Ordering::Relaxed),
    }
}

/// [`AddOptions::default`] with the path checks of [`path_options`].
pub fn add_options() -> AddOptions {
    AddOptions {
        paths: path_options(),
        ..AddOptions::default()
    }
}

/// Applies `core.protectNTFS` and `core.protectHFS` to the path checks of
/// the index (git-config(1); the defaults are NTFS protection everywhere
/// and HFS+ protection on macOS).
pub fn apply_path_protection(config: &ConfigSet) {
    let setting = |key: &str, default: bool| config.bool(key).ok().flatten().unwrap_or(default);
    PROTECT_NTFS.store(setting("core.protectntfs", true), Ordering::Relaxed);
    PROTECT_HFS.store(
        setting("core.protecthfs", cfg!(target_os = "macos")),
        Ordering::Relaxed,
    );
}

/// `core.precomposeUnicode` of the repository of this process, set by
/// [`apply_precompose_unicode`].
static PRECOMPOSE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// Whether `core.precomposeUnicode` applies here: on macOS, and with
/// `RGIT_TEST_PRECOMPOSE_UNICODE=1` everywhere (to test the conversion on
/// file systems that do not tell the forms apart, docs/platforms.md).
pub fn precompose_supported() -> bool {
    static SUPPORTED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *SUPPORTED.get_or_init(|| {
        rgit_worktree::precompose::supported()
            || std::env::var_os("RGIT_TEST_PRECOMPOSE_UNICODE").is_some_and(|v| v == "1")
    })
}

/// Applies `core.precomposeUnicode` (macOS: names read from directories
/// and from the command line are converted to precomposed form).
pub fn apply_precompose_unicode(config: &ConfigSet) {
    let on = config
        .bool("core.precomposeunicode")
        .ok()
        .flatten()
        .unwrap_or(false);
    PRECOMPOSE.store(
        on && precompose_supported(),
        std::sync::atomic::Ordering::Relaxed,
    );
}

/// The `core.precomposeUnicode` value applied last
/// ([`apply_precompose_unicode`]).
pub fn precompose() -> rgit_worktree::precompose::Precompose {
    rgit_worktree::precompose::Precompose::new(
        PRECOMPOSE.load(std::sync::atomic::Ordering::Relaxed),
    )
}

/// Applies `core.hideDotFiles` (Windows: the hidden attribute of dot
/// files git creates).
pub fn apply_hide_dot_files(config: &ConfigSet) {
    let mode = config
        .string("core.hidedotfiles")
        .ok()
        .flatten()
        .and_then(|v| rgit_fs::HideDotFiles::parse(&v.to_string()))
        .unwrap_or(rgit_fs::HideDotFiles::DotGitOnly);
    rgit_fs::set_hide_dot_files(mode);
}

/// Applies `core.longpaths` (Windows: without it a path of 260 characters
/// or more cannot be created or opened).
pub fn apply_long_paths(config: &ConfigSet) {
    rgit_unpack::set_fatal_handler(crate::convert::die_now);
    rgit_fs::longpath::set_long_paths(
        config
            .bool("core.longpaths")
            .ok()
            .flatten()
            .unwrap_or(false),
    );
}

/// The largest `index.maxPathLen`.
const MAX_PATH_LEN_LIMIT: i64 = 2_147_483_647;

/// Applies `index.maxPathLen` to the path checks of the index; an invalid
/// value ends the command, as in git.
pub fn apply_max_path_len(config: &ConfigSet) -> Result<(), Die> {
    let Some(entry) = config.get("index.maxpathlen") else {
        MAX_PATH_LEN.store(rgit_index::DEFAULT_MAX_PATH_LEN, Ordering::Relaxed);
        return Ok(());
    };
    let n = entry.int(rgit_config::IntWidth::U64).map_err(config_err)?;
    if n > MAX_PATH_LEN_LIMIT {
        eprintln!(
            "error: {}",
            msg::value_exceeds_maximum("index.maxpathlen", MAX_PATH_LEN_LIMIT)
        );
        return Err(Die::Fatal(crate::revisions::unable_to_parse(
            "index.maxpathlen",
            entry,
        )));
    }
    MAX_PATH_LEN.store(usize::try_from(n).unwrap_or(usize::MAX), Ordering::Relaxed);
    Ok(())
}

/// Applies `core.unsetenvvars` (Windows: variables children do not get;
/// the default is `PERL5LIB`).
pub fn apply_unset_env_vars(config: &ConfigSet) {
    let list = config
        .string("core.unsetenvvars")
        .ok()
        .flatten()
        .map_or_else(|| "PERL5LIB".to_string(), |v| v.to_string());
    rgit_fs::spawn::set_unset_env_vars(&list);
}

/// Options for reading the index.
pub fn read_options(config: &ConfigSet) -> ReadOptions {
    ReadOptions {
        threads: rgit_porcelain::index::threads(config)
            .ok()
            .flatten()
            .unwrap_or(0),
        ..ReadOptions::default()
    }
}

/// Options for writing `index` (`rgit_porcelain::index::write_options`
/// with the process environment); its warnings are printed.
pub fn write_options(config: &ConfigSet, index: &Index) -> Result<WriteOptions, Die> {
    let mut warnings = Vec::new();
    let opts =
        rgit_porcelain::index::write_options(config, &SystemEnv::default(), index, &mut warnings);
    for w in &warnings {
        eprintln!("{w}");
    }
    opts.map_err(|e| Die::Fatal(e.to_string()))
}

/// `core.splitIndex` (and `GIT_TEST_SPLIT_INDEX`): `Some(true)` to split,
/// `Some(false)` to write whole indexes, `None` to keep what was read.
pub fn split_setting(config: &ConfigSet) -> Option<bool> {
    rgit_porcelain::index::split_setting(config, &SystemEnv::default())
}

/// `core.untrackedCache` (`feature.manyFiles` makes it true by default).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UntrackedSetting {
    /// Add the cache when the index is read.
    True,
    /// Remove it when the index is read.
    False,
    /// Leave the index as it is (`keep`, unset or anything else).
    Keep,
}

/// The value of `core.untrackedCache`.
pub fn untracked_setting(config: &ConfigSet) -> UntrackedSetting {
    match config.get("core.untrackedcache") {
        Some(e) => match e.bool() {
            Ok(true) => UntrackedSetting::True,
            Ok(false) => UntrackedSetting::False,
            Err(_) => UntrackedSetting::Keep,
        },
        None if bool_config(config, "feature.manyfiles").ok().flatten() == Some(true) => {
            UntrackedSetting::True
        }
        None => UntrackedSetting::Keep,
    }
}

/// The operating system name (`uname -s`).
fn system_name() -> String {
    #[cfg(unix)]
    {
        // SAFETY: `uname` fills the zeroed struct; `sysname` is then a
        // NUL-terminated string inside it.
        unsafe {
            let mut u: libc::utsname = std::mem::zeroed();
            if libc::uname(&mut u) == 0 {
                return std::ffi::CStr::from_ptr(u.sysname.as_ptr())
                    .to_string_lossy()
                    .into_owned();
            }
        }
    }
    #[cfg(windows)]
    return "Windows".to_string();
    #[allow(unreachable_code)]
    std::env::consts::OS.to_string()
}

/// Where an untracked cache can be used: the work tree and the system,
/// as a NUL-terminated string.
pub fn untracked_ident(work_tree: &std::path::Path) -> Vec<u8> {
    let mut v = b"Location ".to_vec();
    let work_tree = rgit_fs::path::to_slash(work_tree.to_path_buf());
    v.extend_from_slice(work_tree.as_os_str().as_encoded_bytes());
    v.extend_from_slice(b", system ");
    v.extend_from_slice(system_name().as_bytes());
    v.push(0);
    v
}

/// The walk flags of `status -unormal` (untracked directories as a whole,
/// empty ones hidden).
pub const UNTRACKED_FLAGS_NORMAL: u32 = 6;
/// The walk flags of `status -uall`.
pub const UNTRACKED_FLAGS_ALL: u32 = 0;

/// A new, empty untracked cache for `work_tree`.
pub fn new_untracked_cache(
    index: &Index,
    work_tree: &std::path::Path,
) -> rgit_index::UntrackedCache {
    rgit_index::UntrackedCache::new(
        index.hash_kind(),
        untracked_ident(work_tree),
        UNTRACKED_FLAGS_NORMAL,
    )
}

/// Adds or removes the untracked cache of a freshly read index as
/// `core.untrackedCache` asks; true if that changed the index.
pub fn apply_untracked_setting(
    config: &ConfigSet,
    work_tree: Option<&std::path::Path>,
    index: &mut Index,
) -> bool {
    match untracked_setting(config) {
        UntrackedSetting::True => {
            if let (None, Some(wt)) = (index.untracked_cache(), work_tree) {
                let uc = new_untracked_cache(index, wt);
                index.set_untracked_cache(Some(uc));
                return true;
            }
            false
        }
        UntrackedSetting::False => index.take_untracked_cache().is_some(),
        UntrackedSetting::Keep => false,
    }
}
