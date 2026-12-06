// SPDX-License-Identifier: MIT
//! Work tree content (ADR 0005, step 3, #725): the attributes of paths
//! (gitattributes(5)) and the conversion of file content between the work
//! tree and the repository (line endings, `working-tree-encoding`,
//! `ident`, filter drivers). The work is done by
//! `rgit_porcelain::worktree_content`, which the command line uses too.

use bstr::{BStr, BString, ByteSlice};
use rgit_attr::{AttrId, Attributes, Order, Outcome, Source, State};
use rgit_index::Index;
use rgit_odb::ObjectDatabase;
use rgit_porcelain::worktree_content::{self as content, Converter};

use crate::error::{Diagnostic, Level};
use crate::{Error, Repository, Result};

/// The value of an attribute for a path, borrowed from an
/// [`AttributeChecker`] (see [`AttrState`] for an owned copy).
///
/// ```
/// use rgit::AttrValue;
///
/// let v = AttrValue::Value("cpp".into());
/// assert_eq!(v.as_bytes(), b"cpp");
/// assert_eq!(AttrValue::Unset.as_bytes(), b"unset");
/// assert!(AttrValue::Set.is_set());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttrValue<'a> {
    /// Nothing says anything about the attribute (or `!name` reset it).
    Unspecified,
    /// `name`: the attribute is true.
    Set,
    /// `-name`: the attribute is false.
    Unset,
    /// `name=value`.
    Value(&'a BStr),
}

impl<'a> AttrValue<'a> {
    fn from_state(state: &'a State) -> AttrValue<'a> {
        match state {
            State::Unspecified => AttrValue::Unspecified,
            State::Set => AttrValue::Set,
            State::Unset => AttrValue::Unset,
            State::Value(v) => AttrValue::Value(v.as_bstr()),
        }
    }

    /// Whether the attribute is set (`name`).
    #[must_use]
    pub fn is_set(self) -> bool {
        self == AttrValue::Set
    }

    /// Whether the attribute is unset (`-name`).
    #[must_use]
    pub fn is_unset(self) -> bool {
        self == AttrValue::Unset
    }

    /// Whether nothing specifies the attribute.
    #[must_use]
    pub fn is_unspecified(self) -> bool {
        self == AttrValue::Unspecified
    }

    /// The value of `name=value`.
    #[must_use]
    pub fn value(self) -> Option<&'a BStr> {
        match self {
            AttrValue::Value(v) => Some(v),
            _ => None,
        }
    }

    /// The value as `git check-attr` prints it: `set`, `unset`,
    /// `unspecified` or the value.
    #[must_use]
    pub fn as_bytes(self) -> &'a [u8] {
        match self {
            AttrValue::Unspecified => b"unspecified",
            AttrValue::Set => b"set",
            AttrValue::Unset => b"unset",
            AttrValue::Value(v) => v.as_bytes(),
        }
    }

    /// An owned copy.
    #[must_use]
    pub fn to_state(self) -> AttrState {
        match self {
            AttrValue::Unspecified => AttrState::Unspecified,
            AttrValue::Set => AttrState::Set,
            AttrValue::Unset => AttrState::Unset,
            AttrValue::Value(v) => AttrState::Value(v.to_owned()),
        }
    }
}

/// The value of an attribute for a path, owned ([`Repository::attributes`]).
#[derive(Debug, Clone, Default, PartialEq, Eq, Hash)]
pub enum AttrState {
    /// Nothing says anything about the attribute (or `!name` reset it).
    #[default]
    Unspecified,
    /// `name`: the attribute is true.
    Set,
    /// `-name`: the attribute is false.
    Unset,
    /// `name=value`.
    Value(BString),
}

impl AttrState {
    /// The borrowed form.
    #[must_use]
    pub fn as_value(&self) -> AttrValue<'_> {
        match self {
            AttrState::Unspecified => AttrValue::Unspecified,
            AttrState::Set => AttrValue::Set,
            AttrState::Unset => AttrValue::Unset,
            AttrState::Value(v) => AttrValue::Value(v.as_bstr()),
        }
    }
}

/// Where the `.gitattributes` files inside the repository are read from
/// ([`Repository::attribute_checker`]). The files outside it (the system
/// and global files, `info/attributes`) always apply.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum AttributeSource {
    /// As git's commands read them: the tree named by `attr.tree` if it
    /// is set and names something, else the work tree with the index as
    /// the fall-back for files missing there (`git check-attr`); in a
    /// bare repository without `attr.tree` only the files outside the
    /// repository.
    #[default]
    WorkTree,
    /// The index only (`git check-attr --cached`).
    Index,
    /// The tree of a commit or tree (`git check-attr --source`).
    Tree(rgit_hash::ObjectId),
}

/// Answers which attributes paths have; made by
/// [`Repository::attribute_checker`].
///
/// The checker keeps the attribute files it has read and the stack of
/// directories of the last path, so checking many paths (best in sorted
/// order) reads every `.gitattributes` once and allocates nothing per path
/// except for the values of valued attributes. Not `Send`: use one
/// checker per thread.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// use rgit::{AttributeSource, BStr, Repository};
///
/// let repo = Repository::open(".")?;
/// let mut checker = repo.attribute_checker(["diff", "text"], AttributeSource::WorkTree)?;
/// for path in ["src/main.rs", "logo.png"] {
///     // Like `git check-attr diff text -- <path>`.
///     for (name, value) in checker.check(path) {
///         println!("{path}: {name}: {}", BStr::new(value.as_bytes()));
///     }
/// }
/// # Ok(())
/// # }
/// ```
pub struct AttributeChecker<'r> {
    repo: &'r Repository,
    attrs: Attributes<'r>,
    names: Vec<(BString, AttrId)>,
    out: Outcome,
    /// `builtin_objectmode`, when asked for.
    object_mode: Option<ObjectMode>,
}

/// What `builtin_objectmode` needs, and its value for the last path.
struct ObjectMode {
    id: AttrId,
    /// The work tree (`None`: from the index entry only).
    root: Option<std::path::PathBuf>,
    index: rgit_index::Index,
    state: State,
}

impl std::fmt::Debug for AttributeChecker<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AttributeChecker")
            .field("names", &self.names)
            .finish_non_exhaustive()
    }
}

impl AttributeChecker<'_> {
    fn lookup(&mut self, path: &[u8]) {
        let is_dir = path.last() == Some(&b'/');
        let path = path.strip_suffix(b"/").unwrap_or(path);
        self.attrs.lookup_into(path, is_dir, &mut self.out);
        self.forward_warnings();
        if let Some(m) = &mut self.object_mode {
            // The work tree file, else the index entry.
            let mode = m
                .root
                .as_deref()
                .and_then(|root| {
                    rgit_porcelain::pathspec_attrs::object_mode(root, &m.index, path, false)
                        .ok()
                        .flatten()
                })
                .or_else(|| {
                    rgit_porcelain::pathspec_attrs::object_mode(
                        std::path::Path::new(""),
                        &m.index,
                        path,
                        true,
                    )
                    .ok()
                    .flatten()
                });
            m.state = match mode {
                Some(mode) => State::Value(mode.into_bytes()),
                None => State::Unspecified,
            };
        }
    }

    fn state(&self, id: AttrId) -> &State {
        match &self.object_mode {
            Some(m) if m.id == id => &m.state,
            _ => self.out.get(id),
        }
    }

    fn forward_warnings(&mut self) {
        let warnings = self.attrs.take_warnings();
        if !warnings.is_empty() {
            self.repo
                .push_diagnostics(warnings.into_iter().map(attr_warning));
        }
    }

    /// The attributes the checker was made for, in that order, for
    /// `path`: relative to the top of the work tree, `/`-separated; a
    /// trailing `/` names a directory (patterns ending in `/` match only
    /// directories). Warnings about attribute files go to
    /// [`Repository::take_diagnostics`].
    pub fn check(
        &mut self,
        path: impl AsRef<[u8]>,
    ) -> impl ExactSizeIterator<Item = (&BStr, AttrValue<'_>)> + '_ {
        self.lookup(path.as_ref());
        let this = &*self;
        self.names
            .iter()
            .map(move |(name, id)| (name.as_bstr(), AttrValue::from_state(this.state(*id))))
    }

    /// The state of the first attribute of the checker for `path`
    /// (without converting it to an [`AttrValue`]).
    pub(crate) fn first_state(&mut self, path: &[u8]) -> &State {
        self.lookup(path);
        self.state(self.names[0].1)
    }

    /// All attributes `path` has that are not unspecified, in the order
    /// their names were first seen (`git check-attr --all`).
    pub fn check_all(
        &mut self,
        path: impl AsRef<[u8]>,
    ) -> impl Iterator<Item = (&BStr, AttrValue<'_>)> + '_ {
        self.lookup(path.as_ref());
        let attrs = &self.attrs;
        self.out
            .specified()
            .map(move |(id, state)| (attrs.name(id).as_bstr(), AttrValue::from_state(state)))
    }
}

/// A warning of the attribute code (whole lines, some with `warning: `).
pub(crate) fn attr_warning(w: String) -> Diagnostic {
    Diagnostic {
        level: Level::Warning,
        text: match w.strip_prefix("warning: ") {
            Some(rest) => rest.to_string(),
            None => w,
        },
    }
}

/// A diagnostic of `rgit-porcelain` as one of this crate.
pub(crate) fn diagnostic(d: rgit_porcelain::Diagnostic) -> Diagnostic {
    let level = match d.level {
        rgit_porcelain::Level::Hint => Level::Hint,
        rgit_porcelain::Level::Warning => Level::Warning,
        _ => Level::Error,
    };
    Diagnostic {
        level,
        text: d.text,
    }
}

/// A failed conversion of `path`: `before` are the messages collected
/// up to the failure.
pub(crate) fn conversion_error(
    path: &[u8],
    e: rgit_porcelain::Error,
    before: Vec<rgit_porcelain::Diagnostic>,
) -> Error {
    let message = e.to_string();
    let (_, own) = e.into_parts();
    Error::Conversion {
        path: path.into(),
        message,
        diagnostics: before.into_iter().chain(own).map(diagnostic).collect(),
    }
}

/// Converts file content between the work tree and the repository for
/// many paths; made by [`Repository::content_converter`].
///
/// It reads the attributes and the configuration once and keeps the
/// long-running `process` filter drivers it starts until it is dropped,
/// so converting many files costs one filter process, not one per file.
/// Messages (`warning: CRLF will be replaced by LF ...`, `error: external
/// filter ... failed`) go to [`Repository::take_diagnostics`].
///
/// The conversion takes and returns whole buffers, as the conversion code
/// below it works on whole buffers; the input buffer is reused where the
/// content does not change.
///
/// ```no_run
/// # fn main() -> rgit::Result<()> {
/// let repo = rgit::Repository::open(".")?;
/// let converter = repo.content_converter()?;
/// for path in ["README.md", "src/lib.rs"] {
///     let data = std::fs::read(repo.work_dir().unwrap().join(path)).unwrap();
///     let blob = converter.to_git(path, data)?;
///     println!("{path}: {} bytes in the repository", blob.len());
/// }
/// # Ok(())
/// # }
/// ```
pub struct ContentConverter<'r> {
    repo: &'r Repository,
    inner: Converter<&'r ObjectDatabase, Box<Index>>,
}

impl std::fmt::Debug for ContentConverter<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ContentConverter").finish_non_exhaustive()
    }
}

impl ContentConverter<'_> {
    fn flush_diagnostics(&self) {
        let d = self.inner.take_diagnostics();
        if !d.is_empty() {
            self.repo.push_diagnostics(d.into_iter().map(diagnostic));
        }
    }

    fn result(&self, path: &[u8], r: rgit_porcelain::Result<Vec<u8>>) -> Result<Vec<u8>> {
        match r {
            Ok(d) => {
                self.flush_diagnostics();
                Ok(d)
            }
            Err(e) => Err(conversion_error(path, e, self.inner.take_diagnostics())),
        }
    }

    /// The repository form of `data`, the content of the work tree file
    /// `path` (relative to the top, `/`-separated), as `git add` stores
    /// it: the `clean` or `process` filter driver, then
    /// `working-tree-encoding`, line endings (`text`, `eol`,
    /// `core.autocrlf`) and `ident`. `core.safecrlf` applies as
    /// configured.
    ///
    /// # Errors
    /// [`Error::Conversion`] if a `required` filter driver fails, the
    /// content is not in its `working-tree-encoding`, or
    /// `core.safecrlf=true` refuses an irreversible line ending
    /// conversion.
    pub fn to_git(&self, path: impl AsRef<[u8]>, data: impl Into<Vec<u8>>) -> Result<Vec<u8>> {
        let path = path.as_ref();
        let opts = self.inner.store_options();
        let r = self.inner.to_git(path, data.into(), opts);
        self.result(path, r)
    }

    /// The work tree form of `data`, a blob checked out to `path`, as
    /// `git checkout` writes it: `ident`, line endings and
    /// `working-tree-encoding`, then the `smudge` or `process` filter
    /// driver. The blob's id (for `ident` and `process` filters) is
    /// computed when needed.
    ///
    /// # Errors
    /// [`Error::Conversion`] if a `required` filter driver fails.
    pub fn to_worktree(&self, path: impl AsRef<[u8]>, data: impl Into<Vec<u8>>) -> Result<Vec<u8>> {
        let path = path.as_ref();
        let r = self.inner.to_worktree(path, data.into(), None);
        self.result(path, r)
    }

    /// Whether content of `path` changes at all on its way in or out
    /// (some conversion attribute or a configured filter driver applies).
    /// Content of paths for which this is `false` can be copied as it is.
    pub fn converts(&self, path: impl AsRef<[u8]>) -> bool {
        self.inner.converts(path.as_ref())
    }
}

/// Ends the `process` filters; what they report goes to
/// [`Repository::take_diagnostics`].
impl Drop for ContentConverter<'_> {
    fn drop(&mut self) {
        self.inner.finish();
        self.flush_diagnostics();
    }
}

impl Repository {
    /// The attribute files outside the work tree, read through the
    /// environment of the handle.
    pub(crate) fn attribute_options(&self) -> rgit_attr::Options {
        content::attribute_options(&self.config, Some(self.common_dir()), &*self.env)
    }

    /// A checker for the attributes `names` (gitattributes(5)) of paths,
    /// with `.gitattributes` files from `source`.
    ///
    /// The computed attribute `builtin_objectmode` is the mode the path
    /// has: that of the file in the work tree (`100644`, `100755`,
    /// `120000`, `040000` for a directory, `160000` for a checked-out
    /// submodule), else that of its index entry ([`AttributeSource::Index`]
    /// and bare repositories: the index entry only); unspecified when there
    /// is neither (where `git check-attr` stops with `unable to stat`).
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new())?;
    /// std::fs::write(dir.path().join("notes.txt"), "x\n").unwrap();
    /// let found = repo.attributes("notes.txt", ["builtin_objectmode"])?;
    /// assert_eq!(found[0].1, rgit::AttrState::Value("100644".into()));
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new())?;
    /// std::fs::write(dir.path().join(".gitattributes"), "*.c diff=cpp\n*.png -text\n").unwrap();
    ///
    /// let mut checker = repo.attribute_checker(["diff", "text"], rgit::AttributeSource::WorkTree)?;
    /// let found: Vec<_> = checker.check("lib/a.c").map(|(_, v)| v.to_state()).collect();
    /// assert_eq!(found, [rgit::AttrState::Value("cpp".into()), rgit::AttrState::Unspecified]);
    /// assert!(checker.check("logo.png").nth(1).unwrap().1.is_unset());
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidAttribute`] for a name that is not valid;
    /// [`Error::Corrupt`] if the index cannot be read (sources
    /// [`AttributeSource::WorkTree`] and [`AttributeSource::Index`], and
    /// for `builtin_objectmode`).
    pub fn attribute_checker<N: AsRef<[u8]>>(
        &self,
        names: impl IntoIterator<Item = N>,
        source: AttributeSource,
    ) -> Result<AttributeChecker<'_>> {
        let odb: &ObjectDatabase = &self.odb;
        let source_kind = source;
        let mut object_mode = None;
        let source = match source {
            AttributeSource::Tree(id) => {
                Source::Tree(Some(self.rev_parse(format!("{id}^{{tree}}"))?), odb)
            }
            AttributeSource::Index => Source::Snapshot {
                root: None,
                index: rgit_attr::snapshot(&self.read_index()?, odb),
                order: Order::WorkTreeFirst,
            },
            AttributeSource::WorkTree => match self.attr_tree() {
                Some(tree) => Source::Tree(tree, odb),
                None => match self.work_dir() {
                    Some(root) => Source::Snapshot {
                        root: Some(root.to_path_buf()),
                        index: rgit_attr::snapshot(&self.read_index()?, odb),
                        order: Order::WorkTreeFirst,
                    },
                    None => Source::None,
                },
            },
        };
        let mut attrs = Attributes::new(&self.attribute_options(), source);
        let mut ids = Vec::new();
        for name in names {
            let name = name.as_ref();
            if !rgit_attr::is_valid_name(name) {
                return Err(Error::InvalidAttribute { name: name.into() });
            }
            let id = attrs.id(name);
            if name == rgit_attr::BUILTIN_OBJECTMODE && object_mode.is_none() {
                object_mode = Some(ObjectMode {
                    id,
                    root: match source_kind {
                        AttributeSource::Index => None,
                        _ => self.work_dir().map(std::path::Path::to_path_buf),
                    },
                    index: self.read_index()?,
                    state: State::Unspecified,
                });
            }
            ids.push((BString::from(name), id));
        }
        let mut checker = AttributeChecker {
            repo: self,
            attrs,
            names: ids,
            out: Outcome::default(),
            object_mode,
        };
        checker.forward_warnings();
        Ok(checker)
    }

    /// The tree `attr.tree` names: `None` when it is unset or names
    /// nothing, `Some(None)` (the empty tree) when it names something
    /// that is not a tree-ish (as git does).
    pub(crate) fn attr_tree(&self) -> Option<Option<rgit_hash::ObjectId>> {
        let name = self.config.string("attr.tree").ok().flatten()?;
        let name = name.to_vec();
        self.rev_parse(&name).ok()?;
        let mut peel = name;
        peel.extend_from_slice(b"^{tree}");
        Some(self.rev_parse(&peel).ok())
    }

    /// The attributes `names` of one `path` ([`AttributeSource::WorkTree`]);
    /// for many paths make one [`Repository::attribute_checker`] instead.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new())?;
    /// std::fs::write(dir.path().join(".gitattributes"), "*.sh eol=lf\n").unwrap();
    /// let found = repo.attributes("run.sh", ["eol"])?;
    /// assert_eq!(found, [("eol".into(), rgit::AttrState::Value("lf".into()))]);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// See [`Repository::attribute_checker`].
    pub fn attributes<N: AsRef<[u8]>>(
        &self,
        path: impl AsRef<[u8]>,
        names: impl IntoIterator<Item = N>,
    ) -> Result<Vec<(BString, AttrState)>> {
        let mut checker = self.attribute_checker(names, AttributeSource::WorkTree)?;
        Ok(checker
            .check(path)
            .map(|(name, value)| (name.to_owned(), value.to_state()))
            .collect())
    }

    /// A converter of file content between the work tree and the
    /// repository for many paths (see [`ContentConverter`]).
    /// `.gitattributes` come from the work tree, with the index as the
    /// fall-back (from the index alone in a bare repository).
    ///
    /// # Errors
    /// [`Error::Config`] for an invalid `core.autocrlf` or
    /// `core.safecrlf`; [`Error::Corrupt`] if the index cannot be read.
    pub fn content_converter(&self) -> Result<ContentConverter<'_>> {
        let index = Box::new(self.read_index()?);
        let inner = Converter::new(
            &self.config,
            &self.attribute_options(),
            self.work_dir().map(std::path::Path::to_path_buf),
            self.git_dir(),
            &*self.odb,
            Some(index),
            Order::WorkTreeFirst,
        )
        .map_err(Error::config)?
        .child_env(self.repo.child_env.clone());
        let converter = ContentConverter { repo: self, inner };
        converter.flush_diagnostics();
        Ok(converter)
    }

    /// The repository form of the work tree content `data` of `path`
    /// ([`ContentConverter::to_git`]): what `git add` would store.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new())?;
    /// std::fs::write(dir.path().join(".gitattributes"), "*.txt text\n").unwrap();
    /// assert_eq!(repo.convert_to_git("a.txt", "one\r\ntwo\r\n")?, b"one\ntwo\n");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// Each call reads the attributes and starts filters afresh; for many
    /// files use [`Repository::content_converter`].
    ///
    /// # Errors
    /// See [`Repository::content_converter`] and
    /// [`ContentConverter::to_git`].
    pub fn convert_to_git(
        &self,
        path: impl AsRef<[u8]>,
        data: impl Into<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        self.content_converter()?.to_git(path, data)
    }

    /// The work tree form of the blob content `data` checked out to
    /// `path` ([`ContentConverter::to_worktree`]): what `git checkout`
    /// would write.
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new())?;
    /// std::fs::write(dir.path().join(".gitattributes"), "*.bat eol=crlf\n").unwrap();
    /// assert_eq!(repo.convert_to_worktree("run.bat", "a\nb\n")?, b"a\r\nb\r\n");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// See [`Repository::content_converter`] and
    /// [`ContentConverter::to_worktree`].
    pub fn convert_to_worktree(
        &self,
        path: impl AsRef<[u8]>,
        data: impl Into<Vec<u8>>,
    ) -> Result<Vec<u8>> {
        self.content_converter()?.to_worktree(path, data)
    }
}
