// SPDX-License-Identifier: MIT
//! Work tree content (ADR 0005, step 3, #725): the attributes of paths
//! (gitattributes(5)) and the conversions between the content of a file in
//! the work tree and its blob ("Checking-out and checking-in": `text`,
//! `eol`, `core.autocrlf`, `working-tree-encoding`, `ident` and filter
//! drivers).
//!
//! The pieces the command line and the library share:
//!
//! - [`attribute_options`]: which attribute files outside the work tree
//!   apply (system, global, `info/attributes`) and `core.ignoreCase`;
//! - [`conversion_config`]: `core.autocrlf`, `core.eol`, `core.safecrlf`,
//!   `core.checkRoundtripEncoding`;
//! - [`filter_driver`] and [`filter_failed`]: the configured
//!   `filter.<name>.*` driver and git's message when a `required` one
//!   fails;
//! - [`Converter`]: everything above for one operation, with its own
//!   attribute stack and its own [`FilterSession`] (the `process` filters
//!   it started). Nothing is kept per process.
//!
//! Order (gitattributes(5), "Interaction between checkin/checkout
//! attributes"): on the way into the repository the filter driver runs
//! first, then `working-tree-encoding`, line endings and `ident`; on the
//! way out the other way round.
//!
//! ```no_run
//! use std::sync::Arc;
//! use rgit_attr::Order;
//! use rgit_porcelain::worktree_content::{Converter, attribute_options};
//!
//! # fn demo(repo: &rgit_porcelain::Repo, env: &dyn rgit_config::Environment) -> rgit_porcelain::Result<()> {
//! let opts = attribute_options(&repo.config, Some(&repo.setup.common_dir), env);
//! let conv = Converter::new(
//!     &repo.config,
//!     &opts,
//!     repo.setup.work_tree.clone(),
//!     &repo.setup.git_dir,
//!     repo.odb(),
//!     None::<Arc<rgit_index::Index>>,
//!     Order::WorkTreeFirst,
//! )?;
//! let blob = conv.to_git(b"a.txt", b"line\r\n".to_vec(), conv.store_options())?;
//! conv.finish();
//! # Ok(()) }
//! ```

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::OsString;
use std::ops::Deref;
use std::path::{Path, PathBuf};

use rgit_attr::{AttrId, Attributes, Order, Outcome, Source};
use rgit_config::{ConfigSet, Environment, ValueError};
use rgit_convert::filter::{self, Direction, Driver, FilterSession, Meta};
use rgit_convert::{AutoCrlf, Config, Conversion, Eol, Notice, Options, SafeCrlf, Stats};
use rgit_hash::{HashKind, ObjectId};
use rgit_index::{Index, Stage};
use rgit_object::ObjectKind;
use rgit_odb::ObjectDatabase;

use crate::{Diagnostic, Error, Level, Result};

/// The compiled-in system attributes file.
pub const SYSTEM_ATTRIBUTES: &str = "/etc/gitattributes";

/// The attribute files outside the work tree and `core.ignoreCase`, as
/// git reads them: the system file unless `GIT_ATTR_NOSYSTEM` is true,
/// `core.attributesFile` (else `$XDG_CONFIG_HOME/git/attributes`, else
/// `$HOME/.config/git/attributes`) and, with `common_dir`,
/// `<common_dir>/info/attributes`. Variables come from `env`.
#[must_use]
pub fn attribute_options(
    config: &ConfigSet,
    common_dir: Option<&Path>,
    env: &dyn Environment,
) -> rgit_attr::Options {
    let shown = |p: PathBuf| {
        let s = p.display().to_string();
        (p, s)
    };
    let nosystem = env
        .var("GIT_ATTR_NOSYSTEM")
        .and_then(|v| rgit_config::value::parse_bool(Some(v.as_encoded_bytes())))
        .unwrap_or(false);
    let var = |name: &str| env.var(name).filter(|v| !v.is_empty());
    let global = match config.path("core.attributesfile", env) {
        Ok(Some(p)) => Some(p),
        _ => var("XDG_CONFIG_HOME")
            .map(|x| PathBuf::from(x).join("git").join("attributes"))
            .or_else(|| var("HOME").map(|h| PathBuf::from(h).join(".config/git/attributes"))),
    };
    rgit_attr::Options {
        system: (!nosystem).then(|| shown(PathBuf::from(SYSTEM_ATTRIBUTES))),
        global: global.map(shown),
        info: common_dir.map(|d| shown(rgit_fs::path::join(d, "info/attributes"))),
        ignore_case: config
            .bool("core.ignorecase")
            .ok()
            .flatten()
            .unwrap_or(false),
    }
}

/// `core.autocrlf`, `core.eol`, `core.safecrlf` and
/// `core.checkRoundtripEncoding`.
///
/// # Errors
/// Values git rejects: `core.autocrlf` and `core.safecrlf` must be
/// booleans or `input` / `warn`.
pub fn conversion_config(cfg: &ConfigSet) -> std::result::Result<Config, ValueError> {
    let mut out = Config::default();
    if let Some(e) = cfg.get("core.autocrlf") {
        out.autocrlf = if e.value.as_deref().map(|v| v.as_slice()) == Some(b"input".as_slice()) {
            AutoCrlf::Input
        } else if e.bool()? {
            AutoCrlf::True
        } else {
            AutoCrlf::False
        };
    }
    if let Ok(Some(v)) = cfg.string("core.eol") {
        // Unlike the `eol` attribute, `core.eol` ignores case.
        match v.to_ascii_lowercase().as_slice() {
            b"native" => out.eol = Eol::native(),
            v => {
                if let Some(e) = Eol::parse(v) {
                    out.eol = e;
                }
            }
        }
    }
    if let Some(e) = cfg.get("core.safecrlf") {
        out.safecrlf = if e.value.as_deref().map(|v| v.as_slice()) == Some(b"warn".as_slice()) {
            SafeCrlf::Warn
        } else if e.bool()? {
            SafeCrlf::Fail
        } else {
            SafeCrlf::False
        };
    }
    if let Ok(Some(v)) = cfg.string("core.checkroundtripencoding") {
        out.roundtrip = String::from_utf8_lossy(v.as_ref())
            .split(|c: char| c == ',' || c.is_ascii_whitespace())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect();
    }
    Ok(out)
}

/// The filter driver `filter.<name>.*` (`clean`, `smudge`, `process`,
/// `required`), `None` when none of them is set.
#[must_use]
pub fn filter_driver(cfg: &ConfigSet, name: &[u8]) -> Option<Driver> {
    let shown = String::from_utf8_lossy(name);
    filter::driver(
        &shown,
        |key| {
            cfg.get(format!("filter.{shown}.{key}"))
                .map(|e| e.value.as_ref().map(|v| v.to_vec()))
        },
        cfg.bool(format!("filter.{shown}.required")).ok().flatten(),
    )
}

/// git's message when the `required` driver `driver` did not filter
/// `path` in direction `dir`.
#[must_use]
pub fn filter_failed(dir: Direction, path: &[u8], driver: &str) -> String {
    let shown = String::from_utf8_lossy(path);
    match dir {
        Direction::Clean => rgit_convert::messages::clean_filter_failed(&shown, driver),
        Direction::Smudge => rgit_convert::messages::smudge_filter_failed(&shown, driver),
    }
}

/// A message of the conversion code as a [`Diagnostic`]. `fatal:` lines
/// that do not end the operation (a filter program that cannot be
/// started) keep their level.
fn diagnostic(n: Notice) -> Diagnostic {
    let (level, text) = match n {
        Notice::Warning(m) => (Level::Warning, m),
        Notice::Hint(m) => (Level::Hint, m),
        Notice::Error(m) => (Level::Error, m),
        Notice::Fatal(m) => (Level::Fatal, m),
    };
    Diagnostic { level, text }
}

/// A warning of the attribute code (whole lines, some with `warning: `).
fn attr_warning(w: String) -> Diagnostic {
    match w.strip_prefix("warning: ") {
        Some(rest) => Diagnostic::warning(rest),
        None => Diagnostic::warning(w),
    }
}

/// The attribute stack of a [`Converter`] and the ids of the conversion
/// attributes, with the outcome buffer reused across paths.
struct Lookup {
    attrs: Attributes<'static>,
    ids: [AttrId; 6],
    out: Outcome,
}

/// The conversions of one operation: attributes, configuration, filter
/// drivers and the `process` filters started so far.
///
/// `O` is how the object database is held (`&ObjectDatabase`,
/// `Arc<ObjectDatabase>`), `I` how the index is (`&Index`, `Rc<Index>`):
/// the converter borrows or shares them as the caller does, at no cost per
/// path.
///
/// Messages (`warning: CRLF will be replaced by LF ...`, `error: external
/// filter 'x' failed 1`) collect in the converter: [`Converter::take_diagnostics`].
/// Not `Send`: an operation keeps its converter on its thread.
pub struct Converter<O, I> {
    cfg: Config,
    lookup: RefCell<Lookup>,
    /// The configured filter drivers by name.
    drivers: HashMap<Vec<u8>, Driver>,
    odb: O,
    index: Option<I>,
    hash: HashKind,
    session: RefCell<FilterSession>,
    ctx: filter::Context,
    meta: Meta,
    diagnostics: RefCell<Vec<Diagnostic>>,
    /// The first failure met where no error can be returned
    /// ([`rgit_worktree::stat::ContentFilter`]), with its path.
    failed: RefCell<Option<(Vec<u8>, Error)>>,
}

impl<O, I> std::fmt::Debug for Converter<O, I> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Converter")
            .field("cfg", &self.cfg)
            .field("drivers", &self.drivers)
            .finish_non_exhaustive()
    }
}

impl<O, I> Converter<O, I>
where
    O: Deref<Target = ObjectDatabase>,
    I: Deref<Target = Index>,
{
    /// A converter for the repository with configuration `config`, the
    /// attribute files `attr_options` ([`attribute_options`]), the work
    /// tree `work_tree` (`None`: bare) and the git directory `git_dir`.
    ///
    /// `.gitattributes` files come from the work tree and from the
    /// stage-0 entries of `index`, in `order` (`WorkTreeFirst` for adding
    /// and comparing, `IndexFirst` while a checkout switches trees). The
    /// index also answers whether a file has CR LF in its blob (then
    /// `text=auto` leaves it alone). Its `.gitattributes` blobs are read
    /// once, here.
    ///
    /// Filters run in the top of the work tree with `GIT_DIR` and
    /// `GIT_WORK_TREE` set to this repository, so a filter that calls
    /// `git` reaches it whatever the environment of the process is.
    ///
    /// # Errors
    /// Invalid `core.autocrlf` or `core.safecrlf`.
    pub fn new(
        config: &ConfigSet,
        attr_options: &rgit_attr::Options,
        work_tree: Option<PathBuf>,
        git_dir: &Path,
        odb: O,
        index: Option<I>,
        order: Order,
    ) -> Result<Self> {
        let cfg = conversion_config(config).map_err(|e| Error::fatal(e.to_string()))?;
        let snapshot = index
            .as_deref()
            .map(|i| rgit_attr::snapshot(i, &*odb))
            .unwrap_or_default();
        let source = Source::Snapshot {
            root: work_tree.clone(),
            index: snapshot,
            order,
        };
        let mut attrs = Attributes::new(attr_options, source);
        let ids = rgit_convert::ATTRIBUTES.map(|name| attrs.id(name));
        let diagnostics: Vec<Diagnostic> = attrs
            .take_warnings()
            .into_iter()
            .map(attr_warning)
            .collect();
        let mut drivers = HashMap::new();
        for name in config.subsections("filter") {
            if let Some(d) = filter_driver(config, &name) {
                drivers.insert(name.to_vec(), d);
            }
        }
        let mut env: Vec<(OsString, OsString)> = vec![("GIT_PREFIX".into(), OsString::new())];
        env.push(("GIT_DIR".into(), git_dir.as_os_str().to_owned()));
        if let Some(root) = &work_tree {
            env.push(("GIT_WORK_TREE".into(), root.as_os_str().to_owned()));
        }
        Ok(Converter {
            cfg,
            lookup: RefCell::new(Lookup {
                attrs,
                ids,
                out: Outcome::default(),
            }),
            drivers,
            hash: odb.hash_kind(),
            odb,
            index,
            session: RefCell::new(FilterSession::new()),
            ctx: filter::Context {
                cwd: work_tree,
                env,
            },
            meta: Meta::default(),
            diagnostics: RefCell::new(diagnostics),
            failed: RefCell::new(None),
        })
    }

    /// Tells `process` filters which ref (`ref=`) and commit or tree
    /// (`treeish=`) the blobs smudged from now on come from.
    pub fn set_checkout_meta(&mut self, refname: Option<String>, treeish: Option<&ObjectId>) {
        self.meta.refname = refname;
        self.meta.treeish = treeish.map(ObjectId::to_hex);
    }

    /// The configuration in use.
    #[must_use]
    pub fn config(&self) -> &Config {
        &self.cfg
    }

    /// [`Options`] for storing content (`add`, `hash-object -w`):
    /// `core.safecrlf` as configured, problems fatal.
    #[must_use]
    pub fn store_options(&self) -> Options {
        Options::store(&self.cfg)
    }

    /// The conversion attributes of `path` (relative to the top, `/`
    /// separated).
    pub fn attrs(&self, path: &[u8]) -> rgit_convert::Attrs {
        let mut l = self.lookup.borrow_mut();
        let Lookup { attrs, ids, out } = &mut *l;
        attrs.lookup_into(path, false, out);
        let found = rgit_convert::Attrs::from_states(ids.map(|id| out.get(id)));
        let warnings = attrs.take_warnings();
        if !warnings.is_empty() {
            self.diagnostics
                .borrow_mut()
                .extend(warnings.into_iter().map(attr_warning));
        }
        found
    }

    /// The conversion of `path`.
    pub fn conversion(&self, path: &[u8]) -> Conversion {
        Conversion::new(self.attrs(path), &self.cfg)
    }

    /// The configured filter driver `conv` names, if any.
    #[must_use]
    pub fn driver(&self, conv: &Conversion) -> Option<&Driver> {
        self.drivers.get(conv.attrs.filter.as_deref()?)
    }

    /// Whether the content of `path` may change on its way in or out.
    pub fn converts(&self, path: &[u8]) -> bool {
        let conv = self.conversion(path);
        !conv.is_identity() || self.driver(&conv).is_some()
    }

    /// Whether the stage-0 index blob of `path` is text with CR LF.
    fn index_has_crlf(&self, path: &[u8]) -> bool {
        let Some(entry) = self
            .index
            .as_deref()
            .and_then(|i| i.get(path, Stage::MERGED))
        else {
            return false;
        };
        if !entry.mode.is_file() {
            return false;
        }
        match self.odb.read(&entry.id) {
            Ok(Some(raw)) if raw.kind == ObjectKind::Blob => {
                Stats::new(&raw.data).is_text_with_crlf()
            }
            _ => false,
        }
    }

    /// Runs the driver of `conv` over `data`.
    fn run_filter(
        &self,
        driver: &Driver,
        dir: Direction,
        path: &[u8],
        data: Vec<u8>,
        blob: Option<&ObjectId>,
    ) -> Result<Vec<u8>> {
        let mut meta;
        let meta = if dir == Direction::Smudge {
            meta = self.meta.clone();
            meta.blob = blob.map(ObjectId::to_hex);
            &meta
        } else {
            &self.meta
        };
        let out = self.session.borrow_mut().apply(
            driver,
            dir,
            path,
            &data,
            meta,
            &self.ctx,
            false,
            &mut |n| self.diagnostics.borrow_mut().push(diagnostic(n)),
        );
        match out {
            filter::Outcome::Filtered(d) => Ok(d),
            _ if driver.required => Err(Error::fatal(filter_failed(dir, path, &driver.name))),
            _ => Ok(data),
        }
    }

    /// The blob form of `data`, the work tree content of `path`: the
    /// filter driver, then `working-tree-encoding`, line endings and
    /// `ident`. Use [`Converter::store_options`] for content that is
    /// stored, [`Options::QUIET`] for comparisons.
    ///
    /// # Errors
    /// A `required` filter driver that failed; with `opts.die` an
    /// encoding problem; with `core.safecrlf=true` semantics a line
    /// ending conversion that would not survive a round trip. A `hint:`
    /// that git prints first is a diagnostic of the error.
    pub fn to_git(&self, path: &[u8], data: Vec<u8>, opts: Options) -> Result<Vec<u8>> {
        let conv = self.conversion(path);
        let data = match self.driver(&conv) {
            Some(driver) => self.run_filter(driver, Direction::Clean, path, data, None)?,
            None => data,
        };
        if conv.is_identity() {
            return Ok(data);
        }
        let shown = String::from_utf8_lossy(path);
        rgit_convert::to_git(
            &shown,
            data,
            &conv,
            &self.cfg,
            opts,
            || self.index_has_crlf(path),
            &mut |n| self.diagnostics.borrow_mut().push(diagnostic(n)),
        )
        .map_err(|f| {
            let hint = f.hint.map(|h| Diagnostic {
                level: Level::Hint,
                text: h,
            });
            Error::fatal(f.message).with_diagnostics(hint.into_iter().collect())
        })
    }

    /// The work tree form of `data`, the blob `id` of `path`: `ident`,
    /// line endings and `working-tree-encoding`, then the filter driver.
    /// Without `id` the blob's id is computed when `ident` or a `process`
    /// filter needs it.
    ///
    /// # Errors
    /// A `required` filter driver that failed.
    pub fn to_worktree(
        &self,
        path: &[u8],
        data: Vec<u8>,
        id: Option<&ObjectId>,
    ) -> Result<Vec<u8>> {
        let conv = self.conversion(path);
        let driver = self.driver(&conv);
        if conv.is_identity() && driver.is_none() {
            return Ok(data);
        }
        let computed;
        let id = match id {
            Some(id) => Some(id),
            None if conv.attrs.ident || driver.is_some_and(|d| d.process.is_some()) => {
                computed = rgit_hash::hash_object(self.hash, "blob", &data).ok();
                computed.as_ref()
            }
            None => None,
        };
        let data = if conv.is_identity() {
            data
        } else {
            let shown = String::from_utf8_lossy(path);
            let hex = id.map(ObjectId::to_hex).unwrap_or_default();
            rgit_convert::to_worktree(&shown, data, &conv, &hex, &mut |n| {
                self.diagnostics.borrow_mut().push(diagnostic(n));
            })
        };
        match driver {
            Some(driver) => self.run_filter(driver, Direction::Smudge, path, data, id),
            None => Ok(data),
        }
    }

    /// The messages collected so far, oldest first.
    pub fn take_diagnostics(&self) -> Vec<Diagnostic> {
        std::mem::take(&mut *self.diagnostics.borrow_mut())
    }

    /// The first failure met while the converter served as a
    /// [`rgit_worktree::stat::ContentFilter`] (which cannot return
    /// errors), with the path it happened on.
    pub fn take_failure(&self) -> Option<(Vec<u8>, Error)> {
        self.failed.borrow_mut().take()
    }

    /// Ends the `process` filters this converter started (closes their
    /// input and waits for them; a filter that died of a signal is
    /// reported as a diagnostic). The converter stays usable: a later
    /// conversion starts them again. Dropping the converter ends them
    /// too, without the diagnostics.
    pub fn finish(&self) {
        self.session
            .borrow_mut()
            .finish(&mut |n| self.diagnostics.borrow_mut().push(diagnostic(n)));
    }
}

/// For comparing work tree files with the index: quietly (no
/// `core.safecrlf` checks, problems as diagnostics); a `required` filter
/// that fails gives empty content and is kept for
/// [`Converter::take_failure`].
impl<O, I> rgit_worktree::stat::ContentFilter for Converter<O, I>
where
    O: Deref<Target = ObjectDatabase>,
    I: Deref<Target = Index>,
{
    fn to_git(&self, path: &[u8], data: Vec<u8>) -> Vec<u8> {
        match Converter::to_git(self, path, data, Options::QUIET) {
            Ok(d) => d,
            Err(e) => {
                self.failed
                    .borrow_mut()
                    .get_or_insert_with(|| (path.to_vec(), e));
                Vec::new()
            }
        }
    }

    fn converts(&self, path: &[u8]) -> bool {
        Converter::converts(self, path)
    }
}
