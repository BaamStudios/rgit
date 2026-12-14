// SPDX-License-Identifier: MIT
//! The references side of `fsck`: consistency of the loose ref files
//! (`git refs verify` for the files backend, the subset rgit knows), and
//! the heads of the reachability walk (refs, `HEAD` of every worktree,
//! reflogs, indexes and their cache trees).

use std::path::{Path, PathBuf};

use rgit_hash::ObjectId;
use rgit_object::ObjectKind;
use rgit_object::fsck::{MsgId, Severity};

use super::{
    Checker, ERROR_REACHABLE, ERROR_REFS, Emit, Event, KIND_BITS, Step, USED, messages as msg,
};
use crate::Repo;

/// How the caller reads an index file (the command line with its sparse
/// index hooks).
pub type ReadIndex<'a> = dyn Fn(&Path) -> Result<rgit_index::Index, rgit_index::Error> + 'a;

/// A worktree's git directory and how its per-worktree refs are named.
struct Wt {
    git_dir: PathBuf,
    /// `""` for the current worktree, `worktrees/<id>/` for others.
    prefix: String,
    /// Shown name of its index (`.git/index`, `.git/worktrees/<id>/index`).
    index_name: String,
    current: bool,
}

/// The current worktree first, then the others (main, linked).
fn worktrees(repo: &Repo) -> Vec<Wt> {
    let setup = &repo.setup;
    let common = &setup.common_dir;
    let mut out = vec![Wt {
        git_dir: setup.git_dir.clone(),
        prefix: String::new(),
        index_name: rgit_fs::path::join(&setup.git_dir, "index")
            .display()
            .to_string(),
        current: true,
    }];
    let cur = crate::worktrees::real(&setup.git_dir);
    if crate::worktrees::real(common) != cur {
        out.push(Wt {
            git_dir: common.clone(),
            prefix: "main-worktree/".into(),
            index_name: rgit_fs::path::join(common, "index").display().to_string(),
            current: false,
        });
    }
    for id in crate::worktrees::linked_ids(common) {
        let dir = rgit_fs::path::join(rgit_fs::path::join(common, "worktrees"), &id);
        if crate::worktrees::real(&dir) == cur {
            continue;
        }
        out.push(Wt {
            index_name: rgit_fs::path::join(&dir, "index").display().to_string(),
            git_dir: dir,
            prefix: format!("worktrees/{id}/"),
            current: false,
        });
    }
    out
}

/// Whether a file of the git directory is checked like a reference: a
/// name of capitals, `-` and `_` that ends in `_HEAD` (but not
/// `FETCH_HEAD` or `MERGE_HEAD`), or one of a few others such as `HEAD`.
fn is_root_ref(name: &str) -> bool {
    if name.is_empty()
        || !name
            .bytes()
            .all(|b| b.is_ascii_uppercase() || b == b'-' || b == b'_')
    {
        return false;
    }
    if matches!(name, "FETCH_HEAD" | "MERGE_HEAD") {
        return false;
    }
    name.ends_with("_HEAD")
        || matches!(
            name,
            "HEAD"
                | "AUTO_MERGE"
                | "BISECT_EXPECTED_REV"
                | "NOTES_MERGE_PARTIAL"
                | "NOTES_MERGE_REF"
                | "MERGE_AUTOSTASH"
        )
}

/// Loose ref files below `dir/refs`, sorted by name.
fn loose_refs(dir: &Path, sorted: bool) -> Vec<(String, PathBuf)> {
    let mut out = Vec::new();
    if sorted {
        let mut stack = vec![(String::from("refs"), dir.join("refs"))];
        while let Some((name, path)) = stack.pop() {
            let Ok(rd) = std::fs::read_dir(&path) else {
                continue;
            };
            for e in rd.filter_map(Result::ok) {
                let n = e.file_name().to_string_lossy().into_owned();
                let child = format!("{name}/{n}");
                let p = e.path();
                if p.is_dir() {
                    stack.push((child, p));
                } else if !n.ends_with(".lock") {
                    out.push((child, p));
                }
            }
        }
        out.sort();
    } else {
        directory_order(String::from("refs"), &dir.join("refs"), &mut out);
    }
    out
}

/// The files below `path` in the order the file system lists them, a
/// directory's entries before the next entry of its parent (git checks
/// the references in that order).
fn directory_order(name: String, path: &Path, out: &mut Vec<(String, PathBuf)>) {
    let Ok(rd) = std::fs::read_dir(path) else {
        return;
    };
    for e in rd.filter_map(Result::ok) {
        let n = e.file_name().to_string_lossy().into_owned();
        let child = format!("{name}/{n}");
        let p = e.path();
        if p.is_dir() {
            directory_order(child, &p, out);
        } else if !n.ends_with(".lock") {
            out.push((child, p));
        }
    }
}

/// The value of a ref file (following symbolic refs through `repo`).
fn read_head(repo: &Repo, git_dir: &Path) -> Option<ObjectId> {
    let data = rgit_refs::read_head_file(git_dir).ok()?;
    if let Some(target) = data.strip_prefix(b"ref:") {
        let target = String::from_utf8_lossy(target).trim().to_string();
        return repo.refs.resolve(&target);
    }
    let hex = repo.hash.hex_len();
    let oid = ObjectId::from_hex(repo.hash, data.get(..hex)?).ok()?;
    (!oid.is_null()).then_some(oid)
}

impl Checker {
    /// `references`: check the reference database. A reftable stack is
    /// checked by `reftable` when given (it reports its findings itself
    /// and returns whether one was an error).
    pub fn check_references(
        &mut self,
        repo: &Repo,
        reftable: Option<&mut dyn FnMut() -> bool>,
        emit: &mut Emit<'_>,
    ) {
        if !self.opts.references {
            return;
        }
        if self.opts.verbose {
            emit(Event::Step(Step::RefDatabase));
        }
        let meter = self.opts.meters.is_shown().then(|| {
            rgit_progress::Progress::start(msg::CHECKING_REF_DATABASE, 1, &self.opts.meters)
        });
        self.errors |= self.verify_refs(repo, reftable, emit);
        if let Some(mut m) = meter {
            m.set(1);
            m.stop();
        }
    }

    fn report_ref(&self, name: &str, id: MsgId, detail: &str, emit: &mut Emit<'_>) -> i32 {
        let severity = self.severity(id);
        if severity == Severity::Ignore {
            return 0;
        }
        emit(Event::Reference {
            name,
            id,
            severity,
            detail,
        });
        if severity == Severity::Error {
            ERROR_REFS
        } else {
            0
        }
    }

    /// Check the content of one loose ref file.
    fn check_ref_file(&self, name: &str, path: &Path, emit: &mut Emit<'_>) -> i32 {
        let Ok(data) = std::fs::read(path) else {
            return 0;
        };
        if let Some(target) = data.strip_prefix(b"ref:") {
            let target = String::from_utf8_lossy(target).trim().to_string();
            if name.ends_with("HEAD")
                && !name.starts_with("refs/")
                && !target.starts_with("refs/heads/")
            {
                return self.report_ref(
                    name,
                    MsgId::BadHeadTarget,
                    &msg::bad_head_target(&target),
                    emit,
                );
            }
            return 0;
        }
        let hex = self.hash.hex_len();
        let valid = data.len() >= hex
            && data[..hex].iter().all(u8::is_ascii_hexdigit)
            && ObjectId::from_hex(self.hash, &data[..hex]).is_ok();
        if !valid {
            let shown = String::from_utf8_lossy(&data);
            return self.report_ref(
                name,
                MsgId::BadRefContent,
                shown.trim_end_matches('\n'),
                emit,
            );
        }
        let oid = ObjectId::from_hex(self.hash, &data[..hex]).expect("checked");
        let mut errors = 0;
        if oid.is_null() {
            errors |= self.report_ref(
                name,
                MsgId::BadRefOid,
                &msg::bad_ref_oid(&oid.to_string()),
                emit,
            );
        }
        let rest = &data[hex..];
        if rest.is_empty() {
            errors |= self.report_ref(
                name,
                MsgId::RefMissingNewline,
                msg::REF_MISSING_NEWLINE,
                emit,
            );
        } else if rest != b"\n" {
            if !rest[0].is_ascii_whitespace() {
                let shown = String::from_utf8_lossy(&data);
                errors |= self.report_ref(
                    name,
                    MsgId::BadRefContent,
                    shown.trim_end_matches('\n'),
                    emit,
                );
            } else {
                let shown = String::from_utf8_lossy(rest);
                errors |= self.report_ref(
                    name,
                    MsgId::TrailingRefContent,
                    &msg::trailing_ref_content(&shown),
                    emit,
                );
            }
        }
        errors
    }

    fn verify_refs(
        &self,
        repo: &Repo,
        reftable: Option<&mut dyn FnMut() -> bool>,
        emit: &mut Emit<'_>,
    ) -> i32 {
        if repo.setup.format.ref_storage == rgit_repo::RefStorage::Reftable {
            let failed = reftable.is_some_and(|check| check());
            let mut errors = if failed { ERROR_REFS } else { 0 };
            // `HEAD` of every worktree has to point to a branch.
            for wt in worktrees(repo) {
                let name = match wt.prefix.as_str() {
                    "main-worktree/" => "HEAD".to_owned(),
                    prefix => format!("{prefix}HEAD"),
                };
                let Ok(data) = rgit_refs::read_head_file(&wt.git_dir) else {
                    continue;
                };
                if let Some(target) = data.strip_prefix(b"ref:") {
                    let target = String::from_utf8_lossy(target).trim().to_string();
                    if !target.starts_with("refs/heads/") {
                        errors |= self.report_ref(
                            &name,
                            MsgId::BadHeadTarget,
                            &msg::bad_head_target(&target),
                            emit,
                        );
                    }
                }
            }
            return errors;
        }
        let mut errors = 0;
        if self.opts.verbose {
            emit(Event::Step(Step::RefsConsistency));
        }
        for (name, path) in loose_refs(&repo.setup.common_dir, false) {
            if self.opts.verbose {
                emit(Event::Step(Step::Ref(&name)));
            }
            errors |= self.check_ref_file(&name, &path, emit);
        }
        // The root references in the git directory (`HEAD` of the current
        // worktree among them when it is the main one), as the directory
        // lists them.
        let main_is_current = crate::worktrees::real(&repo.setup.git_dir)
            == crate::worktrees::real(&repo.setup.common_dir);
        if let Ok(rd) = std::fs::read_dir(&repo.setup.common_dir) {
            for e in rd.filter_map(Result::ok) {
                let name = e.file_name().to_string_lossy().into_owned();
                if name == "HEAD" && !main_is_current {
                    continue;
                }
                if is_root_ref(&name) && e.path().is_file() {
                    if self.opts.verbose {
                        emit(Event::Step(Step::Ref(&name)));
                    }
                    errors |= self.check_ref_file(&name, &e.path(), emit);
                }
            }
        }
        for wt in worktrees(repo) {
            if wt.prefix == "main-worktree/" {
                errors |= self.check_ref_file("HEAD", &wt.git_dir.join("HEAD"), emit);
                continue;
            }
            if wt.current && main_is_current {
                continue;
            }
            let name = format!("{}HEAD", wt.prefix);
            if self.opts.verbose {
                emit(Event::Step(Step::Ref(&name)));
            }
            errors |= self.check_ref_file(&name, &wt.git_dir.join("HEAD"), emit);
        }
        if self.opts.verbose {
            let packed = repo.setup.common_dir.join("packed-refs");
            emit(Event::Step(Step::PackedRefs(&packed)));
        }
        errors
    }

    /// Add a ref head, reporting a missing object.
    fn ref_head(&mut self, oid: ObjectId, name: &str, emit: &mut Emit<'_>) {
        let has = self.exists(&oid);
        if !has && self.promised(&oid) {
            // Promised by a promisor remote (partial clone).
            return;
        }
        if !has {
            if self.logging {
                let n = self.number(&oid);
                self.lookup_log.push((n, 0));
            }
            emit(Event::InvalidPointer { name, id: &oid });
            self.errors |= ERROR_REACHABLE;
            return;
        }
        let n = self.touch(&oid);
        if name.starts_with("refs/heads/") && self.kind_of(n) != Some(ObjectKind::Commit) {
            emit(Event::NotACommit { name });
            self.errors |= ERROR_REFS;
        }
        self.push_head(n, || name.to_owned());
    }

    /// The ids the refs and the `HEAD`s of the other work trees point at, in
    /// the order git looks them up: before it reads the objects.
    pub fn ref_tips(repo: &Repo) -> Vec<ObjectId> {
        use rgit_refs::RefStore;
        let mut tips = Vec::new();
        let store = rgit_refs::files::FilesStore::new(&repo.setup.common_dir, repo.hash);
        let items = store
            .iter(&rgit_refs::IterOptions::prefix(""))
            .unwrap_or_default();
        for item in items {
            if let Some(oid) = repo.refs.resolve(item.name()) {
                tips.push(oid);
            }
        }
        for wt in worktrees(repo) {
            if wt.prefix != "main-worktree/" {
                tips.extend(read_head(repo, &wt.git_dir));
            }
        }
        tips
    }

    /// The default heads: all refs, `HEAD` of every worktree and (with
    /// [`super::Options::reflogs`]) the reflog entries.
    pub fn default_heads(&mut self, repo: &Repo, emit: &mut Emit<'_>) {
        use rgit_refs::RefStore;
        let mut count = 0;
        let store = rgit_refs::files::FilesStore::new(&repo.setup.common_dir, repo.hash);
        let items = store
            .iter(&rgit_refs::IterOptions::prefix(""))
            .unwrap_or_default();
        for item in items {
            count += 1;
            let name = item.name().to_string();
            match repo.refs.resolve(&name) {
                Some(oid) => self.ref_head(oid, &name, emit),
                None => {
                    // Unreadable content counts as the null id.
                    let null = repo.hash.null();
                    emit(Event::InvalidPointer {
                        name: &name,
                        id: &null,
                    });
                    self.errors |= ERROR_REACHABLE;
                }
            }
        }
        let wts = worktrees(repo);
        for wt in &wts {
            if wt.prefix == "main-worktree/" {
                continue;
            }
            let name = format!("{}HEAD", wt.prefix);
            if let Some(oid) = read_head(repo, &wt.git_dir) {
                count += 1;
                self.ref_head(oid, &name, emit);
            } else if let Ok(data) = rgit_refs::read_head_file(&wt.git_dir) {
                // A detached HEAD whose object is missing.
                let hex = repo.hash.hex_len();
                if let Some(oid) = data
                    .get(..hex)
                    .and_then(|h| ObjectId::from_hex(repo.hash, h).ok())
                {
                    if !oid.is_null() {
                        count += 1;
                        self.ref_head(oid, &name, emit);
                    }
                }
            }
        }
        if self.opts.reflogs {
            for wt in &wts {
                if wt.prefix == "main-worktree/" {
                    continue;
                }
                let logs = rgit_refs::reflog::FilesReflog::new(
                    &wt.git_dir,
                    &repo.setup.common_dir,
                    repo.hash,
                );
                if let Ok(Some(data)) = logs.read_raw("HEAD") {
                    self.reflog_heads(repo, &data, &format!("{}HEAD", wt.prefix), emit);
                }
            }
            let logs = rgit_refs::reflog::FilesReflog::new(
                &repo.setup.common_dir,
                &repo.setup.common_dir,
                repo.hash,
            );
            if logs.is_reftable() {
                for name in logs.list().unwrap_or_default() {
                    if !name.starts_with("refs/") {
                        continue;
                    }
                    if let Ok(Some(data)) = logs.read_raw(&name) {
                        self.reflog_heads(repo, &data, &name, emit);
                    }
                }
            } else {
                for (name, path) in loose_refs(&repo.setup.common_dir.join("logs"), true) {
                    if let Ok(data) = std::fs::read(&path) {
                        self.reflog_heads(repo, &data, &name, emit);
                    }
                }
            }
        }
        self.default_refs += count;
    }

    fn reflog_heads(&mut self, repo: &Repo, data: &[u8], name: &str, emit: &mut Emit<'_>) {
        self.typed_lookups = 2;
        self.reflog_heads_inner(repo, data, name, emit);
        self.typed_lookups = 0;
    }

    fn reflog_heads_inner(&mut self, repo: &Repo, data: &[u8], name: &str, emit: &mut Emit<'_>) {
        for e in rgit_refs::reflog::Entry::parse_all(data, repo.hash) {
            if self.opts.verbose {
                emit(Event::Step(Step::Reflog {
                    old: &e.old,
                    new: &e.new,
                }));
            }
            for oid in [e.old, e.new] {
                if oid.is_null() {
                    continue;
                }
                let has = self.exists(&oid);
                if !has && self.promised(&oid) {
                    continue;
                }
                if !has {
                    emit(Event::InvalidReflogEntry { name, id: &oid });
                    self.errors |= ERROR_REACHABLE;
                    continue;
                }
                let n = self.touch(&oid);
                self.push_head(n, || format!("{name}@{{{}}}", e.time));
            }
        }
    }

    /// Index entries, cache trees and resolve-undo records of every
    /// worktree's index, read with `read_index`.
    pub fn index_heads(
        &mut self,
        repo: &Repo,
        read_index: &super::ReadIndex<'_>,
        emit: &mut Emit<'_>,
    ) {
        // The entries are looked up with their types.
        self.typed_lookups = 1;
        self.index_heads_typed(repo, read_index, emit);
        self.typed_lookups = 0;
    }

    fn index_heads_typed(
        &mut self,
        repo: &Repo,
        read_index: &super::ReadIndex<'_>,
        emit: &mut Emit<'_>,
    ) {
        for wt in worktrees(repo) {
            let path = if wt.current {
                repo.index_path()
            } else {
                wt.git_dir.join("index")
            };
            if !path.exists() {
                continue;
            }
            let index = match read_index(&path) {
                Ok(i) => i,
                Err(error) => {
                    emit(Event::IndexUnreadable {
                        path: &path,
                        error: &error,
                    });
                    self.errors |= ERROR_REFS;
                    continue;
                }
            };
            let label = if wt.current {
                ""
            } else {
                wt.index_name.as_str()
            };
            for e in index.entries() {
                if e.mode.is_gitlink() {
                    continue;
                }
                let n = self.touch(&e.id);
                self.flags[n as usize] |= USED;
                if self.flags[n as usize] >> KIND_BITS == 0 {
                    self.set_kind(n, ObjectKind::Blob);
                }
                self.push_head(n, || {
                    format!("{label}:{}", String::from_utf8_lossy(e.path()))
                });
            }
            if let Some(tree) = index.cache_tree() {
                let mut stack = vec![(&tree.root, String::new())];
                while let Some((node, dir)) = stack.pop() {
                    // One line per node of the cache tree, valid or not.
                    if self.opts.verbose {
                        emit(Event::Step(Step::CacheTree(&wt.index_name)));
                    }
                    if let Some(id) = node.id() {
                        if !self.exists(id) {
                            emit(Event::InvalidCacheTree {
                                id,
                                index: &wt.index_name,
                            });
                            self.errors |= ERROR_REFS;
                            continue;
                        }
                        let n = self.touch(id);
                        self.flags[n as usize] |= USED;
                        self.push_head(n, || format!("{label}:{dir}"));
                    }
                    for c in node.children.iter().rev() {
                        stack.push((c, format!("{dir}{}/", String::from_utf8_lossy(&c.name))));
                    }
                }
            }
            // The recorded stages of resolved conflicts are reachable too.
            for r in index.resolve_undo() {
                for (mode, id) in r.stages.iter().flatten() {
                    if mode & 0o170000 == 0o160000 {
                        continue;
                    }
                    let n = self.touch(id);
                    self.flags[n as usize] |= USED;
                    if self.flags[n as usize] >> KIND_BITS == 0 {
                        self.set_kind(n, ObjectKind::Blob);
                    }
                    self.push_head(n, || {
                        format!("{label}:{}", String::from_utf8_lossy(&r.path))
                    });
                }
            }
        }
    }
}
