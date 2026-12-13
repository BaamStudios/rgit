// SPDX-License-Identifier: MIT
//! Pieces of `git clone` past the fetch: the configuration of the branch
//! that is checked out, and the initial checkout of a fresh work tree
//! through the unpack machinery (`rgit_unpack`, as `read-tree -u`).

use std::path::Path;

use rgit_config::ConfigSet;
use rgit_hash::ObjectId;
use rgit_index::Index;
use rgit_odb::ObjectDatabase;
use rgit_progress::Meters;
use rgit_progress::callback::Sink;
use rgit_worktree::stat::{Checker, StatOptions};

use crate::worktree_content::Converter;
use crate::{Error, Result};

/// The configuration of the local branch `full` (`refs/heads/<name>`)
/// that tracks the same branch of remote `origin`: `branch.<name>.remote`,
/// `branch.<name>.merge`, and `branch.<name>.rebase` when
/// `branch.autoSetupRebase` is `always` or `remote`. Keys and values in
/// the order git writes them, as [`rgit_bstr`] strings like `full`.
pub fn branch_config(config: &ConfigSet, origin: &str, full: &str) -> Vec<(String, String)> {
    let short = full.strip_prefix("refs/heads/").unwrap_or(full);
    let mut out = vec![
        (format!("branch.{short}.remote"), origin.to_owned()),
        (format!("branch.{short}.merge"), full.to_owned()),
    ];
    let rebase = config
        .string("branch.autosetuprebase")
        .ok()
        .flatten()
        .is_some_and(|v| {
            let v = v.to_string();
            v == "always" || v == "remote"
        });
    if rebase {
        out.push((format!("branch.{short}.rebase"), "true".to_owned()));
    }
    out
}

/// Where an initial checkout writes.
#[derive(Debug, Clone, Copy)]
pub struct Checkout<'a> {
    /// The configuration (conversions, filters).
    pub config: &'a ConfigSet,
    /// The attribute files ([`crate::worktree_content::attribute_options`]).
    pub attr_options: &'a rgit_attr::Options,
    /// The objects.
    pub odb: &'a ObjectDatabase,
    /// The top of the (empty) work tree.
    pub work_tree: &'a Path,
    /// The git directory.
    pub git_dir: &'a Path,
    /// The index file to write.
    pub index_path: &'a Path,
    /// `core.symlinks` and the other stat settings.
    pub stat: StatOptions,
    /// The environment filter drivers start from ([`crate::Repo::child_env`]).
    pub child_env: &'a rgit_config::ChildEnv,
    /// The sparse checkout patterns (`--sparse`): entries outside them
    /// get the skip-worktree bit and are not written.
    pub sparse: Option<&'a rgit_worktree::sparse::Sparse>,
}

/// Smudges blobs with a [`Converter`]; the first failure is kept.
struct Smudge<'a>(
    &'a Converter<&'a ObjectDatabase, Box<Index>>,
    std::cell::RefCell<Option<Error>>,
);

impl rgit_unpack::Filter for Smudge<'_> {
    fn to_worktree(&self, path: &[u8], id: &ObjectId, data: Vec<u8>) -> Vec<u8> {
        match self.0.to_worktree(path, data, Some(id)) {
            Ok(d) => d,
            Err(e) => {
                self.1.borrow_mut().get_or_insert(e);
                Vec::new()
            }
        }
    }
}

/// Check out `tree` into the empty work tree of `target` and write the
/// index, like the checkout of `git clone`: every file is written (with
/// the conversions of the attributes in `tree`), the meters `Updating
/// files` go to `meters`, and the messages of entries that could not be
/// written (returned too) and of the filters go to `sink`.
///
/// # Errors
///
/// The tree cannot be read, a `required` filter failed, or the index
/// cannot be written.
pub fn initial_checkout(
    target: &Checkout<'_>,
    tree: ObjectId,
    meters: &Meters,
    sink: &Sink,
) -> Result<Vec<String>> {
    use rgit_unpack::{Merge, Options, Worktree};
    let hash = target.odb.hash_kind();
    let old = Index::new(hash);
    let checker = Checker::new(target.work_tree, hash, target.stat, None);
    let wt = Worktree {
        root: target.work_tree,
        checker: &checker,
        sink,
    };
    let mut opts = Options {
        sparse: target.sparse,
        reset: true,
        update: true,
        initial_checkout: true,
        ..Options::default()
    };
    let plan = rgit_unpack::plan(target.odb, &old, &Merge::OneWay(tree), Some(&wt), &mut opts)
        .map_err(|e| Error::fatal(e.to_string()))?;
    let converter = Converter::new(
        target.config,
        target.attr_options,
        Some(target.work_tree.to_path_buf()),
        target.git_dir,
        target.odb,
        // The planned index (once per clone): the converter keeps it
        // for its `text=auto` lookups, the plan is consumed below.
        Some(Box::new(plan.index().clone())),
        rgit_attr::Order::IndexFirst,
    )?
    .child_env(target.child_env.clone());
    let smudge = Smudge(&converter, std::cell::RefCell::new(None));
    let applied = plan
        .detect_collisions()
        .apply_with_progress(target.odb, &wt, &smudge, meters);
    converter.finish();
    for d in converter.take_diagnostics() {
        sink.message(
            match d.level {
                crate::Level::Hint => rgit_progress::callback::Level::Hint,
                crate::Level::Warning => rgit_progress::callback::Level::Warning,
                _ => rgit_progress::callback::Level::Error,
            },
            &d.text,
        );
    }
    if let Some(e) = smudge.1.into_inner() {
        return Err(e);
    }
    for e in &applied.errors {
        sink.error(e);
    }
    applied
        .index
        .write_file(
            target.index_path,
            &rgit_fs::LockOptions::new(target.config.shared_repository()),
            &rgit_index::WriteOptions::default(),
        )
        .map_err(|e| Error::fatal(e.to_string()))?;
    Ok(applied.errors)
}

// The steps of a clone between connecting and the checkout, shared by
// `rgit clone` and the facade's `Repository::clone`.

use std::collections::HashSet;
use std::path::PathBuf;

use rgit_fetch::LocalRepo;
use rgit_protocol::v2::RemoteRef;
use rgit_refs::packed::PackedRef;
use rgit_remote::refspec::RefspecSet;

use crate::messages::clone as msg;

/// What `HEAD` of the new repository becomes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewHead {
    /// A branch (full name) and its tip.
    Branch(String, ObjectId),
    /// `--branch <tag>` or `--revision`: detached at the tag (name and
    /// object as advertised).
    Tag(String, ObjectId),
    /// The remote's `HEAD` is detached.
    Detached(ObjectId),
}

impl NewHead {
    /// The object `HEAD` will point at (before peeling a tag).
    pub fn id(&self) -> ObjectId {
        match self {
            NewHead::Branch(_, id) | NewHead::Tag(_, id) | NewHead::Detached(id) => *id,
        }
    }
}

/// What a clone lists from the remote ([`ref_prefixes`]).
#[derive(Debug, Clone, Copy, Default)]
pub struct Listing<'a> {
    /// `--mirror`: everything.
    pub mirror: bool,
    /// `--revision`: everything (the revision may be any ref).
    pub revision: bool,
    /// The tags are fetched (not `--no-tags`).
    pub tags: bool,
    /// `--branch`.
    pub branch: Option<&'a str>,
    /// `--single-branch` (given, or implied by a shallow clone).
    pub single_branch: bool,
    /// Additional fetch refspecs (`-c remote.<name>.fetch=...`).
    pub extra_fetch: &'a [String],
}

/// The `ref-prefix`es of the clone's `ls-refs` (empty: everything).
pub fn ref_prefixes(l: &Listing<'_>) -> Vec<String> {
    let mut out = Vec::new();
    if l.mirror || l.revision {
        return out;
    }
    out.push("refs/heads/".into());
    if l.tags || l.branch.is_some() {
        out.push("refs/tags/".into());
    }
    // The names `--branch` could stand for.
    if let Some(b) = l.branch {
        for p in ["", "refs/", "refs/tags/", "refs/heads/", "refs/remotes/"] {
            out.push(format!("{p}{b}"));
        }
        out.push(format!("refs/remotes/{b}/HEAD"));
    }
    for spec in l.extra_fetch {
        let src = spec.trim_start_matches('+');
        let src = src.split(':').next().unwrap_or(src);
        let prefix = src.split('*').next().unwrap_or(src);
        if !prefix.is_empty() && !src.starts_with('^') {
            out.push(prefix.to_owned());
        }
    }
    // A single branch named by --branch does not need the remote HEAD
    // (and gets no `refs/remotes/<origin>/HEAD` over protocol v2).
    if l.branch.is_none() || !l.single_branch {
        out.push("HEAD".into());
    }
    out
}

/// Drop advertised references with invalid names and invalid symref
/// targets (with a warning to `sink`), and, when `prefixes` is not empty,
/// what a v0/v1 server lists beyond them.
pub fn clean_advertised(refs: &mut Vec<RemoteRef>, prefixes: &[String], sink: &Sink) {
    let valid = |name: &[u8]| {
        rgit_refs::name::is_valid_refname(name, rgit_refs::name::RefNameFlags::ONELEVEL)
    };
    refs.retain(|r| {
        let ok = r.name == b"HEAD" || valid(&r.name);
        if !ok {
            sink.warning(&msg::invalid_advertised_ref(&String::from_utf8_lossy(
                &r.name,
            )));
        }
        ok
    });
    for r in refs.iter_mut() {
        if let Some(t) = r.symref_target.as_ref().filter(|t| !valid(t)) {
            sink.warning(&msg::invalid_symref_target(&String::from_utf8_lossy(t)));
            r.symref_target = None;
        }
    }
    if !prefixes.is_empty() {
        refs.retain(|r| {
            r.name == b"HEAD"
                || prefixes
                    .iter()
                    .any(|p| r.name.starts_with(&rgit_bstr::to_bytes(p)))
        });
    }
}

/// The branch the remote's `HEAD` names: its symref target, else (a
/// detached `HEAD`) the branch at the same commit, preferring
/// `refs/heads/<default_branch()>`, else the first one.
pub fn head_target(refs: &[RemoteRef], default_branch: impl Fn() -> String) -> Option<String> {
    let head = refs.iter().find(|r| r.name == b"HEAD")?;
    if let Some(t) = &head.symref_target {
        return Some(rgit_bstr::from_bytes(t).into_owned());
    }
    let oid = head.oid?;
    let preferred = format!("refs/heads/{}", default_branch());
    let branches = || {
        refs.iter()
            .filter(|r| r.oid == Some(oid) && r.name.starts_with(b"refs/heads/"))
    };
    branches()
        .find(|r| r.name == *rgit_bstr::to_bytes(&preferred))
        .or_else(|| branches().next())
        .map(|r| rgit_bstr::from_bytes(&r.name).into_owned())
}

/// `--revision`: a full object name, or a ref the remote advertises
/// (full name, or the usual `refs/`, `refs/tags/`, `refs/heads/`,
/// `refs/remotes/` abbreviations). Returns the name and the object.
pub fn resolve_revision(
    rev: &str,
    refs: &[RemoteRef],
    hash: rgit_hash::HashKind,
) -> Option<(String, ObjectId)> {
    if rev.len() == hash.hex_len()
        && let Ok(oid) = ObjectId::from_hex(hash, rev.as_bytes())
    {
        return Some((rev.to_owned(), oid));
    }
    let candidates = [
        rev.to_owned(),
        format!("refs/{rev}"),
        format!("refs/tags/{rev}"),
        format!("refs/heads/{rev}"),
        format!("refs/remotes/{rev}"),
        format!("refs/remotes/{rev}/HEAD"),
    ];
    candidates.iter().find_map(|name| {
        refs.iter()
            .find(|r| r.name == *rgit_bstr::to_bytes(name))
            .and_then(|r| r.oid)
            .map(|oid| (name.clone(), oid))
    })
}

/// What the new `HEAD` becomes: `revision` (`--revision`), else `branch`
/// (`--branch`, a branch or a tag), else the remote's `HEAD`
/// (`head_target` from [`head_target`]), else (no `HEAD` advertised) the
/// remote branch named like the local default branch. `None`: nothing
/// to check out (an empty remote or an unborn `HEAD`).
///
/// Names here and in [`NewHead`] are [`rgit_bstr`] strings: bytes that
/// are not UTF-8 are escaped, so any reference name round-trips.
///
/// # Errors
///
/// `revision` or `branch` names nothing the remote `origin` has (git's
/// messages).
pub fn choose_head(
    refs: &[RemoteRef],
    revision: Option<&str>,
    branch: Option<&str>,
    head_target: Option<&str>,
    origin: &str,
    hash: rgit_hash::HashKind,
    default_branch: impl Fn() -> String,
) -> Result<Option<NewHead>> {
    let found = |name: &str| {
        refs.iter()
            .find(|r| r.name == *rgit_bstr::to_bytes(name))
            .and_then(|r| r.oid)
    };
    if let Some(rev) = revision {
        let (name, oid) = resolve_revision(rev, refs, hash)
            .ok_or_else(|| Error::fatal(msg::remote_revision_not_found(rev, origin)))?;
        return Ok(Some(NewHead::Tag(name, oid)));
    }
    if let Some(b) = branch {
        let head = format!("refs/heads/{b}");
        let tag = format!("refs/tags/{b}");
        return found(&head)
            .map(|oid| NewHead::Branch(head.clone(), oid))
            .or_else(|| found(&tag).map(|oid| NewHead::Tag(tag.clone(), oid)))
            .map(Some)
            .ok_or_else(|| Error::fatal(msg::remote_branch_not_found(b, origin)));
    }
    let remote_head = refs.iter().find(|r| r.name == b"HEAD");
    if let Some(oid) = remote_head.and_then(|h| h.oid) {
        return Ok(Some(match head_target {
            Some(t) if t.starts_with("refs/heads/") => NewHead::Branch(t.to_owned(), oid),
            _ => NewHead::Detached(oid),
        }));
    }
    if remote_head.is_none() {
        let name = format!("refs/heads/{}", default_branch());
        if let Some(oid) = found(&name) {
            return Ok(Some(NewHead::Branch(name, oid)));
        }
    }
    Ok(None)
}

/// The initial references of a clone ([`map_initial_refs`]).
#[derive(Debug, Default)]
pub struct InitialRefs {
    /// Local name and value of every reference to write.
    pub refs: Vec<(String, ObjectId)>,
    /// A local name two refspecs map to (the clone fails once the
    /// objects are in, as in git).
    pub duplicate: Option<String>,
    /// Every advertised tag is among `refs` (no tag following needed).
    pub all_tags: bool,
}

/// Map the advertised `refs` through the fetch refspecs `specs` into the
/// references of the new repository; with `all_tags` every advertised
/// tag joins them. Refspecs matching nothing are reported to `sink`.
///
/// # Errors
///
/// A refspec cannot be applied.
pub fn map_initial_refs(
    specs: &RefspecSet,
    refs: &[RemoteRef],
    hash: rgit_hash::HashKind,
    all_tags: bool,
    sink: &Sink,
) -> Result<InitialRefs> {
    let mut errors = Vec::new();
    let mut mapped: Vec<(String, ObjectId)> =
        rgit_fetch::refmap::map_refspecs(specs, refs, hash, &mut errors)
            .map_err(|e| Error::fatal(e.to_string()))?
            .into_iter()
            .filter_map(|e| Some((rgit_bstr::from_bytes(&e.local?).into_owned(), e.oid)))
            .collect();
    for e in errors {
        sink.error(&e);
    }
    let duplicate = {
        let mut names = HashSet::new();
        mapped
            .iter()
            .find(|(n, _)| !names.insert(n.as_str()))
            .map(|(n, _)| n.clone())
    };
    if all_tags {
        for r in refs.iter().filter(|r| is_tag(r)) {
            let name = rgit_bstr::from_bytes(&r.name).into_owned();
            if !mapped.iter().any(|(n, _)| *n == name) {
                mapped.push((name, r.oid.unwrap_or_else(|| hash.null())));
            }
        }
    }
    Ok(InitialRefs {
        refs: mapped,
        duplicate,
        all_tags,
    })
}

fn is_tag(r: &RemoteRef) -> bool {
    r.name.starts_with(b"refs/tags/") && r.oid.is_some()
}

/// The objects to ask for: the values of `initial` and the detached
/// `head` the repository does not have yet (each once). `skip_null`: a
/// local source's broken refs (the null id) are not asked for.
pub fn wants(
    repo: &LocalRepo,
    initial: &InitialRefs,
    head: Option<&NewHead>,
    skip_null: bool,
) -> Vec<ObjectId> {
    let mut wants = Vec::new();
    let mut seen = HashSet::new();
    if skip_null {
        seen.insert(repo.hash.null());
    }
    let detached = match head {
        Some(NewHead::Tag(_, oid) | NewHead::Detached(oid)) => Some(oid),
        _ => None,
    };
    for oid in initial.refs.iter().map(|(_, o)| o).chain(detached) {
        if seen.insert(*oid) && !repo.has_object(oid) {
            wants.push(*oid);
        }
    }
    wants
}

/// `--single-branch` tag following: the advertised tags (not yet in
/// `initial`) that point into the fetched history join `initial`;
/// returns the tag objects still to fetch.
pub fn follow_tags(
    repo: &LocalRepo,
    refs: &[RemoteRef],
    initial: &mut InitialRefs,
) -> Vec<ObjectId> {
    let hash = repo.hash;
    let mut more: Vec<ObjectId> = Vec::new();
    for r in refs.iter().filter(|r| is_tag(r)) {
        let name = rgit_bstr::from_bytes(&r.name).into_owned();
        let oid = r.oid.unwrap_or_else(|| hash.null());
        if initial.refs.iter().any(|(n, _)| *n == name) {
            continue;
        }
        if !repo.has_object(&r.peeled.unwrap_or(oid)) {
            continue;
        }
        if !repo.has_object(&oid) && !more.contains(&oid) {
            more.push(oid);
        }
        initial.refs.push((name, oid));
    }
    more
}

/// The `packed-refs` entries of the initial references, tags peeled.
pub fn packed_refs(repo: &LocalRepo, refs: Vec<(String, ObjectId)>) -> Vec<PackedRef> {
    refs.into_iter()
        .map(|(name, oid)| {
            let peeled = (repo.kind(&oid) == Some(rgit_object::ObjectKind::Tag))
                .then(|| rgit_fetch::graph::peel(&repo.odb, &oid))
                .flatten();
            PackedRef { name, oid, peeled }
        })
        .collect()
}

/// The text of the `.promisor` file of a partial clone's pack: the
/// remote's refs it was fetched for, `<id> <name>` per line.
pub fn promisor_refs(refs: &[RemoteRef]) -> String {
    let mut out = String::new();
    for r in refs {
        if let Some(oid) = r.oid {
            out.push_str(&format!(
                "{} {}\n",
                oid.to_hex(),
                rgit_bstr::from_bytes(&r.name)
            ));
        }
    }
    out
}

/// The git directory of the local repository at `path`: `<path>/.git`
/// (a directory or a gitfile), else `path` itself.
pub fn repository_git_dir(path: &Path) -> PathBuf {
    let gitfile = |file: &Path| -> Option<PathBuf> {
        let text = std::fs::read_to_string(file).ok()?;
        let target = text.trim_end().strip_prefix("gitdir: ")?;
        Some(file.parent().unwrap_or(Path::new(".")).join(target))
    };
    if path.is_file()
        && let Some(dir) = gitfile(path)
    {
        return dir;
    }
    let dot = path.join(".git");
    if dot.is_dir() {
        return dot;
    }
    gitfile(&dot).unwrap_or_else(|| path.to_path_buf())
}

/// The common directory of the git directory `git_dir` (its `commondir`
/// file for a linked work tree), else `git_dir`.
pub fn common_dir_of(git_dir: &Path) -> PathBuf {
    match std::fs::read_to_string(git_dir.join("commondir")) {
        Ok(text) => git_dir.join(text.trim_end()),
        Err(_) => git_dir.to_path_buf(),
    }
}

/// Whether `dir` is a git directory (`HEAD`, and `objects/` and `refs/`
/// in its common directory).
pub fn is_git_directory(dir: &Path) -> bool {
    let common = common_dir_of(dir);
    dir.is_dir()
        && dir.join("HEAD").is_file()
        && common.join("objects").is_dir()
        && common.join("refs").is_dir()
}

/// The object directory of the `--reference` repository `reference`
/// (relative to `cwd`; returned absolute), or why it cannot be used
/// (git's message).
///
/// # Errors
///
/// A linked work tree, not a local repository, a shallow or grafted one.
pub fn reference_objects(reference: &str, cwd: &Path) -> std::result::Result<PathBuf, String> {
    let base = cwd.join(reference);
    let path = rgit_fs::path::canonicalize(&base).unwrap_or(base);
    let git_dir = repository_git_dir(&path);
    if git_dir.join("commondir").is_file() {
        return Err(msg::reference_linked_checkout(reference));
    }
    if !is_git_directory(&git_dir) {
        return Err(msg::reference_not_local(reference));
    }
    if git_dir.join("shallow").is_file() {
        return Err(msg::reference_shallow(reference));
    }
    if git_dir.join("info").join("grafts").is_file() {
        return Err(msg::reference_grafted(reference));
    }
    let objects = git_dir.join("objects");
    Ok(rgit_fs::path::canonicalize(&objects).unwrap_or_else(|_| alternate_form(objects)))
}

/// The objects of a local `--shared` source at `source` (absolute), as
/// git records them: the path as given (not resolved, separators kept)
/// with `/.git` and `/objects` appended with `/`.
pub fn shared_objects(source: &Path) -> PathBuf {
    let append = |dir: &Path, name: &str| {
        let mut out = dir.as_os_str().to_os_string();
        out.push(name);
        PathBuf::from(out)
    };
    let dot = append(source, "/.git");
    let git_dir = if dot.is_dir() {
        dot
    } else {
        repository_git_dir(source)
    };
    append(&common_dir_of(&git_dir), "/objects")
}

/// A resolved path in the form of `objects/info/alternates`: `/`
/// between the components, no `\\?\` (Windows).
#[must_use]
pub fn alternate_form(path: PathBuf) -> PathBuf {
    rgit_fs::path::to_slash(rgit_fs::path::simplified(path))
}

/// Write `objects/info/alternates` of the new repository at `git_dir`
/// with `dirs` (nothing when empty), each line as given (resolved paths
/// in [`alternate_form`], a `--shared` source as the user named it).
/// Returns the file's path.
///
/// # Errors
///
/// The file cannot be written (git's message).
pub fn write_alternates(git_dir: &Path, dirs: &[PathBuf]) -> Result<PathBuf> {
    let info = git_dir.join("objects").join("info");
    let file = info.join("alternates");
    if dirs.is_empty() {
        return Ok(file);
    }
    let mut text = String::new();
    for a in dirs {
        text.push_str(&a.to_string_lossy());
        text.push('\n');
    }
    std::fs::create_dir_all(&info)
        .and_then(|()| std::fs::write(&file, text))
        .map_err(|e| {
            Error::fatal(msg::unable_to_write(
                &file.to_string_lossy(),
                &rgit_messages::strerror(&e),
            ))
        })?;
    Ok(file)
}

/// `--dissociate`: write every object reachable from `tips` into a pack
/// of the new repository (copying from its packs and those of the
/// alternate object directories `borrowed`), drop the packs that came
/// before and the loose objects a pack holds, then remove
/// `alternates_file`.
///
/// # Errors
///
/// An object is missing, or the pack cannot be written.
pub fn dissociate(
    repo: &LocalRepo,
    tips: &[ObjectId],
    borrowed: &[PathBuf],
    alternates_file: &Path,
) -> Result<()> {
    use crate::maintenance::store;
    use rgit_pack::write::{self as pw, Tip, WriteOptions};
    let fatal = |e: &dyn std::fmt::Display| Error::fatal(e.to_string());
    let hash = repo.hash;
    let tips: Vec<Tip> = tips
        .iter()
        .map(|id| Tip {
            id: *id,
            exclude: false,
        })
        .collect();
    let listed = pw::enumerate(&repo.odb, hash, &tips).map_err(|e| fatal(&e))?;
    let ordered = pw::pack_order(&listed, &pw::tag_targets(&repo.odb, &listed));
    let mut packs = repo
        .odb
        .packs()
        .map(|p| p.set().packs())
        .unwrap_or_default();
    for dir in borrowed {
        packs.extend(rgit_pack::PackSet::open(dir.join("pack"), hash).packs());
    }
    let opts = WriteOptions {
        ofs_delta: true,
        ..WriteOptions::default()
    };
    let (_, data) = pw::write_pack(Vec::new(), hash, &ordered, &repo.odb, &packs, &opts)
        .map_err(|e| fatal(&e))?;
    // The packs the local copy brought along are redundant now, like after
    // `git repack -a -d` (packs with a `.keep` file stay).
    let old: Vec<PathBuf> = store::local_packs(&repo.odb, &[])
        .iter()
        .filter(|p| !p.keep)
        .map(store::LocalPack::base)
        .collect();
    let pack = rgit_fetch::store_pack_stream(repo, &mut data.as_slice()).map_err(|e| fatal(&e))?;
    pack.release();
    let objects = repo.objects_dir();
    let pack_dir = objects.join("pack");
    if !old.is_empty() {
        store::remove_multi_pack_index(&pack_dir);
    }
    let new_base = pack.pack.as_ref().map(|p| p.with_extension(""));
    for base in old.iter().filter(|b| Some(*b) != new_base.as_ref()) {
        store::delete_pack(base);
    }
    store::remove_pack_garbage(&pack_dir);
    let packs_now = store::local_packs(&repo.odb, &[]);
    store::prune_packed(&objects, &objects, hash, &packs_now, false, &mut |_| {})?;
    match std::fs::remove_file(alternates_file) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(Error::fatal(e.to_string())),
    }
}

/// The paths of the initial checkout that were written to the same file
/// (a case-insensitive file system): every collided path and every other
/// entry that now names the same file (or, with `ignore_case`, the same
/// path in another case), sorted without regard to case. Empty when
/// nothing collided. Shown after [`msg::PATHS_COLLIDED`].
pub fn collided_paths<'i>(
    root: &Path,
    index: &'i Index,
    collided: &[Vec<u8>],
    ignore_case: bool,
) -> Vec<&'i [u8]> {
    if collided.is_empty() {
        return Vec::new();
    }
    let file_id = |path: &[u8]| -> Option<(u64, u64)> {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            use std::os::unix::fs::MetadataExt;
            let m = std::fs::symlink_metadata(root.join(std::ffi::OsStr::from_bytes(path))).ok()?;
            Some((m.dev(), m.ino()))
        }
        #[cfg(not(unix))]
        {
            // No stable file identity in std here; names are compared.
            let _ = (root, path);
            None
        }
    };
    let ids: HashSet<(u64, u64)> = collided.iter().filter_map(|p| file_id(p)).collect();
    // Looked up in any case, a collided path names the other file that
    // spells it differently, or else the first entry of a directory that
    // does (the one the name hash of the index finds).
    let mut by_name: HashSet<&[u8]> = HashSet::new();
    if ignore_case {
        for c in collided {
            let fc = c.to_ascii_lowercase();
            let mut dir = fc.clone();
            dir.push(b'/');
            let same: Vec<&[u8]> = index
                .entries()
                .iter()
                .map(|e| e.path())
                .filter(|p| *p != c.as_slice() && p.eq_ignore_ascii_case(&fc))
                .collect();
            if same.is_empty() {
                let first = index
                    .entries()
                    .iter()
                    .map(|e| e.path())
                    .find(|p| p.len() > dir.len() && p[..dir.len()].eq_ignore_ascii_case(&dir));
                by_name.extend(first);
            } else {
                by_name.extend(same);
            }
        }
    }
    let mut peers: Vec<&[u8]> = index
        .entries()
        .iter()
        .filter(|e| {
            let p = e.path();
            collided.iter().any(|c| c.as_slice() == p)
                || by_name.contains(p)
                || (!e.mode.is_gitlink() && file_id(p).is_some_and(|id| ids.contains(&id)))
        })
        .map(|e| e.path())
        .collect();
    peers.dedup();
    peers.sort_by_key(|p| p.to_ascii_lowercase());
    peers
}

/// Write the initial references `refs` as a new `packed-refs` file at
/// `path` (no reflog entries, as git's clone writes them).
///
/// # Errors
///
/// The file cannot be locked or written.
pub fn write_packed_refs(
    path: &Path,
    refs: &[PackedRef],
    shared: rgit_fs::SharedRepository,
) -> Result<()> {
    use std::io::Write as _;
    if refs.is_empty() {
        return Ok(());
    }
    let packed = rgit_refs::packed::PackedRefs::from_refs(refs.to_vec());
    let mut lock = rgit_fs::LockFile::acquire(path, &rgit_fs::LockOptions::new(shared))
        .map_err(|e| Error::fatal(e.to_string()))?;
    lock.write_all(&packed.serialize())
        .and_then(|()| lock.commit())
        .map_err(|e| Error::fatal(e.to_string()))
}

/// Whether `path` is a directory without entries.
#[must_use]
pub fn is_empty_dir(path: &Path) -> bool {
    std::fs::read_dir(path).is_ok_and(|mut rd| rd.next().is_none())
}

/// `mkdir -p` for the target directory `dir` of a clone (`shown` as the
/// user named it); an existing directory is fine.
///
/// # Errors
///
/// git's message when the directory or its parents cannot be created.
pub fn create_dir(dir: &Path, shown: &str) -> std::result::Result<(), String> {
    use crate::messages::clone as msg;
    if let Some(parent) = dir.parent()
        && !parent.as_os_str().is_empty()
        && std::fs::create_dir_all(parent).is_err()
    {
        return Err(msg::cannot_create_leading(shown));
    }
    match std::fs::create_dir(dir) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && dir.is_dir() => Ok(()),
        Err(_) => Err(msg::cannot_create_work_tree(shown)),
    }
}

/// What a failed clone removes again: the work tree and the git
/// directory it created, or only their contents when they existed (empty)
/// before. Dropped while [`Cleanup::armed`], it removes them; a clone
/// that succeeds sets `armed` to false.
///
/// ```
/// let dir = std::env::temp_dir().join(format!("rgit-doc-cleanup-{}", std::process::id()));
/// std::fs::create_dir(&dir).unwrap();
/// {
///     let mut cleanup = rgit_porcelain::clone::Cleanup::default();
///     cleanup.work_tree = Some(dir.clone());
///     // ... the clone fails here ...
/// }
/// assert!(!dir.exists());
/// ```
#[derive(Debug)]
pub struct Cleanup {
    /// The work tree (or the directory of a bare clone).
    pub work_tree: Option<std::path::PathBuf>,
    /// The work tree existed before (empty): remove its contents only.
    pub work_tree_existed: bool,
    /// A git directory outside the work tree.
    pub git_dir: Option<std::path::PathBuf>,
    /// The git directory existed before (empty).
    pub git_dir_existed: bool,
    /// Whether dropping removes anything.
    pub armed: bool,
}

impl Default for Cleanup {
    fn default() -> Self {
        Cleanup::new(false)
    }
}

impl Cleanup {
    /// Armed, nothing named yet; `existed` for both directories.
    #[must_use]
    pub fn new(existed: bool) -> Cleanup {
        Cleanup {
            work_tree: None,
            work_tree_existed: existed,
            git_dir: None,
            git_dir_existed: existed,
            armed: true,
        }
    }

    fn remove(path: &Path, existed: bool) {
        if !existed {
            let _ = std::fs::remove_dir_all(path);
            return;
        }
        if let Ok(rd) = std::fs::read_dir(path) {
            for e in rd.flatten() {
                let p = e.path();
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    let _ = std::fs::remove_dir_all(&p);
                } else {
                    let _ = std::fs::remove_file(&p);
                }
            }
        }
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Some(g) = &self.git_dir {
            Cleanup::remove(g, self.git_dir_existed);
        }
        if let Some(w) = &self.work_tree {
            Cleanup::remove(w, self.work_tree_existed);
        }
    }
}

/// The object store copy of a local clone (git-clone.adoc, `--local`):
/// every file under `objects/` is hard-linked (or copied, keeping its
/// modification time), symbolic links are refused, and `info/alternates`
/// is not copied but its entries are added to `alternates` with absolute
/// paths.
///
/// ```
/// # let tmp = std::env::temp_dir().join(format!("rgit-doc-copy-{}", std::process::id()));
/// # let src = tmp.join("src");
/// # std::fs::create_dir_all(src.join("pack")).unwrap();
/// # std::fs::write(src.join("pack/x.pack"), b"PACK").unwrap();
/// let mut alternates = Vec::new();
/// let mut copy = rgit_porcelain::clone::LocalCopy { hardlink: true, alternates: &mut alternates };
/// copy.objects(&src, &tmp.join("dst")).unwrap();
/// assert!(tmp.join("dst/pack/x.pack").exists());
/// # std::fs::remove_dir_all(&tmp).unwrap();
/// ```
#[derive(Debug)]
pub struct LocalCopy<'a> {
    /// Hard-link the files where possible (not `--no-hardlinks`).
    pub hardlink: bool,
    /// The borrowed object directories, added to.
    pub alternates: &'a mut Vec<std::path::PathBuf>,
}

impl LocalCopy<'_> {
    /// Copy the object directory `src` to `dst`.
    ///
    /// # Errors
    ///
    /// git's message for a symbolic link, a directory that cannot be
    /// created, a file that cannot be copied.
    pub fn objects(&mut self, src: &Path, dst: &Path) -> std::result::Result<(), String> {
        if std::fs::symlink_metadata(src).is_ok_and(|m| m.file_type().is_symlink()) {
            return Err(crate::messages::clone::objects_is_symlink(
                &src.to_string_lossy(),
            ));
        }
        self.dir(src, dst, Path::new(""))
    }

    fn dir(
        &mut self,
        src_root: &Path,
        dst_root: &Path,
        rel: &Path,
    ) -> std::result::Result<(), String> {
        use crate::messages::clone as msg;
        let src = src_root.join(rel);
        let dst = dst_root.join(rel);
        if !dst.is_dir() && std::fs::create_dir_all(&dst).is_err() {
            return Err(msg::failed_to_create_directory(&dst.to_string_lossy()));
        }
        let mut entries: Vec<_> = std::fs::read_dir(&src)
            .map_err(|e| e.to_string())?
            .flatten()
            .collect();
        entries.sort_by_key(std::fs::DirEntry::file_name);
        for e in entries {
            let rel = rgit_fs::path::join(rel, e.file_name());
            let ty = e.file_type().map_err(|e| e.to_string())?;
            if ty.is_symlink() {
                return Err(msg::symlink_in_objects(&rel.to_string_lossy()));
            }
            if ty.is_dir() {
                self.dir(src_root, dst_root, &rel)?;
            } else if rel == Path::new("info/alternates") {
                self.borrow_alternates(src_root, &e.path());
            } else {
                self.file(&e.path(), &dst_root.join(&rel))?;
            }
        }
        Ok(())
    }

    fn borrow_alternates(&mut self, objects: &Path, file: &Path) {
        let Ok(text) = std::fs::read_to_string(file) else {
            return;
        };
        for line in text.lines() {
            let line = line.trim_end();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let path = objects.join(line);
            let path = rgit_fs::path::canonicalize(&path).unwrap_or_else(|_| alternate_form(path));
            if !self.alternates.contains(&path) {
                self.alternates.push(path);
            }
        }
    }

    fn file(&self, src: &Path, dst: &Path) -> std::result::Result<(), String> {
        let _ = std::fs::remove_file(dst);
        if self.hardlink && std::fs::hard_link(src, dst).is_ok() {
            return Ok(());
        }
        // A copy gets the default permissions, like a new file, but keeps
        // the modification time, so that the age of loose objects (prune
        // expiry, `gc --prune`) carries over.
        let copied = std::fs::File::open(src).and_then(|mut from| {
            let mut to = std::fs::File::create(dst)?;
            std::io::copy(&mut from, &mut to)?;
            if let Ok(time) = from.metadata().and_then(|m| m.modified()) {
                let _ = to.set_modified(time);
            }
            Ok(())
        });
        copied.map_err(|e| {
            crate::messages::clone::failed_to_copy(
                &dst.to_string_lossy(),
                &rgit_messages::strerror(&e),
            )
        })
    }
}
