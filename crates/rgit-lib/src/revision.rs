// SPDX-License-Identifier: MIT
//! Revision expressions (`gitrevisions(7)`): the repository as
//! `rgit-revwalk` wants to see it, and [`Repository::rev_parse`].

use std::cell::OnceCell;

use rgit_hash::ObjectId;
use rgit_index::{Index, Stage};
use rgit_odb::ObjectDatabase;
use rgit_porcelain::revision::{Config, History, Objects, Refs, WorkTree, options_lenient};
use rgit_revwalk::revision::{
    self, Flags, IndexLookup, Options, Resolver, WorkTreeInfo, WorkTreeLookup,
};

use crate::error::{Diagnostic, Level};
use crate::{Error, Repository, Result};

/// The index of a [`Repository`], read when a revision asks for it
/// (`:<path>`, `:<n>:<path>`).
struct IndexFile<'r> {
    repo: &'r Repository,
    index: OnceCell<Option<Index>>,
}

impl IndexLookup for IndexFile<'_> {
    fn entry(&self, path: &[u8], stage: u8) -> Option<ObjectId> {
        let stage = match stage {
            1 => Stage::BASE,
            2 => Stage::OURS,
            3 => Stage::THEIRS,
            _ => Stage::MERGED,
        };
        self.index
            .get_or_init(|| self.repo.read_index().ok())
            .as_ref()?
            .get(path, stage)
            .map(|e| e.id)
    }
}

/// The diagnostics a [`History`] collected (a damaged commit-graph, bad
/// lines of the graft file) as those of the facade.
pub(crate) fn history_diagnostics(history: &History) -> Vec<Diagnostic> {
    history
        .take_diagnostics()
        .into_iter()
        .map(|d| Diagnostic {
            level: match d.level {
                rgit_porcelain::Level::Warning => Level::Warning,
                rgit_porcelain::Level::Hint => Level::Hint,
                _ => Level::Error,
            },
            text: d.text,
        })
        .collect()
}

fn diagnostics(resolver: &Resolver<'_>) -> Vec<Diagnostic> {
    resolver
        .take_diagnostics()
        .into_iter()
        .map(|d| Diagnostic {
            level: match d.level {
                revision::Level::Warning => Level::Warning,
                revision::Level::Error => Level::Error,
                revision::Level::Hint => Level::Hint,
            },
            text: d.text,
        })
        .collect()
}

impl Repository {
    /// Run `f` with a resolver for this repository. Paths in revision
    /// expressions (`HEAD:src/lib.rs`, `:README`) count from the top of
    /// the work tree: the library has no current directory.
    pub(crate) fn with_resolver<T>(&self, f: impl FnOnce(&Resolver<'_>) -> T) -> T {
        self.with_resolver_on(&self.odb, f)
    }

    /// [`Repository::with_resolver`] reading objects from `odb` (the
    /// object database of a push in quarantine) instead of the handle's
    /// own; references, configuration and the commit-graph are the
    /// handle's.
    pub(crate) fn with_resolver_on<T>(
        &self,
        odb: &ObjectDatabase,
        f: impl FnOnce(&Resolver<'_>) -> T,
    ) -> T {
        let objects = Objects::new(
            odb,
            self.repo.history(),
            self.setup.common_dir.join("objects"),
        );
        let refs = Refs::with_store(self.refs.clone(), &self.setup);
        let config = Config(&self.config);
        let index = IndexFile {
            repo: self,
            index: OnceCell::new(),
        };
        let work_tree = self.work_dir().map(|top| WorkTree(top.to_path_buf()));
        let resolver = Resolver::new(
            revision::Repo {
                objects: &objects,
                refs: &refs,
                config: &config,
                index: Some(&index),
                work_tree: work_tree.as_ref().map(|w| -> &dyn WorkTreeLookup { w }),
                work_tree_info: self.work_dir().map(|top| WorkTreeInfo {
                    path: top.display().to_string(),
                    prefix: String::new(),
                    cwd_inside: true,
                }),
            },
            options_lenient(&self.config, self.object_format(), Options::default().date),
        );
        f(&resolver)
    }

    /// The objects as the revision parser and the history walk read
    /// them: through replace refs (the object database follows them),
    /// grafts, shallow boundaries and the commit-graph of the handle.
    pub(crate) fn objects(&self) -> Objects<&ObjectDatabase, &History> {
        Objects::new(
            &*self.odb,
            self.repo.history(),
            self.setup.common_dir.join("objects"),
        )
    }

    /// The error of a failed lookup of `spec`, with the reason git would
    /// give.
    pub(crate) fn revision_error(resolver: &Resolver<'_>, spec: &str, e: revision::Error) -> Error {
        let message = match e {
            revision::Error::NotFound => resolver.diagnose(spec),
            revision::Error::Fatal(message) => Some(message),
            // The repository could not be read: not a matter of the
            // expression.
            revision::Error::Lookup(e) => {
                return Error::Corrupt {
                    message: e.message(),
                    source: None,
                };
            }
        };
        // `spec` is the backend's form (bytes that are not UTF-8
        // escaped): the error gives the raw bytes back.
        let spec = crate::refs::api_name(spec);
        match message {
            Some(message) => Error::Revision {
                spec,
                message: rgit_bstr::lossy(&message).into_owned(),
                diagnostics: diagnostics(resolver),
            },
            None => Error::RevisionNotFound { spec },
        }
    }

    /// The object a revision expression names: a full or abbreviated
    /// object name, a reference (`main`, `origin/main`, `v1.0`, `HEAD`),
    /// with the suffixes of `gitrevisions(7)` (`HEAD~2`, `v1.0^{commit}`,
    /// `main@{yesterday}`, `@{upstream}`, `HEAD:src/lib.rs`, `:/fix`).
    ///
    /// The object is returned as named: `v1.0` gives the tag object of an
    /// annotated tag, `v1.0^{commit}` the commit.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// let tip = repo.rev_parse("HEAD")?;
    /// let grandparent = repo.rev_parse("HEAD~2")?;
    /// let readme = repo.rev_parse("HEAD:README.md")?;
    /// match repo.rev_parse("no-such-branch") {
    ///     Err(rgit::Error::RevisionNotFound { spec }) => eprintln!("unknown: {spec}"),
    ///     other => { other?; }
    /// }
    /// # let _ = (tip, grandparent, readme);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::RevisionNotFound`] if the expression names nothing,
    /// [`Error::Revision`] with git's message if it cannot be resolved for
    /// a more specific reason (ambiguous short id, reflog too short, no
    /// upstream, path not in the tree).
    pub fn rev_parse(&self, spec: impl AsRef<[u8]>) -> Result<ObjectId> {
        // Bytes that are not UTF-8 (in reference names) are escaped the
        // way the revision parser takes them.
        let text = &*crate::refs::backend_name(spec.as_ref());
        self.with_resolver(|resolver| {
            let result = resolver.resolve_with(text, Flags::default());
            match result {
                Ok(id) => {
                    self.push_diagnostics(diagnostics(resolver));
                    Ok(id)
                }
                Err(e) => Err(Repository::revision_error(resolver, text, e)),
            }
        })
    }
}
