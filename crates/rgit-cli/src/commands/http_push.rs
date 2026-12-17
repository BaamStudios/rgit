// SPDX-License-Identifier: MIT
//! `git http-push` (`Documentation/git-http-push.adoc`): push to a dumb
//! HTTP server that accepts WebDAV. Also the `push` command of
//! `git remote-http` (`crate::commands::remote_http`).
//!
//! Observed with git 2.56 against Apache `mod_dav`: `info/refs` is
//! locked (`LOCK`, exclusive write lock, `Timeout: Second-600`) for the
//! whole push. Objects the server lacks (its loose objects are listed
//! with `PROPFIND <dir>/` of depth 1, its packs through their indexes)
//! are sent loose: `MKCOL objects/xx/` (directory names end in `/`),
//! `PUT objects/xx/<rest>_<token>` and `MOVE` to the final name with
//! `Overwrite: T`. A ref is locked, written with `PUT` and the lock token
//! in an `If:` header, and unlocked; a deleted ref gets `DELETE`. At the
//! end `info/refs` is rewritten (`PUT` with the lock token) and unlocked.

use std::collections::{HashMap, HashSet, VecDeque};
use std::io::Write;

use rgit_config::SystemEnv;
use rgit_fetch::LocalRepo;
use rgit_hash::{HashKind, ObjectId};
use rgit_http::{DumbHttp, Url};
use rgit_object::{Commit, ObjectKind, Tag, Tree};
use rgit_pack::PackIndex;
use rgit_transport::{IpVersion, Settings};

use crate::prelude::*;
use crate::repo;

const USAGE: &str = "usage: git http-push [--all] [--dry-run] [--force] [--verbose] <remote> [<head>...]";

/// One ref to update on the server.
pub struct Update {
    /// The local object (`None`: delete `dst`).
    pub new: Option<ObjectId>,
    /// The remote ref name (`refs/heads/main`).
    pub dst: String,
    /// Skip the fast-forward check.
    pub force: bool,
}

/// A push session with a WebDAV server.
pub struct Pusher<'r> {
    http: DumbHttp,
    repo: &'r LocalRepo,
    hash: HashKind,
    base: Url,
    verbose: bool,
    dry_run: bool,
    /// Loose objects per directory (`xx`), listed on first use.
    dirs: HashMap<String, Option<HashSet<String>>>,
    packs: Option<Vec<PackIndex>>,
    /// The suffix of temporary object names.
    token: String,
}

/// A WebDAV lock.
struct Lock {
    url: Url,
    token: String,
}

impl<'r> Pusher<'r> {
    pub fn new(http: DumbHttp, repo: &'r LocalRepo) -> Pusher<'r> {
        let base = http.url().clone();
        let seed = format!(
            "{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        );
        let token = rgit_hash::hash_object(repo.hash, "blob", seed.as_bytes())
            .map(|o| o.to_hex())
            .unwrap_or_default();
        Pusher {
            http,
            repo,
            hash: repo.hash,
            base,
            verbose: false,
            dry_run: false,
            dirs: HashMap::new(),
            packs: None,
            token,
        }
    }

    pub fn set_verbose(&mut self, v: bool) {
        self.verbose = v;
    }

    pub fn set_dry_run(&mut self, v: bool) {
        self.dry_run = v;
    }

    fn url(&self, path: &str) -> Url {
        self.base.join(path)
    }

    fn req(
        &mut self,
        method: &'static str,
        url: &Url,
        headers: &[(&str, &str)],
        body: Option<&[u8]>,
    ) -> Result<(u16, Vec<u8>), String> {
        self.http
            .request(method, url, headers, body)
            .map_err(|e| e.to_string())
    }

    fn lock(&mut self, path: &str) -> Result<Lock, String> {
        let url = self.url(path);
        let body = "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:lockinfo xmlns:D=\"DAV:\">\n<D:lockscope><D:exclusive/></D:lockscope>\n<D:locktype><D:write/></D:locktype>\n<D:owner>\n<D:href>mailto:rgit</D:href>\n</D:owner>\n</D:lockinfo>";
        let (status, reply) = self.req(
            "LOCK",
            &url,
            &[
                ("Timeout", "Second-600"),
                ("Content-Type", "text/xml"),
            ],
            Some(body.as_bytes()),
        )?;
        if !(200..300).contains(&status) {
            return Err(format!("Unable to lock remote branch {path}"));
        }
        let text = String::from_utf8_lossy(&reply);
        let token = text
            .find("opaquelocktoken:")
            .map(|i| {
                text[i..]
                    .split(['<', '>', ' ', '\n'])
                    .next()
                    .unwrap_or("")
                    .to_string()
            })
            .filter(|t| !t.is_empty())
            .ok_or_else(|| format!("Unable to lock remote branch {path}"))?;
        Ok(Lock { url, token })
    }

    fn unlock(&mut self, lock: &Lock) {
        let header = format!("<{}>", lock.token);
        let _ = self.req("UNLOCK", &lock.url.clone(), &[("Lock-Token", &header)], None);
    }

    /// `PUT` `body` to the locked file.
    fn put_locked(&mut self, lock: &Lock, body: &[u8]) -> Result<(), String> {
        let header = format!("(<{}>)", lock.token);
        let (status, _) = self.req("PUT", &lock.url.clone(), &[("If", &header)], Some(body))?;
        if !(200..300).contains(&status) {
            return Err(format!(
                "PUT error: {}",
                rgit_http::messages::returned_error(status)
            ));
        }
        Ok(())
    }

    /// `MKCOL` each directory of `path` (names ending in `/`).
    fn mkcol_parents(&mut self, path: &str) -> Result<(), String> {
        let mut dir = String::new();
        let parts: Vec<&str> = path.split('/').collect();
        for part in &parts[..parts.len().saturating_sub(1)] {
            dir.push_str(part);
            dir.push('/');
            let url = self.url(&dir);
            let (status, _) = self.req("MKCOL", &url, &[], None)?;
            if !(200..300).contains(&status) && status != 405 {
                return Err(format!("Unable to create remote directory {dir}"));
            }
        }
        Ok(())
    }

    /// Whether the server has `oid` (loose or in a pack).
    fn remote_has(&mut self, oid: &ObjectId) -> Result<bool, String> {
        let hex = oid.to_hex();
        let (dir, rest) = hex.split_at(2);
        if !self.dirs.contains_key(dir) {
            let listing = self.list_dir(&format!("objects/{dir}/"))?;
            self.dirs.insert(dir.to_string(), listing);
        }
        if self.dirs[dir].as_ref().is_some_and(|d| d.contains(rest)) {
            return Ok(true);
        }
        if self.packs.is_none() {
            self.packs = Some(self.load_packs()?);
        }
        Ok(self
            .packs
            .as_ref()
            .is_some_and(|p| p.iter().any(|i| i.lookup(oid).is_some())))
    }

    /// The file names in the collection `path` (`None`: it does not exist).
    fn list_dir(&mut self, path: &str) -> Result<Option<HashSet<String>>, String> {
        let url = self.url(path);
        let body = "<?xml version=\"1.0\" encoding=\"utf-8\" ?>\n<D:propfind xmlns:D=\"DAV:\">\n<D:prop><D:resourcetype/></D:prop>\n</D:propfind>";
        let (status, reply) = self.req(
            "PROPFIND",
            &url,
            &[("Depth", "1"), ("Content-Type", "text/xml")],
            Some(body.as_bytes()),
        )?;
        if status == 404 {
            return Ok(None);
        }
        if status != 207 {
            return Err(format!(
                "PROPFIND {path}: {}",
                rgit_http::messages::returned_error(status)
            ));
        }
        let mut names = HashSet::new();
        for href in hrefs(&String::from_utf8_lossy(&reply)) {
            let href = href.trim_end_matches('/');
            if let Some(name) = href.rsplit('/').next() {
                names.insert(rgit_http::url::percent_decode(name));
            }
        }
        Ok(Some(names))
    }

    fn load_packs(&mut self) -> Result<Vec<PackIndex>, String> {
        let list = self
            .http
            .get_bytes(&self.url("objects/info/packs"))
            .map_err(|e| e.to_string())?
            .unwrap_or_default();
        let mut out = Vec::new();
        for line in list.split(|&b| b == b'\n') {
            let Some(name) = line
                .strip_prefix(b"P pack-")
                .and_then(|n| n.trim_ascii_end().strip_suffix(b".pack"))
            else {
                continue;
            };
            let name = String::from_utf8_lossy(name).into_owned();
            let url = self.url(&format!("objects/pack/pack-{name}.idx"));
            if let Some(bytes) = self.http.get_bytes(&url).map_err(|e| e.to_string())? {
                if let Ok(i) = PackIndex::from_bytes(bytes, format!("pack-{name}.idx"), self.hash) {
                    out.push(i);
                }
            }
        }
        Ok(out)
    }

    /// The objects reachable from `tip` that the server lacks; the
    /// commits in `remote_tips` (and what they reach) count as present.
    fn missing_objects(
        &mut self,
        tip: ObjectId,
        remote_tips: &[ObjectId],
    ) -> Result<Vec<ObjectId>, String> {
        let odb = &self.repo.odb;
        // The commits the server's refs reach, as far as they are local.
        let mut have: HashSet<ObjectId> = HashSet::new();
        let mut queue: VecDeque<ObjectId> = remote_tips
            .iter()
            .filter(|o| self.repo.has_object(o))
            .copied()
            .collect();
        let mut tip_trees = Vec::new();
        while let Some(oid) = queue.pop_front() {
            if !have.insert(oid) {
                continue;
            }
            let Ok(Some(raw)) = odb.read(&oid) else {
                continue;
            };
            match raw.kind {
                ObjectKind::Commit => {
                    if let Ok(c) = Commit::parse(self.hash, &raw.data) {
                        if remote_tips.contains(&oid) {
                            if let Ok(t) = c.tree() {
                                tip_trees.push(t);
                            }
                        }
                        queue.extend(c.parents().unwrap_or_default());
                    }
                }
                ObjectKind::Tag => {
                    if let Ok(t) = Tag::parse(self.hash, &raw.data).and_then(|t| t.object()) {
                        queue.push_back(t);
                    }
                }
                _ => {}
            }
        }
        // The trees of the remote tips are on the server as well.
        let mut queue: VecDeque<ObjectId> = tip_trees.into();
        while let Some(oid) = queue.pop_front() {
            if !have.insert(oid) {
                continue;
            }
            if let Ok(Some(raw)) = odb.read(&oid) {
                if raw.kind == ObjectKind::Tree {
                    if let Ok(t) = Tree::parse(self.hash, &raw.data) {
                        queue.extend(
                            t.entries
                                .iter()
                                .filter(|e| e.mode.bits() & 0o170000 != 0o160000)
                                .map(|e| e.oid),
                        );
                    }
                }
            }
        }
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([tip]);
        while let Some(oid) = queue.pop_front() {
            if have.contains(&oid) || !seen.insert(oid) {
                continue;
            }
            if self.remote_has(&oid)? {
                continue;
            }
            if self.verbose {
                eprintln!("walk {}", oid.to_hex());
            }
            let raw = odb
                .read(&oid)
                .map_err(|e| e.to_string())?
                .ok_or_else(|| format!("unable to read {}", oid.to_hex()))?;
            match raw.kind {
                ObjectKind::Commit => {
                    let c = Commit::parse(self.hash, &raw.data).map_err(|e| e.to_string())?;
                    queue.push_back(c.tree().map_err(|e| e.to_string())?);
                    queue.extend(c.parents().map_err(|e| e.to_string())?);
                }
                ObjectKind::Tree => {
                    let t = Tree::parse(self.hash, &raw.data).map_err(|e| e.to_string())?;
                    queue.extend(
                        t.entries
                            .iter()
                            .filter(|e| e.mode.bits() & 0o170000 != 0o160000)
                            .map(|e| e.oid),
                    );
                }
                ObjectKind::Tag => {
                    let t = Tag::parse(self.hash, &raw.data).map_err(|e| e.to_string())?;
                    queue.push_back(t.object().map_err(|e| e.to_string())?);
                }
                ObjectKind::Blob => {}
            }
            out.push(oid);
        }
        Ok(out)
    }

    /// Send `oid` as a loose object.
    fn send_object(&mut self, oid: &ObjectId) -> Result<(), String> {
        let raw = self
            .repo
            .odb
            .read(oid)
            .map_err(|e| e.to_string())?
            .ok_or_else(|| format!("unable to read {}", oid.to_hex()))?;
        let mut enc = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::default());
        let header = format!("{} {}\0", raw.kind.as_str(), raw.data.len());
        enc.write_all(header.as_bytes())
            .and_then(|()| enc.write_all(&raw.data))
            .map_err(|e| e.to_string())?;
        let data = enc.finish().map_err(|e| e.to_string())?;
        let hex = oid.to_hex();
        let (dir, rest) = hex.split_at(2);
        if self.dirs.get(dir).is_none_or(Option::is_none) {
            let url = self.url(&format!("objects/{dir}/"));
            let (status, _) = self.req("MKCOL", &url, &[], None)?;
            if !(200..300).contains(&status) && status != 405 {
                return Err(format!("MKCOL objects/{dir}/ failed"));
            }
            self.dirs.insert(dir.to_string(), Some(HashSet::new()));
        }
        let tmp = self.url(&format!("objects/{dir}/{rest}_{}", self.token));
        let (status, _) = self.req("PUT", &tmp, &[], Some(&data))?;
        if !(200..300).contains(&status) {
            return Err(format!("PUT {hex} failed, aborting"));
        }
        let dest = self.url(&format!("objects/{dir}/{rest}")).to_string();
        let (status, _) = self.req(
            "MOVE",
            &tmp,
            &[("Destination", &dest), ("Overwrite", "T")],
            None,
        )?;
        if !(200..300).contains(&status) {
            return Err(format!("MOVE {hex} failed, aborting"));
        }
        if let Some(Some(d)) = self.dirs.get_mut(dir) {
            d.insert(rest.to_string());
        }
        if self.verbose {
            eprintln!("    sent {hex}");
        }
        Ok(())
    }

    /// Apply `updates`; `remote` is the server's `info/refs` (name,
    /// value). Returns one result per update and the new `info/refs`.
    pub fn push(
        &mut self,
        updates: &[Update],
        remote: &[(String, ObjectId)],
    ) -> Result<Vec<Result<(), String>>, String> {
        let info_lock = if self.dry_run {
            None
        } else {
            Some(self.lock("info/refs")?)
        };
        let tips: Vec<ObjectId> = remote.iter().map(|(_, o)| *o).collect();
        let mut refs: Vec<(String, ObjectId)> = remote.to_vec();
        let mut results = Vec::new();
        for u in updates {
            let old = remote.iter().find(|(n, _)| *n == u.dst).map(|(_, o)| *o);
            let r = match (old, u.new) {
                (Some(old), Some(new)) if !u.force && old != new && !self.is_ancestor(old, new) => {
                    eprintln!(
                        "error: {}",
                        messages_not_ancestor(&u.dst, &u.dst)
                    );
                    Err("non-fast-forward".to_string())
                }
                _ => self.update(u, &tips),
            };
            if r.is_ok() && !self.dry_run {
                refs.retain(|(n, _)| *n != u.dst);
                if let Some(new) = u.new {
                    refs.push((u.dst.clone(), new));
                }
            }
            results.push(r);
        }
        if let Some(lock) = info_lock {
            if self.verbose {
                eprintln!("Updating remote server info");
            }
            let text = self.info_refs(&mut refs);
            let r = self.put_locked(&lock, text.as_bytes());
            self.unlock(&lock);
            r?;
        }
        Ok(results)
    }

    /// Whether the commit `old` is reachable from `new` (both local).
    fn is_ancestor(&self, old: ObjectId, new: ObjectId) -> bool {
        if !self.repo.has_object(&old) {
            return false;
        }
        let mut seen = HashSet::new();
        let mut queue = VecDeque::from([new]);
        while let Some(c) = queue.pop_front() {
            if c == old {
                return true;
            }
            if !seen.insert(c) {
                continue;
            }
            if let Ok(Some(raw)) = self.repo.odb.read(&c) {
                if raw.kind == ObjectKind::Commit {
                    if let Ok(commit) = Commit::parse(self.hash, &raw.data) {
                        queue.extend(commit.parents().unwrap_or_default());
                    }
                }
            }
        }
        false
    }

    fn update(&mut self, u: &Update, tips: &[ObjectId]) -> Result<(), String> {
        let Some(new) = u.new else {
            if self.verbose {
                eprintln!("Removing remote branch '{}'", u.dst);
            }
            if self.dry_run {
                return Ok(());
            }
            let url = self.url(&u.dst);
            let (status, _) = self.req("DELETE", &url, &[], None)?;
            // A ref only in `packed-refs` has no file to delete.
            if !(200..300).contains(&status) && status != 404 {
                return Err(format!("Unable to remove remote branch {}", u.dst));
            }
            return Ok(());
        };
        if self.verbose {
            eprintln!("updating '{}'", u.dst);
            eprintln!("  to   {}", new.to_hex());
        }
        let objects = self.missing_objects(new, tips)?;
        if self.verbose {
            eprintln!("    sending {} objects", objects.len());
        }
        if self.dry_run {
            return Ok(());
        }
        // Parents before children does not matter for loose objects.
        for o in &objects {
            self.send_object(o)?;
        }
        self.mkcol_parents(&u.dst)?;
        let lock = self.lock(&u.dst)?;
        let r = self.put_locked(&lock, format!("{}\n", new.to_hex()).as_bytes());
        self.unlock(&lock);
        r?;
        if self.verbose {
            eprintln!("    done");
        }
        Ok(())
    }

    /// `info/refs` for `refs`: sorted, annotated tags with their peeled
    /// value when the object is local.
    fn info_refs(&self, refs: &mut [(String, ObjectId)]) -> String {
        refs.sort_by(|a, b| a.0.cmp(&b.0));
        let mut out = String::new();
        for (name, oid) in refs.iter() {
            out.push_str(&format!("{}\t{name}\n", oid.to_hex()));
            let mut cur = *oid;
            let mut peeled = false;
            while let Ok(Some(raw)) = self.repo.odb.read(&cur) {
                if raw.kind != ObjectKind::Tag {
                    break;
                }
                match Tag::parse(self.hash, &raw.data).and_then(|t| t.object()) {
                    Ok(t) => {
                        cur = t;
                        peeled = true;
                    }
                    Err(_) => break,
                }
            }
            if peeled {
                out.push_str(&format!("{}\t{name}^{{}}\n", cur.to_hex()));
            }
        }
        out
    }
}

/// `error:` for a non-fast-forward update (git's wording).
fn messages_not_ancestor(remote: &str, local: &str) -> String {
    crate::messages::dumb_http::not_ancestor(remote, local)
}

/// The `<D:href>` values of a WebDAV reply.
fn hrefs(xml: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = xml;
    while let Some(i) = rest.find(":href>").or_else(|| rest.find("<href>")) {
        let after = &rest[i + rest[i..].find('>').unwrap_or(0) + 1..];
        let end = after.find('<').unwrap_or(after.len());
        let v = after[..end].trim();
        if !v.is_empty() {
            out.push(v.to_string());
        }
        rest = &after[end..];
    }
    out
}

/// The refs of `info/refs` without peeled entries.
pub fn remote_refs(info_refs: &[u8], hash: HashKind) -> Vec<(String, ObjectId)> {
    let mut out = Vec::new();
    for line in info_refs.split(|&b| b == b'\n') {
        let Some(tab) = line.iter().position(|&b| b == b'\t') else {
            continue;
        };
        let name = String::from_utf8_lossy(&line[tab + 1..]).into_owned();
        if name.ends_with("^{}") {
            continue;
        }
        if let Ok(oid) = ObjectId::from_hex(hash, &line[..tab]) {
            out.push((name, oid));
        }
    }
    out
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let mut force = false;
    let mut dry_run = false;
    let mut verbose = false;
    let mut helper_status = false;
    let mut delete = false;
    let mut i = 1;
    while i < argv.len() && argv[i].starts_with('-') {
        match argv[i].as_str() {
            "--all" => {}
            "--force" => force = true,
            "--dry-run" => dry_run = true,
            "--verbose" => verbose = true,
            "--helper-status" => helper_status = true,
            "-d" | "-D" => delete = true,
            _ => return Err(Die::Error(USAGE.into(), 129)),
        }
        i += 1;
    }
    let Some(url) = argv.get(i) else {
        return Err(Die::Error(USAGE.into(), 129));
    };
    let specs = &argv[i + 1..];
    let setup = repo::setup(ctx, repo::Mode::Required)?;
    let config = repo::config(ctx, &setup);
    let repo = crate::odb_env::local_repo(&setup, config, crate::callbacks::stderr_sink()).map_err(|e| Die::from_error(&e))?;
    let env = SystemEnv::default();
    let settings = Settings {
        resolver: None,
        env: &env,
        config: &repo.config,
        ip: IpVersion::Any,
        base_env: ctx.child_env(),
        sink: crate::callbacks::stderr_sink(),
        credentials: rgit_transport::credential::CredentialSource::Interactive,
    };
    let mut http = DumbHttp::connect(url, &settings).map_err(|e| Die::from_error(&e))?;
    let remote = remote_refs(
        http.info_refs().map_err(|e| Die::from_error(&e))?,
        repo.hash,
    );
    let mut updates = Vec::new();
    for spec in specs {
        let plus = spec.starts_with('+');
        let spec = spec.strip_prefix('+').unwrap_or(spec);
        let (src, dst) = spec.split_once(':').unwrap_or((spec, spec));
        let dst = full_name(&repo, dst);
        if delete || src.is_empty() {
            updates.push(Update {
                new: None,
                dst,
                force: true,
            });
            continue;
        }
        let new = resolve(&repo, src)
            .ok_or_else(|| Die::Error(format!("src refspec {src} does not match any"), 1))?;
        updates.push(Update {
            new: Some(new),
            dst,
            force: force || plus,
        });
    }
    let mut pusher = Pusher::new(http, &repo);
    pusher.set_verbose(verbose);
    pusher.set_dry_run(dry_run);
    let results = pusher.push(&updates, &remote).map_err(Die::Fatal)?;
    let mut failed = false;
    for (u, r) in updates.iter().zip(results) {
        match r {
            Ok(()) if helper_status => println!("ok {}", u.dst),
            Ok(()) => {}
            Err(e) => {
                failed = true;
                if helper_status {
                    println!("error {} {e}", u.dst);
                } else {
                    eprintln!("error: {e}");
                }
            }
        }
    }
    Ok(i32::from(failed))
}

/// A ref name or object id of the local repository.
pub fn resolve(repo: &LocalRepo, name: &str) -> Option<ObjectId> {
    if let Ok(o) = ObjectId::from_hex(repo.hash, name.as_bytes()) {
        return Some(o);
    }
    [
        name.to_string(),
        format!("refs/{name}"),
        format!("refs/heads/{name}"),
        format!("refs/tags/{name}"),
    ]
    .iter()
    .find_map(|n| repo.resolve(n))
}

fn full_name(repo: &LocalRepo, name: &str) -> String {
    if name.starts_with("refs/") {
        return name.to_string();
    }
    if repo.resolve(&format!("refs/tags/{name}")).is_some() {
        return format!("refs/tags/{name}");
    }
    format!("refs/heads/{name}")
}
