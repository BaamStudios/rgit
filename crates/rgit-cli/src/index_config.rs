// SPDX-License-Identifier: MIT

//! How the index file is read and written, from configuration
//! (`config/index.adoc`, `config/feature.adoc`): `index.version`,
//! `GIT_INDEX_VERSION`, `feature.manyFiles`, `index.skipHash`,
//! `index.threads`, `index.recordEndOfIndexEntries` and
//! `index.recordOffsetTable`.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use rgit_config::{BoolOrInt, ConfigSet};
use rgit_index::{
    AddOptions, Index, OffsetTable, PathOptions, ReadOptions, SplitMode, SplitOptions, WriteOptions,
};

use crate::Die;
use crate::messages::index_files as msg;

/// The version git uses without configuration: 2, or 3 when an entry
/// needs extended flags.
const DEFAULT_VERSION: u32 = 3;

fn config_err(e: rgit_config::ValueError) -> Die {
    Die::Fatal(e.to_string())
}

fn bool_config(config: &ConfigSet, key: &str) -> Result<Option<bool>, Die> {
    config.bool(key).map_err(config_err)
}

/// `index.threads`: `None` when unset, `Some(0)` for "one per CPU"
/// (`true` or 0), `Some(1)` for no threads (`false` or 1).
fn threads(config: &ConfigSet) -> Result<Option<usize>, Die> {
    let Some(entry) = config.get("index.threads") else {
        return Ok(None);
    };
    Ok(Some(match entry.bool_or_int().map_err(config_err)? {
        BoolOrInt::Bool(true) => 0,
        BoolOrInt::Bool(false) => 1,
        BoolOrInt::Int(n) => usize::try_from(n).unwrap_or(1),
    }))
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
        threads: threads(config).ok().flatten().unwrap_or(0),
        ..ReadOptions::default()
    }
}

/// The version of a new index: `GIT_INDEX_VERSION`, else `index.version`,
/// else 4 with `feature.manyFiles`; an invalid value warns and falls back
/// to git's default.
fn default_version(config: &ConfigSet, many_files: bool) -> Result<u32, Die> {
    if let Some(v) = std::env::var_os("GIT_INDEX_VERSION") {
        return Ok(match v.to_str().and_then(|s| s.parse::<u32>().ok()) {
            Some(n @ 2..=4) => n,
            _ => {
                eprintln!("warning: {}", msg::invalid_version_env(DEFAULT_VERSION));
                DEFAULT_VERSION
            }
        });
    }
    if let Some(v) = config.int("index.version").map_err(config_err)? {
        return Ok(match u32::try_from(v) {
            Ok(n @ 2..=4) => n,
            _ => {
                eprintln!("warning: {}", msg::invalid_version_config(DEFAULT_VERSION));
                DEFAULT_VERSION
            }
        });
    }
    Ok(if many_files { 4 } else { DEFAULT_VERSION })
}

/// Options for writing `index`. The version settings only matter for an
/// index without a version yet (a new one), and only then warn.
pub fn write_options(config: &ConfigSet, index: &Index) -> Result<WriteOptions, Die> {
    let many_files = bool_config(config, "feature.manyfiles")?.unwrap_or(false);
    let default_version = if index.version() == 0 {
        default_version(config, many_files)?
    } else {
        DEFAULT_VERSION
    };
    let threads = threads(config)?;
    // Explicitly enabled threads turn both tables on by default.
    let threaded = threads.is_some_and(|n| n != 1);
    let end_of_entries = bool_config(config, "index.recordendofindexentries")?.unwrap_or(threaded);
    let offset_table = if bool_config(config, "index.recordoffsettable")?.unwrap_or(threaded) {
        match threads.unwrap_or(0) {
            0 => OffsetTable::Auto,
            n => OffsetTable::Threads(n),
        }
    } else {
        OffsetTable::None
    };
    Ok(WriteOptions {
        skip_hash: bool_config(config, "index.skiphash")?.unwrap_or(many_files),
        default_version,
        end_of_entries,
        offset_table,
        split: split_options(config)?,
    })
}

/// `core.splitIndex` (and `GIT_TEST_SPLIT_INDEX`): `Some(true)` to split,
/// `Some(false)` to write whole indexes, `None` to keep what was read.
pub fn split_setting(config: &ConfigSet) -> Option<bool> {
    let test = std::env::var("GIT_TEST_SPLIT_INDEX")
        .ok()
        .and_then(|v| rgit_config::value::parse_bool(Some(v.as_bytes())));
    if test == Some(true) {
        return Some(true);
    }
    config.bool("core.splitindex").ok().flatten()
}

/// The split index settings (`core.splitIndex`, `splitIndex.*`).
fn split_options(config: &ConfigSet) -> Result<SplitOptions, Die> {
    let mode = match split_setting(config) {
        Some(true) => SplitMode::On,
        Some(false) => SplitMode::Off,
        None => SplitMode::Keep,
    };
    let max_percent_change = match config
        .int("splitindex.maxpercentchange")
        .map_err(config_err)?
    {
        Some(n) if (0..=100).contains(&n) => n as u32,
        Some(n) => {
            eprintln!("warning: {}", msg::max_percent_change_range(n));
            20
        }
        None => 20,
    };
    let date = rgit_date::DateContext::from_env();
    let expire = config
        .string("splitindex.sharedindexexpire")
        .ok()
        .flatten()
        .map(|v| v.to_string())
        .unwrap_or_else(|| "2.weeks.ago".to_string());
    let expire_before = rgit_date::parse_expiry_date(&expire, &date).unwrap_or(0);
    Ok(SplitOptions {
        mode,
        max_percent_change,
        expire_before,
    })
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
