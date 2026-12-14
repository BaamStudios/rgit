// SPDX-License-Identifier: MIT
//! `index-pack --stdin`: a pack read from a stream is kept as a pack in
//! the object directory (`pack-<checksum>.pack` with its `.idx`, `.rev`,
//! optionally `.keep` and `.promisor`).

use std::fs::OpenOptions;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

use rgit_fs::{SharedRepository, TempFile};
use rgit_hash::ObjectId;
use rgit_odb::ObjectDatabase;
use rgit_pack::index_pack::{
    self as ip, IndexVersion, IndexedPack, Input, ObjectDb, ObjectHook, Options, Progress,
    messages as m,
};
use rgit_progress::callback::Cancel;

use crate::checks::{CheckError, Checks};

/// Why storing a pack failed. `Display` is git's text (without the
/// `fatal: ` prefix); for [`Error::Pack`] the `error:` lines git prints
/// first are [`ip::Error::errors_before`].
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// Reading, indexing or completing the pack failed.
    #[error("{0}")]
    Pack(ip::Error),
    /// A check of the objects failed.
    #[error("{0}")]
    Check(#[from] CheckError),
    /// A file could not be created.
    #[error("{}", m::cannot_create(.path, .source))]
    Create {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// A finished file could not be moved into place.
    #[error("{}", m::cannot_rename(.path, .source))]
    Rename {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// The `.keep` file could not be written.
    #[error("{}", m::cannot_write_keep(.path, .source))]
    WriteKeep {
        /// The file.
        path: PathBuf,
        /// The cause.
        source: io::Error,
    },
    /// The [`Cancel`] token was cancelled.
    #[error("cancelled")]
    Cancelled,
}

impl Error {
    pub(crate) fn pack(e: ip::Error, cancel: Option<&Cancel>) -> Error {
        if cancel.is_some_and(Cancel::is_cancelled) {
            return Error::Cancelled;
        }
        Error::Pack(e)
    }
}

/// What [`store_pack`] is to do.
pub struct StoreParams<'a> {
    /// The `objects` directory the pack goes to (`<dir>/pack`).
    pub objects_dir: &'a Path,
    /// Objects already there: bases of thin packs, the collision check
    /// and links to objects outside the pack.
    pub odb: &'a ObjectDatabase,
    /// Settings of the indexer (`hash`, `fix_thin`, `pack_header`,
    /// `max_input_size`, `threads`, ...).
    pub options: Options,
    /// fsck and link checks, if any.
    pub checks: Option<&'a Checks<'a>>,
    /// Links must be satisfied by the pack alone
    /// (`--check-self-contained-and-connected`).
    pub self_contained: bool,
    /// Version of the `.idx` to write.
    pub index_version: IndexVersion,
    /// Write the `.rev` file.
    pub write_rev: bool,
    /// Write `pack-<checksum>.keep` with this text (`--keep=<text>`).
    pub keep: Option<&'a str>,
    /// Write `pack-<checksum>.promisor` with this text.
    pub promisor: Option<&'a str>,
    /// Write the index here instead of next to the pack (`-o`).
    pub index_path: Option<&'a Path>,
    /// `core.sharedRepository` of the repository: applied to every file
    /// and directory written.
    pub shared: SharedRepository,
}

/// A pack stored by [`store_pack`].
#[derive(Debug)]
pub struct StoredPack {
    /// The pack as indexed.
    pub indexed: IndexedPack,
    /// The pack's checksum, its name is `pack-<checksum>`.
    pub checksum: ObjectId,
    /// The `.keep` file was written (`false` when it existed already).
    pub kept: bool,
    /// `.gitmodules` blobs trees of the pack name that nobody has.
    pub missing_gitmodules: Vec<ObjectId>,
    /// Where the pack is now.
    pub pack_path: PathBuf,
    /// The `.keep` file, when `kept`.
    pub keep_path: Option<PathBuf>,
}

/// Reads a pack from `reader` into `<objects_dir>/pack` as `index-pack
/// --stdin` does: completes thin packs, runs the checks of
/// [`StoreParams::checks`], then writes the pack and its index. Nothing
/// stays behind when it fails.
///
/// Bytes after the pack are not consumed beyond what was read; they are in
/// [`IndexedPack::trailing_data`] when `options.allow_trailing_data` is set.
///
/// # Errors
/// [`Error`]: the pack is broken, a check failed, a file could not be
/// written or `cancel` was cancelled.
pub fn store_pack(
    reader: &mut dyn Read,
    params: &StoreParams<'_>,
    progress: Option<&mut (dyn Progress + 'static)>,
    cancel: Option<&Cancel>,
) -> Result<StoredPack, Error> {
    let dir = params.objects_dir.join("pack");
    let _ = rgit_fs::create_dir_all_shared(&dir, params.shared);
    let mut tmp =
        TempFile::with_mode(&dir, rgit_fs::PACK_PREFIX, 0o444, params.shared).map_err(|e| {
            Error::Create {
                path: dir.join("tmp_pack_XXXXXX"),
                source: e,
            }
        })?;
    let mut file = tmp.file_mut().try_clone().map_err(|e| Error::Create {
        path: tmp.path().to_path_buf(),
        source: e,
    })?;
    let tmp_path = tmp.path().to_path_buf();
    let mut guarded = CancelReader {
        inner: reader,
        cancel,
    };
    let hook: Option<&dyn ObjectHook> = params
        .checks
        .filter(|c| c.is_active())
        .map(|c| c as &dyn ObjectHook);
    let indexed = ip::index_pack(
        Input::Stream {
            reader: &mut guarded,
            dest: &mut file,
            dest_path: &tmp_path,
        },
        &params.options,
        Some(params.odb as &dyn ObjectDb),
        hook,
        progress,
    )
    .map_err(|e| Error::pack(e, cancel))?;
    drop(file);

    let mut missing_gitmodules = Vec::new();
    if let Some(checks) = params.checks {
        missing_gitmodules = checks.check_special(&indexed, &tmp_path, Some(params.odb))?;
        checks.check_links(&indexed, Some(params.odb), params.self_contained)?;
    }

    let index = indexed
        .index_bytes(params.index_version)
        .map_err(Error::Pack)?;
    let checksum = indexed.checksum();
    let hex = checksum.to_hex();
    let rev = if params.write_rev {
        Some(indexed.rev_bytes().map_err(Error::Pack)?)
    } else {
        None
    };
    let base = dir.join(format!("pack-{hex}"));
    let with = |ext: &str| base.with_extension(ext);
    let mut kept = false;
    let mut keep_path = None;
    if let Some(msg) = params.keep {
        kept = write_keep(&with("keep"), msg)?;
        if kept {
            keep_path = Some(with("keep"));
        }
    }
    if let Some(msg) = params.promisor {
        let text = if msg.is_empty() {
            String::new()
        } else {
            format!("{msg}\n")
        };
        write_file(
            &with("promisor"),
            "tmp_promisor_",
            params.shared,
            text.as_bytes(),
        )?;
    }
    let pack_path = with("pack");
    tmp.persist(&pack_path).map_err(|e| Error::Rename {
        path: pack_path.clone(),
        source: e,
    })?;
    let idx = params
        .index_path
        .map(Path::to_path_buf)
        .unwrap_or_else(|| with("idx"));
    if let Some(rev) = &rev {
        let rev_path = match params.index_path {
            Some(i) => PathBuf::from(rev_name(&i.to_string_lossy())),
            None => with("rev"),
        };
        write_file(&rev_path, "tmp_rev_", params.shared, rev)?;
    }
    write_file(&idx, "tmp_idx_", params.shared, &index)?;
    Ok(StoredPack {
        indexed,
        checksum,
        kept,
        missing_gitmodules,
        pack_path,
        keep_path,
    })
}

/// The `.rev` name for an index name.
pub fn rev_name(idx: &str) -> String {
    match idx.strip_suffix(".idx") {
        Some(b) => format!("{b}.rev"),
        None => format!("{idx}.rev"),
    }
}

/// Writes `data` to `dest` through a temporary file in its directory.
///
/// # Errors
/// [`Error::Create`] or [`Error::Rename`].
pub fn write_file(
    dest: &Path,
    prefix: &str,
    shared: SharedRepository,
    data: &[u8],
) -> Result<(), Error> {
    let dir = match dest.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut tmp = TempFile::with_mode(&dir, prefix, 0o444, shared).map_err(|e| Error::Create {
        path: dir.join(format!("{prefix}XXXXXX")),
        source: e,
    })?;
    tmp.write_all(data).map_err(|e| Error::Create {
        path: tmp.path().to_path_buf(),
        source: e,
    })?;
    tmp.persist(dest).map_err(|e| Error::Rename {
        path: dest.to_path_buf(),
        source: e,
    })
}

/// Creates the `.keep` file; `Ok(false)` if it exists already.
///
/// # Errors
/// [`Error::WriteKeep`].
pub fn write_keep(path: &Path, msg: &str) -> Result<bool, Error> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let fail = |e| Error::WriteKeep {
        path: path.to_path_buf(),
        source: e,
    };
    match opts.open(path) {
        Ok(mut f) => {
            if !msg.is_empty() {
                f.write_all(format!("{msg}\n").as_bytes()).map_err(fail)?;
            }
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(fail(e)),
    }
}

/// A reader that fails once its token is cancelled.
pub(crate) struct CancelReader<'a, 'b> {
    pub(crate) inner: &'a mut (dyn Read + 'b),
    pub(crate) cancel: Option<&'a Cancel>,
}

impl Read for CancelReader<'_, '_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.cancel.is_some_and(Cancel::is_cancelled) {
            return Err(rgit_progress::callback::Cancelled.into());
        }
        self.inner.read(buf)
    }
}
