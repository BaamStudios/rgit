// SPDX-License-Identifier: MIT
//! Writing a commit for a tree, without an index, a work tree or a
//! reference: [`Repository::commit_tree`] (`git commit-tree`).

use bstr::BString;
use rgit_commit::NewCommit as RawNewCommit;
use rgit_hash::ObjectId;
use rgit_object::ObjectKind as RawKind;

use crate::error::Diagnostic;
use crate::{CommitSigner, Error, Repository, Result, Signature};

/// What [`Repository::commit_tree`] writes: a commit for `tree`.
///
/// ```
/// # fn main() -> rgit::Result<()> {
/// # let dir = tempfile::tempdir().unwrap();
/// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new()
///     .bare(true)
///     .open_options(rgit::OpenOptions::isolated()))?;
/// let tree = repo.tree_editor(None)?.write()?;
/// let who = rgit::Signature::new("Jo", "jo@example.com")
///     .with_time(rgit::Time { seconds: 1_700_000_000, offset_minutes: 60 });
///
/// let root = repo.commit_tree(rgit::NewCommit::new(tree, who.clone(), who.clone(), "root\n"))?;
/// let child = repo.commit_tree(
///     rgit::NewCommit::new(tree, who.clone(), who, "child\n")
///         .parent(root)
///         // The host signs; the closure gets the exact bytes and returns
///         // the signature that goes into the `gpgsig` header.
///         .sign(Box::new(|payload: &[u8]| {
///             assert!(payload.starts_with(b"tree "));
///             Ok(b"-----BEGIN SIGNATURE-----\nc2ln\n-----END SIGNATURE-----\n".to_vec())
///         })),
/// )?;
/// assert_eq!(repo.find_commit(&child)?.parents, vec![root]);
/// # Ok(())
/// # }
/// ```
#[must_use]
pub struct NewCommit {
    tree: ObjectId,
    parents: Vec<ObjectId>,
    author: Signature,
    committer: Signature,
    message: BString,
    encoding: Option<BString>,
    signer: Option<CommitSigner>,
}

impl std::fmt::Debug for NewCommit {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("NewCommit")
            .field("tree", &self.tree)
            .field("parents", &self.parents)
            .field("author", &self.author)
            .field("committer", &self.committer)
            .field("message", &self.message)
            .field("encoding", &self.encoding)
            .field("signed", &self.signer.is_some())
            .finish()
    }
}

impl NewCommit {
    /// A commit for `tree` without parents. The identities need a date
    /// ([`Signature::with_time`]); the message is stored exactly as given (no
    /// clean-up, no trailing line feed added).
    pub fn new(
        tree: ObjectId,
        author: Signature,
        committer: Signature,
        message: impl Into<BString>,
    ) -> NewCommit {
        NewCommit {
            tree,
            parents: Vec::new(),
            author,
            committer,
            message: message.into(),
            encoding: None,
            signer: None,
        }
    }

    /// Add a parent (the first one added is the first parent). A parent
    /// that is there already is ignored, like `git commit-tree` does.
    pub fn parent(mut self, parent: ObjectId) -> NewCommit {
        self.parents.push(parent);
        self
    }

    /// Set the parents.
    pub fn parents(mut self, parents: impl IntoIterator<Item = ObjectId>) -> NewCommit {
        self.parents = parents.into_iter().collect();
        self
    }

    /// Record the encoding of the message in an `encoding` header (the
    /// message is not converted; `i18n.commitEncoding`).
    pub fn encoding(mut self, encoding: impl Into<BString>) -> NewCommit {
        self.encoding = Some(encoding.into());
        self
    }

    /// Sign the commit (`git commit-tree -S`): the callback gets the
    /// bytes of the commit as they are written without a signature and
    /// returns the signature, which becomes the `gpgsig` header
    /// (`gpgsig-sha256` in a SHA-256 repository) after the trailing line
    /// feeds are cut. An `Err` stops the commit: [`Error::Refused`].
    pub fn sign(mut self, signer: CommitSigner) -> NewCommit {
        self.signer = Some(signer);
        self
    }
}

fn identity(who: &Signature, role: &str) -> Result<rgit_object::Signature> {
    let bad = |what: &str| Error::InvalidArgument {
        argument: format!("{role}: {} <{}>", who.name, who.email),
        message: format!("{role}: {what}"),
    };
    if who.name.is_empty() {
        return Err(bad("empty ident name not allowed"));
    }
    if [&who.name, &who.email]
        .iter()
        .any(|s| s.iter().any(|b| matches!(b, b'<' | b'>' | b'\n' | 0)))
    {
        return Err(bad(
            "name and address must not contain <, >, a line feed or NUL",
        ));
    }
    let Some(t) = who.time else {
        return Err(bad("a date is needed"));
    };
    Ok(rgit_object::Signature {
        name: who.name.to_vec(),
        email: who.email.to_vec(),
        time: rgit_object::Time::new(t.seconds, t.offset_minutes),
    })
}

impl Repository {
    /// Write a commit for a tree and return its id (`git commit-tree`):
    /// nothing else is touched, no reference, index or work tree, so it
    /// works in a bare repository. Hooks, configuration and the
    /// environment of the handle play no part: everything comes from
    /// `commit`. Build the tree with [`Repository::tree_editor`].
    ///
    /// ```
    /// # fn main() -> rgit::Result<()> {
    /// # let dir = tempfile::tempdir().unwrap();
    /// let repo = rgit::Repository::init(dir.path(), rgit::InitOptions::new()
    ///     .bare(true)
    ///     .open_options(rgit::OpenOptions::isolated()))?;
    /// let tree = repo.tree_editor(None)?.write()?;
    /// let who = rgit::Signature::new("Jo", "jo@example.com")
    ///     .with_time(rgit::Time { seconds: 1_700_000_000, offset_minutes: 0 });
    /// let id = repo.commit_tree(rgit::NewCommit::new(tree, who.clone(), who, "empty\n"))?;
    /// assert_eq!(repo.find_commit(&id)?.summary(), "empty");
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] if the tree or a parent is missing;
    /// [`Error::Corrupt`] if they are not a tree and commits;
    /// [`Error::InvalidArgument`] for an identity without name or date
    /// or with `<`, `>`, a line feed or NUL in it, and for an id of the
    /// other hash; [`Error::Refused`] if the signing callback fails (its
    /// text is the diagnostic); [`Error::Io`] if the object cannot be
    /// written.
    pub fn commit_tree(&self, commit: NewCommit) -> Result<ObjectId> {
        let NewCommit {
            tree,
            parents,
            author,
            committer,
            message,
            encoding,
            signer,
        } = commit;
        let format = self.object_format();
        for id in std::iter::once(&tree).chain(&parents) {
            if id.kind() != format {
                return Err(Error::InvalidArgument {
                    argument: id.to_string(),
                    message: format!("object id of another hash than the repository's ({format})"),
                });
            }
        }
        let author = identity(&author, "author")?;
        let committer = identity(&committer, "committer")?;
        self.read_kind(&tree, RawKind::Tree)?;
        let mut unique: Vec<ObjectId> = Vec::with_capacity(parents.len());
        for p in parents {
            if !unique.contains(&p) {
                self.read_kind(&p, RawKind::Commit)?;
                unique.push(p);
            }
        }
        let mut raw = RawNewCommit {
            tree,
            parents: &unique,
            author: &author,
            committer: &committer,
            encoding: encoding.as_deref().map(|e| &e[..]),
            message: &message,
        }
        .to_commit();
        if let Some(mut sign) = signer {
            match sign(&raw.serialize()) {
                Ok(signature) => rgit_porcelain::commit::add_signature(&mut raw, format, signature),
                Err(text) => {
                    return Err(Error::Refused {
                        message: rgit_porcelain::messages::FAILED_TO_WRITE_COMMIT.to_string(),
                        diagnostics: if text.is_empty() {
                            Vec::new()
                        } else {
                            vec![Diagnostic {
                                level: crate::Level::Error,
                                text,
                            }]
                        },
                    });
                }
            }
        }
        self.odb
            .write(RawKind::Commit, &raw.serialize())
            .map_err(|e| self.write_error(e))
    }
}

const _: () = {
    const fn sendable<T: Send>() {}
    sendable::<NewCommit>();
};
