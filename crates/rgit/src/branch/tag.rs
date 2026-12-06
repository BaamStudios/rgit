// SPDX-License-Identifier: MIT
//! Tags: listing, creating (lightweight and annotated) and deleting.

use bstr::{BStr, BString, ByteSlice};
use rgit_hash::ObjectId;
use rgit_porcelain::ref_update::ObjectInfo;
use rgit_refs::{IterItem, Peeled};

use rgit_commit::message::Cleanup;

use super::{Kinds, transaction_error};
use crate::MessageCleanup;
use crate::error::Diagnostic;
use crate::refs::{RefItems, api_name_owned, backend_name};
use crate::{Error, Repository, Result};

/// A tag, as [`Repository::tags`] lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct TagReference {
    /// The full name (`refs/tags/v1.0`).
    pub name: BString,
    /// What the reference holds: the tag object of an annotated tag, the
    /// tagged object itself for a lightweight one.
    pub id: ObjectId,
    /// The object the tag finally points to (`v1.0^{}`); equal to `id`
    /// for a lightweight tag.
    pub target: ObjectId,
}

impl TagReference {
    /// The name without `refs/tags/` (`v1.0`).
    #[must_use]
    pub fn shorthand(&self) -> &BStr {
        self.name
            .strip_prefix(b"refs/tags/")
            .unwrap_or(&self.name)
            .as_bstr()
    }

    /// Whether this is an annotated tag (a tag object).
    #[must_use]
    pub fn is_annotated(&self) -> bool {
        self.id != self.target
    }
}

/// The tags of [`Repository::tags`], sorted by name: an iterator of
/// [`TagReference`].
pub struct Tags<'r> {
    kinds: Kinds<'r>,
    items: RefItems<'r>,
}

impl std::fmt::Debug for Tags<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Tags").finish_non_exhaustive()
    }
}

impl Iterator for Tags<'_> {
    type Item = TagReference;

    fn next(&mut self) -> Option<TagReference> {
        loop {
            let IterItem::Ref(r) = self.items.next()? else {
                continue;
            };
            // A symbolic reference that leads nowhere is no tag.
            let Some(id) = r.oid else {
                continue;
            };
            // `packed-refs` often knows the peeled value; otherwise the
            // object is looked at (its header only, unless it is a tag).
            let target = match r.peeled {
                Peeled::NotTag => id,
                Peeled::Tag(target) => target,
                Peeled::Unknown => self.kinds.peel_tag(&id).unwrap_or(id),
            };
            return Some(TagReference {
                name: api_name_owned(r.name),
                id,
                target,
            });
        }
    }
}

impl std::iter::FusedIterator for Tags<'_> {}

/// Signs a tag for [`TagOptions::sign`]: gets the bytes of the tag
/// object without signature and returns the signature to append (an
/// ASCII-armored OpenPGP, SSH or X.509 signature), or an error text.
pub type TagSigner = Box<dyn FnMut(&[u8]) -> std::result::Result<Vec<u8>, String> + Send>;

/// How [`Repository::create_tag`] makes a tag.
#[derive(Default)]
#[must_use]
pub struct TagOptions {
    message: Option<BString>,
    cleanup: Option<MessageCleanup>,
    force: bool,
    create_reflog: bool,
    run_hooks: bool,
    cancel: Option<crate::Cancel>,
    signer: Option<TagSigner>,
    /// `-u <key>` / `-s`: `Some(None)` is the default key.
    program_key: Option<Option<String>>,
    config_signing: bool,
}

impl std::fmt::Debug for TagOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TagOptions")
            .field("message", &self.message)
            .field("cleanup", &self.cleanup)
            .field("force", &self.force)
            .field("create_reflog", &self.create_reflog)
            .field("run_hooks", &self.run_hooks)
            .field("signed", &self.signer.is_some())
            .field("program_key", &self.program_key)
            .field("config_signing", &self.config_signing)
            .field("cancel", &self.cancel)
            .finish()
    }
}

impl TagOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::TagOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    pub fn cancel(mut self, cancel: crate::Cancel) -> TagOptions {
        self.cancel = Some(cancel);
        self
    }

    /// A lightweight tag (`git tag <name> <target>`), not replacing an
    /// existing one.
    pub fn new() -> TagOptions {
        TagOptions::default()
    }

    /// Makes an annotated tag with this message (`git tag -a -m`): a tag
    /// object with the committer of the configuration and environment as
    /// tagger. The message is cleaned up as [`TagOptions::cleanup`] says.
    pub fn message(mut self, message: impl Into<BString>) -> TagOptions {
        self.message = Some(message.into());
        self
    }

    /// How the message is cleaned up (`git tag --cleanup`); by default
    /// [`MessageCleanup::Strip`], as `git tag` does.
    pub fn cleanup(mut self, cleanup: MessageCleanup) -> TagOptions {
        self.cleanup = Some(cleanup);
        self
    }

    /// Replaces a tag of the same name (`git tag -f`).
    pub fn force(mut self, force: bool) -> TagOptions {
        self.force = force;
        self
    }

    /// Creates the tag's reflog whatever `core.logAllRefUpdates` says
    /// (`--create-reflog`).
    pub fn create_reflog(mut self, yes: bool) -> TagOptions {
        self.create_reflog = yes;
        self
    }

    /// Runs the `reference-transaction` hook, as `git tag` does (default:
    /// no hooks). What it writes goes to [`Repository::take_diagnostics`].
    pub fn run_hooks(mut self, yes: bool) -> TagOptions {
        self.run_hooks = yes;
        self
    }

    /// Signs the annotated tag with `signer` (`git tag -s` with a program
    /// of your own): it gets the tag object without signature and returns
    /// the signature (ASCII-armored, ending with a newline), which is
    /// appended to the message. Needs [`TagOptions::message`]. Takes
    /// precedence over [`TagOptions::sign_with_key`].
    ///
    /// ```
    /// let options = rgit::TagOptions::new()
    ///     .message("Release 1.0")
    ///     .sign(Box::new(|payload: &[u8]| {
    ///         // Hand `payload` to the signing program of your choice.
    ///         let _ = payload;
    ///         Ok(b"-----BEGIN PGP SIGNATURE-----\n...\n-----END PGP SIGNATURE-----\n".to_vec())
    ///     }));
    /// ```
    pub fn sign(mut self, signer: TagSigner) -> TagOptions {
        self.signer = Some(signer);
        self
    }

    /// Signs the annotated tag with the configured program (`git tag -s`,
    /// `-u <key>`): `gpg.format` chooses `gpg`, `gpgsm` or `ssh-keygen`
    /// (`gpg.program`, `gpg.<format>.program`), `key` the key (`None`:
    /// `user.signingKey`, else the tagger identity, for SSH
    /// `gpg.ssh.defaultKeyCommand`). The programs run in the top of the
    /// work tree. Needs [`TagOptions::message`]. This is the signing code
    /// of `rgit tag -s` (`rgit_porcelain::signing`).
    ///
    /// ```
    /// let options = rgit::TagOptions::new()
    ///     .message("Release 1.0")
    ///     .sign_with_key(Some("ABCD1234"));
    /// ```
    pub fn sign_with_key(mut self, key: Option<&str>) -> TagOptions {
        self.program_key = Some(key.map(str::to_owned));
        self
    }

    /// Reads `tag.gpgSign` (opt-in): when it is true, an annotated tag is
    /// signed with the configured program and `user.signingKey` as
    /// `git tag -a` does; `tag.forceSignAnnotated` the same. Off by
    /// default: a library call runs no programs unless asked to.
    ///
    /// ```
    /// let options = rgit::TagOptions::new().message("Release").config_signing(true);
    /// ```
    pub fn config_signing(mut self, yes: bool) -> TagOptions {
        self.config_signing = yes;
        self
    }
}

impl Repository {
    /// The tags, sorted by name (`git tag -l`), with the object each one
    /// finally points to.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// for tag in repo.tags()? {
    ///     let kind = if tag.is_annotated() { "annotated" } else { "lightweight" };
    ///     println!("{} {} ({kind})", tag.shorthand(), tag.target);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::Corrupt`] if the references cannot be listed.
    pub fn tags(&self) -> Result<Tags<'_>> {
        Ok(Tags {
            kinds: Kinds(&self.odb),
            items: self.reference_items(b"refs/tags/")?,
        })
    }

    /// Creates tag `name` (short, `v1.0`) for the object `target` names
    /// (any revision expression), lightweight or annotated as `options`
    /// say, with git's reflog message (`tag: tagging <id> (<subject>,
    /// <date>)`). Returns what the new reference holds (the tag object of
    /// an annotated tag).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// use rgit::TagOptions;
    ///
    /// let repo = rgit::Repository::open(".")?;
    /// repo.create_tag("v1.0", "HEAD", TagOptions::new().message("Release 1.0"))?;
    /// repo.create_tag("last-good", "HEAD~3", TagOptions::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidRefName`] for a name that is not valid,
    /// [`Error::RevisionNotFound`] for a target that names nothing,
    /// [`Error::Conflict`] if the tag exists (without
    /// [`TagOptions::force`]), the message is empty after the cleanup, or
    /// a hook refused; [`Error::Config`] if an annotated tag needs a tagger
    /// and no identity is configured; [`Error::Locked`].
    pub fn create_tag(
        &self,
        name: impl AsRef<[u8]>,
        target: impl AsRef<[u8]>,
        mut options: TagOptions,
    ) -> Result<ObjectId> {
        crate::cancel::check(options.cancel.as_ref())?;
        use rgit_porcelain::messages::tag as msg;
        let name_bytes = name.as_ref();
        let short = &*backend_name(name_bytes);
        let full = rgit_porcelain::tag::refname(short).map_err(|_| Error::InvalidRefName {
            name: name_bytes.into(),
        })?;
        let object = self.rev_parse(target.as_ref())?;
        let store = self.ref_store()?;
        let old = rgit_porcelain::tag::existing(&store, &full);
        let refuse = |message: String| Error::Conflict {
            message,
            paths: Vec::new(),
            diagnostics: Vec::new(),
        };
        if old.is_some() && !options.force {
            return Err(refuse(msg::already_exists(&rgit_bstr::lossy(short))));
        }
        let kind = Kinds(&self.odb)
            .kind(&object)
            .ok_or(Error::ObjectNotFound { id: object })?;
        let id = match options.message.take() {
            None if options.signer.is_some() || options.program_key.is_some() => {
                return Err(Error::InvalidArgument {
                    argument: "sign".into(),
                    message: "a signed tag needs a message".into(),
                });
            }
            None => object,
            Some(message) => {
                let mode = match options.cleanup.unwrap_or(MessageCleanup::Strip) {
                    MessageCleanup::Whitespace => Cleanup::Whitespace,
                    MessageCleanup::Verbatim => Cleanup::Verbatim,
                    _ => Cleanup::Strip,
                };
                let comment = rgit_porcelain::tag::comment_string(&self.config);
                let cleaned = rgit_porcelain::tag::cleanup(&message, mode, &comment);
                if cleaned.is_empty() && mode != Cleanup::Verbatim {
                    return Err(refuse(msg::NO_TAG_MESSAGE.to_owned()));
                }
                let tagger = self.tagger()?;
                let tag = rgit_porcelain::tag::NewTag {
                    name: short,
                    target: object,
                    kind,
                    tagger: &tagger,
                    message: &cleaned,
                };
                self.write_tag_object(&tag, &mut options)?
            }
        };
        let abbrev = rgit_porcelain::default_abbrev(&self.config, self.object_format(), || {
            self.repo.approximate_object_count()
        });
        let reflog = rgit_porcelain::tag::reflog_message(&self.repo, &object, kind, abbrev);
        crate::cancel::check(options.cancel.as_ref())?;
        let hooks = self.ref_hooks(options.run_hooks)?;
        let kinds = Kinds(&self.odb);
        let mut update_hooks = self.update_hooks(&kinds, hooks.as_ref())?;
        rgit_porcelain::tag::update(
            &store,
            &mut update_hooks,
            &full,
            id,
            old,
            &reflog,
            options.create_reflog,
        )
        .map_err(transaction_error)?;
        Ok(id)
    }

    /// Writes the tag object `tag`, signed as `options` say.
    fn write_tag_object(
        &self,
        tag: &rgit_porcelain::tag::NewTag<'_>,
        options: &mut TagOptions,
    ) -> Result<ObjectId> {
        use rgit_porcelain::signing::UNABLE_TO_SIGN_TAG;
        let flag = |key: &str| self.config.bool(key).ok().flatten() == Some(true);
        let program_key = options.program_key.take().or_else(|| {
            (options.config_signing && (flag("tag.gpgsign") || flag("tag.forcesignannotated")))
                .then_some(None)
        });
        let program = match (&options.signer, program_key) {
            (None, Some(key)) => Some(self.program_signer(
                key,
                format!(
                    "{} <{}>",
                    BStr::new(&tag.tagger.name),
                    BStr::new(&tag.tagger.email)
                ),
            )?),
            _ => None,
        };
        let signing = options.signer.is_some() || program.is_some();
        let mut callback = options.signer.take();
        let mut sign = |data: &[u8]| -> std::result::Result<Vec<u8>, String> {
            match (&mut callback, &program) {
                (Some(f), _) => f(data),
                (None, Some(p)) => p.sign(data),
                (None, None) => Ok(Vec::new()),
            }
        };
        let sign: Option<rgit_porcelain::tag::Sign<'_, String>> =
            if signing { Some(&mut sign) } else { None };
        rgit_porcelain::tag::write_object(&self.repo, tag, sign).map_err(|e| match e {
            rgit_porcelain::tag::ObjectError::Sign(text) => program
                .as_ref()
                .and_then(|p| p.error(UNABLE_TO_SIGN_TAG))
                .unwrap_or_else(|| Error::Refused {
                    message: UNABLE_TO_SIGN_TAG.to_owned(),
                    diagnostics: if text.is_empty() {
                        Vec::new()
                    } else {
                        vec![Diagnostic {
                            level: crate::Level::Error,
                            text,
                        }]
                    },
                }),
            rgit_porcelain::tag::ObjectError::Fatal(e) => Error::corrupt_message(e.to_string()),
            _ => Error::corrupt_message("tag object".to_owned()),
        })
    }

    /// The tagger of a new annotated tag: the committer of the
    /// configuration and environment.
    fn tagger(&self) -> Result<rgit_object::Signature> {
        let ident = rgit_ident::IdentConfig::from_config(&self.config)
            .map_err(|e| Error::config(e.to_string()))?;
        let tagger = rgit_ident::Resolver::new(&ident, &*self.env)
            .ident(rgit_ident::Role::Committer, rgit_ident::Strictness::Strict)
            .map_err(|e| Error::config(e.to_string()))?;
        let raw = tagger.to_bstring();
        rgit_object::SignatureRef::parse(&raw)
            .and_then(|s| s.to_owned())
            .ok_or_else(|| Error::config(raw.to_str_lossy()))
    }

    /// Deletes tag `name` (short) like `git tag -d` and returns what it
    /// held.
    ///
    /// # Errors
    /// [`Error::ReferenceNotFound`] if there is no such tag,
    /// [`Error::Locked`].
    pub fn delete_tag(&self, name: impl AsRef<[u8]>) -> Result<ObjectId> {
        self.delete_tag_cancellable(name.as_ref(), None)
    }

    /// [`Repository::delete_tag`] that stops with [`Error::Cancelled`]
    /// before it changes anything when `cancel` is cancelled.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open(".")?;
    /// repo.delete_tag_with("v0.1", &rgit::Cancel::new())?;
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::delete_tag`], and [`Error::Cancelled`].
    pub fn delete_tag_with(
        &self,
        name: impl AsRef<[u8]>,
        cancel: &crate::Cancel,
    ) -> Result<ObjectId> {
        self.delete_tag_cancellable(name.as_ref(), Some(cancel))
    }

    fn delete_tag_cancellable(
        &self,
        name: &[u8],
        cancel: Option<&crate::Cancel>,
    ) -> Result<ObjectId> {
        crate::cancel::check(cancel)?;
        let name_bytes = name;
        let short = &*backend_name(name_bytes);
        let store = self.ref_store()?;
        let names = [short.to_owned()];
        let (found, _) = rgit_porcelain::tag::find(&store, &names);
        let Some(&(_, id)) = found.first() else {
            return Err(Error::ReferenceNotFound {
                name: name_bytes.into(),
                message: rgit_porcelain::messages::tag::not_found(&name_bytes.to_str_lossy()),
            });
        };
        let kinds = Kinds(&self.odb);
        let mut hooks = self.update_hooks(&kinds, None)?;
        rgit_porcelain::tag::delete(&store, &mut hooks, self.object_format(), &found).map_err(
            |e| match e {
                rgit_porcelain::tag::DeleteError::Name(e)
                | rgit_porcelain::tag::DeleteError::Failed(e) => transaction_error(e),
                _ => Error::corrupt_message("tag deletion".to_owned()),
            },
        )?;
        Ok(id)
    }
}
