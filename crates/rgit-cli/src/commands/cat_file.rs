// SPDX-License-Identifier: MIT
//! `git cat-file` (Documentation/git-cat-file.adoc).
//!
//! `--filters` converts a blob as a checkout of its path would (smudge
//! filters, line endings); other objects are printed unchanged.
//!
//! With `--batch`, `--filters` takes the path from the rest of the input
//! line; the size in the header stays that of the blob.
//!
//! `--textconv` runs the textconv filter of the diff driver for the path
//! on the work tree form of a blob; with `--batch` the path is the rest of
//! the input line, as with `--filters`.
//!
//! `--filter=<spec>` (batch modes only) supports `blob:none`,
//! `blob:limit=<n>` and `object:type=<type>`: a requested object the
//! filter leaves out is reported as `<oid> excluded`, and
//! `--batch-all-objects` skips it.
//!
//! `--use-mailmap` (and `mailmap <bool>` of `--batch-command`) maps the
//! identities in the headers of commits and tags; sizes are those of the
//! rewritten objects.

use std::io::{BufRead, BufWriter, Write};

use bstr::ByteSlice as _;
use rgit_hash::ObjectId;
use rgit_object::{ObjectKind, TreeIter};
use rgit_pack::write::ObjectFilter;

use crate::history::mailmap::Mailmap;
use crate::messages::cat_file as msg;
use crate::repo_objects::Repo;
use crate::prelude::*;
use crate::repo::{self, Mode};
use crate::revision::{Failure, Resolved, SymlinkEnd};

const DEFAULT_FORMAT: &str = "%(objectname) %(objecttype) %(objectsize)";

/// `--batch`, `--batch-check` or `--batch-command`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Batch {
    Contents,
    Check,
    Command,
}

const MODE_E: i32 = b'e' as i32;
const MODE_P: i32 = b'p' as i32;
const MODE_T: i32 = b't' as i32;
const MODE_S: i32 = b's' as i32;
const MODE_TEXTCONV: i32 = b'c' as i32;
const MODE_FILTERS: i32 = b'w' as i32;
const MODE_ALL: i32 = b'b' as i32;

fn mode_name(mode: i32) -> &'static str {
    match mode {
        MODE_E => "-e",
        MODE_P => "-p",
        MODE_T => "-t",
        MODE_S => "-s",
        MODE_TEXTCONV => "--textconv",
        MODE_FILTERS => "--filters",
        _ => "",
    }
}

/// Why a write to standard output failed. Git for Windows reports a pipe
/// whose reader is gone as `Invalid argument` here (observed with
/// `git cat-file --batch-check | head -1`), where other commands end with
/// status 141.
fn write_error(e: &std::io::Error) -> String {
    #[cfg(windows)]
    if matches!(e.raw_os_error(), Some(109 | 232)) {
        return "Invalid argument".to_owned();
    }
    crate::global::strerror(e)
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mode = Cell::new(0);
    let mailmap = Cell::new(false);
    let unknown_type = Cell::new(false);
    let batch: RefCell<Option<(Batch, Option<String>)>> = RefCell::new(None);
    let nul_both = Cell::new(false);
    let nul_in = Cell::new(false);
    let buffer = Cell::new(false);
    let follow = Cell::new(false);
    let unordered = Cell::new(false);
    let path = RefCell::new(None);
    // `--filter` is parsed as it is given; several are combined.
    let filters_given: RefCell<Vec<ObjectFilter>> = RefCell::new(Vec::new());
    let filter_cb = |arg: Option<&str>, unset: bool| -> Result<(), CallbackError> {
        if unset {
            filters_given.borrow_mut().clear();
            return Ok(());
        }
        let spec = arg.unwrap_or_default();
        let f = ObjectFilter::parse(spec).map_err(|e| CallbackError::Fatal(e.to_string()))?;
        filters_given.borrow_mut().push(f);
        Ok(())
    };
    let batch_cb = |which: Batch| {
        let batch = &batch;
        move |arg: Option<&str>, _unset: bool| -> Result<(), CallbackError> {
            let mut b = batch.borrow_mut();
            if b.is_some() {
                return Err(CallbackError::Error(msg::ONLY_ONE_BATCH.into()));
            }
            *b = Some((which, arg.map(str::to_string)));
            Ok(())
        }
    };
    let mut parser = Parser::new(
        msg::CAT_FILE_USAGE,
        vec![
            Opt::group(msg::CAT_FILE_GROUP_CHECK),
            Opt::cmdmode('e', None, &mode, msg::CAT_FILE_HELP_E, MODE_E),
            Opt::cmdmode('p', None, &mode, msg::CAT_FILE_HELP_P, MODE_P),
            Opt::group(msg::CAT_FILE_GROUP_ATTRS),
            Opt::cmdmode('t', None, &mode, msg::CAT_FILE_HELP_T, MODE_T),
            Opt::cmdmode('s', None, &mode, msg::CAT_FILE_HELP_S, MODE_S),
            Opt::flag(None, "allow-unknown-type", &unknown_type, msg::CAT_FILE_HELP_UNKNOWN_TYPE)
                .hidden(),
            Opt::flag(None, "use-mailmap", &mailmap, msg::CAT_FILE_HELP_MAILMAP),
            Opt::alias(None, "mailmap", "use-mailmap"),
            Opt::group(msg::CAT_FILE_GROUP_BATCH),
            Opt::callback(
                None,
                "batch",
                Some("format"),
                msg::CAT_FILE_HELP_BATCH,
                batch_cb(Batch::Contents),
            )
            .optional(None)
            .noneg(),
            Opt::callback(
                None,
                "batch-check",
                Some("format"),
                msg::CAT_FILE_HELP_BATCH_CHECK,
                batch_cb(Batch::Check),
            )
            .optional(None)
            .noneg(),
            Opt::flag('z', None, &nul_in, msg::CAT_FILE_HELP_Z_LOWER).hidden(),
            Opt::flag('Z', None, &nul_both, msg::CAT_FILE_HELP_Z_UPPER),
            Opt::callback(
                None,
                "batch-command",
                Some("format"),
                msg::CAT_FILE_HELP_BATCH_COMMAND,
                batch_cb(Batch::Command),
            )
            .optional(None)
            .noneg(),
            Opt::cmdmode(None, "batch-all-objects", &mode, msg::CAT_FILE_HELP_ALL, MODE_ALL),
            Opt::group(msg::CAT_FILE_GROUP_OPTIMIZE),
            Opt::flag(None, "buffer", &buffer, msg::CAT_FILE_HELP_BUFFER),
            Opt::flag(None, "follow-symlinks", &follow, msg::CAT_FILE_HELP_FOLLOW),
            Opt::flag(None, "unordered", &unordered, msg::CAT_FILE_HELP_UNORDERED),
            Opt::group(msg::CAT_FILE_GROUP_FILTER),
            Opt::cmdmode(None, "textconv", &mode, msg::CAT_FILE_HELP_TEXTCONV, MODE_TEXTCONV),
            Opt::cmdmode(None, "filters", &mode, msg::CAT_FILE_HELP_FILTERS, MODE_FILTERS),
            Opt::string(None, "path", &path, "blob|tree", msg::CAT_FILE_HELP_PATH).literal_argh(),
            Opt::callback(None, "filter", Some("args"), msg::CAT_FILE_HELP_FILTER, filter_cb),
        ],
    );
    let args = parser.parse(argv)?.args;
    let object_filter = {
        let mut given = filters_given.borrow_mut();
        match given.len() {
            0 => None,
            1 => given.pop(),
            _ => Some(ObjectFilter::Combine(std::mem::take(&mut *given))),
        }
    };
    if let Some(f) = &object_filter {
        let usage = |m: &str| {
            crate::argv::errln(&format!("usage: {m}"));
            Err(Die::Exit(129))
        };
        if !matches!(
            f,
            ObjectFilter::BlobNone | ObjectFilter::BlobLimit(_) | ObjectFilter::ObjectType(_)
        ) {
            return usage(&msg::objects_filter_not_supported(f.config_name()));
        }
        if batch.borrow().is_none() {
            return usage(msg::OBJECTS_FILTER_BATCH_ONLY);
        }
    }

    let mut opt = mode.get();
    let all = opt == MODE_ALL;
    if all {
        opt = 0;
    }
    let batch = batch.borrow().clone();
    let path = path.borrow().clone();

    // Option combinations, checked in git's order.
    let filtering = opt == MODE_TEXTCONV || opt == MODE_FILTERS;
    if path.is_some() && !filtering {
        return Err(parser.usage_msg(msg::PATH_NEEDS_FILTERS).into());
    }
    if batch.is_none() {
        for (set, name) in [
            (follow.get(), "--follow-symlinks"),
            (buffer.get(), "--buffer"),
            (all, "--batch-all-objects"),
            (nul_in.get(), "-z"),
            (nul_both.get(), "-Z"),
        ] {
            if set {
                return Err(parser.usage_msg(&msg::requires_batch(name)).into());
            }
        }
    }
    if batch.is_some() {
        if opt != 0 && !filtering {
            return Err(parser
                .usage_msg(&msg::incompatible_with_batch(mode_name(opt)))
                .into());
        }
        if !args.is_empty() {
            return Err(parser.usage_msg(msg::BATCH_NO_ARGS).into());
        }
    } else if filtering {
        if args.len() > 1 {
            return Err(parser.usage_msg(msg::TOO_MANY_ARGS).into());
        }
        if args.is_empty() {
            return Err(parser
                .usage_msg(&msg::object_required("<rev>", mode_name(opt)))
                .into());
        }
    } else if opt == 0 {
        if args.is_empty() {
            return Err(parser.usage_error().into());
        }
        if args.len() != 2 {
            return Err(parser.usage_msg(&msg::only_two_args(args.len())).into());
        }
    } else {
        if args.len() > 1 {
            return Err(parser.usage_msg(msg::TOO_MANY_ARGS).into());
        }
        if args.is_empty() {
            return Err(parser
                .usage_msg(&msg::object_required("<object>", mode_name(opt)))
                .into());
        }
    }
    drop(parser);

    let use_mailmap = mailmap.get();

    let setup = repo::setup(ctx, Mode::Required)?;
    let mut repo = Repo::open(ctx, setup)?;
    let command_mode = matches!(&batch, Some((Batch::Command, _)));
    let mailmap = if use_mailmap || command_mode {
        Some(Mailmap::load_for(ctx)?)
    } else {
        None
    };

    if let Some((kind, format)) = batch {
        let fmt = Format::parse(format.as_deref().unwrap_or(DEFAULT_FORMAT))?;
        let nul_out = nul_both.get();
        let opts = BatchOptions {
            kind,
            fmt,
            mailmap,
            use_mailmap: Cell::new(use_mailmap),
            input_nul: nul_in.get() || nul_out,
            output_nul: nul_out,
            buffer: buffer.get(),
            follow: follow.get(),
            filters: opt == MODE_FILTERS,
            textconv: opt == MODE_TEXTCONV,
            conv: std::cell::OnceCell::new(),
            object_filter,
            all,
            unordered: unordered.get(),
        };
        return if all {
            batch_all(&mut repo, &opts)
        } else {
            batch_stdin(&mut repo, &opts)
        };
    }

    let mailmap = mailmap.filter(|_| use_mailmap);
    if opt == 0 {
        return show_typed(&mut repo, &args[0], &args[1], mailmap.as_ref());
    }
    if opt == MODE_FILTERS {
        return filters(&mut repo, &args[0], path.as_deref());
    }
    if opt == MODE_TEXTCONV {
        return textconv(&mut repo, &args[0], path.as_deref());
    }
    single(&mut repo, opt, &args[0], mailmap.as_ref())
}

/// The path of `--filters` / `--textconv`: `--path`, else the path of
/// `<rev>:<path>`, `:<path>` or `:<stage>:<path>`.
fn filter_path(name: &str, path: Option<&str>) -> Result<String, Die> {
    if let Some(p) = path {
        return Ok(p.to_owned());
    }
    let after = match name.strip_prefix(':') {
        Some(rest) => match rest.as_bytes() {
            [b'0'..=b'3', b':', ..] => Some(&rest[2..]),
            _ => Some(rest),
        },
        None => name.split_once(':').map(|(_, p)| p),
    };
    match after {
        Some(p) => Ok(p.to_owned()),
        None => Err(Die::Fatal(msg::path_required(name))),
    }
}

/// `--textconv`: the blob named `name` through the textconv filter of
/// its path's diff driver (symbolic links and paths without one as they
/// are). The name is resolved before the path is looked at.
fn textconv(repo: &mut Repo, name: &str, path: Option<&str>) -> CmdResult {
    let r = resolve_arg(repo, name)?;
    let path = filter_path(name, path)?;
    let oid = repo.replaced(&r.oid);
    let mut data = read_data(repo, &oid, name)?;
    let conv = crate::convert::Converter::worktree(repo)?;
    let cmd = match conv.attr(path.as_bytes(), b"diff") {
        rgit_attr::State::Value(v) if r.mode != Some(0o120000) => {
            crate::diff::driver::load(&repo.config, &String::from_utf8_lossy(&v))?.textconv
        }
        _ => None,
    };
    if let Some(cmd) = cmd {
        // The filter reads the work tree form (line endings, smudge).
        let text = conv.to_worktree(path.as_bytes(), &oid, data);
        data = crate::diff::driver::run_textconv(&cmd, &text)
            .map_err(|()| Die::Fatal(msg::textconv_failed(name)))?;
    }
    let mut out = std::io::stdout().lock();
    out.write_all(&data)
        .and_then(|()| out.flush())
        .map_err(|e| Die::Fatal(msg::unable_to_write_stdout(&write_error(&e))))?;
    Ok(0)
}

/// `--filters`: the object named `name` (`<rev>:<path>`, or any object
/// with `--path`), blobs converted to their work tree form for the path.
fn filters(repo: &mut Repo, name: &str, path: Option<&str>) -> CmdResult {
    let path = filter_path(name, path)?;
    let r = resolve_arg(repo, name)?;
    let oid = repo.replaced(&r.oid);
    let data = read_data(repo, &oid, name)?;
    let data = if repo.odb.header(&oid).ok().flatten().map(|h| h.kind) == Some(ObjectKind::Blob) {
        let conv = crate::convert::Converter::worktree(repo)?;
        conv.to_worktree(path.as_bytes(), &oid, data)
    } else {
        data
    };
    let mut out = std::io::stdout().lock();
    out.write_all(&data)
        .and_then(|()| out.flush())
        .map_err(|e| Die::Fatal(msg::unable_to_write_stdout(&write_error(&e))))?;
    Ok(0)
}

/// A commit or tag (whose identities a mailmap rewrites).
fn has_idents(kind: ObjectKind) -> bool {
    matches!(kind, ObjectKind::Commit | ObjectKind::Tag)
}

/// Print the lines of a store error as git does.
fn report(e: &rgit_odb::Error) {
    for line in e.git_lines() {
        eprintln!("error: {line}");
    }
}

fn is_invalid_type(e: &rgit_odb::Error) -> bool {
    matches!(e, rgit_odb::Error::InvalidType { .. })
}

/// Resolve a name given on the command line; dies like git.
fn resolve_arg(repo: &mut Repo, name: &str) -> Result<Resolved, Die> {
    match crate::revision::resolver(repo).resolve(name) {
        Ok(r) => Ok(r),
        Err(Failure::Missing {
            diagnosis: Some(d),
        }) => Err(Die::Fatal(d)),
        Err(Failure::Fatal(m)) => Err(Die::Fatal(m)),
        Err(_) => Err(Die::Fatal(msg::not_valid_object_name(name))),
    }
}

/// `-e`, `-p`, `-t`, `-s`.
fn single(repo: &mut Repo, opt: i32, name: &str, mailmap: Option<&Mailmap>) -> CmdResult {
    let r = resolve_arg(repo, name)?;
    let oid = repo.replaced(&r.oid);
    if opt == MODE_E {
        return Ok(if repo.odb.contains(&oid) { 0 } else { 1 });
    }
    let header = match repo.odb.header(&oid) {
        Ok(Some(h)) => h,
        Ok(None) if opt == MODE_P => return Err(Die::Fatal(msg::not_valid_object_name(name))),
        Ok(None) => return Err(Die::Fatal(msg::COULD_NOT_GET_INFO.into())),
        Err(e) if is_invalid_type(&e) => return Err(Die::from_error(&e)),
        Err(e) => {
            report(&e);
            return Err(Die::Fatal(if opt == MODE_P {
                msg::not_valid_object_name(name)
            } else {
                msg::COULD_NOT_GET_INFO.into()
            }));
        }
    };
    let mut out = std::io::stdout().lock();
    match opt {
        MODE_T => {
            let _ = writeln!(out, "{}", header.kind);
        }
        MODE_S => match mailmap {
            Some(mm) if has_idents(header.kind) => {
                let data = read_data(repo, &oid, name)?;
                let _ = writeln!(out, "{}", mm.rewrite_object(header.kind, &data).len());
            }
            _ => {
                let _ = writeln!(out, "{}", header.size);
            }
        },
        _ if header.kind == ObjectKind::Blob && repo.odb.is_big(header.size) => {
            drop(out);
            stream_blob(repo, &oid, name)?;
        }
        _ => {
            let mut data = read_data(repo, &oid, name)?;
            if let Some(mm) = mailmap {
                data = mm.rewrite_object(header.kind, &data);
            }
            if header.kind == ObjectKind::Tree {
                pretty_tree(repo, &data, &mut out);
            } else {
                let _ = out.write_all(&data);
            }
        }
    }
    Ok(0)
}

/// Write blob `oid` to standard output as a stream (git never holds a
/// blob in memory for this).
fn stream_blob(repo: &Repo, oid: &ObjectId, name: &str) -> Result<(), Die> {
    let mut reader = match repo.odb.stream(oid) {
        Ok(Some(r)) => r,
        Ok(None) => return Err(Die::Fatal(msg::bad_file(name))),
        Err(e) if is_invalid_type(&e) => return Err(Die::from_error(&e)),
        Err(e) => {
            report(&e);
            return Err(Die::Fatal(msg::bad_file(name)));
        }
    };
    let mut out = std::io::stdout().lock();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = match std::io::Read::read(&mut reader, &mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                let _ = out.flush();
                return Err(Die::Fatal(stream_error(&e, name)));
            }
        };
        if out.write_all(&buf[..n]).is_err() {
            return Ok(());
        }
    }
    let _ = out.flush();
    Ok(())
}

/// The message for damage found while streaming an object.
fn stream_error(e: &std::io::Error, name: &str) -> String {
    match e.get_ref() {
        Some(inner) => {
            eprintln!("error: {inner}");
            msg::bad_file(name)
        }
        None => crate::global::strerror(e),
    }
}

fn read_data(repo: &Repo, oid: &ObjectId, name: &str) -> Result<Vec<u8>, Die> {
    match repo.odb.read(oid) {
        Ok(Some(raw)) => Ok(raw.data),
        Ok(None) => Err(Die::Fatal(msg::bad_file(name))),
        Err(e) if is_invalid_type(&e) => Err(Die::from_error(&e)),
        Err(e) => {
            report(&e);
            Err(Die::Fatal(msg::bad_file(name)))
        }
    }
}

/// `-p` of a tree: one `ls-tree` line per entry.
fn pretty_tree(repo: &Repo, data: &[u8], out: &mut impl Write) {
    for e in TreeIter::new(repo.hash, data) {
        let Ok(e) = e else { break };
        let kind = match e.mode_bits & 0o170000 {
            0o040000 => "tree",
            0o160000 => "commit",
            _ => "blob",
        };
        let _ = write!(out, "{:06o} {kind} {}\t", e.mode_bits, e.oid);
        let _ = out.write_all(e.name);
        let _ = out.write_all(b"\n");
    }
}

/// `git cat-file <type> <object>`: the object, peeled to `<type>`.
fn show_typed(
    repo: &mut Repo,
    type_name: &str,
    name: &str,
    mailmap: Option<&Mailmap>,
) -> CmdResult {
    let want = ObjectKind::from_name(type_name.as_bytes())
        .ok_or_else(|| Die::Fatal(msg::invalid_object_type(type_name)))?;
    let r = resolve_arg(repo, name)?;
    let mut oid = r.oid;
    for _ in 0..64 {
        let real = repo.replaced(&oid);
        let big_blob = repo
            .odb
            .header(&real)
            .ok()
            .flatten()
            .is_some_and(|h| h.kind == ObjectKind::Blob && repo.odb.is_big(h.size));
        if want == ObjectKind::Blob && big_blob {
            stream_blob(repo, &real, name)?;
            return Ok(0);
        }
        let raw = match repo.odb.read(&real) {
            Ok(Some(raw)) => raw,
            Ok(None) => return Err(Die::Fatal(msg::bad_file(name))),
            Err(e) if is_invalid_type(&e) => return Err(Die::from_error(&e)),
            Err(e) => {
                // git looks the object up three times before it gives up
                // on a damaged loose copy, reporting each attempt.
                if let Some(crate::repo_objects::Location::Loose(path)) = repo.locate(&real) {
                    for _ in 0..3 {
                        report(&e);
                    }
                    return Err(Die::Fatal(msg::loose_object_corrupt(
                        &real.to_hex(),
                        &path.display().to_string(),
                    )));
                }
                report(&e);
                return Err(Die::Fatal(msg::bad_file(name)));
            }
        };
        if raw.kind == want {
            let data = match mailmap {
                Some(mm) => mm.rewrite_object(raw.kind, &raw.data),
                None => raw.data,
            };
            let _ = std::io::stdout().lock().write_all(&data);
            return Ok(0);
        }
        let next = match raw.kind {
            ObjectKind::Tag => rgit_object::Tag::parse(repo.hash, &raw.data)
                .ok()
                .and_then(|t| t.object().ok()),
            ObjectKind::Commit if want == ObjectKind::Tree => {
                rgit_object::Commit::parse(repo.hash, &raw.data)
                    .ok()
                    .and_then(|c| c.tree().ok())
            }
            _ => None,
        };
        match next {
            Some(n) => oid = n,
            None => break,
        }
    }
    Err(Die::Fatal(msg::bad_file(name)))
}

// ----- batch mode ------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
enum Atom {
    Literal(Vec<u8>),
    Name,
    Type,
    Size,
    DiskSize,
    DeltaBase,
    Rest,
    Mode,
}

#[derive(Debug, Clone)]
struct Format {
    atoms: Vec<Atom>,
    uses_rest: bool,
}

impl Format {
    fn parse(s: &str) -> Result<Format, Die> {
        let mut atoms = Vec::new();
        let mut lit = Vec::new();
        let b = s.as_bytes();
        let mut i = 0;
        while i < b.len() {
            if b[i] == b'%' && b.get(i + 1) == Some(&b'(') {
                let Some(end) = s[i..].find(')') else {
                    return Err(Die::Fatal(msg::bad_format_unterminated(&s[i + 1..])));
                };
                let name = &s[i + 2..i + end];
                let atom = match name {
                    "objectname" => Atom::Name,
                    "objecttype" => Atom::Type,
                    "objectsize" => Atom::Size,
                    "objectsize:disk" => Atom::DiskSize,
                    "deltabase" => Atom::DeltaBase,
                    "rest" => Atom::Rest,
                    "objectmode" => Atom::Mode,
                    _ => return Err(Die::Fatal(msg::bad_format(&s[i..=i + end]))),
                };
                if !lit.is_empty() {
                    atoms.push(Atom::Literal(std::mem::take(&mut lit)));
                }
                atoms.push(atom);
                i += end + 1;
            } else {
                lit.push(b[i]);
                i += 1;
            }
        }
        if !lit.is_empty() {
            atoms.push(Atom::Literal(lit));
        }
        let uses_rest = atoms.contains(&Atom::Rest);
        Ok(Format { atoms, uses_rest })
    }
}

struct BatchOptions {
    kind: Batch,
    fmt: Format,
    /// The mailmap, loaded for `--use-mailmap` and `--batch-command`.
    mailmap: Option<Mailmap>,
    /// Identities are mapped now (`--use-mailmap`, `mailmap <bool>`).
    use_mailmap: Cell<bool>,
    input_nul: bool,
    output_nul: bool,
    buffer: bool,
    follow: bool,
    /// `--filters`: blob contents converted for the path after the name.
    filters: bool,
    /// `--textconv`: blob contents through the textconv filter for the
    /// path after the name.
    textconv: bool,
    /// The conversion for `--filters` and `--textconv`, made on first use.
    conv: std::cell::OnceCell<crate::convert::Converter>,
    /// `--filter=`: objects it leaves out are `excluded`.
    object_filter: Option<ObjectFilter>,
    /// `--batch-all-objects`: excluded objects are not listed at all.
    all: bool,
    /// `--unordered`: `--batch-all-objects` in pack order.
    unordered: bool,
}

/// `filter` leaves out an object of type `kind` and `size` bytes.
fn excluded(filter: &ObjectFilter, kind: ObjectKind, size: u64) -> bool {
    match filter {
        ObjectFilter::BlobNone => kind == ObjectKind::Blob,
        ObjectFilter::BlobLimit(n) => kind == ObjectKind::Blob && size >= *n,
        ObjectFilter::ObjectType(k) => kind != *k,
        ObjectFilter::Combine(subs) => subs.iter().any(|f| excluded(f, kind, size)),
        _ => false,
    }
}

/// What one request asks for.
struct Request<'a> {
    name: &'a [u8],
    rest: &'a [u8],
    contents: bool,
}

struct Out {
    w: Option<BufWriter<std::io::StdoutLock<'static>>>,
    term: u8,
    buffer: bool,
    /// The first write error. Once set, nothing more is written: carrying
    /// on after a failed (possibly partial) write would silently drop
    /// bytes from the middle of the stream.
    err: Option<std::io::Error>,
}

impl Out {
    fn new(term: u8, buffer: bool) -> Out {
        Out {
            w: Some(BufWriter::with_capacity(65536, std::io::stdout().lock())),
            term,
            buffer,
            err: None,
        }
    }

    fn write(&mut self, b: &[u8]) {
        if self.err.is_some() {
            return;
        }
        if let Some(w) = self.w.as_mut() {
            if let Err(e) = w.write_all(b) {
                self.err = Some(e);
            }
        }
    }

    fn put(&mut self, b: &[u8]) {
        self.write(b);
    }

    fn end(&mut self) {
        let t = self.term;
        self.write(&[t]);
    }

    /// The first write error as git's fatal message.
    fn check(&self) -> Result<(), Die> {
        match &self.err {
            Some(e) => Err(Die::Fatal(msg::unable_to_write_stdout(&write_error(e)))),
            None => Ok(()),
        }
    }

    /// Flush after a request unless `--buffer`.
    fn done(&mut self) -> Result<(), Die> {
        if !self.buffer {
            return self.flush();
        }
        self.check()
    }

    fn flush(&mut self) -> Result<(), Die> {
        if self.err.is_none() {
            if let Some(w) = self.w.as_mut() {
                if let Err(e) = w.flush() {
                    self.err = Some(e);
                }
            }
        }
        self.check()
    }

    /// Drop buffered output without writing it (test hook of git:
    /// `GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT`).
    fn discard(&mut self) {
        if let Some(w) = self.w.take() {
            let (_, _) = w.into_parts();
        }
    }
}

fn batch_stdin(repo: &mut Repo, opts: &BatchOptions) -> CmdResult {
    let mut out = Out::new(if opts.output_nul { 0 } else { b'\n' }, opts.buffer);
    let delim = if opts.input_nul { 0 } else { b'\n' };
    let stdin = std::io::stdin();
    let mut input = stdin.lock();
    let mut line = Vec::new();
    loop {
        line.clear();
        let n = input
            .read_until(delim, &mut line)
            .map_err(|e| Die::Fatal(crate::global::strerror(&e)))?;
        if n == 0 {
            break;
        }
        if line.last() == Some(&delim) {
            line.pop();
            if delim == b'\n' && line.last() == Some(&b'\r') {
                line.pop();
            }
        }
        if opts.kind == Batch::Command {
            if let Err(d) = command(repo, opts, &line, &mut out) {
                let _ = out.flush();
                return Err(d);
            }
            continue;
        }
        let (name, rest) = if opts.fmt.uses_rest || opts.filters || opts.textconv {
            split_rest(&line)
        } else {
            (&line[..], &b""[..])
        };
        let req = Request {
            name,
            rest,
            contents: opts.kind == Batch::Contents,
        };
        if let Err(d) = one(repo, opts, &req, &mut out) {
            let _ = out.flush();
            return Err(d);
        }
        out.done()?;
    }
    if opts.kind == Batch::Command
        && opts.buffer
        && crate::repo_objects::env_bool("GIT_TEST_CAT_FILE_NO_FLUSH_ON_EXIT", false)
    {
        out.discard();
    } else {
        out.flush()?;
    }
    Ok(0)
}

/// Split at the first whitespace: the name and the rest after the blanks.
fn split_rest(line: &[u8]) -> (&[u8], &[u8]) {
    match line.iter().position(u8::is_ascii_whitespace) {
        Some(i) => {
            let rest = &line[i..];
            let skip = rest.iter().take_while(|c| c.is_ascii_whitespace()).count();
            (&line[..i], &rest[skip..])
        }
        None => (line, b""),
    }
}

/// One line of `--batch-command`.
fn command(repo: &mut Repo, opts: &BatchOptions, line: &[u8], out: &mut Out) -> Result<(), Die> {
    let text = String::from_utf8_lossy(line);
    if line.is_empty() {
        return Err(Die::Fatal(msg::EMPTY_COMMAND.into()));
    }
    if line[0].is_ascii_whitespace() {
        return Err(Die::Fatal(msg::whitespace_before_command(&text)));
    }
    let (cmd, arg) = match line.iter().position(|&c| c == b' ') {
        Some(i) => (&line[..i], Some(&line[i + 1..])),
        None => (line, None),
    };
    match cmd {
        b"contents" | b"info" => {
            let name = String::from_utf8_lossy(cmd);
            let Some(arg) = arg else {
                return Err(Die::Fatal(msg::requires_arguments(&name)));
            };
            let req = Request {
                name: arg,
                rest: b"",
                contents: cmd == b"contents",
            };
            one(repo, opts, &req, out)?;
            out.done()?;
        }
        b"remote-object-info" => {
            let Some(arg) = arg else {
                return Err(Die::Fatal(msg::requires_arguments("remote-object-info")));
            };
            remote_object_info(repo, opts, &String::from_utf8_lossy(arg), out)?;
            out.done()?;
        }
        b"mailmap" => {
            let Some(arg) = arg else {
                return Err(Die::Fatal(msg::requires_arguments("mailmap")));
            };
            match rgit_config::value::parse_bool(Some(arg)) {
                Some(on) => opts.use_mailmap.set(on),
                None => {
                    return Err(Die::Fatal(msg::invalid_mailmap_bool(
                        &String::from_utf8_lossy(arg),
                    )));
                }
            }
        }
        b"flush" => {
            if arg.is_some() {
                return Err(Die::Fatal(msg::takes_no_arguments("flush")));
            }
            if !opts.buffer {
                return Err(Die::Fatal(msg::only_for_buffer("flush")));
            }
            out.flush()?;
        }
        _ => return Err(Die::Fatal(msg::unknown_command(&text))),
    }
    Ok(())
}

/// `remote-object-info <remote> <oid>...`: the formatted line of each
/// object as the remote describes it (protocol v2 `object-info`). Only
/// `%(objectname)`, `%(objecttype)` and `%(objectsize)` have values; the
/// other placeholders are empty.
fn remote_object_info(
    repo: &mut Repo,
    opts: &BatchOptions,
    arg: &str,
    out: &mut Out,
) -> Result<(), Die> {
    let words = crate::alias::split(arg)
        .map_err(|e| Die::Fatal(msg::remote_info_bad_command_line(e)))?;
    let mut words = words.into_iter().filter(|w| !w.is_empty());
    let Some(remote) = words.next() else {
        return Err(Die::Fatal(msg::REMOTE_INFO_NEEDS_REMOTE.into()));
    };
    let hexlen = repo.hash.hex_len();
    let mut ids = Vec::new();
    for w in words {
        // A full id, possibly followed by more text; hex digits alone are
        // an abbreviation.
        let id = w
            .get(..hexlen)
            .and_then(|h| ObjectId::from_hex(repo.hash, h.as_bytes()).ok());
        match id {
            Some(id) => ids.push(id),
            None if w.bytes().all(|b| b.is_ascii_hexdigit()) => {
                return Err(Die::Fatal(msg::remote_info_short_oid(hexlen)));
            }
            None => return Err(Die::Fatal(msg::remote_info_invalid_oid(&w))),
        }
    }
    if ids.is_empty() {
        return Err(Die::Fatal(msg::REMOTE_INFO_NEEDS_OBJECTS.into()));
    }
    let mut attrs = Vec::new();
    if opts.fmt.atoms.contains(&Atom::Size) {
        attrs.push("size");
    }
    if opts.fmt.atoms.contains(&Atom::Type) {
        attrs.push("type");
    }

    let remotes = rgit_remote::Remotes::from_config(&repo.config)
        .map_err(super::ls_remote::remote_config_die)?;
    let git_dir = repo.setup.cwd.join(&repo.setup.git_dir);
    let remote = remotes
        .get(remote.as_bytes(), Some(&git_dir))
        .map_err(|e| Die::from_error(&e))?;
    let url = remote
        .fetch_url()
        .map(|u| u.to_str_lossy().into_owned())
        .unwrap_or_default();
    let env = rgit_config::SystemEnv::default();
    let settings = rgit_fetch::ConnectSettings {
        resolver: None,
        connector: None,
        local_connector: None,
        env: &env,
        config: &repo.config,
        base_env: Vec::new(),
        upload_pack: remote
            .upload_pack
            .as_ref()
            .map(|u| u.to_str_lossy().into_owned()),
        ip: rgit_transport::IpVersion::Any,
        verbose: false,
        sink: crate::callbacks::stderr_sink(),
        cancel: None,
        credentials: rgit_transport::credential::CredentialSource::Interactive,
    };
    let fatal = |e: rgit_fetch::Error| Die::from_error(&e);
    let mut session = rgit_fetch::Session::connect(&url, &settings, "git").map_err(fatal)?;
    if session.version() != rgit_protocol::ProtocolVersion::V2 {
        // Said before the connection closes (and the server complains).
        eprintln!("fatal: {}", msg::OBJECT_INFO_NEEDS_V2);
        drop(session);
        return Err(Die::Exit(128));
    }
    let infos = session.object_info(&attrs, &ids).map_err(fatal)?;
    let _ = session.close();
    let Some(infos) = infos else {
        return Err(Die::Fatal(msg::OBJECT_INFO_NOT_ENABLED.into()));
    };
    for info in infos {
        let Some(values) = info.values else {
            out.put(info.id.as_bytes());
            out.put(b" missing");
            out.end();
            continue;
        };
        let value = |attr: &str| {
            values
                .iter()
                .find(|(a, _)| a == attr)
                .map(|(_, v)| v.as_bytes())
                .unwrap_or_default()
        };
        let mut line = Vec::new();
        for atom in &opts.fmt.atoms {
            match atom {
                Atom::Literal(l) => line.extend_from_slice(l),
                Atom::Name => line.extend_from_slice(info.id.as_bytes()),
                Atom::Type => line.extend_from_slice(value("type")),
                Atom::Size => line.extend_from_slice(value("size")),
                _ => {}
            }
        }
        out.put(&line);
        out.end();
    }
    Ok(())
}

/// Answer one request.
fn one(repo: &mut Repo, opts: &BatchOptions, req: &Request<'_>, out: &mut Out) -> Result<(), Die> {
    let name = String::from_utf8_lossy(req.name).into_owned();
    let resolved = {
        let mut r = crate::revision::resolver(repo);
        if opts.follow {
            r.resolve_follow(&name)
        } else {
            r.resolve(&name).map(Ok)
        }
    };
    let resolved = match resolved {
        Ok(Ok(r)) => r,
        Ok(Err(end)) => {
            let (word, shown) = match end {
                SymlinkEnd::Dangling => ("dangling", req.name.to_vec()),
                SymlinkEnd::NotDir => ("notdir", req.name.to_vec()),
                SymlinkEnd::Loop => ("loop", req.name.to_vec()),
                SymlinkEnd::OutOfTree(p) => ("symlink", p),
            };
            out.put(format!("{word} {}", shown.len()).as_bytes());
            out.end();
            out.put(&shown);
            out.end();
            return Ok(());
        }
        Err(Failure::Fatal(m)) => {
            let _ = out.flush();
            return Err(Die::Fatal(m));
        }
        Err(Failure::Ambiguous) => {
            out.put(req.name);
            out.put(b" ambiguous");
            out.end();
            return Ok(());
        }
        Err(Failure::Missing { .. }) => {
            out.put(req.name);
            out.put(b" missing");
            out.end();
            return Ok(());
        }
    };
    let real = repo.replaced(&resolved.oid);
    show_object(repo, opts, &resolved.oid, &real, resolved.mode, None, req, out)
}

/// Print the formatted line (and contents) for `oid`, read as `real`.
#[allow(clippy::too_many_arguments)]
fn show_object(
    repo: &mut Repo,
    opts: &BatchOptions,
    oid: &ObjectId,
    real: &ObjectId,
    mode: Option<u32>,
    known: Option<rgit_object::ObjectHeader>,
    req: &Request<'_>,
    out: &mut Out,
) -> Result<(), Die> {
    let header = match known.map_or_else(|| repo.odb.header(real), |h| Ok(Some(h))) {
        Ok(Some(h)) => h,
        Ok(None) => {
            if mode.is_some_and(|m| m & 0o170000 == 0o160000) {
                out.put(format!("{oid} submodule").as_bytes());
            } else {
                out.put(req.name);
                out.put(b" missing");
            }
            out.end();
            return Ok(());
        }
        Err(e) if is_invalid_type(&e) => return Err(Die::from_error(&e)),
        Err(e) => {
            report(&e);
            out.put(req.name);
            out.put(b" missing");
            out.end();
            return Ok(());
        }
    };
    if opts
        .object_filter
        .as_ref()
        .is_some_and(|f| excluded(f, header.kind, header.size as u64))
    {
        if !opts.all {
            out.put(format!("{oid} excluded").as_bytes());
            out.end();
        }
        return Ok(());
    }
    // Mapped identities change the contents and so the size.
    let mailmap = opts
        .mailmap
        .as_ref()
        .filter(|_| opts.use_mailmap.get() && has_idents(header.kind));
    let filter_path =
        (opts.filters || opts.textconv) && req.contents && header.kind == ObjectKind::Blob;
    // Large blobs are copied to the output as a stream.
    let stream = req.contents
        && header.kind == ObjectKind::Blob
        && !filter_path
        && repo.odb.is_big(header.size);
    let mut data = None;
    if (req.contents && !stream) || mailmap.is_some() {
        let raw = match repo.odb.read(real) {
            Ok(Some(raw)) => raw.data,
            Ok(None) => return Err(Die::Fatal(msg::bad_file(&oid.to_hex()))),
            Err(e) => {
                report(&e);
                return Err(Die::Fatal(msg::bad_file(&oid.to_hex())));
            }
        };
        data = Some(match mailmap {
            Some(mm) => mm.rewrite_object(header.kind, &raw),
            None => raw,
        });
    }
    let size = match (&data, mailmap) {
        (Some(d), Some(_)) => d.len() as u64,
        _ => header.size as u64,
    };
    let mut line = Vec::new();
    for atom in &opts.fmt.atoms {
        match atom {
            Atom::Literal(l) => line.extend_from_slice(l),
            Atom::Name => line.extend_from_slice(oid.to_hex().as_bytes()),
            Atom::Type => line.extend_from_slice(header.kind.name().as_bytes()),
            Atom::Size => line.extend_from_slice(size.to_string().as_bytes()),
            Atom::DiskSize => line.extend_from_slice(repo.disk_size(real).to_string().as_bytes()),
            Atom::DeltaBase => line.extend_from_slice(repo.delta_base(real).to_hex().as_bytes()),
            Atom::Rest => line.extend_from_slice(req.rest),
            Atom::Mode => {
                if let Some(m) = mode {
                    line.extend_from_slice(format!("{m:06o}").as_bytes());
                }
            }
        }
    }
    if filter_path && req.rest.is_empty() {
        // The header is out before git notices.
        out.put(&line);
        out.end();
        let _ = out.flush();
        return Err(Die::Fatal(msg::missing_path(&oid.to_hex())));
    }
    let data = match data.filter(|_| req.contents) {
        // The header keeps the size of the blob (as git prints it).
        Some(raw) if filter_path => {
            if opts.conv.get().is_none() {
                let _ = opts.conv.set(crate::convert::Converter::worktree(repo)?);
            }
            let conv = opts.conv.get().expect("set above");
            if opts.textconv {
                // `--textconv`: the work tree form through the textconv
                // filter of the path's diff driver; as stored without one.
                let cmd = match conv.attr(req.rest, b"diff") {
                    rgit_attr::State::Value(v) if mode != Some(0o120000) => {
                        crate::diff::driver::load(&repo.config, &String::from_utf8_lossy(&v))?
                            .textconv
                    }
                    _ => None,
                };
                match cmd {
                    Some(cmd) => {
                        let text = conv.to_worktree(req.rest, real, raw);
                        match crate::diff::driver::run_textconv(&cmd, &text) {
                            Ok(t) => Some(t),
                            Err(()) => {
                                out.put(&line);
                                out.end();
                                let _ = out.flush();
                                return Err(Die::Fatal(
                                    crate::messages::userdiff::UNABLE_TO_READ_FILES.into(),
                                ));
                            }
                        }
                    }
                    None => Some(raw),
                }
            } else {
                Some(conv.to_worktree(req.rest, real, raw))
            }
        }
        d => d,
    };
    out.put(&line);
    out.end();
    if stream {
        let mut reader = match repo.odb.stream(real) {
            Ok(Some(r)) => r,
            Ok(None) => return Err(Die::Fatal(msg::bad_file(&oid.to_hex()))),
            Err(e) => {
                report(&e);
                return Err(Die::Fatal(msg::bad_file(&oid.to_hex())));
            }
        };
        let mut buf = vec![0u8; 64 * 1024];
        loop {
            match std::io::Read::read(&mut reader, &mut buf) {
                Ok(0) => break,
                Ok(n) => out.put(&buf[..n]),
                Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
                Err(e) => return Err(Die::Fatal(stream_error(&e, &oid.to_hex()))),
            }
        }
        out.end();
    }
    if let Some(data) = data {
        out.put(&data);
        out.end();
    }
    Ok(())
}

/// `--batch-all-objects`: every object in the repository and its
/// alternates, sorted by id (with `--unordered` in pack order), without
/// replacements.
fn batch_all(repo: &mut Repo, opts: &BatchOptions) -> CmdResult {
    if crate::promisor::has_remote(&repo.config) {
        eprintln!("warning: {}", msg::PROMISOR_WARNING);
    }
    // Every stored object is shown as it is, replace refs play no part.
    repo.no_replace();
    // The ids are not copied into a second vector with their headers.
    let ids: Box<dyn Iterator<Item = (ObjectId, Option<rgit_object::ObjectHeader>)>> = if opts.unordered {
        Box::new(
            repo.odb
                .all_objects_unordered()
                .map_err(|e| Die::from_error(&e))?
                .into_iter(),
        )
    } else {
        Box::new(
            repo.odb
                .all_object_ids()
                .map_err(|e| Die::from_error(&e))?
                .into_iter()
                .map(|oid| (oid, None)),
        )
    };
    let mut out = Out::new(if opts.output_nul { 0 } else { b'\n' }, opts.buffer);
    let contents = opts.kind == Batch::Contents;
    for (oid, known) in ids {
        let hex = oid.to_hex();
        let req = Request {
            name: hex.as_bytes(),
            rest: b"",
            contents,
        };
        if let Err(d) = show_object(repo, opts, &oid, &oid, None, known, &req, &mut out) {
            let _ = out.flush();
            return Err(d);
        }
        // No request is waiting for this answer: the output stays
        // buffered (git writes it in blocks too, with or without
        // `--buffer`).
        out.check()?;
    }
    out.flush()?;
    Ok(0)
}
