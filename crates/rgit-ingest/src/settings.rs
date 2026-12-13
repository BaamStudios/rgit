// SPDX-License-Identifier: MIT
//! The settings of `--strict=<list>` / `--fsck-objects=<list>` of
//! `index-pack` and `unpack-objects` (what `receive-pack` and `fetch` pass
//! on from `receive.fsck.*` / `fetch.fsck.*`; `fsck.*` does not apply).

use std::collections::{HashMap, HashSet};
use std::path::Path;

use rgit_hash::{HashKind, ObjectId};
use rgit_object::fsck::{MsgId, Severity};

use crate::messages;

/// Reads the skip list `path`.
pub type SkipListReader<'a> = dyn FnMut(HashKind, &str) -> Result<HashSet<ObjectId>, String> + 'a;

/// Severities per message id and the objects to leave unchecked.
#[derive(Default, Debug, Clone)]
pub struct FsckSettings {
    /// The raw lists in the order given, checked by [`Self::resolve`].
    pub lists: Vec<String>,
    /// Severity overrides.
    pub severities: HashMap<MsgId, Severity>,
    /// Objects that are not checked (`skiplist=<file>`).
    pub skip: HashSet<ObjectId>,
}

impl FsckSettings {
    /// Settings from `<msg-id>=<severity>` pairs (as `receive.fsck.*`
    /// gives them), `skiplist` naming a file.
    ///
    /// # Errors
    /// The first bad item or unreadable skip list, as git words it.
    pub fn from_pairs(hash: HashKind, pairs: &[(String, String)]) -> Result<FsckSettings, String> {
        let mut s = FsckSettings::default();
        if !pairs.is_empty() {
            s.lists.push(
                pairs
                    .iter()
                    .map(|(k, v)| format!("{k}={v}"))
                    .collect::<Vec<_>>()
                    .join(","),
            );
        }
        s.resolve(hash)?;
        Ok(s)
    }

    /// Checks the lists in order like git (the first bad item ends the
    /// command) and reads the skip lists with [`read_skiplist`].
    ///
    /// # Errors
    /// The text of the first problem.
    pub fn resolve(&mut self, hash: HashKind) -> Result<(), String> {
        self.resolve_with(hash, &mut read_skiplist)
    }

    /// [`Self::resolve`] with a reader for skip lists of the caller's.
    ///
    /// # Errors
    /// The text of the first problem.
    pub fn resolve_with(
        &mut self,
        hash: HashKind,
        read: &mut SkipListReader<'_>,
    ) -> Result<(), String> {
        for list in std::mem::take(&mut self.lists) {
            for item in rgit_object::fsck::split_settings(&list) {
                let (key, value) = item?;
                if key == "skiplist" {
                    self.skip.extend(read(hash, value)?);
                    continue;
                }
                if let Some((id, sev)) = rgit_object::fsck::check_setting(&key, value)? {
                    self.severities.insert(id, sev);
                }
            }
        }
        Ok(())
    }

    /// The severity of `id` after the settings. What `fsck` only warns
    /// about is an error here: `receive.fsckObjects` is there to keep a
    /// tree with `.git` or `..` out of the repository, not to mention it.
    /// A setting for the message itself stands (`hasDotgit=warn`).
    pub fn severity(&self, id: MsgId) -> Severity {
        match self.severities.get(&id) {
            Some(severity) => *severity,
            None => match id.default_severity() {
                Severity::Warn => Severity::Error,
                severity => severity,
            },
        }
    }
}

/// The ids in the skip list file `path` (a relative path counts from the
/// current directory of the process; servers pass absolute paths).
///
/// # Errors
/// The file cannot be read or has a bad line.
pub fn read_skiplist(hash: HashKind, path: &str) -> Result<HashSet<ObjectId>, String> {
    let data =
        std::fs::read(Path::new(path)).map_err(|_| messages::could_not_open_skiplist(path))?;
    let ids = rgit_object::fsck::parse_skiplist(hash, &data)?;
    Ok(ids.into_iter().collect())
}
