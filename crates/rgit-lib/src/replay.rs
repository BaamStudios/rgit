// SPDX-License-Identifier: MIT
//! Cherry-picking and replaying commits without an index or a work tree:
//! [`Repository::cherry_pick_tree`] and [`Repository::replay`].
//!
//! Both merge trees in memory with [`Repository::merge_trees`] and use the
//! merge labels of `git cherry-pick` and `git rebase` (`HEAD`, `<abbrev>
//! (<subject>)`, `parent of <abbrev> (<subject>)`), so the conflict blobs
//! are the ones git leaves in the work tree. No reference, index or work
//! tree is touched; the only writes are objects.

use rgit_hash::ObjectId;
use rgit_object::ObjectKind;

use crate::{Cancel, Error, MergeConflict, MergeOptions, NewCommit, Repository, Result, Signature};

/// How [`Repository::cherry_pick_tree`] picks.
///
/// ```
/// let options = rgit::PickTreeOptions::new().mainline(1).strategy_option("theirs");
/// # let _ = options;
/// ```
#[derive(Debug, Clone, Default)]
#[non_exhaustive]
pub struct PickTreeOptions {
    cancel: Option<Cancel>,
    mainline: Option<usize>,
    strategy_options: Vec<String>,
}

impl PickTreeOptions {
    /// Defaults: no mainline, no strategy options, no cancel token.
    #[must_use]
    pub fn new() -> PickTreeOptions {
        PickTreeOptions::default()
    }

    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled.
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> PickTreeOptions {
        self.cancel = Some(cancel);
        self
    }

    /// The parent (counted from 1) of a merge commit to take as the base
    /// (`git cherry-pick -m`). Required for a merge commit, an error for
    /// any other commit.
    #[must_use]
    pub fn mainline(mut self, parent: usize) -> PickTreeOptions {
        self.mainline = Some(parent);
        self
    }

    /// A strategy option of the merge (`-X<option>`, see
    /// [`MergeOptions::strategy_option`]).
    #[must_use]
    pub fn strategy_option(mut self, option: impl Into<String>) -> PickTreeOptions {
        self.strategy_options.push(option.into());
        self
    }
}

/// The result of [`Repository::cherry_pick_tree`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PickTree {
    /// The merged tree. Conflicted files hold conflict markers in it.
    pub tree: ObjectId,
    /// The paths that could not be merged; empty for a clean pick.
    pub conflicts: Vec<MergeConflict>,
}

impl PickTree {
    /// Whether the pick had no conflicts.
    #[must_use]
    pub fn is_clean(&self) -> bool {
        self.conflicts.is_empty()
    }
}

/// How [`Repository::replay`] replays.
///
/// ```
/// let who = rgit::Signature::new("Jo", "jo@example.com")
///     .with_time(rgit::Time { seconds: 1_700_000_000, offset_minutes: 0 });
/// let options = rgit::ReplayOptions::new(who).keep_empty(true);
/// # let _ = options;
/// ```
#[derive(Clone)]
#[non_exhaustive]
pub struct ReplayOptions {
    committer: Signature,
    cancel: Option<Cancel>,
    keep_empty: bool,
    strategy_options: Vec<String>,
    signer: Option<ReplaySigner>,
    program_key: Option<Option<String>>,
    config_signing: bool,
}

/// Signs the commits of [`Repository::replay`] for [`ReplayOptions::sign`]:
/// gets the bytes of a commit object and returns the signature (an
/// ASCII-armored OpenPGP, SSH or X.509 signature). Shared between clones
/// of the options, so it must be callable from several threads.
pub type ReplaySigner =
    std::sync::Arc<dyn Fn(&[u8]) -> std::result::Result<Vec<u8>, String> + Send + Sync>;

impl std::fmt::Debug for ReplayOptions {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReplayOptions")
            .field("committer", &self.committer)
            .field("keep_empty", &self.keep_empty)
            .field("strategy_options", &self.strategy_options)
            .field("signed", &self.signer.is_some())
            .field("program_key", &self.program_key)
            .field("config_signing", &self.config_signing)
            .finish_non_exhaustive()
    }
}

impl ReplayOptions {
    /// Replay with `committer` (needs a time) as the committer of every
    /// new commit; the author, the author date and the message stay those
    /// of the original.
    #[must_use]
    pub fn new(committer: Signature) -> ReplayOptions {
        ReplayOptions {
            committer,
            cancel: None,
            keep_empty: false,
            strategy_options: Vec::new(),
            signer: None,
            program_key: None,
            config_signing: false,
        }
    }

    /// Sign every new commit with `signer` (as `git rebase -S`): it gets
    /// the commit object and returns the signature, which goes into the
    /// `gpgsig` header. To sign with the configured programs instead see
    /// [`ReplayOptions::sign_with_key`] and
    /// [`ReplayOptions::config_signing`].
    #[must_use]
    pub fn sign(mut self, signer: ReplaySigner) -> ReplayOptions {
        self.signer = Some(signer);
        self
    }

    /// Sign every new commit with the program of `gpg.format`
    /// (`gpg`, `ssh-keygen`, `gpgsm`) and `key` (`-S<key>`; `None`:
    /// `user.signingKey`, else the committer identity, for SSH the key
    /// of `gpg.ssh.defaultKeyCommand`). A [`ReplayOptions::sign`]
    /// callback takes precedence.
    #[must_use]
    pub fn sign_with_key(mut self, key: Option<&str>) -> ReplayOptions {
        self.program_key = Some(key.map(str::to_owned));
        self
    }

    /// Whether to read `commit.gpgSign`: if it is true and neither
    /// [`ReplayOptions::sign`] nor [`ReplayOptions::sign_with_key`] is
    /// given, the commits are signed with the configured program and
    /// `user.signingKey`. Off by default.
    #[must_use]
    pub fn config_signing(mut self, yes: bool) -> ReplayOptions {
        self.config_signing = yes;
        self
    }

    /// Stop with [`Error::Cancelled`] once `cancel` is cancelled; the
    /// token is checked before every commit.
    #[must_use]
    pub fn cancel(mut self, cancel: Cancel) -> ReplayOptions {
        self.cancel = Some(cancel);
        self
    }

    /// Keep commits that become empty (`git rebase --empty=keep`). By
    /// default they are dropped, as `git rebase` does; a commit that was
    /// empty already is always kept.
    #[must_use]
    pub fn keep_empty(mut self, keep: bool) -> ReplayOptions {
        self.keep_empty = keep;
        self
    }

    /// A strategy option of the merges (`-X<option>`).
    #[must_use]
    pub fn strategy_option(mut self, option: impl Into<String>) -> ReplayOptions {
        self.strategy_options.push(option.into());
        self
    }
}

/// One commit of a replay.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Replayed {
    /// The commit that was replayed.
    pub original: ObjectId,
    /// The commit written for it; `None` when it became empty and was
    /// dropped.
    pub new: Option<ObjectId>,
}

/// The commit a replay stopped at.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReplayConflict {
    /// The commit that conflicted.
    pub commit: ObjectId,
    /// The tree with the conflict markers (written to the object
    /// database).
    pub tree: ObjectId,
    /// The conflicted paths.
    pub conflicts: Vec<MergeConflict>,
}

/// The result of [`Repository::replay`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ReplayOutcome {
    /// The tip after the commits written so far: where the work would
    /// continue, or the new tip when `conflict` is `None`.
    pub tip: ObjectId,
    /// The commits handled before the stop (all of them without a
    /// conflict), in order.
    pub replayed: Vec<Replayed>,
    /// The commit that conflicted, if the replay stopped.
    pub conflict: Option<ReplayConflict>,
}

impl ReplayOutcome {
    /// Whether every commit was replayed.
    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.conflict.is_none()
    }
}

struct Loaded {
    commit: rgit_object::Commit,
    tree: ObjectId,
    parents: Vec<ObjectId>,
}

impl Repository {
    fn replay_load(&self, id: &ObjectId) -> Result<Loaded> {
        let data = self.read_kind(id, ObjectKind::Commit)?;
        let commit =
            rgit_object::Commit::parse(self.object_format(), &data).map_err(Error::corrupt)?;
        let tree = commit.tree().map_err(Error::corrupt)?;
        let parents = commit.parents().map_err(Error::corrupt)?;
        Ok(Loaded {
            commit,
            tree,
            parents,
        })
    }

    fn replay_tree_of(&self, id: &ObjectId) -> Result<ObjectId> {
        Ok(self.replay_load(id)?.tree)
    }

    /// One pick: the merged tree, the conflicts and the tree of the base.
    fn pick_step(
        &self,
        id: &ObjectId,
        loaded: &Loaded,
        onto_tree: ObjectId,
        mainline: Option<usize>,
        strategy_options: &[String],
    ) -> Result<(PickTree, ObjectId)> {
        let invalid = |message: String| Error::InvalidArgument {
            argument: id.to_string(),
            message,
        };
        let parent = if loaded.parents.len() > 1 {
            let Some(n) = mainline else {
                return Err(invalid(
                    rgit_porcelain::messages::sequencer::merge_without_mainline(&id.to_string()),
                ));
            };
            match n.checked_sub(1).and_then(|i| loaded.parents.get(i)) {
                Some(p) => Some(*p),
                None => {
                    return Err(invalid(
                        rgit_porcelain::messages::sequencer::no_such_parent(&id.to_string(), n),
                    ));
                }
            }
        } else {
            if mainline.is_some() {
                return Err(invalid(
                    "mainline was specified but commit is not a merge.".to_owned(),
                ));
            }
            loaded.parents.first().copied()
        };
        let (base_tree, base_label_tail) = match parent {
            Some(p) => (self.replay_tree_of(&p)?, true),
            None => (ObjectId::empty_tree(self.object_format()), false),
        };
        let abbrev = self.abbrev(id);
        let subject = String::from_utf8_lossy(rgit_porcelain::sequencer::subject_line(
            loaded.commit.message(),
        ))
        .into_owned();
        let label = format!("{abbrev} ({subject})");
        let base_label = if base_label_tail {
            format!("parent of {label}")
        } else {
            "(empty tree)".to_owned()
        };
        if parent.is_none() {
            // The empty tree need not be stored.
            self.write_empty_tree()?;
        }
        let mut options = MergeOptions::new().labels(base_label, "HEAD", label);
        for x in strategy_options {
            options = options.strategy_option(x.clone());
        }
        let merged = self.merge_trees(base_tree, onto_tree, loaded.tree, &options)?;
        Ok((
            PickTree {
                tree: merged.tree,
                conflicts: merged.conflicts,
            },
            base_tree,
        ))
    }

    fn write_empty_tree(&self) -> Result<()> {
        self.odb
            .write(ObjectKind::Tree, b"")
            .map(|_| ())
            .map_err(|e| self.write_error(e))
    }

    /// Applies the change `commit` made onto the commit `onto` as a
    /// three-way merge of trees, like `git cherry-pick` does in a work
    /// tree: base is the first parent of `commit` (the one `mainline`
    /// names for a merge commit, none for a root commit: the empty
    /// tree), ours is the tree of `onto`, theirs the tree of `commit`.
    /// Nothing is written but the merged blobs and trees: no commit, no
    /// reference, no index, no work tree. Conflicts are an outcome: the
    /// tree then holds the conflict markers, with the labels git uses
    /// (`HEAD`, `<abbrev> (<subject>)`, `parent of <abbrev> (<subject>)`).
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("project.git")?;
    /// let commit = repo.rev_parse("topic")?;
    /// let onto = repo.rev_parse("main")?;
    /// let picked = repo.cherry_pick_tree(&commit, &onto, &rgit::PickTreeOptions::new())?;
    /// if picked.is_clean() {
    ///     println!("new tree {}", picked.tree);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// [`Error::ObjectNotFound`] or [`Error::Corrupt`] when a commit or
    /// tree cannot be read, [`Error::InvalidArgument`] for a merge commit
    /// without [`PickTreeOptions::mainline`], a mainline the commit does
    /// not have or a mainline for a commit that is no merge,
    /// [`Error::Unsupported`] for an unknown strategy option,
    /// [`Error::Cancelled`].
    pub fn cherry_pick_tree(
        &self,
        commit: &ObjectId,
        onto: &ObjectId,
        options: &PickTreeOptions,
    ) -> Result<PickTree> {
        crate::cancel::check(options.cancel.as_ref())?;
        let loaded = self.replay_load(commit)?;
        let onto_tree = self.replay_tree_of(onto)?;
        let (picked, _) = self.pick_step(
            commit,
            &loaded,
            onto_tree,
            options.mainline,
            &options.strategy_options,
        )?;
        Ok(picked)
    }

    /// Replays `commits`, oldest first, onto `onto` without a work tree,
    /// as `git rebase` does: each commit is picked onto the previous
    /// result ([`Repository::cherry_pick_tree`]) and written with its
    /// author, author date and message, the committer of `options` and
    /// the previous result as its only parent. A commit that becomes empty
    /// is dropped (see [`ReplayOptions::keep_empty`]). The replay stops at
    /// the first conflict and says which commit it was; the commits
    /// written so far stay in the object database. No reference is
    /// updated: the caller moves its branch to [`ReplayOutcome::tip`].
    ///
    /// Merge commits in `commits` need a mainline and are an error here.
    /// Not covered: `--autosquash`, `exec`, `--rebase-merges`, fork-point
    /// detection and rerere.
    ///
    /// ```no_run
    /// # fn main() -> rgit::Result<()> {
    /// let repo = rgit::Repository::open("project.git")?;
    /// let onto = repo.rev_parse("main")?;
    /// let commits = [repo.rev_parse("topic~1")?, repo.rev_parse("topic")?];
    /// let who = rgit::Signature::new("Bot", "bot@example.com")
    ///     .with_time(rgit::Time { seconds: 1_700_000_000, offset_minutes: 0 });
    /// let outcome = repo.replay(&commits, &onto, &rgit::ReplayOptions::new(who))?;
    /// if outcome.is_complete() {
    ///     println!("new tip {}", outcome.tip);
    /// }
    /// # Ok(())
    /// # }
    /// ```
    ///
    /// # Errors
    /// As [`Repository::cherry_pick_tree`]; [`Error::InvalidArgument`] for
    /// a commit without a valid author date or a committer without a name
    /// or a time.
    pub fn replay(
        &self,
        commits: &[ObjectId],
        onto: &ObjectId,
        options: &ReplayOptions,
    ) -> Result<ReplayOutcome> {
        let mut tip = *onto;
        let mut tip_tree = self.replay_tree_of(onto)?;
        let program_key = options.program_key.clone().or_else(|| {
            (options.config_signing
                && self.config.bool("commit.gpgsign").ok().flatten() == Some(true))
            .then_some(None)
        });
        let program = match (&options.signer, program_key) {
            (None, Some(key)) => Some(std::sync::Arc::new(self.program_signer(
                key,
                format!(
                    "{} <{}>",
                    String::from_utf8_lossy(&options.committer.name),
                    String::from_utf8_lossy(&options.committer.email)
                ),
            )?)),
            _ => None,
        };
        let mut replayed = Vec::with_capacity(commits.len());
        for id in commits {
            crate::cancel::check(options.cancel.as_ref())?;
            let loaded = self.replay_load(id)?;
            let (picked, base_tree) =
                self.pick_step(id, &loaded, tip_tree, None, &options.strategy_options)?;
            if !picked.conflicts.is_empty() {
                return Ok(ReplayOutcome {
                    tip,
                    replayed,
                    conflict: Some(ReplayConflict {
                        commit: *id,
                        tree: picked.tree,
                        conflicts: picked.conflicts,
                    }),
                });
            }
            let was_empty = loaded.tree == base_tree;
            if picked.tree == tip_tree && !was_empty && !options.keep_empty {
                replayed.push(Replayed {
                    original: *id,
                    new: None,
                });
                continue;
            }
            let author = Signature::parse(loaded.commit.author());
            if author.time.is_none() {
                return Err(Error::InvalidArgument {
                    argument: id.to_string(),
                    message: "the commit has no valid author date".to_owned(),
                });
            }
            let mut new = NewCommit::new(
                picked.tree,
                author,
                options.committer.clone(),
                loaded.commit.message().to_vec(),
            )
            .parent(tip);
            if let Some(e) = loaded.commit.encoding() {
                new = new.encoding(e.to_vec());
            }
            if let Some(f) = &options.signer {
                let f = f.clone();
                new = new.sign(Box::new(move |payload: &[u8]| f(payload)));
            } else if let Some(p) = &program {
                let p = p.clone();
                new = new.sign(Box::new(move |payload: &[u8]| p.sign(payload)));
            }
            let written = match self.commit_tree(new) {
                Ok(w) => w,
                Err(e) => {
                    return Err(program
                        .as_ref()
                        .and_then(|p| p.error(rgit_porcelain::messages::FAILED_TO_WRITE_COMMIT))
                        .unwrap_or(e));
                }
            };
            tip = written;
            tip_tree = picked.tree;
            replayed.push(Replayed {
                original: *id,
                new: Some(written),
            });
        }
        Ok(ReplayOutcome {
            tip,
            replayed,
            conflict: None,
        })
    }
}

const _: () = {
    const fn sendable<T: Send>() {}
    sendable::<PickTreeOptions>();
    sendable::<PickTree>();
    sendable::<ReplayOptions>();
    sendable::<Replayed>();
    sendable::<ReplayConflict>();
    sendable::<ReplayOutcome>();
};
