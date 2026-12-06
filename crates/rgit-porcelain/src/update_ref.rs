// SPDX-License-Identifier: MIT
//! `git update-ref --stdin` (Documentation/git-update-ref.adoc): a session
//! of reference updates read from a stream (text or `-z` format), with
//! transactions (`start`, `prepare`, `commit`, `abort`) and
//! `--batch-updates`, shared by the command line and the library
//! (ADR 0005, step 8, #730).
//!
//! `--batch-updates` leaves out the updates that fail on their own (a
//! missing object, a wrong old value, a name conflict, ...) and applies the
//! rest; each one left out is reported as `rejected <ref> <new> <old>
//! <reason>` when the batch is committed. Errors of the system (I/O, a
//! hook) still fail the whole batch.

use std::io::BufRead;

use rgit_hash::ObjectId;
use rgit_refs::files::FilesStore;
use rgit_refs::name::{RefNameFlags, is_valid_refname};
use rgit_refs::{OldValue, RefUpdate, Transaction, TransactionState};

use crate::messages::update_ref as msg;
use crate::ref_update::{ObjectInfo, UpdateHooks};
use crate::{Diagnostic, Error, Result};

/// Where a session reports: lines for standard output and messages for
/// standard error, in the order they happen.
pub trait Report {
    /// A line for standard output (`start: ok`, `rejected ...`), without
    /// the line feed; written (and flushed) at once.
    fn output(&mut self, line: &str);
    /// A message for standard error.
    fn diagnostic(&mut self, diagnostic: Diagnostic);
    /// Symbolic references are about to be written as symbolic links
    /// (`core.preferSymlinkRefs`); git warns that this is deprecated.
    fn symlink_refs(&mut self) {}
}

/// The settings of a session.
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct Options {
    /// The reflog message of every update (`-m`).
    pub message: String,
    /// Create reflogs whatever `core.logAllRefUpdates` says
    /// (`--create-reflog`).
    pub create_reflog: bool,
    /// NUL-terminated input (`-z`).
    pub z: bool,
    /// Update symbolic references themselves (`--no-deref`).
    pub no_deref: bool,
    /// `--batch-updates`.
    pub batch: bool,
    /// `core.preferSymlinkRefs`: write symbolic references as symbolic
    /// links.
    pub symlinks: bool,
}

impl Options {
    /// A session with the reflog message `message`.
    pub fn new(message: impl Into<String>) -> Options {
        Options {
            message: message.into(),
            ..Options::default()
        }
    }
}

/// Runs the commands of `input` against `store` (`git update-ref
/// --stdin`). `resolve` turns an object name into its id; `hooks` check
/// objects, write reflogs and run the `reference-transaction` hook.
///
/// # Errors
/// git's fatal message for a bad command or a failed step; the updates of
/// a failed transaction are not made.
pub fn run<R: BufRead, O: ObjectInfo + ?Sized>(
    store: &FilesStore,
    resolve: &dyn Fn(&str) -> Option<ObjectId>,
    hash: rgit_hash::HashKind,
    options: &Options,
    input: R,
    hooks: &mut UpdateHooks<'_, O>,
    report: &mut dyn Report,
) -> Result<()> {
    let mut session = Session {
        store,
        resolve,
        hash,
        opts: options,
        report,
        z: options.z,
        no_deref: options.no_deref,
        next_no_deref: false,
        input,
        symlinks: options.symlinks,
        symrefs: Vec::new(),
        batch: options.batch,
        rejected: Vec::new(),
        reject_errors: Vec::new(),
    };
    session.run(hooks)
}

/// A parsed value: present (maybe empty), missing, or end of input.
enum Field {
    Value(String),
    Missing,
    Eof,
}

/// Where the session's transaction stands.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Phase {
    /// Collecting updates; committed at the end of input.
    Implicit,
    /// After `start`; aborted at the end of input.
    Started,
    /// After `prepare`.
    Prepared,
    /// After `commit` or `abort`.
    Closed,
}

struct Session<'a, 'o, R: BufRead> {
    store: &'a FilesStore,
    resolve: &'a dyn Fn(&str) -> Option<ObjectId>,
    hash: rgit_hash::HashKind,
    opts: &'a Options,
    report: &'o mut dyn Report,
    z: bool,
    no_deref: bool,
    next_no_deref: bool,
    input: R,
    /// `core.preferSymlinkRefs`: write symbolic references as symlinks.
    symlinks: bool,
    /// Symbolic references written by the open transaction.
    symrefs: Vec<(String, String)>,
    /// `--batch-updates`.
    batch: bool,
    /// `--batch-updates`: the `rejected` lines of the open transaction.
    rejected: Vec<String>,
    /// `--batch-updates`: the errors of the updates left out when the
    /// transaction was prepared.
    reject_errors: Vec<String>,
}

/// The value of an update in a `rejected` line: object ids in hex,
/// symbolic values as the null id, a missing value as `(null)`.
fn reject_new(v: Option<&rgit_refs::NewValue>, hash: rgit_hash::HashKind) -> String {
    match v {
        Some(rgit_refs::NewValue::Object(o)) => o.to_hex(),
        Some(rgit_refs::NewValue::Symbolic(_)) => ObjectId::null(hash).to_hex(),
        None => msg::REJECT_NO_VALUE.to_owned(),
    }
}

fn reject_old(v: Option<&OldValue>, hash: rgit_hash::HashKind) -> String {
    match v {
        Some(OldValue::Object(o)) => o.to_hex(),
        Some(_) => ObjectId::null(hash).to_hex(),
        None => msg::REJECT_NO_VALUE.to_owned(),
    }
}

/// For an error of preparing a batch: the update it belongs to, the
/// name to report and the reason; `None` for errors that fail the batch.
fn rejection<'e>(
    e: &'e rgit_refs::TransactionError,
    others: &[String],
) -> Option<(&'e str, &'e str, &'static str)> {
    use rgit_refs::{LockReason as L, TransactionError as T};
    Some(match e {
        T::CannotLock { name, reason } => {
            let why = match reason {
                L::Unresolvable(target) => return Some((name, target, msg::REJECT_MISSING)),
                L::MissingButExpected(_) => msg::REJECT_MISSING,
                L::AlreadyExists | L::DanglingSymrefExists => msg::REJECT_EXISTS,
                L::IsAt { .. } => msg::REJECT_INCORRECT_OLD,
                L::ExpectedSymref(_) => msg::REJECT_EXPECTED_SYMREF,
                L::NameConflict { .. } | L::CannotProcessBoth { .. } => msg::REJECT_NAME_CONFLICT,
                // The lock file of another name of the batch is the same
                // file on a case-insensitive file system.
                L::Lock(rgit_fs::LockError::Exists { .. })
                    if others
                        .iter()
                        .any(|o| o != name && o.eq_ignore_ascii_case(name)) =>
                {
                    msg::REJECT_CASE_CONFLICT
                }
                _ => return None,
            };
            (name, name, why)
        }
        T::SymrefMismatch { name, .. } => (name, name, msg::REJECT_INCORRECT_OLD),
        T::NameConflict { new, .. } => (new, new, msg::REJECT_NAME_CONFLICT),
        T::CannotProcessBoth { name, .. } => (name, name, msg::REJECT_NAME_CONFLICT),
        T::DuplicateViaSymref { symref, .. } => (symref, symref, msg::REJECT_NAME_CONFLICT),
        T::DuplicateViaReferent { name, .. } => (name, name, msg::REJECT_NAME_CONFLICT),
        _ => return None,
    })
}

fn fatal(m: String) -> Error {
    Error::fatal(m)
}

impl<'a, R: BufRead> Session<'a, '_, R> {
    fn run<O: ObjectInfo + ?Sized>(&mut self, hooks: &mut UpdateHooks<'_, O>) -> Result<()> {
        let store = self.store;
        let mut tx = Transaction::new(store);
        let mut phase = Phase::Implicit;
        loop {
            let term = if self.z { 0 } else { b'\n' };
            let mut raw = Vec::new();
            let n = self
                .input
                .read_until(term, &mut raw)
                .map_err(|e| fatal(e.to_string()))?;
            if n == 0 {
                break;
            }
            // `line` keeps the newline in text mode (git prints it in
            // messages); in -z mode the NUL is dropped.
            let line = if self.z {
                let l = raw.strip_suffix(b"\0").unwrap_or(&raw);
                String::from_utf8_lossy(l).into_owned()
            } else {
                String::from_utf8_lossy(&raw).into_owned()
            };
            if (self.z && raw == b"\0") || (!self.z && line == "\n") || line.is_empty() {
                return Err(fatal(msg::EMPTY_COMMAND.to_owned()));
            }
            if line.starts_with(|c: char| c.is_ascii_whitespace()) {
                return Err(fatal(msg::whitespace_before_command(&line)));
            }
            let body = if self.z {
                line.as_str()
            } else {
                line.strip_suffix('\n').unwrap_or(&line)
            };
            let (cmd, rest) = match body.split_once(' ') {
                Some((c, _)) => (c, &line[c.len() + 1..]),
                None => (body, ""),
            };
            let has_args = body.contains(' ');
            let control = matches!(cmd, "start" | "prepare" | "commit" | "abort");
            let with_args = matches!(
                cmd,
                "update"
                    | "create"
                    | "delete"
                    | "verify"
                    | "symref-update"
                    | "symref-create"
                    | "symref-delete"
                    | "symref-verify"
                    | "option"
            );
            if !(control && !has_args) && !(with_args && has_args) {
                return Err(fatal(msg::unknown_command(&line)));
            }
            if phase == Phase::Prepared && !matches!(cmd, "commit" | "abort") {
                return Err(fatal(msg::PREPARED_ONLY_CLOSE.to_owned()));
            }
            if phase == Phase::Closed && !matches!(cmd, "start") {
                return Err(fatal(msg::TRANSACTION_CLOSED.to_owned()));
            }
            match cmd {
                "start" => {
                    if phase == Phase::Started {
                        return Err(fatal(msg::CANNOT_RESTART.to_owned()));
                    }
                    if phase == Phase::Closed {
                        tx = Transaction::new(store);
                    }
                    phase = Phase::Started;
                    self.report.output(&msg::ok("start"));
                }
                "prepare" => {
                    if self.batch {
                        tx = self.sift(tx)?;
                    }
                    tx.prepare(hooks)
                        .map_err(|e| fatal(msg::step_failed("prepare", &e.to_string())))?;
                    phase = Phase::Prepared;
                    self.report.output(&msg::ok("prepare"));
                }
                "commit" => {
                    let mut t = std::mem::replace(&mut tx, Transaction::new(store));
                    if self.batch && t.state() == TransactionState::Open {
                        t = self.sift(t)?;
                    }
                    t.commit(hooks)
                        .map_err(|e| fatal(msg::step_failed("commit", &e.to_string())))?;
                    self.write_symlinks();
                    self.print_rejected();
                    phase = Phase::Closed;
                    self.report.output(&msg::ok("commit"));
                }
                "abort" => {
                    let t = std::mem::replace(&mut tx, Transaction::new(store));
                    t.abort(hooks);
                    self.symrefs.clear();
                    self.rejected.clear();
                    self.reject_errors.clear();
                    phase = Phase::Closed;
                    self.report.output(&msg::ok("abort"));
                }
                "option" => {
                    let opt = if self.z {
                        rest
                    } else {
                        rest.strip_suffix('\n').unwrap_or(rest)
                    };
                    if opt == "no-deref" {
                        self.next_no_deref = true;
                    } else {
                        return Err(fatal(msg::option_unknown(rest)));
                    }
                }
                _ => {
                    let update = self.parse_update(cmd, rest)?;
                    if self.batch
                        && let Some(rgit_refs::NewValue::Object(o)) = &update.new
                        && !o.is_null()
                        && let Err(m) = rgit_refs::RefHooks::check_object(hooks, &update.name, o)
                    {
                        // Checked as the update is read, like git.
                        self.report.diagnostic(Diagnostic::error(m));
                        self.reject(&update, &update.name, msg::REJECT_INVALID_NEW);
                        self.next_no_deref = false;
                        continue;
                    }
                    if let Some(rgit_refs::NewValue::Symbolic(t)) = &update.new {
                        hooks.mark_symbolic(&update.name);
                        if update.no_deref {
                            self.symrefs.push((update.name.clone(), t.clone()));
                        }
                    }
                    self.next_no_deref = false;
                    tx.push(update).map_err(|e| fatal(e.to_string()))?;
                }
            }
        }
        match phase {
            Phase::Implicit => {
                if tx.state() == TransactionState::Open {
                    if self.batch {
                        tx = self.sift(tx)?;
                    }
                    tx.commit(hooks).map_err(|e| fatal(e.to_string()))?;
                    self.write_symlinks();
                    self.print_rejected();
                }
            }
            Phase::Started | Phase::Prepared => tx.abort(hooks),
            Phase::Closed => {}
        }
        Ok(())
    }

    /// `--batch-updates`: records `update` as rejected, reported as `name`.
    fn reject(&mut self, update: &RefUpdate, name: &str, reason: &str) {
        let hash = self.hash;
        self.rejected.push(msg::rejected(
            name,
            &reject_new(update.new.as_ref(), hash),
            &reject_old(update.old.as_ref(), hash),
            reason,
        ));
    }

    /// `--batch-updates`: the open transaction `tx` without the updates
    /// that cannot be applied. Trial preparations (without hooks) find
    /// them one at a time, in the order the store checks them; an error
    /// that is not about a single update fails the batch.
    fn sift(&mut self, tx: Transaction<'a>) -> Result<Transaction<'a>> {
        let store = self.store;
        let mut updates = tx.updates().to_vec();
        tx.abort(&mut rgit_refs::NoHooks);
        loop {
            let mut probe = Transaction::new(store);
            for u in &updates {
                probe.push(u.clone()).map_err(|e| fatal(e.to_string()))?;
            }
            let e = match probe.prepare(&mut rgit_refs::NoHooks) {
                Ok(()) => {
                    probe.abort(&mut rgit_refs::NoHooks);
                    break;
                }
                Err(e) => e,
            };
            let names: Vec<String> = updates.iter().map(|u| u.name.clone()).collect();
            let Some((which, shown, reason)) = rejection(&e, &names) else {
                return Err(fatal(e.to_string()));
            };
            let Some(i) = updates.iter().position(|u| u.name == which) else {
                return Err(fatal(e.to_string()));
            };
            // Reported with the `rejected` lines, when the batch is committed.
            self.reject_errors.push(e.to_string());
            let shown = shown.to_owned();
            let update = updates.remove(i);
            self.reject(&update, &shown, reason);
        }
        let mut tx = Transaction::new(store);
        for u in updates {
            tx.push(u).map_err(|e| fatal(e.to_string()))?;
        }
        Ok(tx)
    }

    /// `--batch-updates`: prints the `rejected` lines of the transaction
    /// just committed.
    fn print_rejected(&mut self) {
        // Lines end in LF in -z mode as well.
        for e in std::mem::take(&mut self.reject_errors) {
            self.report.diagnostic(Diagnostic::error(e));
        }
        for line in std::mem::take(&mut self.rejected) {
            self.report.output(&line);
        }
    }

    /// With `core.preferSymlinkRefs`, replaces the symbolic references just
    /// written by symbolic links (deprecated in git, which warns).
    fn write_symlinks(&mut self) {
        let symrefs = std::mem::take(&mut self.symrefs);
        if !self.symlinks || symrefs.is_empty() {
            return;
        }
        self.report.symlink_refs();
        symrefs_as_symlinks(self.store, symrefs);
    }

    /// Parses one update command; `rest` follows `<cmd> `.
    fn parse_update(&mut self, cmd: &str, rest: &str) -> Result<RefUpdate> {
        let symref_noderef = matches!(cmd, "symref-delete" | "symref-verify");
        let no_deref = self.no_deref || self.next_no_deref;
        if symref_noderef && !no_deref {
            return Err(fatal(msg::deref_mode(cmd)));
        }
        let (name, mut rest) = self.parse_refname(cmd, rest)?;
        let hash = self.hash;
        let null = ObjectId::null(hash);
        let update =
            match cmd {
                "update" => {
                    let new =
                        match self.next_field(&mut rest)? {
                            Field::Value(v) => self.oid(cmd, &name, "<new-oid>", &v)?,
                            Field::Missing if self.z => {
                                self.report.diagnostic(Diagnostic::warning(
                                    msg::missing_treat_zero(cmd, &name, "<new-oid>"),
                                ));
                                null
                            }
                            Field::Missing => {
                                return Err(fatal(msg::missing_field(cmd, &name, "<new-oid>")));
                            }
                            Field::Eof => {
                                return Err(fatal(msg::unexpected_eof(cmd, &name, "<new-oid>")));
                            }
                        };
                    let old = match self.next_field(&mut rest)? {
                        Field::Value(v) => Some(self.oid(cmd, &name, "<old-oid>", &v)?),
                        Field::Missing => None,
                        Field::Eof => {
                            return Err(fatal(msg::unexpected_eof(cmd, &name, "<old-oid>")));
                        }
                    };
                    RefUpdate::update(name.as_str(), new, old)
                }
                "create" => {
                    let new = match self.next_field(&mut rest)? {
                        Field::Value(v) => self.oid(cmd, &name, "<new-oid>", &v)?,
                        Field::Missing => {
                            return Err(fatal(msg::missing_field(cmd, &name, "<new-oid>")));
                        }
                        Field::Eof => {
                            return Err(fatal(msg::unexpected_eof(cmd, &name, "<new-oid>")));
                        }
                    };
                    if new.is_null() {
                        return Err(fatal(msg::zero_field(cmd, &name, "<new-oid>")));
                    }
                    RefUpdate::create(name.as_str(), new)
                }
                "delete" => {
                    let old = match self.next_field(&mut rest)? {
                        Field::Value(v) => {
                            let o = self.oid(cmd, &name, "<old-oid>", &v)?;
                            if o.is_null() {
                                return Err(fatal(msg::zero_field(cmd, &name, "<old-oid>")));
                            }
                            Some(o)
                        }
                        Field::Missing => None,
                        Field::Eof => {
                            return Err(fatal(msg::unexpected_eof(cmd, &name, "<old-oid>")));
                        }
                    };
                    RefUpdate::delete(name.as_str(), hash, old)
                }
                "verify" => {
                    let old = match self.next_field(&mut rest)? {
                        Field::Value(v) => self.oid(cmd, &name, "<old-oid>", &v)?,
                        Field::Missing => null,
                        Field::Eof => {
                            return Err(fatal(msg::unexpected_eof(cmd, &name, "<old-oid>")));
                        }
                    };
                    RefUpdate::verify(name.as_str(), old)
                }
                "symref-update" => {
                    let target = self.required_target(cmd, &name, &mut rest, "<new-target>")?;
                    let old = match self.next_field(&mut rest)? {
                        Field::Missing | Field::Eof => None,
                        Field::Value(kind) if kind == "ref" => {
                            let t = self.required_target(cmd, &name, &mut rest, "<old-target>")?;
                            Some(OldValue::Symbolic(t))
                        }
                        Field::Value(kind) if kind == "oid" => match self.next_field(&mut rest)? {
                            Field::Value(v) => {
                                let o = self
                                    .parse_oid(&v)
                                    .ok_or_else(|| fatal(msg::invalid_oid(cmd, &name, &v)))?;
                                Some(OldValue::Object(o))
                            }
                            Field::Missing => {
                                return Err(fatal(msg::missing_field(cmd, &name, "<old-oid>")));
                            }
                            Field::Eof => {
                                return Err(fatal(msg::unexpected_eof(cmd, &name, "<old-oid>")));
                            }
                        },
                        Field::Value(other) => {
                            return Err(fatal(msg::invalid_old_arg(cmd, &name, &other)));
                        }
                    };
                    RefUpdate::symref_update(name.as_str(), target, old)
                }
                "symref-create" => {
                    let target = self.required_target(cmd, &name, &mut rest, "<new-target>")?;
                    RefUpdate::symref_create(name.as_str(), target)
                }
                "symref-delete" => {
                    let old = self.optional_target(cmd, &name, &mut rest, "<old-target>")?;
                    RefUpdate::symref_delete(name.as_str(), hash, old)
                }
                "symref-verify" => {
                    let old = self.optional_target(cmd, &name, &mut rest, "<old-target>")?;
                    RefUpdate::symref_verify(name.as_str(), old)
                }
                _ => unreachable!("checked by the caller"),
            };
        if !self.z && rest != "\n" && !rest.is_empty() {
            return Err(fatal(msg::extra_input(cmd, &name, rest)));
        }
        Ok(update
            .no_deref(no_deref)
            .message(self.opts.message.as_str())
            .create_reflog(self.opts.create_reflog))
    }

    fn required_target(
        &mut self,
        cmd: &str,
        name: &str,
        rest: &mut &str,
        field: &str,
    ) -> Result<String> {
        match self.next_field(rest)? {
            Field::Value(v)
                if !is_valid_refname(&rgit_bstr::to_bytes(&v), RefNameFlags::ONELEVEL) =>
            {
                Err(fatal(msg::invalid_ref_format(&v)))
            }
            Field::Value(v) if !v.is_empty() => Ok(v),
            Field::Value(_) | Field::Missing => Err(fatal(msg::missing_field(cmd, name, field))),
            Field::Eof => Err(fatal(msg::unexpected_eof(cmd, name, field))),
        }
    }

    fn optional_target(
        &mut self,
        cmd: &str,
        name: &str,
        rest: &mut &str,
        field: &str,
    ) -> Result<Option<String>> {
        let _ = (cmd, name, field);
        match self.next_field(rest)? {
            Field::Value(v) if !v.is_empty() => Ok(Some(v)),
            Field::Value(_) | Field::Missing | Field::Eof => Ok(None),
        }
    }

    /// An object name of a field; the empty string and the null id are
    /// zero.
    fn oid(&self, cmd: &str, name: &str, field: &str, value: &str) -> Result<ObjectId> {
        if value.is_empty() {
            return Ok(ObjectId::null(self.hash));
        }
        self.parse_oid(value)
            .ok_or_else(|| fatal(msg::invalid_field(cmd, name, field, value)))
    }

    fn parse_oid(&self, value: &str) -> Option<ObjectId> {
        (self.resolve)(value)
    }

    /// The reference name at the start of `rest`.
    fn parse_refname<'r>(&self, cmd: &str, rest: &'r str) -> Result<(String, &'r str)> {
        let (name, after) = if self.z {
            (rest.to_owned(), "")
        } else {
            parse_arg(rest)?
        };
        if name.is_empty() {
            return Err(fatal(msg::missing_ref(cmd)));
        }
        if !is_valid_refname(name.as_bytes(), RefNameFlags::ONELEVEL) {
            return Err(fatal(msg::invalid_ref_format(&name)));
        }
        Ok((name, after))
    }

    /// The next value: in text mode from `rest` (` <arg>`), in -z mode the
    /// next NUL-terminated field of the input.
    fn next_field(&mut self, rest: &mut &str) -> Result<Field> {
        if self.z {
            let mut buf = Vec::new();
            let n = self
                .input
                .read_until(0, &mut buf)
                .map_err(|e| fatal(e.to_string()))?;
            if n == 0 {
                return Ok(Field::Eof);
            }
            if buf.last() == Some(&0) {
                buf.pop();
            }
            if buf.is_empty() {
                return Ok(Field::Missing);
            }
            return Ok(Field::Value(String::from_utf8_lossy(&buf).into_owned()));
        }
        if let Some(r) = rest.strip_prefix(' ') {
            let (v, after) = parse_arg(r)?;
            *rest = after;
            return Ok(Field::Value(v));
        }
        if rest.starts_with('\n') {
            return Ok(Field::Missing);
        }
        Ok(Field::Eof)
    }
}

/// One text-mode argument: up to the next space or newline, or a C-quoted
/// string.
fn parse_arg(s: &str) -> Result<(String, &str)> {
    if s.starts_with('"') {
        let (value, used) = unquote(s).ok_or_else(|| fatal(msg::badly_quoted(s)))?;
        let after = &s[used..];
        if !(after.is_empty() || after.starts_with(' ') || after.starts_with('\n')) {
            return Err(fatal(msg::junk_after_quoted(s)));
        }
        return Ok((value, after));
    }
    let end = s.find([' ', '\n']).unwrap_or(s.len());
    Ok((s[..end].to_owned(), &s[end..]))
}

/// C-style unquoting of `s` (starting with `"`): the value and the number
/// of bytes used, including both quotes.
fn unquote(s: &str) -> Option<(String, usize)> {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 1;
    while i < b.len() {
        match b[i] {
            b'"' => return Some((String::from_utf8_lossy(&out).into_owned(), i + 1)),
            b'\n' => return None,
            b'\\' => {
                i += 1;
                let c = *b.get(i)?;
                let v = match c {
                    b'a' => 0x07,
                    b'b' => 0x08,
                    b'f' => 0x0c,
                    b'n' => b'\n',
                    b'r' => b'\r',
                    b't' => b'\t',
                    b'v' => 0x0b,
                    b'\\' | b'"' => c,
                    b'0'..=b'3' => {
                        let d1 = *b.get(i + 1)?;
                        let d2 = *b.get(i + 2)?;
                        if !(b'0'..=b'7').contains(&d1) || !(b'0'..=b'7').contains(&d2) {
                            return None;
                        }
                        i += 2;
                        ((c - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0')
                    }
                    _ => return None,
                };
                out.push(v);
            }
            c => out.push(c),
        }
        i += 1;
    }
    None
}

/// `core.preferSymlinkRefs`: replaces the symbolic references just
/// written (`name`, `target`) by symbolic links (on Unix; git warns that
/// this is deprecated, the caller prints that).
pub fn symrefs_as_symlinks(store: &FilesStore, symrefs: Vec<(String, String)>) {
    #[cfg(unix)]
    for (name, target) in symrefs {
        let path = store.ref_path(&name);
        let expected = format!("ref: {target}\n");
        if std::fs::read(&path).is_ok_and(|c| c == *rgit_bstr::to_bytes(&expected)) {
            let tmp = path.with_extension("symlink.tmp");
            if std::os::unix::fs::symlink(&target, &tmp).is_ok() {
                let _ = std::fs::rename(&tmp, &path);
            }
        }
    }
    #[cfg(not(unix))]
    let _ = (store, symrefs);
}
