// SPDX-License-Identifier: MIT
//! `git unpack-objects` (Documentation/git-unpack-objects.adoc): read a
//! pack from standard input and store its objects as loose objects.
//!
//! The pack is parsed and resolved by `rgit_pack::index_pack` (into a
//! temporary file that is removed afterwards); every object is handed to a
//! hook as soon as its id is known and written unless it already exists.
//! `REF_DELTA` bases may come from the repository (thin packs).
//!
//! `--strict` checks every object (`--strict=<msg-id>=<severity>,...`
//! adjusts severities, `skiplist=<file>` leaves objects unchecked) and its
//! links: an object is only written when
//! everything it refers to is in the pack (and itself writable) or in the
//! repository.
//!
//! `-r` skips entries whose data does not inflate and goes on after
//! them; deltas on a skipped entry stay unresolved.
//!
//! Blobs larger than `core.bigFileThreshold` are not held in memory:
//! they are hashed while the pack is read and then copied from the
//! temporary pack file to loose objects as a stream.

use std::collections::HashSet;
use std::io::{self, Write};

use rgit_hash::ObjectId;
use rgit_ingest::{FsckSettings, Level, Report, UnpackError, UnpackParams};
use rgit_pack::index_pack::{self as ip, BadEntry};

use crate::messages::unpack_objects as msg;
use crate::prelude::*;
use crate::repo::{self, Mode};
use crate::repo_objects::Repo;

#[derive(Default)]
struct Args {
    dry_run: bool,
    quiet: bool,
    recover: bool,
    strict: bool,
    /// `--strict=<list>`: severities and skip lists.
    settings: FsckSettings,
    pack_header: Option<(u32, u32)>,
    max_input_size: Option<u64>,
}

fn usage(code: i32) -> Die {
    let text = format!("usage: {}\n", msg::USAGE);
    Die::Output(rgit_options::Exit {
        code,
        stdout: if code == 0 { text.clone() } else { String::new() },
        stderr: if code == 0 { String::new() } else { text },
    })
}

fn parse_args(argv: &[String]) -> Result<Args, Die> {
    let mut a = Args::default();
    for arg in &argv[1..] {
        let (name, value) = match arg.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (arg.as_str(), None),
        };
        match (name, value) {
            ("-n", None) => a.dry_run = true,
            ("-q", None) => a.quiet = true,
            ("-r", None) => a.recover = true,
            ("-h" | "--help-all", None) => return Err(usage(0)),
            ("--strict", v) => {
                a.strict = true;
                if let Some(v) = v {
                    a.settings.lists.push(v.to_string());
                }
            }
            ("--pack_header", Some(v)) => {
                let (ver, n) = v.split_once(',').ok_or_else(|| Die::Fatal(msg::bad(arg)))?;
                let ver = ver.parse().map_err(|_| Die::Fatal(msg::bad(arg)))?;
                let n = n.parse().map_err(|_| Die::Fatal(msg::bad(arg)))?;
                a.pack_header = Some((ver, n));
            }
            ("--max-input-size", Some(v)) => {
                a.max_input_size = Some(parse_size(v).ok_or_else(|| usage(129))?);
            }
            _ => return Err(usage(129)),
        }
    }
    Ok(a)
}

/// A size with an optional `k`, `m` or `g` suffix.
fn parse_size(s: &str) -> Option<u64> {
    let (num, mult) = match s.char_indices().last() {
        Some((i, 'k' | 'K')) => (&s[..i], 1u64 << 10),
        Some((i, 'm' | 'M')) => (&s[..i], 1 << 20),
        Some((i, 'g' | 'G')) => (&s[..i], 1 << 30),
        _ => (s, 1),
    };
    num.parse::<u64>().ok()?.checked_mul(mult)
}

/// Diagnostics of the checks go to standard error as they come.
struct StderrReport;

impl Report for StderrReport {
    fn line(&self, level: Level, text: &str) {
        let mut err = crate::argv::stderr();
        let _ = writeln!(err, "{}{text}", level.prefix());
    }

    fn lines(&self, lines: &[(Level, String)]) {
        let mut err = crate::argv::stderr();
        for (level, text) in lines {
            let _ = writeln!(err, "{}{text}", level.prefix());
        }
    }
}

/// The command's error for a failure of the library.
fn die(e: UnpackError) -> Die {
    match e {
        UnpackError::Pack(e) => fail(e),
        other => Die::from_error(&other),
    }
}

/// git's wording for the errors of a pack read by `unpack-objects`.
fn fail(e: ip::Error) -> Die {
    match e {
        ip::Error::EarlyEof => Die::Fatal(msg::EARLY_EOF.into()),
        ip::Error::SignatureMismatch => Die::Fatal(msg::BAD_PACK_FILE.into()),
        ip::Error::Version(v) => Die::Fatal(msg::unknown_version(v)),
        ip::Error::ChecksumMismatch => Die::Fatal(msg::FINAL_SHA1.into()),
        ip::Error::Unresolved(_) => Die::Fatal(msg::UNRESOLVED.into()),
        ip::Error::TooLarge(_) => Die::Fatal(msg::TOO_LARGE.into()),
        ip::Error::Hook(m) => Die::Fatal(m),
        ip::Error::BadObject {
            what: BadEntry::DeltaBaseOutOfBound,
            ..
        } => Die::Fatal(msg::OFS_OUT_OF_BOUND.into()),
        ip::Error::BadObject { ref what, .. } => {
            for line in e.errors_before() {
                eprintln!("error: {line}");
            }
            match what {
                BadEntry::UnknownType(t) => eprintln!("error: {}", msg::bad_object_type(*t)),
                other => eprintln!("error: {other}"),
            }
            Die::Exit(1)
        }
        other => {
            for line in other.errors_before() {
                eprintln!("error: {line}");
            }
            Die::Fatal(other.to_string())
        }
    }
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut args = parse_args(argv)?;
    let setup = repo::setup(ctx, Mode::Required)?;
    let mut repo = Repo::open(ctx, setup)?;
    // The pack holds stored objects; replacements play no part.
    repo.no_replace();
    let hash = repo.hash;
    args.settings.resolve(hash).map_err(Die::Fatal)?;
    super::pack_objects::tune_allocator();

    // The parents of shallow commits (`$GIT_SHALLOW_FILE` or `shallow`)
    // are not links.
    let shallow: HashSet<ObjectId> = if args.strict {
        rgit_fetch::shallow::read(
            &rgit_fetch::shallow::file_for(&repo.setup.common_dir, &rgit_config::SystemEnv::default()),
            hash,
        )
        .into_iter()
        .collect()
    } else {
        HashSet::new()
    };
    let objects_dir = crate::repo_objects::objects_dir(&repo.setup);
    let params = UnpackParams {
        odb: &repo.odb,
        objects_dir: &objects_dir,
        settings: &args.settings,
        shallow,
        strict: args.strict,
        dry_run: args.dry_run,
        recover: args.recover,
        pack_header: args.pack_header,
        max_input_size: args.max_input_size,
        report: &StderrReport,
        shared: repo.shared(),
        release_memory: Some(super::pack_objects::release_memory),
    };
    let _ = args.quiet;
    let stdin = io::stdin();
    let mut lock = stdin.lock();
    let unpacked = rgit_ingest::unpack_objects(&mut lock, &params, None).map_err(die)?;
    // Input read past the pack belongs to the caller.
    let mut out = rgit_fs::stdio::stdout().lock();
    let _ = out.write_all(&unpacked.trailing);
    let _ = out.flush();
    Ok(0)
}
