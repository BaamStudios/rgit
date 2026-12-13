// SPDX-License-Identifier: MIT
//! Running an `am` session: each mail taken apart, its patch applied
//! (with `-3` falling back to a three-way merge of a base rebuilt from
//! the blob ids of the patch) and committed; `--continue`, `--skip` and
//! `--abort`. The order of the messages is git's; the caller's [`Host`]
//! prints them, applies, merges, commits and runs the hooks.

use std::path::{Path, PathBuf};

use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_merge::MergeResult;
use rgit_object::Signature;

use super::state::{self, Author, Empty, Keep, Settings};
use crate::messages::am as msg;

/// An answer to the `--interactive` question.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// Apply this patch.
    Yes,
    /// Skip it.
    No,
    /// Apply this and every further patch without asking.
    All,
}

/// What differs between the command line and the library.
pub trait Host {
    /// The error type.
    type Error;

    /// `core.sharedRepository` of the repository.
    fn shared(&self) -> rgit_fs::SharedRepository;
    /// A fatal error with `message` (exit 128).
    fn fatal(&mut self, message: String) -> Self::Error;
    /// An error that was already reported, ending with exit `code`.
    fn exit(&mut self, code: i32) -> Self::Error;
    /// An error with `message` and exit `code`.
    fn error(&mut self, message: String, code: i32) -> Self::Error;
    /// An I/O error.
    fn io_error(&mut self, error: std::io::Error) -> Self::Error;
    /// A line of the standard output.
    fn out(&mut self, line: &str);
    /// Text of the standard output.
    fn out_raw(&mut self, text: &[u8]);
    /// A line of the standard error (with its `error: ` or `warning: `
    /// prefix).
    fn err(&mut self, line: &str);
    /// The hints after a failed patch (`advice.mergeConflict`).
    ///
    /// # Errors
    /// As the host decides.
    fn advise(&mut self, text: &str) -> Result<(), Self::Error>;

    /// The commit `HEAD` points to.
    ///
    /// # Errors
    /// `HEAD` cannot be read.
    fn head(&mut self) -> Result<Option<ObjectId>, Self::Error>;
    /// The tree of `commit`.
    ///
    /// # Errors
    /// It cannot be read.
    fn tree_of(&mut self, commit: &ObjectId) -> Result<ObjectId, Self::Error>;
    /// The message and the author of `commit` (`rebase --apply`).
    fn original(&mut self, commit: &ObjectId) -> Option<(Vec<u8>, Signature)>;
    /// `message` with the committer's `Signed-off-by` trailer.
    ///
    /// # Errors
    /// The committer is not known.
    fn signoff(&mut self, message: &[u8]) -> Result<Vec<u8>, Self::Error>;
    /// `--interactive`: asks about the current patch (`final-commit` and
    /// `patch` in `dir`; `resolved` after a conflict).
    ///
    /// # Errors
    /// As the host decides.
    fn ask(&mut self, dir: &Path, resolved: bool) -> Result<Answer, Self::Error> {
        let _ = (dir, resolved);
        Ok(Answer::Yes)
    }

    /// `apply --index <opts> <patch>`; `quiet` keeps its messages back.
    ///
    /// # Errors
    /// The patch cannot be read or the index written.
    fn apply_index(
        &mut self,
        patch: &Path,
        opts: &[String],
        quiet: bool,
    ) -> Result<bool, Self::Error>;
    /// `apply --build-fake-ancestor=<index> <opts> <patch>`.
    ///
    /// # Errors
    /// As [`Host::apply_index`].
    fn build_fake_ancestor(
        &mut self,
        patch: &Path,
        opts: &[String],
        index: &Path,
    ) -> Result<bool, Self::Error>;
    /// `apply --cached <opts> <patch>` on the index file `index`.
    ///
    /// # Errors
    /// As [`Host::apply_index`].
    fn apply_cached(
        &mut self,
        patch: &Path,
        opts: &[String],
        index: &Path,
    ) -> Result<bool, Self::Error>;
    /// `write-tree` of the index file `index` (`None`: failed, reported).
    ///
    /// # Errors
    /// As the host decides.
    fn write_tree(&mut self, index: &Path) -> Result<Option<ObjectId>, Self::Error>;
    /// The lines after "Using index info...": `M` or `D`, a tab and the
    /// quoted path of each file of `base` that differs in `head_tree`.
    ///
    /// # Errors
    /// A tree cannot be read.
    fn index_info(&mut self, base: &ObjectId, head_tree: &ObjectId) -> Result<String, Self::Error>;
    /// The three-way merge of `theirs` into `head_tree` from `base` (the
    /// labels `HEAD`, `subject` and the constructed ancestor), written to
    /// the index and the work tree. `None` when checking it out failed
    /// (reported).
    ///
    /// # Errors
    /// The merge cannot run.
    fn three_way_merge(
        &mut self,
        base: &ObjectId,
        head_tree: &ObjectId,
        theirs: &ObjectId,
        subject: &str,
    ) -> Result<Option<MergeResult>, Self::Error>;
    /// rerere after a conflict (`autoupdate`: `--[no-]rerere-autoupdate`).
    ///
    /// # Errors
    /// As the host decides.
    fn rerere(&mut self, autoupdate: Option<bool>) -> Result<(), Self::Error>;
    /// `rerere clear`.
    ///
    /// # Errors
    /// As the host decides.
    fn rerere_clear(&mut self) -> Result<(), Self::Error>;
    /// Commits the index with `message` and `author` (the dates of
    /// `--ignore-date` and `--committer-date-is-author-date` are the
    /// host's), moves `HEAD` with the reflog entry of `am`.
    ///
    /// # Errors
    /// The commit cannot be written.
    fn commit(&mut self, message: &[u8], author: &Author) -> Result<ObjectId, Self::Error>;
    /// Runs hook `name` with `args`; whether it succeeded.
    ///
    /// # Errors
    /// It cannot run.
    fn hook(&mut self, name: &str, args: &[String]) -> Result<bool, Self::Error>;
    /// `rebase --apply` is done: the rewritten list (`<old> <new>` lines)
    /// for the notes and the `post-rewrite` hook.
    ///
    /// # Errors
    /// As the host decides.
    fn rewritten(&mut self, list: &[u8]) -> Result<(), Self::Error>;
    /// `gc --auto` after a session of `am`.
    fn auto_maintenance(&mut self) {}
    /// Refreshes the stat data of the index.
    ///
    /// # Errors
    /// As the host decides.
    fn refresh_index(&mut self) -> Result<(), Self::Error>;
    /// Paths where the index differs from `HEAD`, sorted.
    ///
    /// # Errors
    /// The index cannot be read.
    fn dirty_paths(&mut self) -> Result<Vec<String>, Self::Error>;
    /// Whether the index has conflicts, and whether it matches
    /// `head_tree`.
    ///
    /// # Errors
    /// The index cannot be read.
    fn index_state(&mut self, head_tree: &ObjectId) -> Result<(bool, bool), Self::Error>;
    /// Resets the index and the work tree to `HEAD` (`--skip`); the exit
    /// code (128: refused, reported).
    ///
    /// # Errors
    /// As the host decides.
    fn reset_to_head(&mut self) -> Result<i32, Self::Error>;
    /// Whether the index and the work tree can be reset (no path of the
    /// index became a directory with files); reported when not.
    ///
    /// # Errors
    /// The index cannot be read.
    fn safe_to_reset(&mut self) -> Result<bool, Self::Error>;
    /// `--abort`: back to `orig` (`ORIG_HEAD`) with `reset --merge`; the
    /// exit code. `None`: the session started on an unborn branch: the
    /// index is emptied and the branch removed.
    ///
    /// # Errors
    /// As the host decides.
    fn reset_to_orig(&mut self, orig: Option<&str>) -> Result<i32, Self::Error>;
}

/// What applying a patch did.
enum Applied {
    Yes,
    /// Failed; the messages are reported.
    No,
    /// The three-way merge left `HEAD`'s tree as it was.
    Already,
}

/// An `am` session in `.git/rebase-apply`.
pub struct Session<'h, H: Host> {
    host: &'h mut H,
    /// The state directory.
    pub dir: PathBuf,
    /// The git directory (`ORIG_HEAD`).
    pub git_dir: PathBuf,
    /// The configuration (`mailinfo.*`, `i18n.commitEncoding`).
    pub config: ConfigSet,
    /// The object format.
    pub hash: HashKind,
    /// The options of the session.
    pub saved: Settings,
    /// The options for the current mail.
    pub cur: Settings,
    /// `--resolvemsg`.
    pub resolvemsg: Option<String>,
    /// `--no-verify`.
    pub no_verify: bool,
    /// `--empty`.
    pub empty: Empty,
    /// `--rebasing`, or a session it started.
    pub rebasing: bool,
    /// `-i`: ask before each patch (until "accept all").
    pub interactive: bool,
}

type Res<T, H> = Result<T, <H as Host>::Error>;

impl<'h, H: Host> Session<'h, H> {
    /// A session in `dir` with the options `settings`.
    pub fn new(
        host: &'h mut H,
        dir: PathBuf,
        git_dir: PathBuf,
        config: ConfigSet,
        hash: HashKind,
        settings: Settings,
    ) -> Session<'h, H> {
        Session {
            host,
            dir,
            git_dir,
            config,
            hash,
            saved: settings.clone(),
            cur: settings,
            resolvemsg: None,
            no_verify: false,
            empty: Empty::Stop,
            rebasing: false,
            interactive: false,
        }
    }

    /// The host.
    pub fn host(&mut self) -> &mut H {
        self.host
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.join(name)
    }

    fn read(&self, name: &str) -> Option<String> {
        std::fs::read_to_string(self.path(name)).ok()
    }

    fn write(&mut self, name: &str, data: impl AsRef<[u8]>) -> Res<(), H> {
        let path = self.path(name);
        std::fs::write(path, data).map_err(|e| self.host.io_error(e))
    }

    fn number(&self, name: &str) -> usize {
        state::number(&self.dir, name)
    }

    fn msgnum(&self, n: usize) -> String {
        state::msgnum(&self.dir, n)
    }

    /// Loads the options saved in the state directory.
    pub fn load_settings(&mut self) {
        let s = state::load(&self.dir);
        self.saved = s.clone();
        self.cur = s;
    }

    /// The hints after a failure.
    fn advise_failure(&mut self, show_patch: bool, empty: bool) -> Res<(), H> {
        let mut text = String::new();
        if show_patch {
            text.push_str(msg::HINT_SHOW_PATCH);
            text.push('\n');
        }
        match &self.resolvemsg {
            Some(r) => {
                text.push_str(r);
                text.push('\n');
            }
            None => {
                let cmd = if self.interactive {
                    "git am -i"
                } else {
                    "git am"
                };
                text.push_str(&msg::hint_continue(cmd));
                text.push('\n');
                text.push_str(&msg::hint_skip(cmd));
                text.push('\n');
                if empty {
                    text.push_str(&msg::hint_allow_empty(cmd));
                    text.push('\n');
                }
                text.push_str(&msg::hint_abort(cmd));
                text.push('\n');
            }
        }
        self.host.advise(text.trim_end_matches('\n'))
    }

    fn head_tree(&mut self, head: Option<ObjectId>) -> Res<ObjectId, H> {
        match head {
            Some(h) => self.host.tree_of(&h),
            None => Ok(ObjectId::empty_tree(self.hash)),
        }
    }

    // ------------------------------------------------------------------
    // Parsing a mail.

    fn commit_encoding(&self) -> String {
        self.config
            .string("i18n.commitencoding")
            .ok()
            .flatten()
            .map(|s| s.to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "UTF-8".to_owned())
    }

    fn mailinfo_options(&self) -> rgit_mailinfo::Options {
        let mut o = rgit_mailinfo::Options::default();
        if let Some(b) = self.config.bool("mailinfo.scissors").ok().flatten() {
            o.use_scissors = b;
        }
        if let Some(v) = self.config.string("mailinfo.quotedcr").ok().flatten()
            && let Some(q) = rgit_mailinfo::QuotedCr::parse(&v.to_string())
        {
            o.quoted_cr = q;
        }
        o.keep_subject = self.cur.keep == Keep::Yes;
        o.keep_non_patch = self.cur.keep == Keep::NonPatch;
        o.add_message_id = self.cur.message_id;
        if let Some(s) = self.cur.scissors {
            o.use_scissors = s;
        }
        if let Some(q) = self.cur.quoted_cr {
            o.quoted_cr = q;
        }
        o.metainfo_charset = self.cur.utf8.then(|| self.commit_encoding());
        o
    }

    /// Takes mail `n` apart; `Ok(false)` when it has no patch and is to be
    /// dropped.
    fn parse_mail(&mut self, n: usize) -> Res<bool, H> {
        let mail_path = self.path(&self.msgnum(n));
        let data = std::fs::read(&mail_path).map_err(|e| self.host.io_error(e))?;
        let info = rgit_mailinfo::info(&data, &self.mailinfo_options());
        for e in &info.errors {
            self.host.err(&format!("error: {e}"));
        }
        for w in &info.warnings {
            self.host.err(&format!("warning: {w}"));
        }
        if info.failed {
            return Err(self
                .host
                .fatal(msg::could_not_parse(&mail_path.to_string_lossy())));
        }
        self.write("info", &info.info)?;
        self.write("msg", &info.msg)?;
        self.write("patch", &info.patch)?;
        if info.format_flowed {
            self.host.err(&format!("warning: {}", msg::FORMAT_FLOWED));
        }
        let mi = state::parse_info(&info.info);
        // The identity is re-coded to the commit encoding even with
        // `--no-utf8`, which keeps only the message as it is.
        let ident = if self.cur.utf8 {
            None
        } else {
            let mut o = self.mailinfo_options();
            o.metainfo_charset = Some(self.commit_encoding());
            Some(state::parse_info(&rgit_mailinfo::info(&data, &o).info))
        };
        let ident = ident.as_ref().unwrap_or(&mi);
        if mi.subject == msg::PINE_INTERNAL_DATA.as_bytes() {
            // The first message of a Pine mailbox holds the folder's data.
            return Ok(false);
        }
        let mut message = mi.subject.clone();
        message.extend_from_slice(b"\n\n");
        message.extend_from_slice(&info.msg);
        let mut message = rgit_commit::message::stripspace(&message, None);
        if self.cur.sign {
            message = self.host.signoff(&message)?;
        }
        let mut author = Author {
            name: ident.author.clone(),
            email: ident.email.clone(),
            date: mi.date.clone(),
        };
        // `rebase --apply`: the original commit's message and author.
        if self.rebasing
            && let Some(orig) = state::original_commit(&data, self.hash)
        {
            if let Some((m, a)) = self.host.original(&orig) {
                message = m;
                if self.cur.sign {
                    message = self.host.signoff(&message)?;
                }
                author = Author {
                    name: a.name.to_vec(),
                    email: a.email.to_vec(),
                    date: format!("@{}", a.time).into_bytes(),
                };
            }
            self.write("original-commit", format!("{}\n", orig.to_hex()))?;
        }
        self.write("author-script", state::author_script(&author))?;
        self.write("final-commit", &message)?;
        if info.patch.is_empty() {
            let subject = String::from_utf8_lossy(state::first_line(&message)).into_owned();
            match self.empty {
                Empty::Drop => {
                    self.host.out(&msg::skipping(&subject));
                    return Ok(false);
                }
                Empty::Keep => {
                    self.host.out(&msg::creating_empty(&subject));
                }
                Empty::Stop => {
                    self.host.out(msg::PATCH_IS_EMPTY);
                    self.advise_failure(false, true)?;
                    return Err(self.host.exit(128));
                }
            }
        }
        Ok(true)
    }

    fn ask(&mut self, resolved: bool) -> Res<bool, H> {
        let dir = self.dir.clone();
        Ok(match self.host.ask(&dir, resolved)? {
            Answer::Yes => true,
            Answer::No => false,
            Answer::All => {
                self.interactive = false;
                true
            }
        })
    }

    // ------------------------------------------------------------------
    // Applying.

    /// Applies the patch to index and work tree; with `-3` falls back to
    /// a three-way merge.
    fn apply_patch(&mut self, subject: &str) -> Res<Applied, H> {
        let patch = self.path("patch");
        let opts = self.cur.apply_opts.clone();
        if !self.cur.threeway {
            let ok = self.host.apply_index(&patch, &opts, false)?;
            return Ok(if ok { Applied::Yes } else { Applied::No });
        }
        if self.host.apply_index(&patch, &opts, true)? {
            return Ok(Applied::Yes);
        }
        self.three_way(subject)
    }

    fn three_way(&mut self, subject: &str) -> Res<Applied, H> {
        let tmp = self.path("patch-merge-index");
        let patch = self.path("patch");
        let opts = self.cur.apply_opts.clone();
        let _ = std::fs::remove_file(&tmp);
        if !self.host.build_fake_ancestor(&patch, &opts, &tmp)? {
            self.host.err(&format!("error: {}", msg::NO_FAKE_ANCESTOR));
            return Ok(Applied::No);
        }
        let Some(base) = self.host.write_tree(&tmp)? else {
            return Ok(Applied::No);
        };
        let head = self.host.head()?;
        let head_tree = self.head_tree(head)?;
        if !self.cur.quiet {
            self.host.out(msg::USING_INDEX_INFO);
            let text = self.host.index_info(&base, &head_tree)?;
            self.host.out_raw(text.as_bytes());
        }
        if !self.host.apply_cached(&patch, &opts, &tmp)? {
            return Ok(Applied::No);
        }
        let Some(theirs) = self.host.write_tree(&tmp)? else {
            return Ok(Applied::No);
        };
        let _ = std::fs::remove_file(&tmp);
        if !self.cur.quiet {
            self.host.out(msg::FALLING_BACK);
        }
        let Some(result) = self
            .host
            .three_way_merge(&base, &head_tree, &theirs, subject)?
        else {
            return Ok(Applied::No);
        };
        if !self.cur.quiet {
            let mut text = Vec::new();
            for m in &result.messages {
                text.extend_from_slice(&m.text);
                text.push(b'\n');
            }
            self.host.out_raw(&text);
        }
        if !result.clean {
            let rerere = self.cur.rerere;
            self.host.rerere(rerere)?;
            self.host.err(&format!("error: {}", msg::FAILED_TO_MERGE));
            return Ok(Applied::No);
        }
        if result.tree == head_tree {
            self.host.out(msg::ALREADY_APPLIED);
            return Ok(Applied::Already);
        }
        Ok(Applied::Yes)
    }

    // ------------------------------------------------------------------
    // Committing.

    fn commit(&mut self, message: &[u8]) -> Res<(), H> {
        if message.contains(&0) {
            return Err(self.host.error(msg::NUL_IN_MESSAGE.to_owned(), 128));
        }
        let author_data = std::fs::read(self.path("author-script")).unwrap_or_default();
        let author = state::read_author_script(&author_data);
        let oid = self.host.commit(message, &author)?;
        self.write("abort-safety", format!("{}\n", oid.to_hex()))?;
        if self.rebasing
            && let Some(orig) = self.read("original-commit")
        {
            self.append_rewritten(orig.trim(), &oid)?;
        }
        Ok(())
    }

    fn append_rewritten(&mut self, orig: &str, new: &ObjectId) -> Res<(), H> {
        use std::io::Write as _;
        let path = self.path("rewritten");
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .and_then(|mut f| writeln!(f, "{orig} {}", new.to_hex()))
            .map_err(|e| self.host.io_error(e))
    }

    // ------------------------------------------------------------------
    // The loop.

    fn next_patch(&mut self) -> Res<(), H> {
        let n = self.number("next") + 1;
        self.write("next", format!("{n}\n"))?;
        for f in ["author-script", "final-commit", "original-commit"] {
            let _ = std::fs::remove_file(self.path(f));
        }
        // The command line options were for the patch just finished.
        self.cur = self.saved.clone();
        Ok(())
    }

    /// Fails the current patch: "Patch failed at", hints, exit 128.
    fn fail_patch(&mut self, n: usize, subject: &str) -> Res<i32, H> {
        let num = self.msgnum(n);
        self.host.out(&msg::patch_failed(&num, subject));
        self.advise_failure(true, false)?;
        Ok(128)
    }

    /// Starts a new session with `mails`: writes them and the options,
    /// remembers `HEAD` (`ORIG_HEAD`, `abort-safety`), refuses a dirty
    /// index and applies the mails. The exit code.
    ///
    /// # Errors
    /// The state cannot be written, a dirty index, and the errors of
    /// [`Session::run`].
    pub fn start(&mut self, mails: &[Vec<u8>]) -> Res<i32, H> {
        std::fs::create_dir_all(&self.dir).map_err(|e| self.host.io_error(e))?;
        for (i, m) in mails.iter().enumerate() {
            let name = self.msgnum(i + 1);
            self.write(&name, m)?;
        }
        self.write("last", format!("{}\n", mails.len()))?;
        self.write("next", "1\n")?;
        state::save(&self.dir, &self.saved).map_err(|e| self.host.io_error(e))?;
        if self.rebasing {
            self.write("rebasing", "")?;
        } else {
            self.write("applying", "")?;
        }
        let head = self.host.head()?;
        match head {
            Some(h) if self.rebasing => {
                self.write("abort-safety", format!("{}\n", h.to_hex()))?;
            }
            Some(h) => {
                rgit_refs::write_root_ref_file(
                    &self.git_dir,
                    "ORIG_HEAD",
                    format!("{}\n", h.to_hex()).as_bytes(),
                    self.host.shared(),
                )
                .map_err(|e| self.host.io_error(e))?;
                self.write("abort-safety", format!("{}\n", h.to_hex()))?;
            }
            None => {
                let _ = rgit_refs::remove_root_ref_file(&self.git_dir, "ORIG_HEAD");
                self.write("abort-safety", "")?;
            }
        }
        let dirty = self.host.dirty_paths()?;
        if !dirty.is_empty() {
            self.write("dirtyindex", "t")?;
            return Err(self.host.fatal(msg::dirty_index(&dirty.join(" "))));
        }
        self.run(false)
    }

    /// Applies the mails from `next` on (`--retry`: `retry`, the current
    /// one is not parsed again). The exit code: 0 when all are done (the
    /// state directory is removed), 128 when a patch failed, 1 when a
    /// hook refused.
    ///
    /// # Errors
    /// The state cannot be read or written, and the host's errors.
    pub fn run(&mut self, mut retry: bool) -> Res<i32, H> {
        self.host.refresh_index()?;
        loop {
            let n = self.number("next");
            let last = self.number("last");
            if n > last || n == 0 {
                break;
            }
            if !self.path(&self.msgnum(n)).is_file() {
                self.next_patch()?;
                retry = false;
                continue;
            }
            if !retry {
                if !self.parse_mail(n)? {
                    self.next_patch()?;
                    continue;
                }
                if !self.no_verify {
                    let shown = self.path("final-commit").to_string_lossy().into_owned();
                    if !self.host.hook("applypatch-msg", &[shown])? {
                        return Ok(1);
                    }
                }
            }
            retry = false;
            if self.interactive && !self.ask(false)? {
                self.next_patch()?;
                continue;
            }
            let message = std::fs::read(self.path("final-commit")).unwrap_or_default();
            let subject = String::from_utf8_lossy(state::first_line(&message)).into_owned();
            let patch_empty = std::fs::metadata(self.path("patch")).map_or(true, |m| m.len() == 0);
            if !self.cur.quiet && !(patch_empty && self.empty == Empty::Keep) {
                self.host.out(&msg::applying(&subject));
            }
            if !patch_empty {
                match self.apply_patch(&subject)? {
                    Applied::Yes => {}
                    // The merge changed nothing: no commit.
                    Applied::Already => {
                        self.next_patch()?;
                        continue;
                    }
                    Applied::No => return self.fail_patch(n, &subject),
                }
            }
            if !self.no_verify && !self.host.hook("pre-applypatch", &[])? {
                return Ok(1);
            }
            self.commit(&message)?;
            let _ = self.host.hook("post-applypatch", &[])?;
            self.next_patch()?;
        }
        if self.rebasing
            && let Ok(list) = std::fs::read(self.path("rewritten"))
            && !list.is_empty()
        {
            self.host.rewritten(&list)?;
        }
        let _ = std::fs::remove_dir_all(&self.dir);
        if !self.rebasing {
            self.host.auto_maintenance();
        }
        Ok(0)
    }

    // ------------------------------------------------------------------
    // Resuming.

    /// `--continue` (`allow_empty`: `--allow-empty`). The exit code.
    ///
    /// # Errors
    /// As [`Session::run`].
    pub fn resolved(&mut self, allow_empty: bool) -> Res<i32, H> {
        let message = std::fs::read(self.path("final-commit")).unwrap_or_default();
        let subject = String::from_utf8_lossy(state::first_line(&message)).into_owned();
        self.host.out(&msg::applying(&subject));
        if self.interactive && !self.ask(true)? {
            self.next_patch()?;
            return self.run(false);
        }
        // The message may have been edited.
        let mut message = std::fs::read(self.path("final-commit")).unwrap_or_default();
        let head = self.host.head()?;
        let head_tree = self.head_tree(head)?;
        let (conflicts, unchanged) = self.host.index_state(&head_tree)?;
        if conflicts {
            self.host.out(msg::UNMERGED);
            self.advise_failure(false, false)?;
            return Ok(128);
        }
        if unchanged {
            let patch_empty = std::fs::metadata(self.path("patch")).is_ok_and(|m| m.len() == 0);
            if !(allow_empty && patch_empty) {
                self.host.out(msg::NO_CHANGES);
                self.advise_failure(false, false)?;
                return Ok(128);
            }
            self.host.out(msg::RECORDED_EMPTY);
        }
        self.host.rerere(None)?;
        if self.cur.sign {
            message = self.host.signoff(&message)?;
        }
        self.commit(&message)?;
        let _ = self.host.hook("post-applypatch", &[])?;
        self.next_patch()?;
        self.run(false)
    }

    /// `--skip`. The exit code.
    ///
    /// # Errors
    /// As [`Session::run`].
    pub fn skip(&mut self) -> Res<i32, H> {
        self.host.rerere_clear()?;
        let code = self.host.reset_to_head()?;
        if code != 0 {
            return Ok(code);
        }
        // For `rebase --skip` the skipped commit counts as rewritten to the
        // commit it was dropped on (the `post-rewrite` input).
        if self.rebasing
            && let Some(orig) = self.read("original-commit")
            && let Some(head) = self.host.head()?
        {
            self.append_rewritten(orig.trim(), &head)?;
        }
        self.next_patch()?;
        self.run(false)
    }

    /// `--abort`. The exit code.
    ///
    /// # Errors
    /// As the host's resets.
    pub fn abort(&mut self) -> Res<i32, H> {
        if !state::in_progress(&self.dir) || self.path("dirtyindex").exists() {
            let _ = std::fs::remove_dir_all(&self.dir);
            return Ok(0);
        }
        let head = self.host.head()?;
        let safety = self.read("abort-safety").map(|s| s.trim().to_owned());
        let head_hex = head.map(|h| h.to_hex()).unwrap_or_default();
        if safety.as_deref().unwrap_or("") != head_hex {
            self.host.err(&format!("warning: {}", msg::MOVED_HEAD));
            let _ = std::fs::remove_dir_all(&self.dir);
            return Ok(0);
        }
        let orig = rgit_refs::read_root_ref_file(&self.git_dir, "ORIG_HEAD")
            .ok()
            .and_then(|d| String::from_utf8(d).ok())
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        self.host.rerere_clear()?;
        if !self.host.safe_to_reset()? {
            return Ok(128);
        }
        let code = self.host.reset_to_orig(orig.as_deref())?;
        if code != 0 {
            return Ok(code);
        }
        let _ = std::fs::remove_dir_all(&self.dir);
        Ok(0)
    }
}
