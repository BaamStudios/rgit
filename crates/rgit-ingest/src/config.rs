// SPDX-License-Identifier: MIT
//! The `pack.*` and `core.*` settings that shape a pack stored by
//! [`store_pack`](crate::store_pack).

use rgit_config::ConfigSet;
use rgit_fs::SharedRepository;
use rgit_pack::index_pack::IndexVersion;

/// How a received pack is indexed.
#[derive(Clone, Debug)]
pub struct PackSettings {
    /// `pack.threads` (0 picks a default).
    pub threads: usize,
    /// `pack.indexVersion`.
    pub index_version: IndexVersion,
    /// `pack.writeReverseIndex`.
    pub write_rev: bool,
    /// Compression of objects appended to complete a thin pack:
    /// `core.looseCompression`, else `core.compression`, else 1.
    pub compression_level: i32,
    /// `core.bigFileThreshold`.
    pub big_file_threshold: u64,
    /// `core.sharedRepository`.
    pub shared: SharedRepository,
    /// Called now and then while unpacking, to give memory back to the
    /// system (the allocator's free pages). Not a setting of the
    /// repository: the host sets it.
    pub release_memory: Option<fn()>,
}

impl Default for PackSettings {
    fn default() -> PackSettings {
        PackSettings {
            threads: 0,
            index_version: IndexVersion {
                version: 2,
                ..IndexVersion::default()
            },
            write_rev: true,
            compression_level: 1,
            big_file_threshold: rgit_odb::DEFAULT_BIG_FILE_THRESHOLD,
            shared: SharedRepository::Umask,
            release_memory: None,
        }
    }
}

impl PackSettings {
    /// The settings in `cfg`.
    ///
    /// # Errors
    /// A bad `core.bigFileThreshold`.
    pub fn from_config(cfg: &ConfigSet) -> Result<PackSettings, rgit_config::ValueError> {
        let v = cfg.int("pack.indexversion").ok().flatten().unwrap_or(2);
        Ok(PackSettings {
            threads: cfg
                .int("pack.threads")
                .ok()
                .flatten()
                .and_then(|n| usize::try_from(n).ok())
                .unwrap_or(0),
            index_version: IndexVersion {
                version: if v == 1 { 1 } else { 2 },
                ..IndexVersion::default()
            },
            write_rev: cfg
                .bool("pack.writereverseindex")
                .ok()
                .flatten()
                .unwrap_or(true),
            compression_level: cfg
                .int("core.loosecompression")
                .ok()
                .flatten()
                .or_else(|| cfg.int("core.compression").ok().flatten())
                .unwrap_or(1) as i32,
            big_file_threshold: cfg
                .ulong("core.bigfilethreshold")?
                .unwrap_or(rgit_odb::DEFAULT_BIG_FILE_THRESHOLD),
            shared: cfg.shared_repository(),
            release_memory: None,
        })
    }
}
