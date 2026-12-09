// SPDX-License-Identifier: MIT
//! Commits as text (ADR 0005, step 6, #728): the formats of `git log
//! --pretty`/`--format` ([`Repository::commit_format`],
//! [`Repository::format_commit`]), with mailmap, the output encoding
//! (`i18n.logOutputEncoding`), date formats, notes (`%N`), decorations
//! (`%d`), trailers (`%(trailers)`) and signatures (`%G?`).
//!
//! The text is made by the code the command line uses
//! (`rgit_porcelain::pretty`), so it is the same as `git log -1
//! --format=<format> <commit>` prints (without colours).

use std::sync::OnceLock;

use bstr::BString;
use rgit_date::{DateContext, DateMode, DateStyle};
use rgit_hash::ObjectId;
use rgit_object::{Commit as RawCommit, ObjectKind};
use rgit_porcelain::messages::pretty as msg;
use rgit_porcelain::notes::{Display, DisplayOptions, DisplayRefs};
use rgit_porcelain::pretty::decorate::{Colors, Decorations, Filter, Parts};
use rgit_porcelain::pretty::mailmap::BlobLookup;
use rgit_porcelain::pretty::userformat::{self, BadColor, DescribeRequest, Item, Lookup};
use rgit_porcelain::pretty::{self, Entry, Mailmap, Pretty, PrettyError, Style, recode};
use rgit_porcelain::revision::Refs;
use rgit_porcelain::signature::{Check, Settings as SignSettings};

use crate::{DescribeOptions, Error, Repository, Result};

/// A `--pretty`/`--format` format read once for many commits; made by
/// [`Repository::commit_format`].
///
/// Formatting many commits with one `CommitFormat` reads the mailmap,
/// the notes and the decorations once.
pub struct CommitFormat<'r> {
    repo: &'r Repository,
    style: Style,
    user: Option<userformat::Settings>,
    /// The user format string and whether it ends with a newline
    /// (`tformat:`).
    format: Option<(Vec<u8>, bool)>,
    encoding: Vec<u8>,
    abbrev: usize,
    abbrev_commit: bool,
    notes_shown: bool,
    notes: OnceLock<Display>,
    decorations: OnceLock<Decorations>,
    signing: OnceLock<std::result::Result<SignSettings, String>>,
}

impl std::fmt::Debug for CommitFormat<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommitFormat")
            .field("pretty", &self.style.pretty)
            .finish_non_exhaustive()
    }
}

impl Repository {
    /// Read the format `format` as `git log --pretty=<format>` does: a
    /// built-in name (`oneline`, `short`, `medium`, `full`, `fuller`,
    /// `reference`, `email`, `mboxrd`, `raw`; abbreviations work),
    /// `format:<text>`, `tformat:<text>`, an alias (`pretty.<name>`), or
    /// text with a `%` placeholder (a `tformat:`).
    ///
    /// Settings come from the configuration as `git log` reads them:
    /// `log.date`, `log.mailmap` (built-in formats; on by default),
    /// `i18n.logOutputEncoding`, `core.abbrev`, the `trailer.*` keys.
    ///
    /// ```
    /// # let dir = tempfile::tempdir().unwrap();
    /// # let run = |args: &[&str]| assert!(std::process::Command::new("git")
    /// #     .args(args).current_dir(dir.path()).env("GIT_CONFIG_NOSYSTEM", "1")
    /// #     .env("HOME", dir.path()).status().unwrap().success());
    /// # run(&["init", "-q"]);
    /// # run(&["-c", "user.name=A U Thor", "-c", "user.email=a@example.com", "commit",
    /// #       "-q", "--allow-empty", "-m", "first", "-m", "Signed-off-by: A <a@e>"]);
    /// let repo = rgit::OpenOptions::isolated().open(dir.path())?;
    /// let format = repo.commit_format("%an: %s%n%(trailers:key=Signed-off-by,valueonly)")?;
    /// let head = repo.rev_parse("HEAD")?;
    /// assert_eq!(format.format(&head)?, "A U Thor: first\nA <a@e>\n\n");
    /// # Ok::<(), rgit::Error>(())
    /// ```
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] for a format that is none of these (or
    /// an alias loop), [`Error::Unsupported`] for a format rgit does not
    /// have, [`Error::Config`] for an invalid `log.date`.
    pub fn commit_format(&self, format: &str) -> Result<CommitFormat<'_>> {
        let alias = |name: &str| -> Option<String> {
            let v = self.config.string(format!("pretty.{name}")).ok()??;
            Some(v.to_string())
        };
        let invalid = |message: String| Error::InvalidArgument {
            argument: format.to_owned(),
            message,
        };
        let parsed = Pretty::parse(format, &alias).map_err(|e| match e {
            PrettyError::Invalid => invalid(msg::invalid_pretty(format)),
            PrettyError::Loop => invalid(msg::pretty_alias_loop(format)),
            PrettyError::Unsupported(name) => Error::Unsupported {
                feature: "pretty format",
                detail: name.to_owned(),
            },
        })?;
        let date_mode = match self.config.string("log.date") {
            Ok(Some(v)) => {
                rgit_date::parse_date_mode(&v.to_string(), false).map_err(Error::config)?
            }
            _ => DateMode::default(),
        };
        let use_mailmap = self
            .config
            .bool("log.mailmap")
            .ok()
            .flatten()
            .unwrap_or(true);
        let date_ctx = DateContext::from_vars(|name| self.env.var(name));
        let abbrev = rgit_porcelain::default_abbrev(&self.config, self.object_format(), || {
            self.repo.approximate_object_count()
        });
        let (user, user_format) = match &parsed {
            Pretty::User { format, terminator } => (true, Some((format.clone(), *terminator))),
            Pretty::Reference => (true, Some((b"%C(auto)%h (%s, %ad)".to_vec(), true))),
            _ => (false, None),
        };
        let user = user.then(|| userformat::Settings {
            mailmap: self.mailmap(),
            date_mode: if parsed == Pretty::Reference {
                DateMode::new(DateStyle::Short)
            } else {
                date_mode.clone()
            },
            date_ctx: DateContext::from_vars(|name| self.env.var(name)),
            color: false,
            colors: None,
            trailers: rgit_trailer::Config::from_config(&self.config)
                .map(|(c, _)| c)
                .unwrap_or_default(),
            columns: 80,
            notes: true,
            source: false,
        });
        let abbrev_commit = self.config.bool("log.abbrevcommit").ok().flatten() == Some(true)
            && parsed != Pretty::Raw;
        Ok(CommitFormat {
            repo: self,
            style: Style {
                mailmap: (use_mailmap && user.is_none()).then(|| self.mailmap()),
                pretty: parsed,
                date_mode,
                date_ctx,
                commit_color: None,
                zero: false,
                tab_width: None,
                highlight: None,
            },
            user,
            format: user_format,
            encoding: recode::output_encoding(&self.config),
            abbrev,
            abbrev_commit,
            notes_shown: false,
            notes: OnceLock::new(),
            decorations: OnceLock::new(),
            signing: OnceLock::new(),
        })
    }

    /// Commit `id` in `format` (see [`Repository::commit_format`]).
    /// For many commits, make the [`CommitFormat`] once.
    ///
    /// # Errors
    /// See [`Repository::commit_format`] and [`CommitFormat::write`].
    pub fn format_commit(&self, id: &ObjectId, format: &str) -> Result<BString> {
        self.commit_format(format)?.format(id)
    }

    /// The repository's mailmap (`.mailmap`, `mailmap.file`,
    /// `mailmap.blob`).
    pub(crate) fn mailmap(&self) -> Mailmap {
        let home = self.env.var("HOME").map(std::path::PathBuf::from);
        let mut diagnostics = Vec::new();
        let read_blob = |spec: &str| {
            let Ok(id) = self.rev_parse(spec) else {
                return BlobLookup::Unresolved;
            };
            match self.odb.read(&id) {
                Ok(Some(raw)) if raw.kind == ObjectKind::Blob => BlobLookup::Blob(raw.data),
                Ok(Some(_)) => BlobLookup::NotBlob,
                _ => BlobLookup::Unresolved,
            }
        };
        let mailmap = Mailmap::load(
            &self.setup,
            &self.config,
            home.as_deref(),
            &read_blob,
            &mut diagnostics,
        );
        self.push_diagnostics(diagnostics.into_iter().map(crate::branch::diagnostic));
        mailmap
    }
}

impl CommitFormat<'_> {
    /// The date format of `--date=<format>` (`relative`, `local`,
    /// `iso`, `iso-strict`, `rfc`, `short`, `raw`, `human`, `unix`,
    /// `format:<strftime>`, `default`), instead of `log.date`.
    ///
    /// # Errors
    /// [`Error::InvalidArgument`] for an unknown format.
    pub fn date_format(mut self, format: &str) -> Result<Self> {
        let mode =
            rgit_date::parse_date_mode(format, false).map_err(|e| Error::InvalidArgument {
                argument: format.to_owned(),
                message: e.to_string(),
            })?;
        if let Some(user) = &mut self.user {
            user.date_mode = mode.clone();
        }
        self.style.date_mode = mode;
        Ok(self)
    }

    /// Show identities through the mailmap in the built-in formats
    /// (`--[no-]use-mailmap`; default `log.mailmap`, on). The `%aN`-style
    /// placeholders always use it, the others never.
    #[must_use]
    pub fn mailmap(mut self, on: bool) -> Self {
        if self.user.is_none() {
            self.style.mailmap = on.then(|| self.repo.mailmap());
        }
        self
    }

    /// The encoding of the text (`--encoding`; default
    /// `i18n.logOutputEncoding`, else `i18n.commitEncoding`, else UTF-8).
    /// Commits stored in another encoding are converted.
    #[must_use]
    pub fn encoding(mut self, name: impl AsRef<[u8]>) -> Self {
        self.encoding = name.as_ref().to_vec();
        self
    }

    /// Abbreviate the commit name of the built-in formats
    /// (`--abbrev-commit`; default `log.abbrevCommit`).
    #[must_use]
    pub fn abbrev_commit(mut self, on: bool) -> Self {
        self.abbrev_commit = on;
        self
    }

    /// Show the notes of the default notes refs after the message of the
    /// built-in formats (`--notes`; off, as with `git log --pretty=<name>`).
    /// `%N` shows them whatever this says.
    #[must_use]
    pub fn notes(mut self, on: bool) -> Self {
        self.notes_shown = on;
        self
    }

    /// Commit `id` as text.
    ///
    /// # Errors
    /// See [`CommitFormat::write`].
    pub fn format(&self, id: &ObjectId) -> Result<BString> {
        let mut out = Vec::new();
        self.write(id, &mut out)?;
        Ok(out.into())
    }

    /// Append commit `id` as text to `out`: what `git log -1
    /// --pretty=<format> <id>` prints (a `format:` without the newline at
    /// the end, every other format with it).
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`], [`Error::Corrupt`] when `id` is not a
    /// commit, [`Error::InvalidArgument`] for a `%C(...)` that is not a
    /// colour or a width that is too large.
    pub fn write(&self, id: &ObjectId, out: &mut Vec<u8>) -> Result<()> {
        let raw = self.repo.read_kind(id, ObjectKind::Commit)?;
        let bad = || Error::corrupt_message(crate::messages::bad_commit(id));
        let stored = RawCommit::parse(self.repo.object_format(), &raw).map_err(|_| bad())?;
        let converted = if self.format.is_some() {
            recode::reencode_for_format(&raw, stored.encoding(), &self.encoding)
        } else {
            recode::reencode(&raw, stored.encoding(), &self.encoding)
        };
        let commit = match converted {
            Some(data) => RawCommit::parse(self.repo.object_format(), &data).map_err(|_| bad())?,
            None => stored,
        };
        let history = self.repo.repo.history();
        let parents = if history.shallow().contains(id) {
            Vec::new()
        } else if let Some(grafted) = history.grafted_parents(id) {
            grafted.to_vec()
        } else {
            commit.parents().map_err(|_| bad())?
        };
        if let (Some((format, terminator)), Some(settings)) = (&self.format, &self.user) {
            let item = Item {
                id,
                commit: &commit,
                parents: &parents,
                mark: b'>',
                source: None,
                column: 0,
                reflog: None,
            };
            let text = userformat::expand(format, settings, &item, &FormatLookup { f: self })
                .map_err(|e| {
                    let message = match e {
                        BadColor::Spec(v) => msg::invalid_color(&v),
                        BadColor::TooWide(n) => msg::number_too_large(n),
                    };
                    Error::InvalidArgument {
                        argument: String::from_utf8_lossy(format).into_owned(),
                        message,
                    }
                })?;
            out.extend_from_slice(&text);
            if *terminator {
                out.push(b'\n');
            }
            return Ok(());
        }
        let name = if self.abbrev_commit {
            self.repo.repo.abbrev(id, self.abbrev)
        } else {
            id.to_hex()
        };
        let merge: Vec<String> = if parents.len() > 1 {
            parents
                .iter()
                .map(|p| self.repo.repo.abbrev(p, self.abbrev))
                .collect()
        } else {
            Vec::new()
        };
        let notes = if self.notes_shown {
            self.display().formatted(&self.repo.odb, id)
        } else {
            Vec::new()
        };
        let entry = Entry {
            name: &name,
            shown_parents: &[],
            merge_parents: &merge,
            commit: &commit,
            raw: &raw,
            decoration: &[],
            signature: &[],
            reflog: None,
            as_mail: true,
            full_id: id.to_hex(),
            source: "",
            notes: &notes,
        };
        pretty::write_entry(out, &self.style, &entry, true);
        Ok(())
    }

    /// The notes of the default notes refs (`notes.displayRef` too).
    fn display(&self) -> &Display {
        self.notes.get_or_init(|| {
            let repo = self.repo;
            let var = |name: &str| repo.env.var(name).map(|v| v.to_string_lossy().into_owned());
            let (notes_ref, display_ref) = (var("GIT_NOTES_REF"), var("GIT_NOTES_DISPLAY_REF"));
            let env = DisplayRefs {
                notes_ref: notes_ref.as_deref(),
                display_ref: display_ref.as_deref(),
            };
            let mut diagnostics = Vec::new();
            let display = Display::load(
                &DisplayOptions::default(),
                &repo.config,
                env,
                &repo.refs,
                &repo.odb,
                &mut diagnostics,
            );
            let display = display.unwrap_or_else(|m| {
                diagnostics.push(rgit_porcelain::Diagnostic::error(m.message()));
                Display::default()
            });
            repo.push_diagnostics(diagnostics.into_iter().map(crate::branch::diagnostic));
            display
        })
    }

    fn decorations(&self) -> &Decorations {
        self.decorations.get_or_init(|| {
            let repo = self.repo;
            let objects = repo.objects();
            let refs = Refs::with_store(repo.refs.clone(), &repo.setup);
            let base = repo
                .env
                .var("GIT_REPLACE_REF_BASE")
                .map(|v| v.to_string_lossy().into_owned())
                .filter(|v| !v.is_empty())
                .unwrap_or_else(|| rgit_porcelain::DEFAULT_REPLACE_REF_BASE.to_owned());
            let mut diagnostics = Vec::new();
            let d = Decorations::load(
                &refs,
                &objects,
                &repo.config,
                &Filter::default(),
                (&base, true),
                &mut diagnostics,
            );
            repo.push_diagnostics(diagnostics.into_iter().map(crate::branch::diagnostic));
            d
        })
    }
}

/// The repository lookups of the user format placeholders.
struct FormatLookup<'f, 'r> {
    f: &'f CommitFormat<'r>,
}

impl Lookup for FormatLookup<'_, '_> {
    fn abbrev(&self, id: &ObjectId) -> String {
        self.f.repo.repo.abbrev(id, self.f.abbrev)
    }

    fn decoration(&self, id: &ObjectId, parts: &Parts, colors: Option<&Colors>) -> Vec<u8> {
        self.f.decorations().format(id, parts, colors)
    }

    fn notes(&self, id: &ObjectId) -> Option<Vec<u8>> {
        self.f.display().raw(&self.f.repo.odb, id)
    }

    fn signature(&self, _id: &ObjectId, commit: &RawCommit) -> std::rc::Rc<Check> {
        let repo = self.f.repo;
        let settings = self.f.signing.get_or_init(|| {
            let mut s =
                SignSettings::from_config(&repo.config, &*repo.env).map_err(|b| b.message)?;
            s.program_dir = Some(repo.work_dir().unwrap_or(repo.git_dir()).to_path_buf());
            Ok(s)
        });
        let Ok(settings) = settings else {
            return std::rc::Rc::default();
        };
        let raw = commit.serialize();
        let check = match rgit_porcelain::signature::commit_signature(repo.object_format(), &raw) {
            Some((payload, sig)) => {
                let dates = DateContext::from_vars(|name| repo.env.var(name));
                let mut c = rgit_porcelain::signature::check(settings, &dates, &payload, &sig);
                repo.push_diagnostics(
                    std::mem::take(&mut c.diagnostics)
                        .into_iter()
                        .map(crate::branch::diagnostic),
                );
                c
            }
            None => Check::default(),
        };
        std::rc::Rc::new(check)
    }

    fn describe(&self, id: &ObjectId, request: &DescribeRequest, out: &mut Vec<u8>) {
        let mut options = DescribeOptions::new().rev(id.to_hex());
        if let Some(tags) = request.tags {
            options = options.tags(tags);
        }
        if let Some(n) = request.abbrev {
            options = options.abbrev(n);
        }
        for m in &request.matching {
            options = options.matching(m.clone());
        }
        for e in &request.exclude {
            options = options.exclude(e.clone());
        }
        if let Ok(d) = self.f.repo.describe(options) {
            out.extend_from_slice(d.as_bstr());
        }
    }
}
