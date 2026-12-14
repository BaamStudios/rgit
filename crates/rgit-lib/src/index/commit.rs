// SPDX-License-Identifier: MIT
//! `git commit` ([`Repository::commit`]).

use std::ffi::OsString;
use std::path::PathBuf;

use bstr::{BStr, BString, ByteSlice};
use rgit_commit::NewCommit;
use rgit_commit::message::{self as cmsg, Cleanup};
use rgit_config::Environment;
use rgit_hash::ObjectId;
use rgit_ident::{IdentConfig, Resolver, Role, Strictness};
use rgit_porcelain::commit as pc;

use crate::error::Diagnostic;
use crate::{Error, Repository, Result, Signature, Time, messages};

/// How [`Repository::commit`] cleans up the message
/// (`git commit --cleanup`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum MessageCleanup {
    /// Remove leading and trailing empty lines, trailing whitespace and
    /// repeated empty lines; add the final line feed (`whitespace`, what
    /// `git commit -m` does).
    #[default]
    Whitespace,
    /// [`MessageCleanup::Whitespace`] and remove lines that start with the
    /// comment character (`strip`).
    Strip,
    /// Store the message exactly as given (`verbatim`).
    Verbatim,
}

/// A callback that gets the output of each hook that ran.
type HookOutput = Box<dyn FnMut(&str, &BStr) + Send>;

/// Signs a commit for [`CommitOptions::sign`]: gets the bytes of the
/// commit object and returns the signature (an ASCII-armored OpenPGP,
/// SSH or X.509 signature, what `gpg -bsa` or `ssh-keygen -Y sign`
/// print), or an error text.
pub type CommitSigner = Box<dyn FnMut(&[u8]) -> std::result::Result<Vec<u8>, String> + Send>;

/// The options of [`Repository::commit`]. There is no editor in the
/// library: the message is given ([`CommitOptions::message`]) or, for
/// an amend, taken over from the amended commit.
///
/// ```
/// let options = rgit::CommitOptions::new()
///     .message("Fix the frobnicator\n\nIt frobbed twice.")
///     .signoff(true);
/// ```
#[derive(Default)]
pub struct CommitOptions {
    message: Option<BString>,
    author: Option<Signature>,
    committer: Option<Signature>,
    amend: bool,
    allow_empty: bool,
    allow_empty_message: bool,
    parents: Option<Vec<ObjectId>>,
    signoff: bool,
    run_hooks: bool,
    cleanup: MessageCleanup,
    hook_output: Option<HookOutput>,
    signer: Option<CommitSigner>,
    cancel: Option<crate::Cancel>,
    program_key: Option<Option<String>>,
    config_signing: bool,
    auto_maintenance: bool,
}

impl std::fmt::Debug for CommitOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CommitOptions")
            .field("message", &self.message)
            .field("author", &self.author)
            .field("committer", &self.committer)
            .field("amend", &self.amend)
            .field("allow_empty", &self.allow_empty)
            .field("allow_empty_message", &self.allow_empty_message)
            .field("parents", &self.parents)
            .field("signoff", &self.signoff)
            .field("run_hooks", &self.run_hooks)
            .field("cleanup", &self.cleanup)
            .field("signed", &self.signer.is_some())
            .field("program_key", &self.program_key)
            .field("config_signing", &self.config_signing)
            .field("auto_maintenance", &self.auto_maintenance)
            .finish_non_exhaustive()
    }
}

impl CommitOptions {
    /// Stop with [`Error::Cancelled`](crate::Error::Cancelled) once
    /// `cancel` is cancelled. The token is checked before the operation
    /// starts and before it writes, so a cancelled operation leaves the
    /// repository as it was.
    ///
    /// ```
    /// let cancel = rgit::Cancel::new();
    /// let options = rgit::CommitOptions::new().cancel(cancel.clone());
    /// // Any thread can stop the operation with `cancel.cancel()`.
    /// cancel.cancel();
    /// # let _ = options;
    /// ```
    #[must_use]
    pub fn cancel(mut self, cancel: crate::Cancel) -> CommitOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Commit the index on top of `HEAD`, without hooks.
    #[must_use]
    pub fn new() -> CommitOptions {
        CommitOptions::default()
    }

    /// The commit message (`-m`); cleaned up as
    /// [`CommitOptions::cleanup`] says.
    #[must_use]
    pub fn message(mut self, message: impl AsRef<[u8]>) -> CommitOptions {
        self.message = Some(message.as_ref().into());
        self
    }

    /// The author instead of the configured identity (`--author`); a
    /// signature without time gets the current time (or
    /// `GIT_AUTHOR_DATE` of the repository's environment).
    #[must_use]
    pub fn author(mut self, author: Signature) -> CommitOptions {
        self.author = Some(author);
        self
    }

    /// The committer instead of the configured identity.
    #[must_use]
    pub fn committer(mut self, committer: Signature) -> CommitOptions {
        self.committer = Some(committer);
        self
    }

    /// Replace the commit at `HEAD` (`--amend`): its parents, its author
    /// and, unless a message is given, its message are taken over.
    #[must_use]
    pub fn amend(mut self, yes: bool) -> CommitOptions {
        self.amend = yes;
        self
    }

    /// Make the commit even when its tree is that of its parent
    /// (`--allow-empty`).
    #[must_use]
    pub fn allow_empty(mut self, yes: bool) -> CommitOptions {
        self.allow_empty = yes;
        self
    }

    /// Accept a message that is empty after the cleanup
    /// (`--allow-empty-message`).
    #[must_use]
    pub fn allow_empty_message(mut self, yes: bool) -> CommitOptions {
        self.allow_empty_message = yes;
        self
    }

    /// The parents instead of `HEAD` (and `MERGE_HEAD`), in order. An
    /// empty list makes a root commit.
    #[must_use]
    pub fn parents(mut self, parents: impl IntoIterator<Item = ObjectId>) -> CommitOptions {
        self.parents = Some(parents.into_iter().collect());
        self
    }

    /// Add a `Signed-off-by` trailer for the committer (`-s`).
    #[must_use]
    pub fn signoff(mut self, yes: bool) -> CommitOptions {
        self.signoff = yes;
        self
    }

    /// Run the `pre-commit`, `prepare-commit-msg`, `commit-msg`,
    /// `reference-transaction`, `post-commit` and (after an amend)
    /// `post-rewrite` hooks of the repository, as `git commit` does
    /// (without `--no-verify`). Off by default: a library call runs no
    /// programs unless asked to.
    #[must_use]
    pub fn run_hooks(mut self, yes: bool) -> CommitOptions {
        self.run_hooks = yes;
        self
    }

    /// Sign the commit with `signer` (`git commit -S`): it gets the
    /// commit object and returns the signature, which goes into the
    /// object's `gpgsig` header. To sign with the configured programs
    /// instead see [`CommitOptions::sign_with_key`] and
    /// [`CommitOptions::config_signing`].
    ///
    /// ```
    /// let options = rgit::CommitOptions::new()
    ///     .message("Signed")
    ///     .sign(Box::new(|payload: &[u8]| {
    ///         // Hand `payload` to the signing program of your choice.
    ///         let _ = payload;
    ///         Ok(b"-----BEGIN PGP SIGNATURE-----\n...\n-----END PGP SIGNATURE-----\n".to_vec())
    ///     }));
    /// ```
    #[must_use]
    pub fn sign(mut self, signer: CommitSigner) -> CommitOptions {
        self.signer = Some(signer);
        self
    }

    /// Sign the commit with the configured program (`git commit
    /// -S[<key>]`): `gpg.format` chooses `gpg`, `gpgsm` or `ssh-keygen`
    /// (`gpg.program`, `gpg.<format>.program`), `key` the key (`None`:
    /// `user.signingKey`, else the committer identity, for SSH
    /// `gpg.ssh.defaultKeyCommand`). The programs run in the top of the
    /// work tree. A [`CommitOptions::sign`] callback takes precedence.
    ///
    /// ```
    /// let options = rgit::CommitOptions::new()
    ///     .message("Signed")
    ///     .sign_with_key(Some("ABCD1234"));
    /// ```
    #[must_use]
    pub fn sign_with_key(mut self, key: Option<&str>) -> CommitOptions {
        self.program_key = Some(key.map(str::to_owned));
        self
    }

    /// Read `commit.gpgSign` (opt-in): when it is true and neither
    /// [`CommitOptions::sign`] nor [`CommitOptions::sign_with_key`] is
    /// given, the commit is signed with the configured program and
    /// `user.signingKey`, as `git commit` does. Off by default: a library
    /// call runs no programs unless asked to.
    ///
    /// ```
    /// let options = rgit::CommitOptions::new().message("Maybe signed").config_signing(true);
    /// ```
    #[must_use]
    pub fn config_signing(mut self, yes: bool) -> CommitOptions {
        self.config_signing = yes;
        self
    }

    /// After the commit, run the automatic maintenance as `git commit`
    /// does: [`Repository::maintenance_run_auto`](crate::Repository::maintenance_run_auto)
    /// (`git maintenance run --auto`; nothing when `maintenance.auto` or
    /// `gc.auto=0` switch it off). Its failures are not the commit's and
    /// come back as warnings
    /// ([`Repository::take_diagnostics`](crate::Repository::take_diagnostics)).
    /// With [`CommitOptions::run_hooks`] it runs its hooks too
    /// (`pre-auto-gc`, `gc.recentObjectsHook`); without, a configured
    /// `gc.recentObjectsHook` skips the tasks that would need it, with a
    /// warning. Off by default.
    ///
    /// ```
    /// let options = rgit::CommitOptions::new().message("Tidy").auto_maintenance(true);
    /// ```
    #[must_use]
    pub fn auto_maintenance(mut self, yes: bool) -> CommitOptions {
        self.auto_maintenance = yes;
        self
    }

    /// The former name of [`CommitOptions::auto_maintenance`].
    ///
    /// ```
    /// #[allow(deprecated)]
    /// let options = rgit::CommitOptions::new().message("Tidy").auto_gc(true);
    /// ```
    #[deprecated(note = "use `auto_maintenance`: the step runs `git maintenance run --auto`")]
    #[must_use]
    pub fn auto_gc(self, yes: bool) -> CommitOptions {
        self.auto_maintenance(yes)
    }

    /// How the message is cleaned up.
    #[must_use]
    pub fn cleanup(mut self, cleanup: MessageCleanup) -> CommitOptions {
        self.cleanup = cleanup;
        self
    }

    /// Get the output of every hook that ran successfully: the name of
    /// the hook and what it wrote to standard output and standard error.
    /// Without it the output is dropped (a failing hook's output is in
    /// [`Error::HookFailed`]).
    #[must_use]
    pub fn on_hook_output(mut self, f: impl FnMut(&str, &BStr) + Send + 'static) -> CommitOptions {
        self.hook_output = Some(Box::new(f));
        self
    }
}

/// git's `±hhmm` offset as minutes.
fn tz_minutes(tz: i32) -> i32 {
    let sign = if tz < 0 { -1 } else { 1 };
    let abs = tz.abs();
    sign * (abs / 100 * 60 + abs % 100)
}

/// Collects what the hooks write (an [`rgit_hook::Output`] writer).
#[derive(Clone, Default)]
struct Collected(std::rc::Rc<std::cell::RefCell<Vec<u8>>>);

impl std::io::Write for Collected {
    fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
        self.0.borrow_mut().extend_from_slice(b);
        Ok(b.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// The hooks of the repository, if asked to run them.
struct Hooks<'a> {
    hooks: rgit_hook::Hooks,
    collected: Collected,
    output: &'a mut Option<HookOutput>,
}

impl Hooks<'_> {
    /// Run `event` with `args`; a failure is [`Error::HookFailed`].
    fn run(
        &mut self,
        event: &str,
        args: &[&std::ffi::OsStr],
        env: &[(OsString, OsString)],
    ) -> Result<()> {
        self.run_with_input(event, args, env, b"")
    }

    /// [`Hooks::run`] with `input` on the hook's standard input.
    fn run_with_input(
        &mut self,
        event: &str,
        args: &[&std::ffi::OsStr],
        env: &[(OsString, OsString)],
        input: &[u8],
    ) -> Result<()> {
        let mut opts = rgit_hook::RunOptions::with_args(args.iter().copied());
        if !input.is_empty() {
            opts = opts.stdin(rgit_hook::Input::Data(input));
        }
        opts.env = env.to_vec();
        let outcome = self
            .hooks
            .run(event, &opts)
            .map_err(|message| Error::Config { message })?;
        let output = std::mem::take(&mut *self.collected.0.borrow_mut());
        if !outcome.ok() {
            return Err(Error::HookFailed {
                hook: event.to_string(),
                code: outcome.code,
                output: output.into(),
            });
        }
        if outcome.ran > 0 {
            if let Some(f) = self.output.as_mut() {
                f(event, output.as_bstr());
            }
        }
        Ok(())
    }
}

impl Repository {
    /// The identity of `role`: `given`, or the configuration and the
    /// environment of the handle (`user.name`, `GIT_AUTHOR_NAME`, ...).
    fn signature(
        &self,
        role: Role,
        given: Option<Signature>,
        resolver: &Resolver<'_>,
    ) -> Result<rgit_object::Signature> {
        let ident_err = |e: rgit_ident::IdentError| Error::Config { message: e.message };
        let (name, email, time) = match given {
            Some(sig) => {
                let time = match sig.time {
                    Some(t) => rgit_object::Time {
                        seconds: t.seconds,
                        offset_minutes: t.offset_minutes,
                        negative: t.offset_minutes < 0,
                    },
                    None => {
                        let (secs, tz) = resolver.date(role).map_err(ident_err)?;
                        rgit_object::Time {
                            seconds: secs as i64,
                            offset_minutes: tz_minutes(tz),
                            negative: tz < 0,
                        }
                    }
                };
                (sig.name.to_vec(), sig.email.to_vec(), time)
            }
            None => {
                let id = resolver
                    .ident(role, Strictness::Strict)
                    .map_err(ident_err)?;
                let time = rgit_object::Time {
                    seconds: id.time as i64,
                    offset_minutes: tz_minutes(id.tz),
                    negative: id.tz < 0,
                };
                (id.name.to_vec(), id.email.to_vec(), time)
            }
        };
        Ok(rgit_object::Signature { name, email, time })
    }

    /// The hooks of the repository (`core.hooksPath` or `hooks/`), run
    /// at the top of the work tree.
    fn hooks<'o>(&self, output: &'o mut Option<HookOutput>) -> Result<Hooks<'o>> {
        let collected = Collected::default();
        let hooks = self
            .hook_set()?
            .with_output(rgit_hook::Output::writer(collected.clone()));
        Ok(Hooks {
            hooks,
            collected,
            output,
        })
    }

    /// The hooks of the repository (`core.hooksPath` or `hooks/`), run
    /// at the top of the work tree; their output goes where the caller
    /// says ([`rgit_hook::Hooks::with_output`]).
    pub(crate) fn hook_set(&self) -> Result<rgit_hook::Hooks> {
        let env: &dyn Environment = &*self.env;
        let run_dir: PathBuf = self
            .work_dir()
            .unwrap_or_else(|| self.git_dir())
            .to_path_buf();
        let dir = match self
            .config
            .path("core.hookspath", env)
            .map_err(Error::config)?
        {
            Some(p) if p.is_absolute() => rgit_hook::HookDir {
                shown: p.clone(),
                path: p,
            },
            Some(p) => rgit_hook::HookDir {
                path: run_dir.join(&p),
                shown: p,
            },
            None => {
                let path = self.common_dir().join("hooks");
                rgit_hook::HookDir {
                    shown: path.clone(),
                    path,
                }
            }
        };
        Ok(rgit_hook::Hooks::new(
            &self.config,
            Some(dir),
            run_dir,
            Vec::new(),
            rgit_messages::Advisor::default(),
            None,
        )
        .with_child_env(self.repo.child_env.clone()))
    }

    /// Record the index as a new commit on the current branch (or the
    /// detached `HEAD`) and return its id, as `git commit -m <message>`
    /// does. A merge in progress (`MERGE_HEAD`) becomes a merge commit,
    /// and its state is removed, as is the state of a cherry-pick or
    /// revert the commit concludes.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("/path/to/checkout")?;
    /// repo.add(["."], rgit::AddOptions::new())?;
    /// let id = repo.commit(rgit::CommitOptions::new().message("Update the docs"))?;
    /// println!("[{:.7}] Update the docs", id);
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::NothingToCommit`] when the tree is that of the parent
    /// (see [`CommitOptions::allow_empty`]); [`Error::Conflict`] for an
    /// index with unmerged paths; [`Error::Refused`] for an empty message
    /// or no message without [`CommitOptions::amend`];
    /// [`Error::Config`] when no identity is configured;
    /// [`Error::HookFailed`] when `pre-commit` or `commit-msg` refuses;
    /// [`Error::Locked`] when another writer holds the index or the
    /// branch.
    pub fn commit(&self, mut options: CommitOptions) -> Result<ObjectId> {
        crate::cancel::check(options.cancel.as_ref())?;
        let env: &dyn Environment = &*self.env;
        let ident_config = IdentConfig::from_config(&self.config).map_err(|p| Error::Config {
            message: p
                .stderr_text()
                .trim_end()
                .trim_start_matches("fatal: ")
                .to_string(),
        })?;
        let resolver = Resolver::new(&ident_config, env);
        let head = self.head()?.id();
        let old = match (options.amend, head) {
            (true, Some(id)) => Some(self.parse_commit(&id)?),
            (true, None) => {
                return Err(Error::Refused {
                    message: messages::NOTHING_TO_AMEND.to_string(),
                    diagnostics: Vec::new(),
                });
            }
            (false, _) => None,
        };
        // Concluding a cherry-pick keeps the author of the picked commit.
        let git_dir = self.git_dir();
        let picked = match (options.amend, &options.parents) {
            (false, None) => rgit_refs::read_root_ref_text(git_dir, "CHERRY_PICK_HEAD")
                .ok()
                .and_then(|s| {
                    ObjectId::from_hex(self.object_format(), s.trim_end().as_bytes()).ok()
                })
                .map(|id| self.parse_commit(&id))
                .transpose()?,
            _ => None,
        };
        let author = match (options.author.take(), old.as_ref().or(picked.as_ref())) {
            (Some(a), _) => self.signature(Role::Author, Some(a), &resolver)?,
            (None, Some(from)) if from.author.time.is_some() => {
                self.signature(Role::Author, Some(from.author.clone()), &resolver)?
            }
            (None, _) => self.signature(Role::Author, None, &resolver)?,
        };
        let committer = self.signature(Role::Committer, options.committer.take(), &resolver)?;
        let hook_env: Vec<(OsString, OsString)> = vec![
            (
                "GIT_AUTHOR_NAME".into(),
                author.name.to_os_str_lossy().into_owned(),
            ),
            (
                "GIT_AUTHOR_EMAIL".into(),
                author.email.to_os_str_lossy().into_owned(),
            ),
            ("GIT_AUTHOR_DATE".into(), format!("@{}", author.time).into()),
            ("GIT_EDITOR".into(), ":".into()),
        ];
        let mut hooks = if options.run_hooks {
            let mut hooks = self.hooks(&mut options.hook_output)?;
            hooks.run("pre-commit", &[], &hook_env)?;
            Some(hooks)
        } else {
            None
        };

        let (mut index, lock, mtime) = self.read_index_locked()?;
        if index.has_conflicts() {
            let mut paths: Vec<BString> = Vec::new();
            for e in index.entries().iter().filter(|e| e.stage().get() != 0) {
                if paths.last().map(|p| p.as_slice()) != Some(e.path()) {
                    paths.push(e.path().into());
                }
            }
            return Err(Error::Conflict {
                message: messages::UNMERGED_FILES.to_string(),
                paths,
                diagnostics: Vec::new(),
            });
        }
        let (tree, cache_tree) = rgit_commit::write_tree_cached(
            &self.odb,
            &index,
            &rgit_commit::WriteTreeOptions::default(),
        )
        .map_err(Error::corrupt)?;
        if cache_tree.is_some() {
            index.set_cache_tree(cache_tree);
        }

        // The state of a merge or pick in progress counts unless the
        // parents are given.
        let picking = !options.amend && options.parents.is_none();
        let merge_heads: Vec<ObjectId> = if !picking {
            Vec::new()
        } else {
            std::fs::read(git_dir.join("MERGE_HEAD"))
                .unwrap_or_default()
                .lines()
                .filter_map(|l| ObjectId::from_hex(self.object_format(), l.trim_ascii()).ok())
                .collect()
        };
        let parents: Vec<ObjectId> = match (options.parents.take(), &old) {
            (Some(p), _) => p,
            (None, Some(old)) => old.parents.clone(),
            (None, None) => head
                .into_iter()
                .chain(merge_heads.iter().copied())
                .collect(),
        };
        if !options.allow_empty && !options.amend && parents.len() < 2 {
            let parent_tree = match parents.first() {
                Some(p) => self.parse_commit(p)?.tree,
                None => self.object_format().empty_tree(),
            };
            if parent_tree == tree {
                return Err(Error::NothingToCommit);
            }
        }

        // The message.
        let comment = self
            .config
            .string("core.commentchar")
            .ok()
            .flatten()
            .filter(|c| c.as_bytes() != b"auto" && !c.is_empty())
            .map_or_else(|| "#".to_string(), |c| c.to_string());
        let mut message: Vec<u8> = match (options.message.take(), &old) {
            (Some(m), _) => m.into(),
            (None, Some(old)) => old.message.to_vec(),
            (None, None) => {
                return Err(Error::Refused {
                    message: messages::EMPTY_MESSAGE.to_string(),
                    diagnostics: Vec::new(),
                });
            }
        };
        let mode = match options.cleanup {
            MessageCleanup::Whitespace => Cleanup::Whitespace,
            MessageCleanup::Strip => Cleanup::Strip,
            MessageCleanup::Verbatim => Cleanup::Verbatim,
        };
        message = cmsg::cleanup(&message, mode, &comment);
        if options.signoff {
            let (trailers, warnings) =
                rgit_trailer::Config::from_config(&self.config).unwrap_or_default();
            self.push_diagnostics(warnings.into_iter().map(Diagnostic::warning));
            message = rgit_trailer::append_signoff(
                &message,
                &pc::signoff_line(&committer),
                &trailers,
                comment.as_bytes(),
            );
        }
        if let Some(hooks) = hooks.as_mut() {
            let editmsg = git_dir.join("COMMIT_EDITMSG");
            std::fs::write(&editmsg, &message).map_err(|e| Error::io(&editmsg, e))?;
            hooks.run(
                "prepare-commit-msg",
                &[editmsg.as_os_str(), "message".as_ref()],
                &hook_env,
            )?;
            hooks.run("commit-msg", &[editmsg.as_os_str()], &hook_env)?;
            let edited = std::fs::read(&editmsg).map_err(|e| Error::io(&editmsg, e))?;
            message = cmsg::cleanup(&edited, mode, &comment);
        }
        let empty = if mode == Cleanup::Verbatim {
            message.is_empty()
        } else {
            cmsg::is_empty(&message, None)
        };
        if empty && !options.allow_empty_message {
            return Err(Error::Refused {
                message: messages::EMPTY_MESSAGE.to_string(),
                diagnostics: Vec::new(),
            });
        }

        // The object and the reference.
        let encoding = pc::commit_encoding(&self.config);
        let new = NewCommit {
            tree,
            parents: &parents,
            author: &author,
            committer: &committer,
            encoding: encoding.as_deref(),
            message: &message,
        };
        let prepared = pc::prepare(&new).map_err(|e| Error::Refused {
            message: e.to_string(),
            diagnostics: e
                .diagnostics()
                .iter()
                .map(|d| Diagnostic {
                    level: crate::Level::Error,
                    text: d.text.clone(),
                })
                .collect(),
        })?;
        if prepared.not_utf8 {
            self.push_diagnostics([Diagnostic::warning(
                rgit_commit::messages::NOT_UTF8_WARNING
                    .trim_start_matches("Warning: ")
                    .to_string(),
            )]);
        }
        let concludes = pc::Concludes {
            amend: options.amend,
            merge: parents.len() > 1 && !merge_heads.is_empty(),
            cherry_pick: picking && rgit_refs::root_ref_exists(git_dir, "CHERRY_PICK_HEAD"),
            revert: picking && rgit_refs::root_ref_exists(git_dir, "REVERT_HEAD"),
            rebase: git_dir.join("rebase-merge").is_dir(),
            initial: head.is_none(),
        };
        crate::cancel::check(options.cancel.as_ref())?;
        let ref_hooks = self.ref_hooks(options.run_hooks)?;
        let kinds = crate::branch::Kinds(&self.odb);
        let mut update_hooks = self.update_hooks(&kinds, ref_hooks.as_ref())?;
        let store = self.ref_store()?;
        // The program signer: `-S[<key>]`, else `commit.gpgSign` when
        // asked to read it; a callback wins.
        let program_key = options.program_key.take().or_else(|| {
            (options.config_signing
                && self.config.bool("commit.gpgsign").ok().flatten() == Some(true))
            .then_some(None)
        });
        let program = match (&options.signer, program_key) {
            (None, Some(key)) => Some(self.program_signer(
                key,
                format!(
                    "{} <{}>",
                    BStr::new(&committer.name),
                    BStr::new(&committer.email)
                ),
            )?),
            _ => None,
        };
        type SignFn<'s> = dyn FnMut(&[u8]) -> std::result::Result<Vec<u8>, String> + 's;
        let mut sign: Option<Box<SignFn<'_>>> = match (options.signer.take(), &program) {
            (Some(mut f), _) => Some(Box::new(move |payload: &[u8]| f(payload))),
            (None, Some(p)) => Some(Box::new(|payload: &[u8]| p.sign(payload))),
            (None, None) => None,
        };
        let subject = prepared.subject;
        let id = pc::record(
            &self.odb,
            &store,
            &mut update_hooks,
            prepared.commit,
            pc::Record {
                git_dir,
                head,
                concludes,
                reflog_kind: None,
                subject: Some(&subject),
                sign: sign
                    .as_mut()
                    .map(|f| f as &mut dyn FnMut(&[u8]) -> std::result::Result<Vec<u8>, String>),
            },
        )
        .map_err(|e| match e {
            pc::RecordError::Sign(_) if program.as_ref().is_some_and(|p| p.failed()) => program
                .as_ref()
                .and_then(|p| p.error(rgit_porcelain::messages::FAILED_TO_WRITE_COMMIT))
                .unwrap_or(Error::Refused {
                    message: rgit_porcelain::messages::FAILED_TO_WRITE_COMMIT.to_string(),
                    diagnostics: Vec::new(),
                }),
            pc::RecordError::Sign(text) => Error::Refused {
                message: rgit_porcelain::messages::FAILED_TO_WRITE_COMMIT.to_string(),
                diagnostics: vec![Diagnostic {
                    level: crate::Level::Error,
                    text,
                }],
            },
            pc::RecordError::Write(e) => Error::corrupt(e),
            pc::RecordError::Ref(e) => crate::branch::transaction_error(e),
        })?;
        drop(update_hooks);
        self.write_locked_index(&mut index, mtime, lock)?;
        let mut steps = After {
            repo: self,
            hooks: hooks.as_mut(),
            env: &hook_env,
            author: &author,
            committer: &committer,
            auto_maintenance: options.auto_maintenance,
            run_hooks: options.run_hooks,
        };
        let amended = head.filter(|_| options.amend);
        pc::after_commit(&mut steps, amended, id, false)?;
        Ok(id)
    }
}

/// What follows a commit of the library: `rerere` (when it is on), the
/// `post-commit` and `post-rewrite` hooks (when they run; their failure
/// does not undo the commit, githooks(5)), the notes of an amended commit
/// and the automatic maintenance (when asked for).
struct After<'a, 'h> {
    repo: &'a Repository,
    hooks: Option<&'a mut Hooks<'h>>,
    env: &'a [(OsString, OsString)],
    author: &'a rgit_object::Signature,
    committer: &'a rgit_object::Signature,
    auto_maintenance: bool,
    /// The commit runs hooks: so does its automatic maintenance
    /// (`pre-auto-gc`, `gc.recentObjectsHook`).
    run_hooks: bool,
}

impl pc::AfterCommit for After<'_, '_> {
    type Error = Error;

    fn rerere(&mut self) -> Result<()> {
        self.repo.rerere_auto()
    }

    fn post_commit(&mut self) -> Result<()> {
        if let Some(hooks) = self.hooks.as_mut() {
            let _ = hooks.run("post-commit", &[], self.env);
        }
        Ok(())
    }

    fn copy_notes(&mut self, old: &ObjectId, new: &ObjectId) -> Result<()> {
        self.repo
            .copy_notes_after_amend(old, new, self.author, self.committer)
    }

    fn post_rewrite(&mut self, input: &[u8]) -> Result<()> {
        if let Some(hooks) = self.hooks.as_mut() {
            let _ = hooks.run_with_input("post-rewrite", &["amend".as_ref()], self.env, input);
        }
        Ok(())
    }

    fn auto_gc(&mut self) {
        if !self.auto_maintenance {
            return;
        }
        // A failing maintenance does not undo the commit; it is reported,
        // as git shows the errors of its `maintenance run --auto`.
        let options = crate::MaintenanceAutoOptions::new().run_hooks(self.run_hooks);
        if let Err(e) = self.repo.maintenance_run_auto(&options) {
            self.repo
                .push_diagnostics([crate::Diagnostic::warning(e.to_string())]);
        }
    }
}

impl Signature {
    /// A signature with `name` and `email`; without a time,
    /// [`Repository::commit`] stamps it with the current time.
    ///
    /// ```
    /// let me = rgit::Signature::new("A U Thor", "author@example.com");
    /// assert_eq!(me.time, None);
    /// ```
    #[must_use]
    pub fn new(name: impl AsRef<[u8]>, email: impl AsRef<[u8]>) -> Signature {
        Signature {
            name: name.as_ref().into(),
            email: email.as_ref().into(),
            time: None,
        }
    }

    /// The signature with `time`.
    #[must_use]
    pub fn with_time(mut self, time: Time) -> Signature {
        self.time = Some(time);
        self
    }
}

/// The library's side of [`rgit_porcelain::notes::rewrite`].
struct NotesRewrite<'a> {
    repo: &'a Repository,
    author: &'a rgit_object::Signature,
    committer: &'a rgit_object::Signature,
}

impl rgit_porcelain::notes::RewriteSteps for NotesRewrite<'_> {
    type Error = Error;

    fn load(&mut self, refname: &str) -> Result<(Option<ObjectId>, rgit_notes::Notes)> {
        let odb = &self.repo.odb;
        let head = rgit_refs::RefStore::resolve_oid(&self.repo.refs, refname)
            .ok()
            .flatten();
        let tree = head.and_then(|id| rgit_porcelain::notes::notes_tree(odb, &id));
        let head = head.filter(|id| {
            self.repo
                .read_kind(id, rgit_object::ObjectKind::Commit)
                .is_ok()
        });
        let notes = rgit_notes::Notes::load(odb, tree.as_ref()).map_err(Error::corrupt)?;
        Ok((head, notes))
    }

    fn notes_error(&mut self, error: rgit_notes::Error) -> Error {
        Error::corrupt(error)
    }

    fn commit(
        &mut self,
        refname: &str,
        notes: &rgit_notes::Notes,
        parent: Option<ObjectId>,
        message: &str,
    ) -> Result<()> {
        let repo = self.repo;
        let parents: Vec<ObjectId> = parent.into_iter().collect();
        let text = format!("{message}\n");
        let id = rgit_porcelain::notes::write_commit(
            &repo.odb,
            notes,
            &parents,
            text.as_bytes(),
            self.author,
            self.committer,
        )
        .map_err(Error::corrupt_message)?;
        let update =
            rgit_refs::RefUpdate::update(refname, id, parent).message(format!("notes: {message}"));
        repo.run_updates(&repo.ref_store()?, vec![update], &[])
    }
}

impl Repository {
    /// Copies the notes of the amended commit `old` to `new` as `git
    /// commit --amend` does ([`rgit_porcelain::notes::rewrite`] with
    /// `notes.rewrite.amend`, `notes.rewriteRef`, `notes.rewriteMode` and
    /// `GIT_NOTES_REWRITE_*` of the handle's environment). Each ref gets a
    /// notes commit by `author`.
    fn copy_notes_after_amend(
        &self,
        old: &ObjectId,
        new: &ObjectId,
        author: &rgit_object::Signature,
        committer: &rgit_object::Signature,
    ) -> Result<()> {
        let message = rgit_porcelain::messages::notes::added_by("commit --amend");
        self.rewrite_notes("amend", &[(*old, *new)], &message, author, committer)
    }

    /// Copies the notes of rewritten commits, `pairs` of (old, new), as
    /// `command` (`amend`, `rebase`) does: [`rgit_porcelain::notes::rewrite`]
    /// with `notes.rewrite.<command>`, `notes.rewriteRef`,
    /// `notes.rewriteMode` and `GIT_NOTES_REWRITE_*` of the handle's
    /// environment. Each changed notes ref gets a commit with `message`.
    pub(crate) fn rewrite_notes(
        &self,
        command: &str,
        pairs: &[(ObjectId, ObjectId)],
        message: &str,
        author: &rgit_object::Signature,
        committer: &rgit_object::Signature,
    ) -> Result<()> {
        if pairs.is_empty() {
            return Ok(());
        }
        let said = crate::maintenance::CollectSink::default();
        let settings = rgit_porcelain::notes::rewrite_settings(
            &self.config,
            &*self.env,
            &self.ref_store()?,
            command,
            &said.sink(),
        );
        self.push_diagnostics(said.take());
        let Some(settings) = settings else {
            return Ok(());
        };
        let mut steps = NotesRewrite {
            repo: self,
            author,
            committer,
        };
        rgit_porcelain::notes::rewrite(&mut steps, &self.odb, &settings, pairs, message)
    }
}
