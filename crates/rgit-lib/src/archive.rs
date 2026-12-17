// SPDX-License-Identifier: MIT
//! Archives of a tree (ADR 0005, rgit-cove #68): `git archive` as a
//! library call ([`Repository::archive`]). The archive is made by the
//! engine of `rgit archive` (`rgit_archive::engine`), so the bytes are the
//! same as the command line writes for the same inputs.

use std::cell::Cell;
use std::collections::HashMap;
use std::io::{self, Write};
use std::rc::Rc;
use std::sync::Arc;

use bstr::{BStr, BString};
use rgit_archive::engine::{self, Format, Host, Job};
use rgit_archive::gzip::{GzipWriter, MAX_LEVEL};
use rgit_attr::{Attributes, Order, Source};
use rgit_hash::ObjectId;
use rgit_index::Index;
use rgit_object::ObjectKind;
use rgit_pathspec::{ParseOptions, Pathspec};
use rgit_porcelain::worktree_content::Converter;

use crate::{Cancel, CommitFormat, Diagnostic, Error, Level, Repository, Result};

/// The format of an archive made by [`Repository::archive`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum ArchiveFormat {
    /// A tar archive (`git archive --format=tar`).
    Tar,
    /// A gzip-compressed tar (`--format=tar.gz`, internal gzip).
    TarGz {
        /// The compression level, 0 to 9 (`git archive` uses 6 unless
        /// told otherwise).
        level: u32,
    },
    /// A zip archive (`--format=zip`).
    Zip {
        /// The deflate level, 0 to 9 (`git archive` uses 6 unless told
        /// otherwise).
        level: u32,
    },
}

/// What [`Repository::archive`] does. Made with [`ArchiveOptions::new`];
/// the other settings are builders.
///
/// The settings that `git archive` reads from the configuration come from
/// the repository's configuration (as opened, so the caller decides
/// whether the user's and the system's files are part of it): `tar.umask`
/// and `core.bigFileThreshold`, `core.maxTreeDepth`, `core.protectNTFS`
/// and `core.protectHFS`.
#[derive(Clone)]
pub struct ArchiveOptions {
    format: ArchiveFormat,
    prefix: Option<BString>,
    paths: Vec<BString>,
    mtime: Option<u64>,
    umask: Option<u32>,
    cancel: Option<Cancel>,
    filter: Option<ArchiveFilter>,
}

/// A content filter for [`ArchiveOptions::content_filter`]: gets the path
/// of a regular file in the archived tree (without the prefix) and the
/// content of its blob, and returns the content to archive instead, or
/// `None` to keep the blob (as far as the attributes convert it).
pub type ArchiveFilter =
    Arc<dyn Fn(&BStr, &[u8]) -> Result<Option<Vec<u8>>> + Send + Sync + 'static>;

type ArchiveFilterFn = dyn Fn(&BStr, &[u8]) -> Result<Option<Vec<u8>>> + Send + Sync;

impl std::fmt::Debug for ArchiveOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ArchiveOptions")
            .field("format", &self.format)
            .field("prefix", &self.prefix)
            .field("paths", &self.paths)
            .field("mtime", &self.mtime)
            .field("umask", &self.umask)
            .field("content_filter", &self.filter.is_some())
            .finish_non_exhaustive()
    }
}

impl ArchiveOptions {
    /// Archive in `format`, the whole tree, without a prefix.
    #[must_use]
    pub fn new(format: ArchiveFormat) -> ArchiveOptions {
        ArchiveOptions {
            format,
            prefix: None,
            paths: Vec::new(),
            mtime: None,
            umask: None,
            cancel: None,
            filter: None,
        }
    }

    /// Run `filter` on the content of every regular file (not on
    /// symlinks and submodules) before it is archived, in place of the
    /// `filter.<name>` drivers of the attributes, which the library never
    /// starts: a host replaces what a smudge filter would (for example a
    /// Git LFS pointer by the file it stands for). The closure gets the
    /// path in the tree and the blob as stored, and returns the new
    /// content or `None` to leave the blob alone. The content it returns
    /// then goes through the usual conversions of the attributes (`text`,
    /// `eol`, `ident`, `working-tree-encoding`), and the sizes in the tar
    /// headers and the zip entries are those of the filtered content. A
    /// file the filter sees is read into memory, whatever its size. An
    /// error stops the archive with that error. Without a filter nothing
    /// is added to the work per file.
    ///
    /// ```
    /// let options = rgit::ArchiveOptions::new(rgit::ArchiveFormat::Tar).content_filter(
    ///     std::sync::Arc::new(|_path, blob| {
    ///         Ok(blob.starts_with(b"version https://git-lfs").then(|| b"real content".to_vec()))
    ///     }),
    /// );
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn content_filter(mut self, filter: ArchiveFilter) -> ArchiveOptions {
        self.filter = Some(filter);
        self
    }

    /// Prepend `prefix` to every path (`--prefix`). A prefix that ends
    /// with `/` is written as a directory of its own first.
    #[must_use]
    pub fn prefix(mut self, prefix: impl AsRef<[u8]>) -> ArchiveOptions {
        self.prefix = Some(BString::from(prefix.as_ref()));
        self
    }

    /// Archive only what these pathspecs select (`git archive <tree-ish>
    /// -- <path>...`). Every pathspec has to match something. Magic
    /// (`:(glob)`, `:(exclude)`, `:(attr:...)`) is written in the
    /// pathspec itself; the `GIT_*_PATHSPECS` variables are not read.
    #[must_use]
    pub fn paths<I, P>(mut self, paths: I) -> ArchiveOptions
    where
        I: IntoIterator<Item = P>,
        P: AsRef<[u8]>,
    {
        self.paths = paths
            .into_iter()
            .map(|p| BString::from(p.as_ref()))
            .collect();
        self
    }

    /// The modification time of the entries, in seconds since the epoch
    /// (`--mtime`), instead of the committer date of a commit or the
    /// current time for a tree.
    #[must_use]
    pub fn mtime(mut self, seconds: u64) -> ArchiveOptions {
        self.mtime = Some(seconds);
        self
    }

    /// The umask applied to the modes of tar entries, instead of
    /// `tar.umask` (default `0o002`).
    #[must_use]
    pub fn umask(mut self, umask: u32) -> ArchiveOptions {
        self.umask = Some(umask);
        self
    }

    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled. It is
    /// checked before every entry and while the content of a large
    /// blob is copied.
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> ArchiveOptions {
        self.cancel = Some(cancel);
        self
    }
}

/// What [`Repository::archive`] wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ArchiveSummary {
    /// The tree that was archived.
    pub tree: ObjectId,
    /// The commit it was taken from, if the tree-ish was a commit or a
    /// tag of one (its id is in the archive, as `git archive` writes it).
    pub commit: Option<ObjectId>,
    /// The modification time of the entries, in seconds.
    pub mtime: u64,
    /// The number of bytes written to the output (after compression).
    pub bytes: u64,
}

/// Counts what passes through.
struct Counting<'a> {
    inner: &'a mut dyn Write,
    count: &'a Cell<u64>,
}

impl Write for Counting<'_> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.count.set(self.count.get() + n as u64);
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl Repository {
    /// Write an archive of `treeish` (a commit, a tag that points to one,
    /// or a tree) to `out`, as `git archive` does.
    ///
    /// The bytes are the same as `rgit archive` writes for the same
    /// arguments: the `export-ignore` and `export-subst` attributes of
    /// the archived tree, the commit id in a pax header of a tar and the
    /// zip comment, the modification time (the committer date of a
    /// commit, the current time for a tree, or [`ArchiveOptions::mtime`]),
    /// `tar.umask`, submodules as empty directories. The call blocks and
    /// can run in `spawn_blocking`; it writes `out` sequentially and
    /// flushes it at the end.
    ///
    /// What differs from the command line: attributes come from the
    /// archived tree only (no `--worktree-attributes`), no files are
    /// added (`--add-file`), no `tar.<format>.command` filters and no
    /// remote archives; `filter.<name>` drivers are not run (see
    /// [`ArchiveOptions::content_filter`] to do their job in process; the blob is
    /// archived with the line ending, `ident` and `working-tree-encoding`
    /// conversions of its attributes, but without the driver); `tar.umask
    /// = user` is read as the default `0o002` (the library does not read
    /// the process umask; give [`ArchiveOptions::umask`] to choose).
    /// Messages go to [`Repository::take_diagnostics`].
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let run = |args: &[&str]| assert!(std::process::Command::new("git")
    /// #     .args(args).current_dir(dir.path()).env("GIT_CONFIG_NOSYSTEM", "1")
    /// #     .env("HOME", dir.path()).status().unwrap().success());
    /// # run(&["init", "-q"]);
    /// # std::fs::write(dir.path().join("a.txt"), "hello\n").unwrap();
    /// # run(&["add", "a.txt"]);
    /// # run(&["-c", "user.name=A", "-c", "user.email=a@example.com", "commit", "-q", "-m", "first"]);
    /// let repo = rgit::OpenOptions::isolated().open(dir.path())?;
    /// let head = repo.rev_parse("HEAD")?;
    /// let mut tar_gz = Vec::new();
    /// let options = rgit::ArchiveOptions::new(rgit::ArchiveFormat::TarGz { level: 6 })
    ///     .prefix("project-1.0/");
    /// let summary = repo.archive(&head, &options, &mut tar_gz)?;
    /// assert_eq!(summary.commit, Some(head));
    /// assert_eq!(summary.bytes as usize, tar_gz.len());
    /// # Ok::<(), rgit::Error>(())
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] for a missing object,
    /// [`Error::InvalidArgument`] for a `treeish` that is not a tree-ish,
    /// a pathspec that does not parse or a level above 9,
    /// [`Error::PathNotFound`] for a pathspec that matches nothing,
    /// [`Error::Corrupt`] for an object that cannot be read, a tree
    /// deeper than `core.maxTreeDepth` or with a path no checkout would
    /// take (`..`, `.git/x`), [`Error::Output`] when `out` fails,
    /// [`Error::Cancelled`], [`Error::Config`], [`Error::Conversion`].
    pub fn archive(
        &self,
        treeish: &ObjectId,
        options: &ArchiveOptions,
        out: &mut dyn Write,
    ) -> Result<ArchiveSummary> {
        crate::cancel::check(options.cancel.as_ref())?;
        let level_ok = |l: u32| l <= MAX_LEVEL.min(9);
        match options.format {
            ArchiveFormat::TarGz { level } | ArchiveFormat::Zip { level } if !level_ok(level) => {
                return Err(Error::InvalidArgument {
                    argument: level.to_string(),
                    message: format!("compression level {level} is not between 0 and 9"),
                });
            }
            _ => {}
        }
        let (tree, commit) = self.archive_peel(treeish)?;
        let mtime = match (options.mtime, commit) {
            (Some(m), _) => m,
            (None, Some(c)) => self.archive_commit_time(&c)?,
            // The current time, as the command line does for a tree.
            (None, None) => std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map_or(0, |d| d.as_secs()),
        };
        let invalid = |message: String| Error::InvalidArgument {
            argument: options
                .paths
                .iter()
                .map(|p| String::from_utf8_lossy(p).into_owned())
                .collect::<Vec<_>>()
                .join(" "),
            message,
        };
        let pathspec = Pathspec::parse(&options.paths, &ParseOptions::default())
            .map_err(|e| invalid(e.to_string()))?;
        let umask = match options.umask {
            Some(u) => u,
            None => match self.config.get("tar.umask").and_then(|e| e.value.as_ref()) {
                Some(v) if v.as_slice() == b"user" => 0o002,
                _ => self
                    .config
                    .int("tar.umask")
                    .map_err(Error::config)?
                    .map_or(0o002, |v| v as u32),
            },
        };
        let big_file_threshold = self
            .config
            .int64("core.bigfilethreshold")
            .map_err(Error::config)?
            .map_or(512 << 20, |v| v.max(0) as u64);
        let max_tree_depth = self
            .config
            .int("core.maxtreedepth")
            .map_err(Error::config)?
            .unwrap_or(2048);
        let mut path_options = rgit_index::PathOptions::default();
        let flag = |key: &str| self.config.bool(key).ok().flatten();
        path_options.protect_ntfs = flag("core.protectntfs").unwrap_or(path_options.protect_ntfs);
        path_options.protect_hfs = flag("core.protecthfs").unwrap_or(path_options.protect_hfs);
        let local_mtime = {
            let date = rgit_date::DateContext::from_vars(|name| self.env.var(name));
            let m = i64::try_from(mtime).unwrap_or(i64::MAX);
            m + rgit_date::tz_to_minutes(date.local_tz(m)) * 60
        };
        let (engine_format, gzip_level) = match options.format {
            ArchiveFormat::Tar => (Format::Tar, None),
            ArchiveFormat::TarGz { level } => (Format::Tar, Some(level)),
            ArchiveFormat::Zip { level } => (Format::Zip { level }, None),
        };
        let job = Job {
            odb: &self.odb,
            hash: self.object_format(),
            tree,
            commit,
            mtime,
            local_mtime,
            base: Vec::new(),
            prefix: options
                .prefix
                .as_ref()
                .map(|p| p.to_vec())
                .unwrap_or_default(),
            pathspec,
            format: engine_format,
            verbose: false,
            extras: Vec::new(),
            umask,
            big_file_threshold,
            max_tree_depth,
            path_options,
            cancel: options.cancel.clone(),
        };
        let attrs = Attributes::new(
            &self.attribute_options(),
            Source::Tree(Some(tree), &*self.odb),
        );
        let converter = Converter::<Arc<rgit_odb::ObjectDatabase>, Rc<Index>>::new(
            &self.config,
            &self.attribute_options(),
            None,
            self.git_dir(),
            Arc::clone(&self.odb),
            None,
            Order::IndexFirst,
        )
        .map_err(Error::config)?
        .attribute_files(engine::attribute_files(&self.odb, job.hash, &tree));
        let mut host = ArchiveHost {
            repo: self,
            filter: options.filter.as_deref(),
            converter,
            formats: HashMap::new(),
            failure: None,
        };
        let count = Cell::new(0u64);
        let sink = Counting {
            inner: out,
            count: &count,
        };
        let done = match gzip_level {
            None => engine::run(&job, &mut host, attrs, || Ok(sink)).and_then(|mut w| {
                w.flush().map_err(engine::Error::Write)?;
                Ok(())
            }),
            Some(level) => engine::run(&job, &mut host, attrs, || {
                GzipWriter::new(sink, level).map_err(engine::Error::Write)
            })
            .and_then(|g| {
                let mut w = g.finish().map_err(engine::Error::Write)?;
                w.flush().map_err(engine::Error::Write)?;
                Ok(())
            }),
        };
        if let Err(e) = done {
            return Err(host.failure.take().unwrap_or_else(|| archive_error(e)));
        }
        Ok(ArchiveSummary {
            tree,
            commit,
            mtime,
            bytes: count.get(),
        })
    }

    /// The tree and (for a commit or a tag of one) the commit of the
    /// tree-ish `id`.
    fn archive_peel(&self, id: &ObjectId) -> Result<(ObjectId, Option<ObjectId>)> {
        let mut cur = *id;
        // git gives up on chains of tags deeper than this, too.
        for _ in 0..64 {
            let raw = self
                .odb
                .read(&cur)
                .map_err(Error::corrupt)?
                .ok_or(Error::ObjectNotFound { id: cur })?;
            match raw.kind {
                ObjectKind::Tag => {
                    cur = rgit_object::Tag::parse(self.object_format(), &raw.data)
                        .and_then(|t| t.object())
                        .map_err(Error::corrupt)?;
                }
                ObjectKind::Commit => {
                    let commit = rgit_object::Commit::parse(self.object_format(), &raw.data)
                        .map_err(Error::corrupt)?;
                    return Ok((commit.tree().map_err(Error::corrupt)?, Some(cur)));
                }
                ObjectKind::Tree => return Ok((cur, None)),
                _ => {
                    return Err(Error::InvalidArgument {
                        argument: id.to_hex(),
                        message: format!("not a tree object: {}", cur.to_hex()),
                    });
                }
            }
        }
        Err(Error::InvalidArgument {
            argument: id.to_hex(),
            message: format!("not a tree object: {}", id.to_hex()),
        })
    }

    fn archive_commit_time(&self, id: &ObjectId) -> Result<u64> {
        let raw = self.read_kind(id, ObjectKind::Commit)?;
        let commit =
            rgit_object::Commit::parse(self.object_format(), &raw).map_err(Error::corrupt)?;
        Ok(commit
            .committer()
            .and_then(|c| c.time())
            .map_or(0, |t| t.seconds.max(0) as u64))
    }
}

/// The facade's error for an error of the archive engine.
fn archive_error(e: engine::Error) -> Error {
    match e {
        engine::Error::Cancelled => Error::Cancelled,
        engine::Error::Write(source) => Error::Output { source },
        engine::Error::PathspecNoMatch(spec) => Error::PathNotFound {
            message: e_message_pathspec(&spec),
            path: BString::from(spec),
        },
        e => Error::corrupt_message(e.to_string()),
    }
}

fn e_message_pathspec(spec: &str) -> String {
    rgit_archive::messages::pathspec_did_not_match(spec)
}

/// The library's side of the archive engine: conversions without filter
/// drivers, formats through [`CommitFormat`], messages to the
/// repository's diagnostics.
struct ArchiveHost<'r> {
    repo: &'r Repository,
    filter: Option<&'r ArchiveFilterFn>,
    converter: Converter<Arc<rgit_odb::ObjectDatabase>, Rc<Index>>,
    /// `export-subst` formats read so far, by text.
    formats: HashMap<String, CommitFormat<'r>>,
    /// What a failed callback failed with.
    failure: Option<Error>,
}

impl Host for ArchiveHost<'_> {
    fn converts(&self, path: &[u8]) -> bool {
        // Filter drivers are programs: the library does not start them.
        self.filter.is_some() || !self.converter.conversion(path).is_identity()
    }

    fn to_worktree(
        &mut self,
        path: &[u8],
        id: &ObjectId,
        data: Vec<u8>,
    ) -> std::result::Result<Vec<u8>, engine::Error> {
        let mut data = data;
        if let Some(filter) = self.filter {
            match filter(BStr::new(path), &data) {
                Ok(Some(new)) => data = new,
                Ok(None) => {}
                Err(e) => {
                    self.failure = Some(e);
                    return Err(engine::Error::Host);
                }
            }
        }
        let conv = self.converter.conversion(path);
        if conv.is_identity() {
            return Ok(data);
        }
        let shown = String::from_utf8_lossy(path).into_owned();
        let mut notes = Vec::new();
        let out =
            rgit_convert::to_worktree(&shown, data, &conv, &id.to_hex(), &mut |n| notes.push(n));
        for n in notes {
            let (level, text) = match n {
                rgit_convert::Notice::Warning(m) => (Level::Warning, m),
                rgit_convert::Notice::Hint(m) => (Level::Hint, m),
                rgit_convert::Notice::Error(m) | rgit_convert::Notice::Fatal(m) => {
                    (Level::Error, m)
                }
            };
            self.repo.push_diagnostics([Diagnostic { level, text }]);
        }
        Ok(out)
    }

    fn expand(
        &mut self,
        commit: &ObjectId,
        format: &[u8],
    ) -> std::result::Result<Vec<u8>, engine::Error> {
        let text = match String::from_utf8(format.to_vec()) {
            Ok(t) => t,
            Err(_) => {
                self.failure = Some(Error::InvalidArgument {
                    argument: String::from_utf8_lossy(format).into_owned(),
                    message: "an export-subst format that is not UTF-8".to_owned(),
                });
                return Err(engine::Error::Host);
            }
        };
        if !self.formats.contains_key(&text) {
            match self.repo.commit_format(&format!("format:{text}")) {
                Ok(f) => {
                    self.formats.insert(text.clone(), f);
                }
                Err(e) => {
                    self.failure = Some(e);
                    return Err(engine::Error::Host);
                }
            }
        }
        match self.formats[&text].format(commit) {
            Ok(out) => Ok(out.into()),
            Err(e) => {
                self.failure = Some(e);
                Err(engine::Error::Host)
            }
        }
    }

    fn diff_binary(&self, driver: &str) -> Option<bool> {
        self.repo
            .config
            .bool(format!("diff.{driver}.binary"))
            .ok()
            .flatten()
    }

    fn diagnostic(&mut self, line: &str) {
        let (level, text) = if let Some(t) = line.strip_prefix("warning: ") {
            (Level::Warning, t)
        } else if let Some(t) = line.strip_prefix("error: ") {
            (Level::Error, t)
        } else if let Some(t) = line.strip_prefix("hint: ") {
            (Level::Hint, t)
        } else {
            (Level::Info, line)
        };
        self.repo.push_diagnostics([Diagnostic {
            level,
            text: text.to_owned(),
        }]);
    }

    fn verbose(&mut self, _path: &[u8]) {}
}
