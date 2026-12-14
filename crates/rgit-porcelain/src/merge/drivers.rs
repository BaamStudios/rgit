// SPDX-License-Identifier: MIT
//! Merge attributes and drivers of a repository for `rgit-merge`
//! (gitattributes(5) "Performing a three-way merge", config/merge.adoc),
//! shared by `merge` and the library (#731): the `merge` attribute
//! (`text`, `binary`, `union`, a custom driver, or unset),
//! `merge.default`, `conflict-marker-size`, custom drivers
//! (`merge.<driver>.driver` with `%O %A %B %L %P %S %X %Y`, run by the
//! shell in the top of the work tree on temporary files) and their
//! `merge.<driver>.recursive` driver for inner merges, and the
//! renormalization of `merge.renormalize` (done by the caller's
//! converter).

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io::Write as _;
use std::path::PathBuf;
use std::rc::Rc;

use rgit_attr::{AttrId, Attributes, Order, Source, State};
use rgit_config::ConfigSet;
use rgit_hash::{HashKind, ObjectId};
use rgit_index::{Index, PathOptions};
use rgit_merge::{Driver, DriverInput, PathMerge};
use rgit_odb::ObjectDatabase;

use crate::messages::merge as msg;

/// Converts a merged blob to the work tree and back (`merge.renormalize`).
pub type Renormalize = Box<dyn Fn(&[u8], Vec<u8>) -> Vec<u8>>;

/// What the drivers need from their caller.
pub struct Host {
    /// Variables the custom drivers run with (on top of
    /// [`Host::child_env`]).
    pub env: Vec<(OsString, OsString)>,
    /// The environment the custom drivers start from: the process
    /// environment for the command line, [`crate::Repo::child_env`] for a
    /// library.
    pub child_env: rgit_config::ChildEnv,
    /// The renormalization of `merge.renormalize`, if wanted.
    pub renormalize: Option<Renormalize>,
    /// Opens the object database of a submodule (its `objects`
    /// directory).
    pub open_odb: Box<dyn Fn(PathBuf, HashKind) -> ObjectDatabase>,
    /// Receives warnings (whole lines: "warning: ...").
    pub warn: Box<dyn Fn(&str)>,
    /// Called before a custom driver runs (the command line flushes its
    /// output).
    pub before_run: Box<dyn Fn()>,
}

impl Host {
    /// No renormalization, no environment, warnings dropped, submodule
    /// databases opened with their packs.
    pub fn quiet() -> Host {
        Host {
            env: Vec::new(),
            child_env: rgit_config::ChildEnv::inherit(),
            renormalize: None,
            open_odb: Box::new(|dir, hash| {
                ObjectDatabase::open(dir, hash, rgit_odb::LooseOptions::default())
            }),
            warn: Box::new(|_| {}),
            before_run: Box::new(|| {}),
        }
    }
}

struct Lookup {
    attrs: Attributes<'static>,
    merge: AttrId,
    marker: AttrId,
}

/// The merge attributes and drivers of a repository.
pub struct RepoPathMerge {
    lookup: RefCell<Lookup>,
    config: ConfigSet,
    root: PathBuf,
    host: Host,
    hash: HashKind,
    /// The object databases of checked-out submodules by path.
    submodules: RefCell<HashMap<Vec<u8>, Option<Rc<ObjectDatabase>>>>,
    /// Paths whose invalid marker size was reported.
    warned: RefCell<HashSet<Vec<u8>>>,
}

impl std::fmt::Debug for RepoPathMerge {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("RepoPathMerge")
    }
}

/// Adds the `.gitattributes` files of `tree` that `index` lacks.
pub fn add_attribute_files(
    odb: &ObjectDatabase,
    paths: PathOptions,
    index: &mut Index,
    tree: &ObjectId,
) {
    let Ok(entries) = rgit_unpack::tree_entries(odb, tree) else {
        return;
    };
    let add = rgit_index::AddOptions {
        paths,
        ok_to_replace: false,
        skip_df_check: true,
        skip_path_check: true,
    };
    for e in entries {
        let p = e.path();
        let name = p.rsplit(|&b| b == b'/').next().unwrap_or(p);
        if name == b".gitattributes" && index.get(p, rgit_index::Stage::MERGED).is_none() {
            let _ = index.add(e, add);
        }
    }
}

/// The attributes a merge looks up: `attr_tree` (`Some(None)`: the empty
/// tree) only when given (`--attr-source`, `attr.tree`), else the work
/// tree `work_tree` with `index` as the fall-back.
pub fn merge_attributes(
    odb: &ObjectDatabase,
    options: &rgit_attr::Options,
    paths: PathOptions,
    work_tree: Option<PathBuf>,
    index: &Index,
    attr_tree: Option<Option<ObjectId>>,
) -> Attributes<'static> {
    let source = match attr_tree {
        Some(tree) => {
            let mut t = Index::new(odb.hash_kind());
            if let Some(tree) = tree {
                add_attribute_files(odb, paths, &mut t, &tree);
            }
            Source::Snapshot {
                root: None,
                index: rgit_attr::snapshot(&t, odb),
                order: Order::WorkTreeFirst,
            }
        }
        None => Source::Snapshot {
            root: work_tree,
            index: rgit_attr::snapshot(index, odb),
            order: Order::WorkTreeFirst,
        },
    };
    Attributes::new(options, source)
}

impl RepoPathMerge {
    /// The drivers of a repository with the configuration `config`, the
    /// attributes `attrs` (see [`merge_attributes`]), custom drivers
    /// running in `root` (the top of the work tree).
    pub fn new(
        config: ConfigSet,
        root: PathBuf,
        hash: HashKind,
        mut attrs: Attributes<'static>,
        host: Host,
    ) -> RepoPathMerge {
        let merge = attrs.id(b"merge");
        let marker = attrs.id(b"conflict-marker-size");
        RepoPathMerge {
            lookup: RefCell::new(Lookup {
                attrs,
                merge,
                marker,
            }),
            config,
            root,
            host,
            hash,
            submodules: RefCell::new(HashMap::new()),
            warned: RefCell::new(HashSet::new()),
        }
    }

    fn config_value(&self, key: &str) -> Option<Vec<u8>> {
        self.config
            .get(key)
            .and_then(|e| e.value.as_ref())
            .map(|v| v.to_vec())
    }

    /// The driver called `name`: a built-in one or a configured custom
    /// one (an unknown name merges as text).
    fn named(&self, name: &[u8], inner: bool) -> Driver {
        match name {
            b"text" => return Driver::Text,
            b"binary" => return Driver::Binary,
            b"union" => return Driver::Union,
            _ => {}
        }
        let n = String::from_utf8_lossy(name);
        if inner {
            if let Some(r) = self.config_value(&format!("merge.{n}.recursive")) {
                if r != name {
                    return self.named(&r, false);
                }
            }
        }
        if self.config_value(&format!("merge.{n}.driver")).is_some() {
            Driver::Custom(name.to_vec())
        } else {
            Driver::Text
        }
    }

    /// The object database of the submodule checked out at `path`.
    fn submodule_odb(&self, path: &[u8]) -> Option<Rc<ObjectDatabase>> {
        if let Some(o) = self.submodules.borrow().get(path) {
            return o.clone();
        }
        let dir = self.root.join(String::from_utf8_lossy(path).as_ref());
        let odb = rgit_submodule::gitdir::git_dir_of(&dir).and_then(|g| {
            let objects = g.join("objects");
            objects
                .is_dir()
                .then(|| Rc::new((self.host.open_odb)(objects, self.hash)))
        });
        self.submodules
            .borrow_mut()
            .insert(path.to_vec(), odb.clone());
        odb
    }
}

/// `s` quoted for the shell like git's `sq_quote`: `'...'`, with `'` and
/// `!` escaped outside the quotes.
fn sq(s: &[u8]) -> String {
    let s = String::from_utf8_lossy(s);
    let mut out = String::with_capacity(s.len() + 2);
    out.push('\'');
    for c in s.chars() {
        match c {
            '\'' | '!' => {
                out.push('\'');
                out.push('\\');
                out.push(c);
                out.push('\'');
            }
            _ => out.push(c),
        }
    }
    out.push('\'');
    out
}

fn seed() -> u64 {
    let t = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos() as u64)
        .unwrap_or(1);
    (t ^ (u64::from(std::process::id()) << 32)) | 1
}

/// A new temporary file `.merge_file_XXXXXX` in `dir` holding `data`, for
/// its owner only (as git creates it): it holds a version of a file that
/// may not be in the work tree, whose files others may read.
fn temp_file(dir: &std::path::Path, data: &[u8], seed: &mut u64) -> std::io::Result<String> {
    const CHARS: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";
    loop {
        let mut name = String::from(".merge_file_");
        for _ in 0..6 {
            *seed ^= *seed << 13;
            *seed ^= *seed >> 7;
            *seed ^= *seed << 17;
            name.push(CHARS[(*seed % CHARS.len() as u64) as usize] as char);
        }
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        match options.open(dir.join(&name)) {
            Ok(mut f) => {
                f.write_all(data)?;
                return Ok(name);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(e),
        }
    }
}

impl PathMerge for RepoPathMerge {
    fn driver(&self, path: &[u8], inner: bool) -> (Driver, Option<usize>) {
        let (merge, marker) = {
            let mut l = self.lookup.borrow_mut();
            let out = l.attrs.lookup(path, false);
            let r = (out.get(l.merge).clone(), out.get(l.marker).clone());
            for w in l.attrs.take_warnings() {
                (self.host.warn)(&w);
            }
            r
        };
        let driver = match merge {
            State::Set => Driver::Text,
            State::Unset => Driver::Binary,
            State::Value(v) => self.named(&v, inner),
            State::Unspecified => match self.config_value("merge.default") {
                Some(v) => self.named(&v, inner),
                None => Driver::Text,
            },
        };
        let size = match marker {
            State::Value(v) => {
                let s = String::from_utf8_lossy(&v).into_owned();
                match s.parse::<i64>() {
                    Ok(n) if n > 0 => usize::try_from(n).ok(),
                    Ok(_) => None,
                    Err(_) => {
                        if self.warned.borrow_mut().insert(path.to_vec()) {
                            (self.host.warn)(&format!("warning: {}", msg::invalid_marker_size(&s)));
                        }
                        None
                    }
                }
            }
            _ => None,
        };
        (driver, size)
    }

    fn run(&self, name: &[u8], input: &DriverInput<'_>) -> Result<(Vec<u8>, bool), String> {
        let n = String::from_utf8_lossy(name).into_owned();
        let cmd = self
            .config_value(&format!("merge.{n}.driver"))
            .unwrap_or_default();
        let fail = || msg::FAILED_INTERNAL_MERGE.to_owned();
        let mut seed = seed();
        let o = temp_file(&self.root, input.base, &mut seed).map_err(|_| fail())?;
        let a = temp_file(&self.root, input.ours, &mut seed).map_err(|_| fail())?;
        let b = temp_file(&self.root, input.theirs, &mut seed).map_err(|_| fail())?;
        let mut line = String::new();
        let cmd = String::from_utf8_lossy(&cmd).into_owned();
        let mut chars = cmd.chars();
        while let Some(c) = chars.next() {
            if c != '%' {
                line.push(c);
                continue;
            }
            match chars.next() {
                Some('O') => line.push_str(&o),
                Some('A') => line.push_str(&a),
                Some('B') => line.push_str(&b),
                Some('L') => line.push_str(&input.marker_size.to_string()),
                Some('P') => line.push_str(&sq(input.path)),
                Some('S') => line.push_str(&sq(input.base_label)),
                Some('X') => line.push_str(&sq(input.ours_label)),
                Some('Y') => line.push_str(&sq(input.theirs_label)),
                Some('%') => line.push('%'),
                Some(other) => {
                    line.push('%');
                    line.push(other);
                }
                None => line.push('%'),
            }
        }
        (self.host.before_run)();
        let mut command = std::process::Command::new(rgit_fs::spawn::shell_path());
        self.host.child_env.apply(&mut command);
        let status = command
            .arg("-c")
            .arg(&line)
            .current_dir(&self.root)
            .envs(self.host.env.iter().map(|(k, v)| (k, v)))
            .stdin(std::process::Stdio::null())
            .status();
        let result = std::fs::read(self.root.join(&a));
        for f in [&o, &a, &b] {
            let _ = std::fs::remove_file(self.root.join(f));
        }
        let status = status.map_err(|_| fail())?;
        // Windows reports the raw wait status of an MSYS shell killed by a
        // signal (9 << 8); Git for Windows keeps only the low byte.
        let code = match status.code().map(|c| c & 0xff) {
            Some(c) if c < 128 => c,
            _ => return Err(fail()),
        };
        let data = result.map_err(|_| fail())?;
        Ok((data, code == 0))
    }

    fn submodule_is_ancestor(
        &self,
        path: &[u8],
        ancestor: &ObjectId,
        descendant: &ObjectId,
    ) -> Option<bool> {
        let odb = self.submodule_odb(path)?;
        let has = |id: &ObjectId| matches!(odb.read(id), Ok(Some(_)));
        if !has(ancestor) || !has(descendant) {
            return None;
        }
        if ancestor == descendant {
            return Some(true);
        }
        let commits = rgit_merge::ObjectCommits {
            objects: &*odb,
            shallow: std::collections::HashSet::new(),
            label: Box::new(|id: &ObjectId| id.to_hex().into_bytes()),
            graph: None,
        };
        let bases = rgit_merge::merge_bases(&commits, ancestor, descendant).ok()?;
        Some(bases.contains(ancestor))
    }

    fn submodule_merges(&self, path: &[u8], ours: &ObjectId, theirs: &ObjectId) -> Vec<Vec<u8>> {
        use rgit_refs::RefStore;
        let Some(odb) = self.submodule_odb(path) else {
            return Vec::new();
        };
        let dir = self.root.join(String::from_utf8_lossy(path).as_ref());
        let Some(git_dir) = rgit_submodule::gitdir::git_dir_of(&dir) else {
            return Vec::new();
        };
        let store = rgit_refs::files::FilesStore::new(git_dir, self.hash);
        let tips: Vec<ObjectId> = store
            .iter(&rgit_refs::IterOptions::prefix(""))
            .unwrap_or_default()
            .into_iter()
            .filter_map(|i| match i {
                rgit_refs::IterItem::Ref(r) => r.oid,
                _ => None,
            })
            .collect();
        // The commits reachable from the references, parents first.
        let mut parents: std::collections::HashMap<ObjectId, Vec<ObjectId>> =
            std::collections::HashMap::new();
        let mut order: Vec<ObjectId> = Vec::new();
        let mut stack: Vec<(ObjectId, bool)> = tips.iter().rev().map(|t| (*t, false)).collect();
        while let Some((id, done)) = stack.pop() {
            if done {
                order.push(id);
                continue;
            }
            if parents.contains_key(&id) {
                continue;
            }
            let Ok(info) = rgit_merge::read_commit(&*odb, &id) else {
                continue;
            };
            stack.push((id, true));
            for p in info.parents.iter().rev() {
                if !parents.contains_key(p) {
                    stack.push((*p, false));
                }
            }
            parents.insert(id, info.parents);
        }
        // Which commits contain `ours` and `theirs`.
        let mut reach: std::collections::HashMap<ObjectId, (bool, bool)> =
            std::collections::HashMap::new();
        for id in &order {
            let mut r = (id == ours, id == theirs);
            for p in &parents[id] {
                if let Some(pr) = reach.get(p) {
                    r = (r.0 || pr.0, r.1 || pr.1);
                }
            }
            reach.insert(*id, r);
        }
        let both = |id: &ObjectId| reach.get(id) == Some(&(true, true));
        // The earliest of them: no parent contains both.
        let mut seen = std::collections::HashSet::new();
        let mut out = Vec::new();
        for id in &order {
            if !both(id) || parents[id].iter().any(&both) || !seen.insert(*id) {
                continue;
            }
            let Ok(Some(raw)) = odb.read(id) else {
                continue;
            };
            let Ok(commit) = rgit_object::Commit::parse(self.hash, &raw.data) else {
                continue;
            };
            let subject = commit
                .message()
                .split(|&b| b == b'\n')
                .next()
                .unwrap_or_default();
            let mut line = id.to_hex().as_bytes()[..7].to_vec();
            line.push(b' ');
            line.extend_from_slice(subject);
            out.push(line);
        }
        out
    }

    fn renormalize(&self, path: &[u8], data: Vec<u8>) -> Vec<u8> {
        match &self.host.renormalize {
            Some(f) => f(path, data),
            None => data,
        }
    }
}
