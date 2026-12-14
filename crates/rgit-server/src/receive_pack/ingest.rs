// SPDX-License-Identifier: MIT
//! Storing the pack of a push in the quarantine directory, in-process:
//! `unpack-objects` below `receive.unpackLimit` objects, else `index-pack
//! --fix-thin --keep`. Both backends call [`ingest`].

use std::collections::HashSet;
use std::io::Read;

use rgit_hash::ObjectId;
use rgit_ingest::{
    Checks, FsckSettings, Level, PackSettings, Quarantine, Report, StoreParams, UnpackParams,
};
use rgit_odb::ObjectDatabase;
use rgit_pack::index_pack::Options;

use super::messages as m;
use super::{IngestOptions, Sink};

/// Sends the diagnostics of the checks to the pushing user.
pub struct SinkReport<'a>(pub &'a dyn Sink);

impl Report for SinkReport<'_> {
    fn line(&self, level: Level, text: &str) {
        self.0
            .write(format!("{}{text}\n", level.prefix()).as_bytes());
    }
}

/// What [`ingest`] needs besides the pack.
pub struct IngestEnv<'a> {
    /// Where the objects go.
    pub quarantine: &'a Quarantine,
    /// The quarantine and the repository, as [`Quarantine::open`] makes it.
    pub odb: &'a ObjectDatabase,
    /// How a kept pack is indexed.
    pub pack: &'a PackSettings,
    /// The repository's shallow commits (and the client's, for this push).
    pub shallow: HashSet<ObjectId>,
    /// Complete thin packs (`false` only to test the refusal).
    pub fix_thin: bool,
    /// The text of the `.keep` file that protects a pack until the
    /// references point to it.
    pub keep_label: &'a str,
    /// Stops reading and storing the pack.
    pub cancel: Option<&'a rgit_progress::callback::Cancel>,
}

/// Stores the pack that follows on `input` (its header, `opts.version` and
/// `opts.objects`, was read already). Returns the name of the `.keep` file
/// (below `pack/`) of a kept pack. The text of the error is git's status
/// for the push (`index-pack abnormal exit`); what went wrong was sent to
/// `sink`.
///
/// # Errors
/// `unpack-objects abnormal exit` or `index-pack abnormal exit`.
pub fn ingest(
    input: &mut dyn Read,
    opts: &IngestOptions,
    env: &IngestEnv<'_>,
    sink: &dyn Sink,
) -> Result<Option<String>, String> {
    let program = if opts.keep_pack {
        "index-pack"
    } else {
        "unpack-objects"
    };
    let failed = |text: &dyn std::fmt::Display| {
        sink.write(format!("fatal: {text}\n").as_bytes());
        m::abnormal_exit(program)
    };
    let hash = env.odb.hash_kind();
    let mut settings = FsckSettings::from_pairs(hash, &opts.fsck_msgs).map_err(|e| failed(&e))?;
    if !opts.fsck {
        settings = FsckSettings::default();
    }
    let report = SinkReport(sink);
    let max_input = (opts.max_input_size > 0).then_some(opts.max_input_size);
    if opts.keep_pack {
        let mut options = Options::new(hash);
        options.threads = env.pack.threads;
        options.max_input_size = max_input;
        options.fix_thin = env.fix_thin;
        options.reject_duplicates = opts.fsck;
        options.pack_header = Some((opts.version, opts.objects));
        options.compression_level = env.pack.compression_level;
        options.big_file_threshold = env.pack.big_file_threshold;
        // What follows the pack on the stream is not ours to read.
        options.allow_trailing_data = true;
        let checks = Checks::new(
            hash,
            opts.fsck,
            opts.fsck,
            &settings,
            env.shallow.clone(),
            &report,
        );
        let params = StoreParams {
            objects_dir: env.quarantine.path(),
            odb: env.odb,
            options,
            checks: Some(&checks),
            self_contained: false,
            index_version: env.pack.index_version,
            write_rev: env.pack.write_rev,
            keep: Some(env.keep_label),
            promisor: None,
            index_path: None,
            shared: env.pack.shared,
        };
        let stored = rgit_ingest::store_pack(input, &params, None, env.cancel).map_err(|e| {
            if let rgit_ingest::Error::Pack(p) = &e {
                for line in p.errors_before() {
                    report.line(Level::Error, &line);
                }
            }
            failed(&e)
        })?;
        Ok(stored
            .keep_path
            .and_then(|p| p.file_name().map(|n| n.to_string_lossy().into_owned())))
    } else {
        let params = UnpackParams {
            odb: env.odb,
            objects_dir: env.quarantine.path(),
            settings: &settings,
            shallow: env.shallow.clone(),
            strict: opts.fsck,
            dry_run: false,
            recover: false,
            pack_header: Some((opts.version, opts.objects)),
            max_input_size: max_input,
            report: &report,
            shared: env.pack.shared,
            release_memory: env.pack.release_memory,
        };
        rgit_ingest::unpack_objects(input, &params, env.cancel).map_err(|e| {
            if let rgit_ingest::UnpackError::Pack(p) = &e {
                for line in p.errors_before() {
                    report.line(Level::Error, &line);
                }
            }
            failed(&e)
        })?;
        Ok(None)
    }
}
