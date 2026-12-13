// SPDX-License-Identifier: MIT
//! `git bundle create | verify | list-heads | unbundle`
//! (Documentation/git-bundle.adoc, Documentation/gitformat-bundle.adoc).
//!
//! `create` walks `rev-list --boundary <git-rev-list-args>`: the boundary
//! commits become the prerequisites, the refs the positive arguments name
//! (see [`crate::history::bundle_walk`]) the references, and the objects
//! reachable from them but not from the prerequisites the (thin) pack.
//! Version 2 is written for SHA-1, version 3 (`@object-format`) for
//! SHA-256 or when asked for; `--filter` writes `@filter` and leaves the
//! filtered objects out.
//!
//! `verify`, `list-heads` and `unbundle` read the header with
//! `rgit_bundle`; `unbundle` stores the pack like a fetch does
//! (`rgit_fetch::bundle`).

use std::collections::HashSet;
use std::io::{BufRead, BufReader, IsTerminal, Read, Write};
use std::path::Path;

use rgit_bundle::{FilterSpec, Header, HeaderError, Prerequisite, Reference};
use rgit_fetch::LocalRepo;
use rgit_fetch::bundle::{self as fb, OpenBundle, OpenError, Prerequisites};
use rgit_hash::{HashKind, ObjectId};
use rgit_object::{Commit, ObjectKind, Tag};
use rgit_pack::write::{self as pw, Tip};

use crate::messages::bundle as msg;
use crate::prelude::*;

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut parser = Parser::new(
        &[
            msg::USAGE_CREATE,
            msg::USAGE_VERIFY,
            msg::USAGE_LIST_HEADS,
            msg::USAGE_UNBUNDLE,
        ],
        vec![
            Opt::subcommand("create"),
            Opt::subcommand("verify"),
            Opt::subcommand("list-heads"),
            Opt::subcommand("unbundle"),
        ],
    );
    let parsed = parser.parse(argv)?;
    match parsed.subcommand.as_deref() {
        Some("create") => create(ctx, &parsed.args),
        Some("verify") => verify(ctx, &parsed.args),
        Some("list-heads") => list_heads(&parsed.args),
        _ => unbundle(ctx, &parsed.args),
    }
}

/// The name a bundle file is shown with (`-` is standard input).
fn shown_name(file: &str) -> &str {
    if file == "-" { msg::STDIN_NAME } else { file }
}

/// `file` as seen from the top of the work tree, where setting up the
/// repository left us (`file` is relative to the directory we started in).
fn from_prefix(setup: &rgit_repo::Setup, file: &str) -> String {
    match &setup.prefix {
        Some(p) if file != "-" && !crate::argv::path(file).is_absolute() => {
            let joined = Path::new(p).join(&*crate::argv::path(file));
            rgit_bstr::from_os(joined.as_os_str()).into_owned()
        }
        _ => file.to_owned(),
    }
}

/// Open the bundle `file` (`-`: standard input); errors are printed and
/// give the exit code.
fn open(file: &str) -> Result<OpenBundle, Die> {
    open_shown(file, file)
}

/// Open the bundle at `file`; `shown` is how messages name it.
fn open_shown(file: &str, shown: &str) -> Result<OpenBundle, Die> {
    let opened = if file == "-" {
        let stdin: Box<dyn BufRead + Send> = Box::new(BufReader::new(std::io::stdin()));
        fb::open_reader(stdin)
    } else {
        fb::open(&crate::argv::path(file))
    };
    opened.map_err(|e| match e {
        OpenError::CannotOpen(_) => Die::Error(msg::could_not_open(shown), 1),
        OpenError::Header(HeaderError::NotABundle) => {
            Die::Error(rgit_bundle::messages::not_a_bundle(shown_name(shown)), 1)
        }
        OpenError::Header(HeaderError::Error(m)) => Die::Error(m, 1),
        OpenError::Header(HeaderError::Fatal(m)) => Die::Fatal(m),
        OpenError::Header(HeaderError::Io(_)) => Die::Error(msg::could_not_open(shown), 1),
    })
}

/// The refs of `header` matching `names` (all without names), one per
/// line: `<id> <name>`.
fn print_refs(header: &Header, names: &[String]) {
    let mut out = rgit_fs::stdio::stdout().lock();
    for r in &header.references {
        if !names.is_empty() && !names.iter().any(|n| n.as_bytes() == r.name.as_slice()) {
            continue;
        }
        let _ = write!(out, "{} ", r.id.to_hex());
        let _ = out.write_all(&r.name);
        let _ = out.write_all(b"\n");
    }
}

fn open_repo(ctx: &Context, setup: &rgit_repo::Setup) -> Result<LocalRepo, Die> {
    let config = crate::repo::load_config(ctx, setup)?;
    crate::odb_env::local_repo(setup, config, crate::callbacks::stderr_sink()).map_err(|e| Die::Fatal(e.to_string()))
}

fn list_heads(argv: &[String]) -> CmdResult {
    let mut parser = Parser::new(&[msg::USAGE_LIST_HEADS], vec![]);
    let args = parser.parse(argv)?.args;
    let Some(file) = args.first() else {
        return Err(parser.usage_msg(msg::NEED_FILE).into());
    };
    let bundle = open(file)?;
    print_refs(&bundle.header, &args[1..]);
    Ok(0)
}

fn verify(ctx: &Context, argv: &[String]) -> CmdResult {
    let quiet = Cell::new(0);
    let mut parser = Parser::new(
        &[msg::USAGE_VERIFY],
        vec![Opt::bool('q', "quiet", &quiet, msg::H_VERIFY_QUIET)],
    );
    let args = parser.parse(argv)?.args;
    let Some(file) = args.first() else {
        return Err(parser.usage_msg(msg::NEED_FILE).into());
    };
    let Some(setup) = crate::repo::setup_gently(ctx)? else {
        return Err(Die::Error(msg::NEED_REPO_VERIFY.into(), 1));
    };
    let bundle = open_shown(&from_prefix(&setup, file), file)?;
    let repo = open_repo(ctx, &setup)?;
    let check = fb::check_prerequisites(&repo, &bundle.header);
    if let Prerequisites::Missing(_) = check {
        check.report(&crate::callbacks::stderr_sink());
        return Ok(1);
    }
    check.report(&crate::callbacks::stderr_sink());
    if check == Prerequisites::Ok {
        // git on Windows names the file with forward slashes.
        let shown = if cfg!(windows) {
            shown_name(file).replace('\\', "/")
        } else {
            shown_name(file).to_owned()
        };
        eprintln!("{}", msg::is_okay(&shown));
    }
    let h = &bundle.header;
    if quiet.get() == 0 {
        let mut out = rgit_fs::stdio::stdout().lock();
        let _ = writeln!(out, "{}", msg::contains_refs(h.references.len()));
        drop(out);
        print_refs(h, &[]);
        let mut out = rgit_fs::stdio::stdout().lock();
        if h.prerequisites.is_empty() {
            let _ = writeln!(out, "{}", msg::COMPLETE_HISTORY);
        } else {
            let _ = writeln!(out, "{}", msg::requires_refs(h.prerequisites.len()));
            for p in &h.prerequisites {
                let _ = writeln!(out, "{} ", p.id.to_hex());
            }
        }
        let _ = writeln!(out, "{}", msg::uses_hash(h.hash.name()));
        if let Some(f) = &h.filter {
            let _ = writeln!(out, "{}", msg::uses_filter(f.as_str()));
        }
    }
    Ok(i32::from(check != Prerequisites::Ok))
}

fn unbundle(ctx: &Context, argv: &[String]) -> CmdResult {
    let progress = Cell::new(0);
    let mut parser = Parser::new(
        &[msg::USAGE_UNBUNDLE],
        vec![Opt::bool(None, "progress", &progress, msg::H_PROGRESS)],
    );
    let args = parser.parse(argv)?.args;
    let Some(file) = args.first() else {
        return Err(parser.usage_msg(msg::NEED_FILE).into());
    };
    let Some(setup) = crate::repo::setup_gently(ctx)? else {
        return Err(Die::Fatal(msg::NEED_REPO_UNBUNDLE.into()));
    };
    let mut bundle = open_shown(&from_prefix(&setup, file), file)?;
    let repo = open_repo(ctx, &setup)?;
    let check = fb::check_prerequisites(&repo, &bundle.header);
    if check != Prerequisites::Ok {
        check.report(&crate::callbacks::stderr_sink());
        return Ok(1);
    }
    let opts = fb::UnbundleOptions {
        progress: crate::callbacks::meters(progress.get() > 0),
        title: Some(msg::UNBUNDLING.to_owned()),
        fsck: None,
    };
    match fb::unbundle(&repo, &mut bundle, &opts) {
        Ok(pack) => pack.release(),
        Err(e) => {
            eprintln!("fatal: {e}");
            eprintln!("error: {}", msg::INDEX_PACK_DIED);
            return Ok(1);
        }
    }
    print_refs(&bundle.header, &args[1..]);
    Ok(0)
}

/// Pull `--filter` (and `--no-filter`) out of the rev-list arguments, and
/// drop `--objects` (the bundle has the objects anyway).
fn take_filters(args: &[String]) -> (Vec<String>, Vec<String>) {
    let mut rest = Vec::new();
    let mut filters = Vec::new();
    let mut i = 0;
    while i < args.len() {
        let a = &args[i];
        if a == "--" {
            rest.extend(args[i..].iter().cloned());
            break;
        }
        if let Some(v) = a.strip_prefix("--filter=") {
            filters.push(v.to_owned());
        } else if a == "--filter" && i + 1 < args.len() {
            filters.push(args[i + 1].clone());
            i += 1;
        } else if a == "--no-filter" {
            filters.clear();
        } else if a != "--objects" {
            rest.push(a.clone());
        }
        i += 1;
    }
    (rest, filters)
}

/// The subject of a commit as `%s` shows it: the first paragraph, lines
/// joined with spaces.
fn subject(message: &[u8]) -> Vec<u8> {
    let text = String::from_utf8_lossy(message);
    let mut lines = text.lines().skip_while(|l| l.trim().is_empty());
    let mut out = String::new();
    for l in lines.by_ref() {
        if l.trim().is_empty() {
            break;
        }
        if !out.is_empty() {
            out.push(' ');
        }
        out.push_str(l.trim_end());
    }
    out.into_bytes()
}

/// Whether the tagger date of the tag `data` is within `--since` /
/// `--until` (a tag without date is).
fn tag_in_range(hash: HashKind, data: &[u8], since: Option<i64>, until: Option<i64>) -> bool {
    let Ok(tag) = Tag::parse(hash, data) else {
        return true;
    };
    let Some(time) = tag.tagger().and_then(|t| t.time()) else {
        return true;
    };
    if since.is_some_and(|s| time.seconds < s) {
        return false;
    }
    if until.is_some_and(|u| time.seconds > u) {
        return false;
    }
    true
}

fn create(ctx: &Context, argv: &[String]) -> CmdResult {
    let quiet = Cell::new(i32::from(!std::io::stderr().is_terminal()));
    let progress = Cell::new(0);
    let version = Cell::new(-1);
    let mut parser = Parser::new(
        &[msg::USAGE_CREATE],
        vec![
            Opt::quiet(&quiet, msg::H_CREATE_QUIET),
            Opt::set_int(None, "progress", &progress, msg::H_PROGRESS, 1),
            Opt::integer(None, "version", &version, msg::H_VERSION),
        ],
    )
    .flags(ParseFlags {
        stop_at_non_option: true,
        keep_dashdash: true,
        ..Default::default()
    });
    let args = parser.parse(argv)?.args;
    let Some(file) = args.first().cloned() else {
        return Err(parser.usage_msg(msg::NEED_FILE).into());
    };
    let Some(setup) = crate::repo::setup_gently(ctx)? else {
        return Err(Die::Fatal(msg::NEED_REPO_CREATE.into()));
    };
    let show_progress = progress.get() > 0 || quiet.get() == 0;
    let hash = setup.format.object_format;
    let (rev_args, filters) = take_filters(&args[1..]);
    let filter = FilterSpec::parse_all(&filters).map_err(Die::Fatal)?;
    let version = match version.get() {
        -1 if filter.is_some() || hash != HashKind::Sha1 => 3,
        -1 => 2,
        2 if filter.is_some() || hash != HashKind::Sha1 => {
            return Err(Die::Fatal(msg::cannot_write_v2(hash.name())));
        }
        v @ (2 | 3) => v as u32,
        v => return Err(Die::Fatal(msg::unsupported_version(v))),
    };
    if crate::argv::path(&file).is_dir() {
        return Err(Die::Fatal(msg::cannot_create_dir(&file)));
    }
    let stdin = if rev_args
        .iter()
        .take_while(|a| *a != "--")
        .any(|a| a == "--stdin")
    {
        let mut input = Vec::new();
        let _ = std::io::stdin().lock().read_to_end(&mut input);
        Some(input)
    } else {
        None
    };
    let walked = crate::history::bundle_walk(ctx, &rev_args, stdin.as_deref())?;

    let config = crate::repo::load_config(ctx, &setup)?;
    let odb = crate::repo::odb_with_config(&setup, &config)?;
    let shown: HashSet<ObjectId> = walked.shown.iter().copied().collect();
    let boundary: HashSet<ObjectId> = walked.boundary.iter().copied().collect();
    let mut header = Header::new(version, hash);
    header.filter = filter;
    // The pack starts from every positive argument, also from refs left
    // out of the header because the walk did not list them (like git:
    // `bundle create --since=<date> --all` packs an old branch tip that
    // the prerequisites do not reach, t6020). Only tags outside the
    // date range are dropped.
    let mut pack_tips: Vec<ObjectId> = walked.positive.clone();
    for r in &walked.refs {
        let Ok(Some(raw)) = odb.read(&r.id) else {
            continue;
        };
        match raw.kind {
            ObjectKind::Tag => {
                if !tag_in_range(hash, &raw.data, walked.max_age, walked.min_age) {
                    continue;
                }
            }
            ObjectKind::Commit => {
                pack_tips.push(r.id);
                if boundary.contains(&r.id)
                    || walked
                        .negative
                        .iter()
                        .any(|n| rgit_fetch::graph::is_ancestor(&odb, &r.id, n))
                {
                    continue;
                }
                if !shown.contains(&r.id) {
                    eprintln!("warning: {}", msg::ref_excluded(&r.given));
                    continue;
                }
            }
            _ => {}
        }
        header.references.push(Reference {
            id: r.id,
            name: r.name.clone().into_bytes(),
        });
    }
    if header.references.is_empty() {
        return Err(Die::Fatal(msg::EMPTY_BUNDLE.into()));
    }
    for id in &walked.boundary {
        let comment = odb
            .read(id)
            .ok()
            .flatten()
            .and_then(|raw| Commit::parse(hash, &raw.data).ok())
            .map(|c| subject(c.message()))
            .unwrap_or_default();
        header.prerequisites.push(Prerequisite { id: *id, comment });
    }

    // The objects: reachable from the refs, not from the prerequisites.
    pack_tips.extend(header.references.iter().map(|r| r.id));
    let mut seen_tips = HashSet::new();
    pack_tips.retain(|id| seen_tips.insert(*id));
    let mut tips: Vec<Tip> = pack_tips
        .iter()
        .map(|id| Tip {
            id: *id,
            exclude: false,
        })
        .collect();
    // Like git, everything the negative arguments reach is left out too
    // (not only what the prerequisites reach).
    tips.extend(
        walked
            .boundary
            .iter()
            .chain(walked.negative.iter())
            .map(|id| Tip {
                id: *id,
                exclude: true,
            }),
    );
    let sparse = config.bool("pack.usesparse").ok().flatten().unwrap_or(true);
    let object_filter = match &header.filter {
        Some(f) => Some(pw::ObjectFilter::parse(f.as_str()).map_err(|e| Die::Fatal(e.to_string()))?),
        None => None,
    };
    let patterns = match &object_filter {
        Some(f) => super::pack_objects::sparse_patterns(ctx, f)?,
        None => Vec::new(),
    };
    let pattern_refs: Vec<&dyn pw::SparsePatterns> =
        patterns.iter().map(|p| p as &dyn pw::SparsePatterns).collect();
    let walk = pw::EnumerateOptions {
        sparse,
        filter: object_filter.as_ref(),
        sparse_patterns: &pattern_refs,
        ..Default::default()
    };
    let (listed, bases) =
        pw::enumerate_with(&odb, hash, &tips, &walk).map_err(|e| Die::Fatal(e.to_string()))?;
    let mut opts = super::pack_objects::config_options(&config)?;
    opts.ofs_delta = true;
    opts.progress = pw::WriteProgress {
        meters: crate::callbacks::meters(show_progress),
        compress: show_progress,
        write: show_progress,
        throughput: show_progress,
    };
    if show_progress {
        super::pack_objects::show_enumerated(&listed, &bases);
    }
    let ordered = pw::pack_order(&listed, &pw::tag_targets(&odb, &listed));
    let packs = odb.packs().map(|p| p.set().packs()).unwrap_or_default();

    let write = |out: &mut dyn Write| -> Result<pw::PackSummary, Die> {
        header
            .write(out)
            .map_err(|e| Die::Fatal(e.to_string()))?;
        let (summary, _) =
            pw::write_thin_pack(&mut *out, hash, &ordered, &bases, &odb, &packs, &opts)
                .map_err(|e| Die::Fatal(e.to_string()))?;
        Ok(summary)
    };
    let summary = if file == "-" {
        let mut out = std::io::BufWriter::with_capacity(1 << 16, rgit_fs::stdio::stdout().lock());
        let s = write(&mut out)?;
        out.flush().map_err(|e| Die::Fatal(e.to_string()))?;
        s
    } else {
        let own = crate::argv::path(&file).into_owned();
        let target = std::path::absolute(&own).unwrap_or(own);
        let mut lock = rgit_fs::LockFile::acquire(&target, &rgit_fs::LockOptions::new(config.shared_repository()))
            .map_err(|e| Die::Fatal(e.to_string()))?;
        let s = {
            let mut out = std::io::BufWriter::with_capacity(1 << 16, &mut lock);
            let s = write(&mut out)?;
            out.flush().map_err(|e| Die::Fatal(e.to_string()))?;
            s
        };
        lock.commit().map_err(|e| Die::Fatal(e.to_string()))?;
        s
    };
    if show_progress {
        eprintln!(
            "{}",
            crate::messages::pack_objects::total(
                summary.entries.len(),
                summary.deltas,
                summary.reused,
                summary.reused_deltas
            )
        );
    }
    Ok(0)
}
