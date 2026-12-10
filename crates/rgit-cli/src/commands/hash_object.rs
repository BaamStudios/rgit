// SPDX-License-Identifier: MIT
//! `git hash-object` (Documentation/git-hash-object.adoc).
//!
//! Blobs read from files in a repository (or from standard input with
//! `--path`) go through the content conversion (filter drivers, line
//! endings, `ident`, `working-tree-encoding`) for their path unless
//! `--no-filters` is given; `core.safecrlf` applies with `-w`.

use std::io::{BufRead, Read, Write};

use rgit_hash::HashKind;
use rgit_object::ObjectKind;
use rgit_object::fsck::{self, Control, MsgId, Severity};

use crate::messages::hash_object as msg;
use crate::repo_objects::Repo;
use crate::prelude::*;
use crate::repo::{self, Mode};

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let kind_name = RefCell::new(None);
    let write = Cell::new(false);
    let stdin = Cell::new(0);
    let stdin_paths = Cell::new(false);
    let no_filters = Cell::new(false);
    let literally = Cell::new(false);
    let path = RefCell::new(None);
    let mut parser = Parser::new(
        msg::HASH_OBJECT_USAGE,
        vec![
            Opt::string('t', None, &kind_name, "type", msg::HASH_OBJECT_HELP_T),
            Opt::flag('w', None, &write, msg::HASH_OBJECT_HELP_W),
            Opt::countup(None, "stdin", &stdin, msg::HASH_OBJECT_HELP_STDIN),
            Opt::flag(None, "stdin-paths", &stdin_paths, msg::HASH_OBJECT_HELP_STDIN_PATHS),
            Opt::flag(None, "no-filters", &no_filters, msg::HASH_OBJECT_HELP_NO_FILTERS),
            Opt::flag(None, "literally", &literally, msg::HASH_OBJECT_HELP_LITERALLY),
            Opt::string(None, "path", &path, "file", msg::HASH_OBJECT_HELP_PATH),
        ],
    );
    let args = parser.parse(argv)?.args;
    if stdin.get() > 1 {
        return Err(parser.error_with_usage(msg::MULTIPLE_STDIN).into());
    }
    if stdin_paths.get() {
        if stdin.get() > 0 {
            return Err(parser.error_with_usage(msg::STDIN_PATHS_WITH_STDIN).into());
        }
        if !args.is_empty() {
            return Err(parser.error_with_usage(msg::STDIN_PATHS_WITH_FILES).into());
        }
        if path.borrow().is_some() {
            return Err(parser.error_with_usage(msg::STDIN_PATHS_WITH_PATH).into());
        }
    }
    if no_filters.get() && path.borrow().is_some() {
        return Err(parser.error_with_usage(msg::PATH_WITH_NO_FILTERS).into());
    }
    drop(parser);

    let kind = match kind_name.borrow().as_deref() {
        None => ObjectKind::Blob,
        Some(t) => ObjectKind::from_name(t.as_bytes())
            .ok_or_else(|| Die::Fatal(msg::invalid_object_type(t)))?,
    };

    // Outside a repository hashing works with the default hash; writing
    // needs one.
    let setup = if write.get() {
        Some(repo::setup(ctx, Mode::Required)?)
    } else {
        repo::setup_gently(ctx)?
    };
    let prefix = setup
        .as_ref()
        .and_then(|s| s.prefix.as_ref())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();
    let repo = match setup {
        Some(s) => Some(Repo::open(ctx, s)?),
        None => None,
    };
    let hasher = Hasher {
        hash: repo.as_ref().map_or(HashKind::Sha1, |r| r.hash),
        repo: repo.as_ref(),
        kind,
        write: write.get(),
        literally: literally.get(),
    };
    let conv = match &repo {
        Some(r) if kind == ObjectKind::Blob && !no_filters.get() => {
            Some(crate::convert::Converter::worktree(r)?)
        }
        _ => None,
    };
    let path = path.borrow().clone();
    // The blob form of `data` as if it were at `at` (relative to the top).
    let filter = |at: Option<&str>, data: Vec<u8>| -> Result<Vec<u8>, Die> {
        let (Some(c), Some(at)) = (&conv, at) else {
            return Ok(data);
        };
        let opts = if write.get() {
            rgit_convert::Options::store(c.config())
        } else {
            rgit_convert::Options::QUIET
        };
        c.to_git(&crate::argv::bytes(at), data, opts)
    };

    // Regular files above core.bigFileThreshold without a conversion are
    // hashed (and stored) as a stream.
    let threshold = repo
        .as_ref()
        .map_or(rgit_odb::DEFAULT_BIG_FILE_THRESHOLD, |r| r.odb.big_file_threshold());
    let streamed = |file: &str, at: &str| -> Result<Option<rgit_hash::ObjectId>, Die> {
        if kind != ObjectKind::Blob {
            return Ok(None);
        }
        let Ok(meta) = std::fs::metadata(&*crate::argv::path(file)) else {
            return Ok(None);
        };
        if !meta.is_file() || meta.len() <= threshold {
            return Ok(None);
        }
        if conv.as_ref().is_some_and(|c| c.converts(&crate::argv::bytes(at))) {
            return Ok(None);
        }
        let path = &*crate::argv::path(file);
        let result = match (&repo, write.get()) {
            (Some(r), true) => crate::large::blob_from_file(&r.odb, r.hash, path, meta.len(), true),
            _ => crate::large::blob_from_file_unstored(hasher.hash, path, meta.len()),
        };
        match result {
            Ok(id) => Ok(Some(id)),
            Err(crate::large::FileError::Read(e)) => Err(Die::Fatal(msg::could_not_open_for_reading(
                file,
                &crate::global::strerror(&e),
            ))),
            Err(crate::large::FileError::Odb(e)) => {
                for line in e.git_lines() {
                    eprintln!("error: {line}");
                }
                Err(Die::Fatal(msg::unable_to_add_to_database(Some(file))))
            }
        }
    };

    // Standard input that is a regular file above the threshold is
    // streamed like a file argument.
    let stdin_streamed = || -> Result<Option<rgit_hash::ObjectId>, Die> {
        #[cfg(unix)]
        {
            use std::os::fd::AsFd;
            if kind != ObjectKind::Blob {
                return Ok(None);
            }
            if let Some(at) = path.as_deref() {
                if conv.as_ref().is_some_and(|c| c.converts(at.as_bytes())) {
                    return Ok(None);
                }
            }
            let Ok(fd) = std::io::stdin().as_fd().try_clone_to_owned() else {
                return Ok(None);
            };
            let mut file = std::fs::File::from(fd);
            let Ok(meta) = file.metadata() else {
                return Ok(None);
            };
            // The size is the whole file, wherever standard input stands
            // in it (a short read is then an error, as in git).
            let size = meta.len();
            if !meta.is_file() || size <= threshold {
                return Ok(None);
            }
            let hash = repo.as_ref().map_or(HashKind::Sha1, |r| r.hash);
            let result = match (&repo, write.get()) {
                (Some(r), true) => {
                    crate::large::blob_from_reader(&r.odb, hash, &mut file, size, true)
                }
                _ => crate::large::blob_from_reader_unstored(hash, &mut file, size),
            };
            match result {
                Ok(id) => Ok(Some(id)),
                Err(crate::large::FileError::Read(e))
                    if e.kind() == std::io::ErrorKind::UnexpectedEof =>
                {
                    Err(Die::Fatal(msg::unable_to_hash("(null)")))
                }
                Err(crate::large::FileError::Read(e)) => Err(Die::Fatal(
                    msg::could_not_read_from_stdin(&crate::global::strerror(&e)),
                )),
                Err(crate::large::FileError::Odb(e)) => {
                    for line in e.git_lines() {
                        eprintln!("error: {line}");
                    }
                    Err(Die::Fatal(msg::unable_to_add_to_database(None)))
                }
            }
        }
        #[cfg(not(unix))]
        Ok(None)
    };

    let mut out = rgit_fs::stdio::stdout().lock();
    if stdin.get() > 0 {
        if let Some(oid) = stdin_streamed()? {
            let _ = writeln!(out, "{oid}");
        } else {
        let mut data = Vec::new();
        std::io::stdin()
            .lock()
            .read_to_end(&mut data)
            .map_err(|e| Die::Fatal(msg::could_not_read_from_stdin(&crate::global::strerror(&e))))?;
        let data = filter(path.as_deref(), data)?;
        let oid = hasher.hash(&data, path.as_deref())?;
        let _ = writeln!(out, "{oid}");
        }
    }
    for a in &args {
        let file = prefixed(&prefix, a);
        if let Some(oid) = streamed(&file, path.as_deref().unwrap_or(&file))? {
            let _ = writeln!(out, "{oid}");
            continue;
        }
        let data = read_file(&file)?;
        let data = filter(Some(path.as_deref().unwrap_or(&file)), data)?;
        let oid = hasher.hash(&data, Some(&file))?;
        let _ = writeln!(out, "{oid}");
    }
    if stdin_paths.get() {
        let stdin = std::io::stdin();
        for line in stdin.lock().split(b'\n') {
            let mut line = line.map_err(|e| Die::Fatal(crate::global::strerror(&e)))?;
            // A line ends with LF or CRLF (git strips both everywhere).
            if line.last() == Some(&b'\r') {
                line.pop();
            }
            let name = if line.first() == Some(&b'"') {
                crate::quote::c_unquote(&line)
                    .ok_or_else(|| Die::Fatal(msg::LINE_BADLY_QUOTED.into()))?
            } else {
                line
            };
            // git does not apply the prefix to these paths.
            let file = rgit_bstr::from_vec(name);
            if let Some(oid) = streamed(&file, &file)? {
                let _ = writeln!(out, "{oid}");
                let _ = out.flush();
                continue;
            }
            let data = read_file(&file)?;
            let data = filter(Some(&file), data)?;
            let oid = hasher.hash(&data, Some(&file))?;
            let _ = writeln!(out, "{oid}");
            let _ = out.flush();
        }
    }
    Ok(0)
}

/// A path given on the command line, relative to where the command was
/// started.
fn prefixed(prefix: &str, path: &str) -> String {
    if prefix.is_empty() || rgit_fs::path::is_absolute(crate::argv::path(path)) {
        path.to_string()
    } else {
        format!("{prefix}{path}")
    }
}

fn read_file(path: &str) -> Result<Vec<u8>, Die> {
    if rgit_fs::path::is_null_device(path) {
        return Ok(Vec::new());
    }
    let os_path = crate::argv::path(path);
    let meta = std::fs::metadata(&os_path).map_err(|e| {
        Die::Fatal(msg::could_not_open_for_reading(
            path,
            &crate::global::strerror(&e),
        ))
    })?;
    // Character devices and FIFOs (e.g. /dev/null) are read like files.
    if meta.is_dir() {
        return Err(Die::Fatal(msg::unable_to_hash(path)));
    }
    std::fs::read(&os_path).map_err(|e| {
        Die::Fatal(msg::could_not_open_for_reading(
            path,
            &crate::global::strerror(&e),
        ))
    })
}

struct Hasher<'a> {
    hash: HashKind,
    repo: Option<&'a Repo>,
    kind: ObjectKind,
    write: bool,
    literally: bool,
}

impl Hasher<'_> {
    /// Hash (and with `-w` write) `data`, read from `source` (`None` for
    /// standard input).
    fn hash(&self, data: &[u8], source: Option<&str>) -> Result<rgit_hash::ObjectId, Die> {
        if !self.literally && self.kind != ObjectKind::Blob && !passes_fsck(self.kind, self.hash, data) {
            return Err(Die::Fatal(msg::REFUSING_MALFORMED.into()));
        }
        match (self.write, self.repo) {
            (true, Some(repo)) => repo.odb.write(self.kind, data).map_err(|e| {
                for line in e.git_lines() {
                    eprintln!("error: {line}");
                }
                Die::Fatal(msg::unable_to_add_to_database(source))
            }),
            _ => rgit_hash::hash_object(self.hash, self.kind.name(), data)
                .map_err(|e| Die::Fatal(e.to_string())),
        }
    }
}

/// Check an object like git does before creating it: every finding that
/// is not ignored by default is an error (strict mode, `fsck.*`
/// configuration does not apply). Returns whether the object passes.
fn passes_fsck(kind: ObjectKind, hash: HashKind, data: &[u8]) -> bool {
    let mut failed = false;
    let mut extra_header = None;
    let mut err = crate::argv::stderr();
    fsck::check_object(kind, hash, data, &fsck::Options::default(), &mut |f| {
        let ignored = f.id.default_severity() == Severity::Ignore;
        if f.id == MsgId::ExtraHeaderEntry {
            extra_header = Some(!ignored);
        }
        if !ignored {
            if let Some(cause) = &f.cause {
                let _ = writeln!(err, "error: {cause}");
            }
            let _ = writeln!(err, "error: {}", msg::object_fails_fsck(&f.to_string()));
            failed = true;
            // Like git, the first error ends the check.
            return Control::Stop;
        }
        Control::Continue
    });
    // The extra-header check of a tag runs last and its verdict replaces
    // the earlier ones (git behaves this way; an ignored extra header lets
    // the tag pass).
    match (kind, extra_header) {
        (ObjectKind::Tag, Some(v)) => !v,
        _ => !failed,
    }
}
