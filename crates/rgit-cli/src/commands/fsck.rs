// SPDX-License-Identifier: MIT
//! `git fsck` (Documentation/git-fsck.adoc, fsck-msgids, config/fsck):
//! verify the objects of the repository and their connectivity.
//!
//! The checks are `rgit_porcelain::fsck`, the checker the library runs
//! too; this command parses the options, names the heads given on the
//! command line, checks a reftable stack and prints the events of the
//! checker as git's lines.
//!
//! The exit code combines 1 (bad objects), 2 (missing or unreachable
//! pointers), 4 (bad packs), 8 (bad references) and 16 (a bad
//! commit-graph) like git.

#[path = "fsck/gitmodules.rs"]
pub(crate) mod gitmodules;

use std::collections::{HashMap, HashSet};
use std::io::Write;

use rgit_hash::{HashKind, ObjectId};
use rgit_object::ObjectKind;
use rgit_object::fsck::{MsgId, Severity};
use rgit_porcelain::fsck::{self as check, Event, Step};

use crate::messages::fsck as msg;
use crate::prelude::*;
use crate::repo::{self, Mode};
use crate::repo_objects::Repo;

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let verbose = Cell::new(false);
    let unreachable = Cell::new(false);
    let dangling = Cell::new(-1);
    let tags = Cell::new(false);
    let root = Cell::new(false);
    let cache = Cell::new(false);
    let reflogs = Cell::new(true);
    let full = Cell::new(true);
    let connectivity = Cell::new(false);
    let strict = Cell::new(false);
    let lost_found = Cell::new(false);
    let progress = Cell::new(-1);
    let name_objects = Cell::new(false);
    let references = Cell::new(true);
    let mut parser = Parser::new(
        msg::USAGE,
        vec![
            Opt::flag('v', "verbose", &verbose, msg::H_VERBOSE),
            Opt::flag(None, "unreachable", &unreachable, msg::H_UNREACHABLE),
            Opt::bool(None, "dangling", &dangling, msg::H_DANGLING),
            Opt::flag(None, "tags", &tags, msg::H_TAGS),
            Opt::flag(None, "root", &root, msg::H_ROOT),
            Opt::flag(None, "cache", &cache, msg::H_CACHE),
            Opt::flag(None, "reflogs", &reflogs, msg::H_REFLOGS),
            Opt::flag(None, "full", &full, msg::H_FULL),
            Opt::flag(None, "connectivity-only", &connectivity, msg::H_CONNECTIVITY),
            Opt::flag(None, "strict", &strict, msg::H_STRICT),
            Opt::flag(None, "lost-found", &lost_found, msg::H_LOST_FOUND),
            Opt::bool(None, "progress", &progress, msg::H_PROGRESS),
            Opt::flag(None, "name-objects", &name_objects, msg::H_NAME_OBJECTS),
            Opt::flag(None, "references", &references, msg::H_REFERENCES),
        ],
    );
    let args = parser.parse(argv)?.args;
    drop(parser);
    let lost = lost_found.get();
    // Progress meters: `--progress`, else when stderr is a terminal; never
    // with `--verbose`.
    let show_progress = !verbose.get()
        && match progress.get() {
            -1 => crate::callbacks::stderr_is_terminal(),
            v => v != 0,
        };
    let opts = check::Options {
        verbose: verbose.get(),
        unreachable: unreachable.get(),
        // --lost-found implies dangling output.
        dangling: dangling.get() != 0 || lost,
        tags: tags.get(),
        root: root.get(),
        cache: cache.get(),
        reflogs: reflogs.get(),
        full: full.get(),
        connectivity_only: connectivity.get(),
        strict: strict.get(),
        lost_found: lost,
        name_objects: name_objects.get(),
        references: references.get(),
        meters: crate::callbacks::meters(show_progress),
        cancel: None,
    };

    let setup = repo::setup(ctx, Mode::Required)?;
    let mut repo = Repo::open(ctx, setup)?;
    // fsck checks the stored objects, not their replacements.
    repo.no_replace();
    repo.read_grafts();
    let mut c = check::Checker::new(&repo, opts)?;
    let emit = &mut print_event;

    let (verbose, strict) = (c.options().verbose, c.options().strict);
    let mut reftable = || {
        crate::commands::refs::verify::reftable(&repo.setup, &repo.config, verbose, strict)
            .unwrap_or(true)
    };
    c.check_references(&repo, Some(&mut reftable), emit);
    c.scan_objects(&repo, emit);

    // Heads.
    let hash = repo.hash;
    let read_index = |path: &std::path::Path| {
        crate::sparse_index::read_file(path, hash, &rgit_index::ReadOptions::verified())
    };
    if !args.is_empty() {
        for arg in &args {
            let resolved = crate::revision::resolver(&mut repo).resolve(arg).ok().map(|r| r.oid);
            c.head_argument(arg, resolved, emit);
        }
        if c.options().cache {
            c.index_heads(&repo, &read_index, emit);
        }
    } else {
        c.default_heads(&repo, emit);
        c.index_heads(&repo, &read_index, emit);
    }
    Ok(c.finish(&repo, emit)?.exit_code)
}

fn kind_name(k: Option<ObjectKind>) -> &'static str {
    k.map_or("unknown", |k| k.name())
}

/// An object as git names it in reports: with its name when
/// `--name-objects` found one.
fn label(id: &ObjectId, name: Option<&str>) -> String {
    match name {
        Some(n) => format!("{id} ({n})"),
        None => id.to_string(),
    }
}

/// A path as git prints it: with `/` separators on every platform.
fn slash_path(p: &std::path::Path) -> String {
    let s = p.display().to_string();
    if cfg!(windows) { s.replace('\\', "/") } else { s }
}

/// Print one event of the checker as git does.
fn print_event(ev: Event<'_>) {
    let mut err = std::io::stderr().lock();
    let mut out = rgit_fs::stdio::stdout().lock();
    let _ = match ev {
        Event::Step(step) => {
            let line = match step {
                Step::RefDatabase => msg::CHECKING_REF_DATABASE.to_owned(),
                Step::RefsConsistency => msg::CHECKING_REFS_CONSISTENCY.to_owned(),
                Step::Ref(name) => msg::checking(name),
                Step::PackedRefs(p) => msg::checking(&format!("packed-refs file {}", slash_path(p))),
                Step::ObjectDirectories { several: true } => msg::CHECKING_OBJECT_DIRECTORIES.to_owned(),
                Step::ObjectDirectories { several: false } => msg::CHECKING_OBJECT_DIRECTORY.to_owned(),
                Step::Object { id, kind } => msg::checking(&format!("{} {id}", kind.name())),
                Step::Id(id) => msg::checking(&id.to_string()),
                Step::Reflog { old, new } => msg::checking(&format!("reflog {old}->{new}")),
                Step::CacheTree(index) => msg::checking(&format!("cache tree of {index}")),
                Step::Connectivity { objects } => msg::checking_connectivity(objects),
            };
            writeln!(err, "{line}")
        }
        Event::Reference { name, id, severity, detail } => {
            let level = if severity == Severity::Error { "error" } else { "warning" };
            writeln!(err, "{}", msg::ref_finding(level, name, &format!("{id}: {detail}")))
        }
        Event::CorruptLoose { id, path, error } => print_corrupt_loose(&mut err, id, path, error),
        Event::BadPack { error, .. } => writeln!(err, "error: {error}"),
        Event::PackedHashMismatch { id, pack, offset, .. } => writeln!(
            err,
            "error: {}",
            msg::packed_hash_mismatch(&id.to_string(), &pack.display().to_string(), offset)
        ),
        Event::PackedUnreadable { error, .. } => {
            for l in error.chain() {
                let _ = writeln!(err, "error: {l}");
            }
            Ok(())
        }
        Event::TreeError { cause, .. } => writeln!(err, "error: {cause}"),
        Event::BrokenLinks { id, kind } => writeln!(err, "{}", msg::broken_links(kind.name(), &id.to_string())),
        Event::TypeMismatch { id, is, expected } => writeln!(
            err,
            "error: {}",
            msg::type_mismatch(&id.to_string(), is.name(), expected.name())
        ),
        Event::Root { id } => writeln!(out, "{}", msg::root(&id.to_string())),
        Event::Tagged { tag, target, kind, name } => writeln!(
            out,
            "{}",
            msg::tagged(kind.name(), &target.to_string(), &String::from_utf8_lossy(name), &tag.to_string())
        ),
        Event::Object { id, kind, msg_id, severity, detail, cause } => {
            let level = if severity == Severity::Error { "error" } else { "warning" };
            if severity == Severity::Error
                && let Some(c) = cause
            {
                let _ = writeln!(err, "error: {c}");
            }
            writeln!(err, "{}", msg::finding(level, kind.name(), &id.to_string(), &format!("{msg_id}: {detail}")))
        }
        Event::InvalidParameter { arg } => writeln!(err, "error: {}", msg::invalid_parameter(arg)),
        Event::InvalidPointer { name, id } => {
            writeln!(err, "error: {}", msg::invalid_sha1_pointer(name, &id.to_string()))
        }
        Event::NotACommit { name } => writeln!(err, "error: {}", msg::not_a_commit(name)),
        Event::InvalidReflogEntry { name, id } => {
            writeln!(err, "error: {}", msg::invalid_reflog_entry(name, &id.to_string()))
        }
        Event::IndexUnreadable { error, .. } => writeln!(err, "error: {error}"),
        Event::InvalidCacheTree { id, index } => {
            writeln!(err, "error: {}", msg::invalid_cache_tree(&id.to_string(), index))
        }
        Event::NoDefaultReferences => writeln!(err, "{}", msg::NO_DEFAULT_REFERENCES),
        Event::BrokenLink { from, from_kind, from_name, to, to_kind, to_name } => writeln!(
            out,
            "{}",
            msg::broken_link(kind_name(from_kind), &label(from, from_name), to_kind.name(), &label(to, to_name))
        ),
        Event::Midx(n) => writeln!(err, "{n}"),
        Event::MidxUnreadable { error } => writeln!(err, "error: {error}"),
        Event::RevIndexInvalid { pack, problems } => {
            for p in problems {
                let _ = writeln!(err, "error: {p}");
            }
            writeln!(err, "error: {}", msg::invalid_rev_index(&pack.display().to_string()))
        }
        Event::RevIndexUnreadable { pack, error } => {
            let _ = writeln!(err, "error: {error}");
            writeln!(err, "error: {}", msg::unable_to_load_rev_index(&pack.display().to_string()))
        }
        Event::BitmapChecksum { path } => {
            writeln!(err, "error: {}", msg::bitmap_invalid_checksum(&path.display().to_string()))
        }
        Event::Missing { id, kind, name } => writeln!(out, "{}", msg::missing(kind_name(kind), &label(id, name))),
        Event::Unreachable { id, kind, .. } => writeln!(out, "{}", msg::unreachable(kind.name(), &id.to_string())),
        Event::Dangling { id, kind } => writeln!(out, "{}", msg::dangling(kind.name(), &id.to_string())),
        Event::CommitGraph { line } => writeln!(err, "{line}"),
        _ => Ok(()),
    };
}

/// A loose object that cannot be read, in git's words.
fn print_corrupt_loose(
    err: &mut impl Write,
    oid: &ObjectId,
    path: &std::path::Path,
    e: &rgit_odb::Error,
) -> std::io::Result<()> {
    let shown = path.display().to_string();
    match e {
        rgit_odb::Error::HashMismatch { actual, .. } => {
            return writeln!(err, "error: {}", rgit_odb::messages::hash_path_mismatch(actual, path));
        }
        rgit_odb::Error::InflateHeader { zlib, .. } => {
            writeln!(err, "error: {}", rgit_odb::messages::inflate_data_error(zlib))?;
            writeln!(err, "error: {}", msg::unable_to_unpack_header(&shown))?;
        }
        rgit_odb::Error::InvalidType { found, .. } => {
            writeln!(
                err,
                "error: {}",
                msg::unable_to_parse_type(&String::from_utf8_lossy(found), &shown)
            )?;
        }
        rgit_odb::Error::HeaderTooLong { .. } | rgit_odb::Error::BadHeader { .. } => {
            writeln!(err, "error: {e}")?;
            writeln!(err, "error: {}", msg::unable_to_unpack_header(&shown))?;
        }
        _ => {
            for l in e.git_lines() {
                writeln!(err, "error: {l}")?;
            }
            writeln!(err, "error: {}", msg::unable_to_unpack_contents(&shown))?;
        }
    }
    writeln!(err, "error: {}", msg::object_corrupt(&oid.to_string(), &shown))
}

/// The ids of the skip list file `path` (relative to the current
/// directory), with git's messages for a missing file or a bad line.
pub(crate) fn read_skiplist_file(hash: HashKind, path: &str) -> Result<HashSet<ObjectId>, Die> {
    Ok(check::read_skiplist(hash, path)?)
}

/// The settings of `--strict=<list>` / `--fsck-objects=<list>` of
/// index-pack and unpack-objects (what receive-pack and fetch pass on from
/// `receive.fsck.*` / `fetch.fsck.*`; `fsck.*` does not apply).
#[derive(Default, Debug)]
pub(crate) struct StrictSettings {
    /// The raw lists in command-line order, checked by [`Self::resolve`].
    pub lists: Vec<String>,
    pub severities: HashMap<MsgId, Severity>,
    pub skip: HashSet<ObjectId>,
}

impl StrictSettings {
    /// Check the lists in order like git (the first bad item ends the
    /// command) and read the skip lists.
    pub(crate) fn resolve(&mut self, hash: HashKind) -> Result<(), Die> {
        for list in std::mem::take(&mut self.lists) {
            for item in rgit_object::fsck::split_settings(&list) {
                let (key, value) = item.map_err(Die::Fatal)?;
                if key == "skiplist" {
                    self.skip.extend(read_skiplist_file(hash, value)?);
                    continue;
                }
                if let Some((id, sev)) = rgit_object::fsck::check_setting(&key, value).map_err(Die::Fatal)? {
                    self.severities.insert(id, sev);
                }
            }
        }
        Ok(())
    }

    /// The severity of `id` after the settings. What `fsck` only warns
    /// about is an error here: `receive.fsckObjects` is there to keep a
    /// tree with `.git` or `..` out of the repository, not to mention it.
    /// A setting for the message itself stands (`hasDotgit=warn`).
    pub(crate) fn severity(&self, id: MsgId) -> Severity {
        match self.severities.get(&id) {
            Some(severity) => *severity,
            None => match id.default_severity() {
                Severity::Warn => Severity::Error,
                severity => severity,
            },
        }
    }
}
