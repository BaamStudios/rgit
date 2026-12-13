// SPDX-License-Identifier: MIT
//! `git index-pack` (Documentation/git-index-pack.adoc): build the `.idx`
//! (and `.rev`) for a pack file, or store a pack read from stdin in
//! `objects/pack/`. The work is done by `rgit_pack::index_pack`; this file
//! handles the command line, the repository, the output files and the
//! `--strict` checks.
//!
//! `--verify-stat` / `--verify-stat-only` (used by `verify-pack`) print the
//! object list and the histogram of delta chain lengths after verifying.
//!
//! `--strict=<msg-id>=<severity>,skiplist=<file>,...` takes the settings
//! that receive-pack and fetch pass on (`fsck.*` configuration does not
//! apply here, as observed from git).
//!
//! `--promisor[=<message>]` marks the stored pack as a promisor pack
//! (partial clone) with a `.promisor` file holding the message.
//!
//! Not supported yet: `core.sharedRepository` file modes.

use std::collections::{HashMap, HashSet};
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rgit_config::{ConfigSet, LoadOptions, StaticRepoFacts, SystemEnv, sources};
use rgit_fs::TempFile;
use rgit_hash::{HashKind, ObjectId};
use rgit_object::fsck::{self, Control, MsgId, Severity};
use rgit_pack::index_pack::{
    self as ip, IndexVersion, IndexedPack, Input, ObjectDb, ObjectHook, Options, Progress,
    messages as m,
};
use rgit_odb::LooseOptions;
use rgit_pack::ObjectKind;

use crate::commands::fsck::StrictSettings;
use crate::prelude::*;

/// What the command line asked for.
#[derive(Default)]
struct Args {
    verbose: bool,
    stdin: bool,
    fix_thin: bool,
    /// `--strict`: fsck plus connectivity.
    strict: bool,
    /// `--fsck-objects` or `--strict`.
    fsck: bool,
    /// `<msg-id>=<severity>` overrides and skip lists.
    settings: StrictSettings,
    self_contained: bool,
    verify: bool,
    /// `--verify-stat` (`Some(false)`) / `--verify-stat-only` (`Some(true)`).
    stat: Option<bool>,
    keep: Option<String>,
    /// `--promisor[=<message>]`.
    promisor: Option<String>,
    threads: Option<usize>,
    pack_header: Option<(u32, u32)>,
    index_version: Option<IndexVersion>,
    output: Option<String>,
    max_input_size: Option<u64>,
    object_format: Option<HashKind>,
    rev_index: Option<bool>,
    progress_title: Option<String>,
    pack: Option<String>,
}

fn usage() -> Die {
    Die::Output(rgit_options::Exit {
        code: rgit_options::EXIT_USAGE,
        stdout: String::new(),
        stderr: format!("usage: {}\n", m::USAGE),
    })
}

/// `strtoul`-like: decimal, `0x` hex or leading-zero octal.
fn parse_c_ulong(s: &str) -> Option<u64> {
    if let Some(h) = s.strip_prefix("0x").or_else(|| s.strip_prefix("0X")) {
        u64::from_str_radix(h, 16).ok()
    } else if s.len() > 1 && s.starts_with('0') {
        u64::from_str_radix(&s[1..], 8).ok()
    } else {
        s.parse().ok()
    }
}

/// A size with an optional `k`, `m` or `g` suffix.
fn parse_size(s: &str) -> Option<u64> {
    let (num, mult) = match s.char_indices().last() {
        Some((i, 'k' | 'K')) => (&s[..i], 1u64 << 10),
        Some((i, 'm' | 'M')) => (&s[..i], 1 << 20),
        Some((i, 'g' | 'G')) => (&s[..i], 1 << 30),
        _ => (s, 1),
    };
    num.parse::<u64>().ok()?.checked_mul(mult)
}

fn parse_index_version(arg: &str, value: &str) -> Result<IndexVersion, Die> {
    let bad = || Die::Fatal(m::bad_arg(arg));
    let (v, off) = match value.split_once(',') {
        Some((v, off)) => (v, Some(off)),
        None => (value, None),
    };
    let version: u32 = v.parse().map_err(|_| bad())?;
    if version != 1 && version != 2 {
        return Err(bad());
    }
    let mut out = IndexVersion {
        version,
        ..IndexVersion::default()
    };
    if let Some(off) = off.filter(|o| !o.is_empty()) {
        out.large_offset_limit = parse_c_ulong(off).ok_or_else(bad)?;
    }
    Ok(out)
}

fn parse_args(argv: &[String]) -> Result<Args, Die> {
    let mut a = Args::default();
    if argv.len() == 2 && (argv[1] == "-h" || argv[1] == "--help-all") {
        return Err(Die::Output(rgit_options::Exit {
            code: 0,
            stdout: format!("usage: {}\n", m::USAGE),
            stderr: String::new(),
        }));
    }
    let mut i = 1;
    while i < argv.len() {
        let arg = argv[i].as_str();
        i += 1;
        if !arg.starts_with('-') {
            if a.pack.is_some() {
                return Err(usage());
            }
            a.pack = Some(arg.to_string());
            continue;
        }
        let (name, value) = match arg.split_once('=') {
            Some((n, v)) => (n, Some(v)),
            None => (arg, None),
        };
        match (name, value) {
            ("--stdin", None) => a.stdin = true,
            ("--fix-thin", None) => a.fix_thin = true,
            ("--strict", v) | ("--fsck-objects", v) => {
                if name == "--strict" {
                    a.strict = true;
                }
                a.fsck = true;
                if let Some(v) = v {
                    a.settings.lists.push(v.to_string());
                }
            }
            ("--check-self-contained-and-connected", None) => a.self_contained = true,
            ("--verify", None) => a.verify = true,
            ("--verify-stat", None) => {
                a.verify = true;
                a.stat = Some(false);
            }
            ("--verify-stat-only", None) => {
                a.verify = true;
                a.stat = Some(true);
            }
            ("--keep", v) => a.keep = Some(v.unwrap_or("").to_string()),
            ("--promisor", v) => a.promisor = Some(v.unwrap_or("").to_string()),
            ("--threads", Some(v)) => {
                a.threads = Some(v.parse::<usize>().map_err(|_| usage())?);
            }
            ("--pack_header", Some(v)) => {
                let (ver, n) = v.split_once(',').ok_or_else(usage)?;
                let ver = ver.parse().map_err(|_| usage())?;
                let n = n.parse().map_err(|_| usage())?;
                a.pack_header = Some((ver, n));
            }
            ("--index-version", Some(v)) => a.index_version = Some(parse_index_version(arg, v)?),
            ("--max-input-size", Some(v)) => {
                a.max_input_size = Some(parse_size(v).ok_or_else(usage)?);
            }
            ("--object-format", Some(v)) => {
                a.object_format =
                    Some(HashKind::from_name(v).ok_or_else(|| Die::Fatal(m::unknown_hash(v)))?);
            }
            ("--rev-index", None) => a.rev_index = Some(true),
            ("--no-rev-index", None) => a.rev_index = Some(false),
            ("--progress-title", None) => {
                let t = argv.get(i).ok_or_else(usage)?;
                i += 1;
                a.progress_title = Some(t.clone());
            }
            ("-o", None) => {
                let o = argv.get(i).ok_or_else(usage)?;
                i += 1;
                a.output = Some(o.clone());
            }
            ("-v", None) => a.verbose = true,
            // Accepted for compatibility; rgit does not print these.
            ("--show-resolving-progress", None) | ("--report-end-of-input", None) => {}
            _ => return Err(usage()),
        }
    }
    if a.pack.is_none() && !a.stdin {
        return Err(usage());
    }
    if a.promisor.is_some() && a.pack.is_some() {
        return Err(Die::Fatal(m::PROMISOR_WITH_PACK_NAME.into()));
    }
    Ok(a)
}

/// The repository, if there is one.
struct Repo {
    git_dir: PathBuf,
    common_dir: PathBuf,
    worktree: Option<PathBuf>,
    hash: HashKind,
}

impl Repo {
    fn objects_dir(&self) -> PathBuf {
        match std::env::var_os("GIT_OBJECT_DIRECTORY").filter(|v| !v.is_empty()) {
            Some(d) => PathBuf::from(d),
            None => rgit_fs::path::join(&self.common_dir, "objects"),
        }
    }
}

/// Gentle setup: no repository is fine.
fn discover(ctx: &Context) -> Result<Option<Repo>, Die> {
    let env = SystemEnv::default();
    let mut opts = rgit_repo::SetupOptions::from_process().map_err(crate::repo::die)?;
    if let Some(d) = &ctx.git_dir {
        opts.git_dir = Some(d.into());
    }
    if let Some(w) = &ctx.work_tree {
        opts.work_tree = Some(w.into());
    }
    if ctx.bare {
        opts.implicit_work_tree = false;
    }
    let mut protected =
        rgit_repo::StandardProtectedConfig::new(&env, crate::repo::command_line(ctx));
    match rgit_repo::discover(&opts, &mut protected) {
        // As with git, a `GIT_DIR` that is no repository means no
        // repository here (t1050 "index-pack").
        Err(rgit_repo::Error::NotAGitDir(_)) => Ok(None),
        Err(e) => Err(crate::repo::die(e)),
        Ok(Err(_)) => Ok(None),
        Ok(Ok(setup)) => {
            for w in &setup.warnings {
                eprintln!("warning: {w}");
            }
            // Paths on the command line stay relative to the directory the
            // command was started in.
            let abs = |p: &Path| std::path::absolute(setup.cwd.join(p)).unwrap_or(p.to_path_buf());
            Ok(Some(Repo {
                git_dir: abs(&setup.git_dir),
                common_dir: abs(&setup.common_dir),
                worktree: setup.work_tree.clone(),
                hash: setup.format.object_format,
            }))
        }
    }
}

fn load_config(ctx: &Context, repo: Option<&Repo>) -> ConfigSet {
    let env = SystemEnv::default();
    let facts = repo.map(|r| StaticRepoFacts {
        git_dir: Some(r.git_dir.clone()),
        worktree: r.worktree.clone(),
        branch: None,
    });
    let opts = LoadOptions {
        env: &env,
        repo: facts.as_ref().map(|f| f as &dyn rgit_config::RepoFacts),
        includes: true,
    };
    let repo_cfg = repo.map(|r| sources::RepoConfig {
        common_dir: r.common_dir.clone(),
        git_dir: r.git_dir.clone(),
        worktree_config: None,
    });
    let mut set = ConfigSet::new();
    let _ = sources::load_standard(
        opts,
        repo_cfg.as_ref(),
        &crate::repo::command_line(ctx),
        sources::ScopeFilter::default(),
        &mut set,
    );
    if rgit_odb::apply_pack_window_config(&set) == Ok(true) {
        crate::pack_memory_limited();
    }
    set
}

/// `--strict` / `--fsck-objects` / `--check-self-contained-and-connected`.
struct Checks<'a> {
    hash: HashKind,
    fsck: bool,
    settings: &'a StrictSettings,
    /// Collected links, when connectivity is checked.
    links: Option<Mutex<Vec<ObjectId>>>,
    /// `.gitmodules` / `.gitattributes` blobs named by trees, to check
    /// after indexing (with `fsck`).
    queued: Mutex<Vec<(ObjectId, fsck::SpecialFile)>>,
    /// Shallow commits (`$GIT_SHALLOW_FILE` or `shallow`): their parents
    /// are not links.
    shallow: HashSet<ObjectId>,
}

impl Checks<'_> {
    fn severity(&self, id: MsgId) -> Severity {
        self.settings.severity(id)
    }

    fn collect_links(
        &self,
        id: &ObjectId,
        kind: ObjectKind,
        data: &[u8],
        out: &Mutex<Vec<ObjectId>>,
    ) {
        let mut found = Vec::new();
        match kind {
            ObjectKind::Tree => {
                for e in rgit_object::TreeIter::new(self.hash, data) {
                    let Ok(e) = e else { break };
                    // Submodule commits live in another repository.
                    if e.mode_bits & 0o170000 != 0o160000 {
                        found.push(e.oid);
                    }
                }
            }
            ObjectKind::Commit => {
                if let Ok(c) = rgit_object::Commit::parse(self.hash, data) {
                    found.extend(c.tree());
                    if let Ok(p) = c.parents() {
                        if !self.shallow.contains(id) {
                            found.extend(p);
                        }
                    }
                }
            }
            ObjectKind::Tag => {
                if let Ok(t) = rgit_object::Tag::parse(self.hash, data) {
                    found.extend(t.object());
                }
            }
            ObjectKind::Blob => {}
        }
        if !found.is_empty() {
            out.lock().unwrap_or_else(|p| p.into_inner()).extend(found);
        }
    }
}

impl ObjectHook for Checks<'_> {
    fn object(&self, id: &ObjectId, kind: ObjectKind, data: &[u8]) -> Result<(), String> {
        if let Some(links) = &self.links {
            self.collect_links(id, kind, data, links);
        }
        if !self.fsck || self.settings.skip.contains(id) {
            return Ok(());
        }
        if kind == ObjectKind::Tree {
            let mut found = Vec::new();
            for e in rgit_object::TreeIter::new(self.hash, data) {
                let Ok(e) = e else { break };
                if e.mode_bits & 0o170000 != 0o100000 {
                    continue;
                }
                if let Some(f @ (fsck::SpecialFile::Gitmodules | fsck::SpecialFile::Gitattributes)) =
                    fsck::special_file(e.name)
                {
                    found.push((e.oid, f));
                }
            }
            if !found.is_empty() {
                self.queued
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .extend(found);
            }
        }
        let okind = match kind {
            ObjectKind::Commit => rgit_object::ObjectKind::Commit,
            ObjectKind::Tree => rgit_object::ObjectKind::Tree,
            ObjectKind::Blob => rgit_object::ObjectKind::Blob,
            ObjectKind::Tag => rgit_object::ObjectKind::Tag,
        };
        let mut failed = false;
        let mut lines = Vec::new();
        fsck::check_object(
            okind,
            self.hash,
            data,
            &fsck::Options::default(),
            &mut |f| {
                match self.severity(f.id) {
                    Severity::Ignore => {}
                    Severity::Warn | Severity::Info => {
                        lines.push(format!("warning: {}", m::fsck_finding(id, &f)));
                    }
                    Severity::Error | Severity::Fatal => {
                        if let Some(c) = &f.cause {
                            lines.push(format!("error: {c}"));
                        }
                        lines.push(format!("error: {}", m::fsck_finding(id, &f)));
                        failed = true;
                        return Control::Stop;
                    }
                }
                Control::Continue
            },
        );
        if !lines.is_empty() {
            let mut err = crate::argv::stderr();
            for l in lines {
                let _ = writeln!(err, "{l}");
            }
        }
        if failed {
            Err(m::FSCK_ERROR.to_string())
        } else {
            Ok(())
        }
    }
}

/// `.gitmodules` blobs of the pack (`--strict` / `--fsck-objects`).
fn check_gitmodules(
    checks: &Checks<'_>,
    pack_file: &Path,
    hash: HashKind,
    indexed: &IndexedPack,
    ids: &[ObjectId],
) -> Result<(), Die> {
    let idx = indexed.index_bytes(IndexVersion::default()).map_err(fail)?;
    let data = std::fs::read(pack_file).map_err(|e| Die::Fatal(m::cannot_create(pack_file, &e)))?;
    let pack = rgit_pack::Pack::from_bytes(idx, data, pack_file, hash).map_err(|e| Die::from_error(&e))?;
    let mut cache = rgit_pack::DeltaBaseCache::default();
    let mut failed = false;
    for id in ids.iter().filter(|id| !checks.settings.skip.contains(id)) {
        let Ok(Some(obj)) = pack.read(id, &mut cache) else {
            continue;
        };
        if obj.kind != ObjectKind::Blob {
            continue;
        }
        for (msg_id, text) in crate::commands::fsck::gitmodules::check(&obj.data) {
            let finding = format!("{}: {text}", msg_id.name());
            match checks.severity(msg_id) {
                Severity::Ignore => {}
                Severity::Warn | Severity::Info => eprintln!("warning: {}", m::fsck_finding(id, &finding)),
                Severity::Error | Severity::Fatal => {
                    eprintln!("error: {}", m::fsck_finding(id, &finding));
                    failed = true;
                }
            }
        }
    }
    if failed {
        return Err(Die::Fatal(m::FSCK_ERROR.into()));
    }
    Ok(())
}

/// Removes a file on drop unless disarmed.
struct RemoveOnDrop(Option<PathBuf>);

impl Drop for RemoveOnDrop {
    fn drop(&mut self) {
        if let Some(p) = self.0.take() {
            let _ = std::fs::remove_file(p);
        }
    }
}

fn fail(e: ip::Error) -> Die {
    for line in e.errors_before() {
        eprintln!("error: {line}");
    }
    Die::from_error(&e)
}

/// `x.pack` -> `x.<ext>`; `None` if `name` does not end in `.pack`.
fn sibling(name: &str, ext: &str) -> Option<String> {
    name.strip_suffix(".pack").map(|b| format!("{b}.{ext}"))
}

/// The `.rev` name for an index name.
fn rev_name(idx: &str) -> String {
    match idx.strip_suffix(".idx") {
        Some(b) => format!("{b}.rev"),
        None => format!("{idx}.rev"),
    }
}

/// Write `data` to `dest` through a temporary file in its directory.
fn write_file(
    dest: &Path,
    prefix: &str,
    shared: rgit_fs::SharedRepository,
    data: &[u8],
) -> Result<(), Die> {
    let dir = match dest.parent() {
        Some(d) if !d.as_os_str().is_empty() => d.to_path_buf(),
        _ => PathBuf::from("."),
    };
    let mut tmp = TempFile::with_mode(&dir, prefix, 0o444, shared)
        .map_err(|e| Die::Fatal(m::cannot_create(&dir.join(format!("{prefix}XXXXXX")), &e)))?;
    tmp.write_all(data)
        .map_err(|e| Die::Fatal(m::cannot_create(tmp.path(), &e)))?;
    tmp.persist(dest)
        .map_err(|e| Die::Fatal(m::cannot_rename(dest, &e)))
}

/// Create the `.keep` file; `Ok(false)` if it already exists.
fn write_keep(path: &Path, msg: &str) -> Result<bool, Die> {
    let mut opts = OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    match opts.open(path) {
        Ok(mut f) => {
            if !msg.is_empty() {
                f.write_all(format!("{msg}\n").as_bytes())
                    .map_err(|e| Die::Fatal(m::cannot_write_keep(path, &e)))?;
            }
            Ok(true)
        }
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => Ok(false),
        Err(e) => Err(Die::Fatal(m::cannot_write_keep(path, &e))),
    }
}

fn config_bool(cfg: &ConfigSet, key: &str) -> Option<bool> {
    cfg.bool(key).ok().flatten()
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut args = parse_args(argv)?;
    let repo = discover(ctx)?;
    args.settings.resolve(
        args.object_format
            .or(repo.as_ref().map(|r| r.hash))
            .unwrap_or(HashKind::Sha1),
    )?;
    let cfg = load_config(ctx, repo.as_ref());
    // Outside a repository nothing is shared.
    let shared = if repo.is_some() {
        cfg.shared_repository()
    } else {
        rgit_fs::SharedRepository::Umask
    };

    if args.fix_thin && !args.stdin {
        return Err(Die::Fatal(m::FIX_THIN_NEEDS_STDIN.into()));
    }
    if args.stdin && args.object_format.is_some() {
        return Err(Die::Fatal(m::OBJECT_FORMAT_WITH_STDIN.into()));
    }
    if args.stdin && repo.is_none() {
        return Err(Die::Fatal(m::STDIN_NEEDS_REPO.into()));
    }
    if args.verify && args.pack.is_none() {
        return Err(Die::Fatal(m::VERIFY_NEEDS_NAME.into()));
    }
    let hash = args
        .object_format
        .or(repo.as_ref().map(|r| r.hash))
        .unwrap_or(HashKind::Sha1);

    // Output names.
    let index_name: Option<String> = match (&args.output, &args.pack) {
        (Some(o), _) => Some(o.clone()),
        (None, Some(p)) => Some(sibling(p, "idx").ok_or_else(|| Die::Fatal(m::not_a_pack_name(p)))?),
        (None, None) => None,
    };
    let keep_name: Option<String> = match &args.pack {
        Some(p) => sibling(p, "keep").or_else(|| {
            let i = index_name.as_deref()?;
            Some(format!("{}.keep", i.strip_suffix(".idx").unwrap_or(i)))
        }),
        None => None,
    };

    let mut version = args.index_version.unwrap_or_else(|| {
        let v = cfg.int("pack.indexversion").ok().flatten().unwrap_or(2);
        IndexVersion {
            version: if v == 1 { 1 } else { 2 },
            ..IndexVersion::default()
        }
    });
    let write_rev = args.rev_index.unwrap_or_else(|| {
        match std::env::var("GIT_TEST_WRITE_REV_INDEX") {
            Ok(v) if !v.is_empty() => rgit_config::value::parse_bool(Some(v.as_bytes())).unwrap_or(true),
            _ => config_bool(&cfg, "pack.writereverseindex").unwrap_or(true),
        }
    });
    let threads = args.threads.unwrap_or_else(|| {
        cfg.int("pack.threads")
            .ok()
            .flatten()
            .and_then(|n| usize::try_from(n).ok())
            .unwrap_or(0)
    });
    // Objects appended by --fix-thin are compressed like loose objects.
    let compression = cfg
        .int("core.loosecompression")
        .ok()
        .flatten()
        .or_else(|| cfg.int("core.compression").ok().flatten())
        .unwrap_or(1) as i32;

    // --verify: the index to compare with.
    let existing_index = if args.verify {
        // The pack next to the index must exist, and the index must be
        // readable.
        let name = index_name.as_deref().expect("pack name checked");
        let pack_of_index = format!("{}.pack", name.strip_suffix(".idx").unwrap_or(name));
        if !Path::new(&pack_of_index).is_file() {
            return Err(Die::Fatal(m::cannot_open_pack(name)));
        }
        let cannot = || Die::Fatal(m::cannot_open_index(Path::new(name)));
        let data = std::fs::read(name).map_err(|_| cannot())?;
        if let Err(e) = rgit_pack::PackIndex::from_bytes(data.clone(), name, hash) {
            eprintln!("error: {}", crate::argv::noted(&e, e.to_string()));
            return Err(cannot());
        }
        if args.index_version.is_none() {
            if let Some(v) = IndexVersion::of(&data, hash) {
                version = v;
            }
        }
        Some(data)
    } else {
        None
    };

    // Packs, loose objects and alternates of the repository.
    let odb = repo
        .as_ref()
        .map(|r| crate::odb_env::open_with_packs(r.objects_dir(), hash, LooseOptions::default()));
    let checks = Checks {
        hash,
        fsck: args.fsck,
        settings: &args.settings,
        links: (args.strict || args.self_contained).then(|| Mutex::new(Vec::new())),
        queued: Mutex::new(Vec::new()),
        shallow: repo
            .as_ref()
            .map(|r| {
                rgit_fetch::shallow::read(&rgit_fetch::shallow::file_for(&r.common_dir, &rgit_config::SystemEnv::default()), hash)
                    .into_iter()
                    .collect()
            })
            .unwrap_or_default(),
    };
    let hook: Option<&dyn ObjectHook> =
        (args.fsck || args.self_contained).then_some(&checks as &dyn ObjectHook);

    let mut opts = Options::new(hash);
    opts.threads = threads;
    opts.max_input_size = args.max_input_size;
    opts.fix_thin = args.fix_thin;
    opts.reject_duplicates = args.strict || args.verify;
    opts.pack_header = args.pack_header;
    opts.compression_level = compression;
    opts.big_file_threshold = cfg
        .ulong("core.bigfilethreshold")
        .map_err(|e| Die::from_error(&e))?
        .unwrap_or(rgit_odb::DEFAULT_BIG_FILE_THRESHOLD);
    // Data after the pack on a pipe belongs to the caller and is passed
    // on to stdout; in a regular file it is junk.
    opts.allow_trailing_data = args.stdin && !stdin_is_file();

    let mut meter = rgit_pack::index_pack::meter::PackMeter::new(
        args.progress_title.as_deref(),
        args.stdin,
        crate::callbacks::meters(true),
    );
    let progress: Option<&mut (dyn Progress + 'static)> =
        args.verbose.then_some(&mut meter as &mut (dyn Progress + 'static));
    let db: Option<&dyn ObjectDb> = odb.as_ref().map(|o| o as &dyn ObjectDb);

    // Read the pack.
    let mut pack_tmp: Option<TempFile> = None;
    let mut pack_guard = RemoveOnDrop(None);
    let indexed: IndexedPack = if args.stdin {
        let (mut file, path) = match &args.pack {
            Some(p) => {
                let mut o = OpenOptions::new();
                o.read(true).write(true).create_new(true);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::OpenOptionsExt;
                    o.mode(0o444);
                }
                let f = o
                    .open(p)
                    .map_err(|e| Die::Fatal(m::cannot_create(Path::new(p), &e)))?;
                pack_guard.0 = Some(PathBuf::from(p));
                (f, PathBuf::from(p))
            }
            None => {
                let dir = repo.as_ref().expect("checked").objects_dir().join("pack");
                let _ = rgit_fs::create_dir_all_shared(&dir, cfg.shared_repository());
                let mut t = TempFile::with_mode(&dir, rgit_fs::PACK_PREFIX, 0o444, cfg.shared_repository()).map_err(|e| {
                    Die::Fatal(m::cannot_create(&dir.join("tmp_pack_XXXXXX"), &e))
                })?;
                let f = t
                    .file_mut()
                    .try_clone()
                    .map_err(|e| Die::Fatal(m::cannot_create(t.path(), &e)))?;
                let p = t.path().to_path_buf();
                pack_tmp = Some(t);
                (f, p)
            }
        };
        let stdin = io::stdin();
        let mut lock = stdin.lock();
        ip::index_pack(
            Input::Stream {
                reader: &mut lock,
                dest: &mut file,
                dest_path: &path,
            },
            &opts,
            db,
            hook,
            progress,
        )
        .map_err(fail)?
    } else {
        let p = args.pack.as_deref().expect("checked");
        ip::index_pack(Input::File(Path::new(p)), &opts, db, hook, progress).map_err(fail)?
    };

    // Special blobs named by trees but not in the pack: they must be
    // looked up locally. A missing `.gitmodules` blob is reported to the
    // caller after the pack name.
    let mut missing_gitmodules = Vec::new();
    {
        let queued = std::mem::take(&mut *checks.queued.lock().unwrap_or_else(|p| p.into_inner()));
        let in_pack: HashSet<ObjectId> = indexed.objects().iter().map(|o| o.id).collect();
        let mut gitmodules_in_pack = Vec::new();
        for (id, f) in queued {
            if in_pack.contains(&id) {
                if f == fsck::SpecialFile::Gitmodules && !gitmodules_in_pack.contains(&id) {
                    gitmodules_in_pack.push(id);
                }
                continue;
            }
            let Some(db) = &odb else {
                return Err(Die::Fatal(m::QUEUED_OUTSIDE_REPO.into()));
            };
            if f == fsck::SpecialFile::Gitmodules && !db.contains(&id) && !missing_gitmodules.contains(&id) {
                missing_gitmodules.push(id);
            }
        }
        if !gitmodules_in_pack.is_empty() {
            let pack_file = match (&pack_tmp, &args.pack) {
                (Some(t), _) => t.path().to_path_buf(),
                (None, Some(p)) => PathBuf::from(p),
                (None, None) => unreachable!("a pack was read"),
            };
            check_gitmodules(&checks, &pack_file, hash, &indexed, &gitmodules_in_pack)?;
        }
    }

    // Connectivity.
    if let Some(links) = &checks.links {
        let links = std::mem::take(&mut *links.lock().unwrap_or_else(|p| p.into_inner()));
        let have: HashSet<ObjectId> = indexed.objects().iter().map(|o| o.id).collect();
        for l in links {
            if have.contains(&l) {
                continue;
            }
            let local = !args.self_contained && odb.as_ref().is_some_and(|o| o.contains(&l));
            if !local {
                return Err(Die::Fatal(m::missing_link(&l)));
            }
        }
    }

    let index = indexed.index_bytes(version).map_err(fail)?;
    if let Some(old) = existing_index {
        // Statistics come before the comparison with the old index.
        if let Some(only) = args.stat {
            let p = args.pack.as_deref().expect("checked");
            print_stats(Path::new(p), hash, &indexed, !only)?;
        }
        let name = index_name.expect("checked");
        if old != index {
            return Err(Die::Fatal(m::index_differs(Path::new(&name))));
        }
        if write_rev {
            let rev = rev_name(&name);
            if let Ok(old_rev) = std::fs::read(&rev) {
                if old_rev != indexed.rev_bytes().map_err(fail)? {
                    return Err(Die::Fatal(m::index_differs(Path::new(&rev))));
                }
            }
        }
        pack_guard.0 = None;
        return Ok(0);
    }

    let hex = indexed.checksum().to_hex();
    let rev = if write_rev {
        Some(indexed.rev_bytes().map_err(fail)?)
    } else {
        None
    };
    let mut kept = false;
    match pack_tmp {
        Some(tmp) => {
            let dir = tmp.path().parent().expect("in objects/pack").to_path_buf();
            let base = dir.join(format!("pack-{hex}"));
            let with = |ext: &str| base.with_extension(ext);
            if let Some(msg) = &args.keep {
                kept = write_keep(&with("keep"), msg)?;
            }
            if let Some(msg) = &args.promisor {
                let text = if msg.is_empty() {
                    String::new()
                } else {
                    format!("{msg}\n")
                };
                write_file(&with("promisor"), "tmp_promisor_", shared, text.as_bytes())?;
            }
            tmp.persist(with("pack"))
                .map_err(|e| Die::Fatal(m::cannot_rename(&with("pack"), &e)))?;
            let idx = match &index_name {
                Some(i) => PathBuf::from(i),
                None => with("idx"),
            };
            if let Some(rev) = &rev {
                let rev_path = match &index_name {
                    Some(i) => PathBuf::from(rev_name(i)),
                    None => with("rev"),
                };
                write_file(&rev_path, "tmp_rev_", shared, rev)?;
            }
            write_file(&idx, "tmp_idx_", shared, &index)?;
        }
        None => {
            let idx = index_name.expect("named pack");
            if let (Some(msg), Some(k)) = (&args.keep, &keep_name) {
                kept = write_keep(Path::new(k), msg)?;
            }
            if let Some(rev) = &rev {
                write_file(Path::new(&rev_name(&idx)), "tmp_rev_", shared, rev)?;
            }
            write_file(Path::new(&idx), "tmp_idx_", shared, &index)?;
        }
    }
    pack_guard.0 = None;

    let mut out = rgit_fs::stdio::stdout().lock();
    let line = if args.stdin {
        format!("{}\t{hex}\n", if kept { "keep" } else { "pack" })
    } else {
        format!("{hex}\n")
    };
    let _ = out.write_all(line.as_bytes());
    for id in &missing_gitmodules {
        let _ = writeln!(out, "{id}");
    }
    let _ = out.write_all(indexed.trailing_data());
    let _ = out.flush();
    Ok(0)
}

/// `--verify-stat[-only]`: the object list (with `list`) and the
/// histogram of delta chain lengths, in pack order like git.
fn print_stats(pack: &Path, hash: HashKind, indexed: &IndexedPack, list: bool) -> Result<(), Die> {
    let data = rgit_pack::PackData::open(pack, hash).map_err(|e| Die::from_error(&e))?;
    let objects = indexed.objects();
    let by_offset: HashMap<u64, usize> = objects.iter().enumerate().map(|(i, o)| (o.offset, i)).collect();
    let by_id: HashMap<ObjectId, usize> = objects.iter().enumerate().map(|(i, o)| (o.id, i)).collect();
    // Per entry: inflated size and the index of the delta base.
    let mut size = Vec::with_capacity(objects.len());
    let mut base: Vec<Option<usize>> = Vec::with_capacity(objects.len());
    for o in objects {
        let h = data.entry_header(o.offset).map_err(|e| Die::from_error(&e))?;
        size.push(h.size);
        base.push(match h.kind {
            rgit_pack::EntryKind::Base(_) => None,
            rgit_pack::EntryKind::OfsDelta { base_offset } => by_offset.get(&base_offset).copied(),
            rgit_pack::EntryKind::RefDelta { base } => by_id.get(&base).copied(),
        });
    }
    // Chain depth, iteratively (chains can be long).
    let mut depth: Vec<Option<u32>> = vec![None; objects.len()];
    for i in 0..objects.len() {
        let mut chain = Vec::new();
        let mut cur = i;
        let mut d = loop {
            if let Some(d) = depth[cur] {
                break d;
            }
            match base[cur] {
                None => {
                    depth[cur] = Some(0);
                    break 0;
                }
                Some(b) if chain.len() <= objects.len() => {
                    chain.push(cur);
                    cur = b;
                }
                Some(_) => break 0,
            }
        };
        while let Some(c) = chain.pop() {
            d += 1;
            depth[c] = Some(d);
        }
    }
    // Entries in pack order: the next entry starts where one ends.
    let mut order: Vec<usize> = (0..objects.len()).collect();
    order.sort_by_key(|&i| objects[i].offset);
    let mut histogram: Vec<u64> = Vec::new();
    let mut out = rgit_fs::stdio::stdout().lock();
    for (k, &i) in order.iter().enumerate() {
        let o = &objects[i];
        let d = depth[i].unwrap_or(0) as usize;
        if histogram.len() <= d {
            histogram.resize(d + 1, 0);
        }
        histogram[d] += 1;
        if !list {
            continue;
        }
        let end = order.get(k + 1).map_or(data.entries_end(), |&n| objects[n].offset);
        let mut line = format!(
            "{} {:<6} {} {} {}",
            o.id,
            o.kind.name(),
            size[i],
            end - o.offset,
            o.offset
        );
        if let Some(b) = base[i] {
            line.push_str(&format!(" {d} {}", objects[b].id));
        }
        let _ = writeln!(out, "{line}");
    }
    for (d, &n) in histogram.iter().enumerate() {
        if d == 0 {
            let _ = writeln!(out, "{}", m::stat_non_delta(n));
        } else if n > 0 {
            let _ = writeln!(out, "{}", m::stat_chain_length(d, n));
        }
    }
    let _ = out.flush();
    Ok(())
}

/// Whether standard input is a regular file (not a pipe or terminal).
fn stdin_is_file() -> bool {
    #[cfg(unix)]
    {
        use std::os::fd::AsFd;
        io::stdin()
            .as_fd()
            .try_clone_to_owned()
            .map(std::fs::File::from)
            .and_then(|f| f.metadata())
            .is_ok_and(|m| m.is_file())
    }
    #[cfg(not(unix))]
    {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn index_version_argument() {
        let v = parse_index_version("--index-version=2,0x40000", "2,0x40000").ok().unwrap();
        assert_eq!(v.version, 2);
        assert_eq!(v.large_offset_limit, 0x40000);
        let v = parse_index_version("--index-version=1", "1").ok().unwrap();
        assert_eq!(v.version, 1);
        assert!(parse_index_version("--index-version=3", "3").is_err());
        assert!(parse_index_version("--index-version=x", "x").is_err());
        assert!(parse_index_version("--index-version=2,", "2,").is_ok());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("20"), Some(20));
        assert_eq!(parse_size("2k"), Some(2048));
        assert_eq!(parse_size("1m"), Some(1 << 20));
        assert_eq!(parse_size("x"), None);
    }
}
