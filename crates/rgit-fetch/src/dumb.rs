// SPDX-License-Identifier: MIT
//! Fetching from a dumb HTTP server (`Documentation/gitprotocol-http.adoc`,
//! "Dumb Clients"; `git-http-fetch(1)`).
//!
//! The refs come from `info/refs` (and `HEAD` for the default branch).
//! Objects are walked from the wanted tips: every object the repository
//! did not have before is downloaded and its references followed. An
//! object is first asked for as a loose object (`objects/xx/yyyy`); when
//! that is missing, the alternates of the remote (`objects/info/
//! http-alternates`, else `objects/info/alternates`) are added once, and
//! then the packs (`objects/info/packs`) are searched through their
//! indexes; the pack holding the object is downloaded, indexed and stored
//! like a fetched pack. Observed with git 2.56: alternates count as a
//! redirect (used only with `http.followRedirects=true` and protocols
//! allowed for URLs that do not come from the user), and indexes of packs
//! the repository already has are not downloaded again.

use std::collections::{HashSet, VecDeque};
use std::io::Read;
use std::path::PathBuf;

use rgit_hash::{HashKind, ObjectId};
use rgit_http::{DumbFile, DumbHttp, Url};
use rgit_object::{Commit, ObjectHeader, ObjectKind, Tag, Tree};
use rgit_pack::PackIndex;
use rgit_protocol::v2::RemoteRef;

use crate::{Error, LocalRepo, Result};

/// More than the header of a loose object takes (`<type> <size>\0`).
const LOOSE_HEADER_MAX: usize = 64;
/// A loose object up to this size is stored from memory, a larger one
/// from the stream.
const LOOSE_IN_MEMORY_MAX: u64 = 8 * 1024 * 1024;

/// The header of the loose object file `compressed` and the length of the
/// header, if the file is the object `oid`.
///
/// The file is inflated in pieces and never further than the size its
/// header gives: a file of a few megabytes can inflate to gigabytes, and
/// what was sent as one object must not have to fit into memory before
/// it is known to be that object.
fn checked_loose(
    hash: HashKind,
    oid: &ObjectId,
    compressed: &[u8],
) -> Option<(ObjectHeader, usize)> {
    checked_inflated(hash, oid, flate2::read::ZlibDecoder::new(compressed))
}

/// [`checked_loose`] on the inflated bytes.
fn checked_inflated(
    hash: HashKind,
    oid: &ObjectId,
    mut inflated: impl Read,
) -> Option<(ObjectHeader, usize)> {
    let mut start = [0u8; LOOSE_HEADER_MAX];
    let got = read_up_to(&mut inflated, &mut start).ok()?;
    let (header, skip) = ObjectHeader::parse(&start[..got]).ok()?;
    let mut hasher = rgit_hash::object_hasher(hash, header.kind.as_str(), header.size);
    hasher.update(&start[skip..got]);
    let mut seen = (got - skip) as u64;
    let mut piece = vec![0u8; 64 * 1024];
    while seen <= header.size {
        let n = read_up_to(&mut inflated, &mut piece).ok()?;
        if n == 0 {
            break;
        }
        hasher.update(&piece[..n]);
        seen += n as u64;
    }
    let id = hasher.finalize().ok()?;
    (seen == header.size && id == *oid).then_some((header, skip))
}

/// Fill `buf` from `r`; fewer bytes only at the end of the stream.
fn read_up_to(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        match r.read(&mut buf[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    Ok(n)
}
use rgit_progress::callback::Sink;

/// A dumb HTTP remote.
pub struct DumbRemote {
    http: DumbHttp,
    hash: HashKind,
    verbose: bool,
    /// Where the steps and problems of the walk are reported.
    sink: Sink,
    /// The repository first, then its alternates.
    bases: Vec<Base>,
    alternates_loaded: bool,
}

/// One object store on the server.
struct Base {
    /// The repository URL (`<base>/objects/...` holds the objects).
    url: Url,
    /// `objects/info/packs`, read on first use.
    packs: Option<Vec<RemotePack>>,
}

struct RemotePack {
    /// The hex name (`pack-<name>.pack`).
    name: String,
    /// The index, downloaded on first use; `None` inside once it is known
    /// to be useless (the pack is local already).
    index: Option<Option<PackIndex>>,
    /// Downloaded in this session.
    fetched: bool,
}

/// What a walk stored.
#[derive(Debug, Default)]
pub struct Walked {
    /// The `.keep` files of the stored packs (released by the caller).
    pub keeps: Vec<PathBuf>,
    /// Every object written or received.
    pub objects: HashSet<ObjectId>,
}

impl DumbRemote {
    /// A remote reached through `http`; its messages (alternates added,
    /// objects not found, the steps with [`DumbRemote::set_verbose`]) go
    /// to `sink`.
    pub fn new(http: DumbHttp, sink: Sink) -> DumbRemote {
        let url = http.url().clone();
        DumbRemote {
            http,
            hash: HashKind::Sha1,
            verbose: false,
            sink,
            bases: vec![Base { url, packs: None }],
            alternates_loaded: false,
        }
    }

    /// The HTTP session (for a push after the refs were listed).
    pub fn into_http(self) -> DumbHttp {
        self.http
    }

    /// Report each step to the sink (`http-fetch -v`).
    pub fn set_verbose(&mut self, verbose: bool) {
        self.verbose = verbose;
    }

    /// The object format of the remote (from its `info/refs`; SHA-1 for
    /// an empty one).
    pub fn object_format(&self) -> HashKind {
        self.hash
    }

    /// Use `hash` for object ids (`http-fetch` takes the repository's).
    pub fn set_object_format(&mut self, hash: HashKind) {
        self.hash = hash;
    }

    /// The repository URL as git prints it.
    pub fn display_url(&self) -> String {
        self.http.display_url()
    }

    /// `GET` any file of the server; `None` if it does not exist.
    pub fn get_file(&mut self, url: &Url) -> rgit_http::Result<Option<Vec<u8>>> {
        self.http.get_bytes(url)
    }

    /// The refs of `info/refs` with `HEAD` first (a symbolic ref when the
    /// remote `HEAD` names a branch); sets the object format.
    pub fn refs(&mut self) -> Result<Vec<RemoteRef>> {
        let body = self.http.info_refs().map_err(http_error)?.to_vec();
        let mut refs: Vec<RemoteRef> = Vec::new();
        let mut format = None;
        for line in body.split(|&b| b == b'\n') {
            let line = line.strip_suffix(b"\r").unwrap_or(line);
            let Some(tab) = line.iter().position(|&b| b == b'\t') else {
                continue;
            };
            let (hex, name) = (&line[..tab], &line[tab + 1..]);
            let kind = match format {
                Some(k) => k,
                None => match HashKind::from_hex_len(hex.len()) {
                    Some(k) => {
                        format = Some(k);
                        k
                    }
                    None => continue,
                },
            };
            let Ok(oid) = ObjectId::from_hex(kind, hex) else {
                continue;
            };
            if let Some(base) = name.strip_suffix(b"^{}") {
                if let Some(r) = refs.iter_mut().rev().find(|r| r.name == base) {
                    r.peeled = Some(oid);
                }
                continue;
            }
            refs.push(RemoteRef {
                name: name.to_vec(),
                oid: Some(oid),
                symref_target: None,
                peeled: None,
            });
        }
        self.hash = format.unwrap_or(HashKind::Sha1);
        let head_url = self.http.url().join("HEAD");
        if let Some(head) = self.http.get_bytes(&head_url).map_err(http_error)? {
            let text = head.trim_ascii_end();
            if let Some(target) = text.strip_prefix(b"ref: ") {
                let target = target.trim_ascii();
                if let Some(oid) = refs.iter().find(|r| r.name == target).and_then(|r| r.oid) {
                    refs.insert(
                        0,
                        RemoteRef {
                            name: b"HEAD".to_vec(),
                            oid: Some(oid),
                            symref_target: Some(target.to_vec()),
                            peeled: None,
                        },
                    );
                }
            } else if let Ok(oid) = ObjectId::from_hex(self.hash, text) {
                refs.insert(
                    0,
                    RemoteRef {
                        name: b"HEAD".to_vec(),
                        oid: Some(oid),
                        symref_target: None,
                        peeled: None,
                    },
                );
            }
        }
        Ok(refs)
    }

    /// Download everything reachable from `wants` that `repo` did not
    /// have. With `recover`, objects the repository has are walked as
    /// well (after an interrupted fetch).
    pub fn walk(&mut self, repo: &LocalRepo, wants: &[ObjectId], recover: bool) -> Result<Walked> {
        let mut out = Walked::default();
        let mut seen: HashSet<ObjectId> = HashSet::new();
        let mut queue: VecDeque<ObjectId> = wants.iter().copied().collect();
        let result = (|| {
            while let Some(oid) = queue.pop_front() {
                if !seen.insert(oid) {
                    continue;
                }
                let had = repo.has_object(&oid) && !out.objects.contains(&oid);
                if had && !recover {
                    continue;
                }
                // A downloaded pack may have brought it already.
                if !had && !repo.has_object(&oid) {
                    self.obtain(repo, &oid, &mut out)?;
                }
                if self.verbose {
                    self.sink.info(&format!("walk {}", oid.to_hex()));
                }
                let Some(raw) = repo.odb.read(&oid)? else {
                    return Err(missing(&oid));
                };
                match raw.kind {
                    ObjectKind::Commit => {
                        let c = Commit::parse(self.hash, &raw.data)
                            .map_err(|e| Error::fatal(e.to_string()))?;
                        queue.push_back(c.tree().map_err(|e| Error::fatal(e.to_string()))?);
                        queue.extend(c.parents().map_err(|e| Error::fatal(e.to_string()))?);
                    }
                    ObjectKind::Tree => {
                        let t = Tree::parse(self.hash, &raw.data)
                            .map_err(|e| Error::fatal(e.to_string()))?;
                        // Submodule commits live elsewhere.
                        queue.extend(
                            t.entries
                                .iter()
                                .filter(|e| e.mode.bits() & 0o170000 != 0o160000)
                                .map(|e| e.oid),
                        );
                    }
                    ObjectKind::Tag => {
                        let t = Tag::parse(self.hash, &raw.data)
                            .map_err(|e| Error::fatal(e.to_string()))?;
                        queue.push_back(t.object().map_err(|e| Error::fatal(e.to_string()))?);
                    }
                    ObjectKind::Blob => {}
                }
            }
            Ok(())
        })();
        match result {
            Ok(()) => Ok(out),
            Err(e) => {
                for k in &out.keeps {
                    let _ = std::fs::remove_file(k);
                }
                Err(e)
            }
        }
    }

    /// Get `oid` into `repo`: loose from any store, else from a pack.
    fn obtain(&mut self, repo: &LocalRepo, oid: &ObjectId, out: &mut Walked) -> Result<()> {
        let hex = oid.to_hex();
        let mut i = 0;
        while i < self.bases.len() {
            let url = self.bases[i]
                .url
                .join(&format!("objects/{}/{}", &hex[..2], &hex[2..]));
            if let Some(data) = self.http.get_bytes(&url).map_err(http_error)? {
                self.store_loose(repo, oid, &data)?;
                out.objects.insert(*oid);
                if self.verbose {
                    self.sink.info(&format!("got {hex}"));
                }
                return Ok(());
            }
            if i == 0 && !self.alternates_loaded {
                self.load_alternates()?;
            }
            i += 1;
        }
        for b in 0..self.bases.len() {
            if self.search_packs(repo, b, oid, out)? {
                return Ok(());
            }
        }
        self.sink.error(&crate::messages::dumb_unable_to_find(
            &hex,
            &self.display_url(),
        ));
        Err(missing(oid))
    }

    /// Check a downloaded loose object against `oid` and store it.
    fn store_loose(&self, repo: &LocalRepo, oid: &ObjectId, compressed: &[u8]) -> Result<()> {
        let bad = || Error::fatal(crate::messages::dumb_bad_object(&oid.to_hex()));
        let (header, skip) = checked_loose(self.hash, oid, compressed).ok_or_else(bad)?;
        // It is the object: inflate it once more to store it.
        let mut inflated = flate2::read::ZlibDecoder::new(compressed);
        let mut start = [0u8; LOOSE_HEADER_MAX];
        inflated.read_exact(&mut start[..skip]).map_err(|_| bad())?;
        if header.size > LOOSE_IN_MEMORY_MAX {
            repo.odb
                .write_stream(header.kind, header.size, &mut inflated)?;
            return Ok(());
        }
        let mut content = Vec::with_capacity(header.size as usize);
        inflated
            .take(header.size)
            .read_to_end(&mut content)
            .map_err(|_| bad())?;
        repo.odb.write(header.kind, &content)?;
        Ok(())
    }

    /// Add the alternates of the repository (once).
    fn load_alternates(&mut self) -> Result<()> {
        self.alternates_loaded = true;
        let base = self.bases[0].url.clone();
        if self.verbose {
            self.sink
                .info(&format!("Getting alternates list for {}", trimmed(&base)));
        }
        let http = self
            .http
            .get_bytes(&base.join("objects/info/http-alternates"))
            .map_err(http_error)?;
        let list = match http {
            Some(l) => Some(l),
            None => self
                .http
                .get_bytes(&base.join("objects/info/alternates"))
                .map_err(http_error)?,
        };
        let Some(list) = list else {
            return Ok(());
        };
        // Alternates are a redirect the server chose: only with
        // `http.followRedirects=true`.
        if !self.http.follows_all_redirects() {
            return Ok(());
        }
        for line in list.split(|&b| b == b'\n') {
            let line = String::from_utf8_lossy(line).trim().to_string();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some(url) = alternate_url(&base, &line) else {
                continue;
            };
            if !self.http.scheme_allowed(url.scheme.as_str()) {
                continue;
            }
            if self.bases.iter().any(|b| b.url == url) {
                continue;
            }
            self.sink.info(&crate::messages::adding_alternate(&trimmed(
                &url.without_credentials(),
            )));
            self.bases.push(Base { url, packs: None });
        }
        Ok(())
    }

    /// Find `oid` in the packs of store `b`; download the pack holding it.
    fn search_packs(
        &mut self,
        repo: &LocalRepo,
        b: usize,
        oid: &ObjectId,
        out: &mut Walked,
    ) -> Result<bool> {
        if self.bases[b].packs.is_none() {
            let url = self.bases[b].url.clone();
            if self.verbose {
                self.sink
                    .info(&format!("Getting pack list for {}", trimmed(&url)));
            }
            let list = self
                .http
                .get_bytes(&url.join("objects/info/packs"))
                .map_err(http_error)?
                .unwrap_or_default();
            let mut packs = Vec::new();
            for line in list.split(|&b| b == b'\n') {
                let Some(name) = line
                    .strip_prefix(b"P pack-")
                    .and_then(|n| n.trim_ascii_end().strip_suffix(b".pack"))
                else {
                    continue;
                };
                let name = String::from_utf8_lossy(name).into_owned();
                if name.len() == self.hash.hex_len() && name.bytes().all(|c| c.is_ascii_hexdigit())
                {
                    packs.push(RemotePack {
                        name,
                        index: None,
                        fetched: false,
                    });
                }
            }
            self.bases[b].packs = Some(packs);
        }
        let pack_dir = repo.objects_dir().join("pack");
        let n = self.bases[b].packs.as_ref().map_or(0, Vec::len);
        // The indexes of all packs the repository lacks are read at once
        // (observed: git downloads each of them on the first lookup).
        for p in 0..n {
            let (name, known) = {
                let pack = &self.bases[b].packs.as_ref().expect("read above")[p];
                (pack.name.clone(), pack.index.is_some())
            };
            if !known {
                let index = if pack_dir.join(format!("pack-{name}.pack")).exists() {
                    None
                } else {
                    Some(self.fetch_index(b, &name)?)
                };
                self.bases[b].packs.as_mut().expect("read above")[p].index = Some(index);
            }
        }
        for p in 0..n {
            let (name, fetched) = {
                let pack = &self.bases[b].packs.as_ref().expect("read above")[p];
                (pack.name.clone(), pack.fetched)
            };
            if fetched {
                continue;
            }
            let holds = self.bases[b].packs.as_ref().expect("read above")[p]
                .index
                .as_ref()
                .and_then(Option::as_ref)
                .is_some_and(|i| i.lookup(oid).is_some());
            if !holds {
                continue;
            }
            if self.verbose {
                self.sink.info(&format!("Getting pack {name}"));
                self.sink.info(&format!(" which contains {}", oid.to_hex()));
            }
            let url = self.bases[b]
                .url
                .join(&format!("objects/pack/pack-{name}.pack"));
            let received = match self.http.get(&url, None).map_err(http_error)? {
                DumbFile::Found { mut body, .. } => {
                    crate::session::store_pack_stream(repo, &mut body)?
                }
                _ => return Err(Error::fatal(crate::messages::dumb_pack_missing(&name))),
            };
            let pack = &mut self.bases[b].packs.as_mut().expect("read above")[p];
            pack.fetched = true;
            pack.index = Some(None);
            out.objects.extend(received.objects.iter().copied());
            out.keeps.extend(received.keep.clone());
            return Ok(true);
        }
        Ok(false)
    }

    /// Download and check the index of pack `name` of store `b`.
    fn fetch_index(&mut self, b: usize, name: &str) -> Result<PackIndex> {
        if self.verbose {
            self.sink.info(&format!("Getting index for pack {name}"));
        }
        let url = self.bases[b]
            .url
            .join(&format!("objects/pack/pack-{name}.idx"));
        let bytes = self
            .http
            .get_bytes(&url)
            .map_err(http_error)?
            .ok_or_else(|| Error::fatal(crate::messages::dumb_index_missing(name)))?;
        let bad = || Error::fatal(crate::messages::dumb_bad_index(name));
        let index = PackIndex::from_bytes(bytes, format!("pack-{name}.idx"), self.hash)
            .map_err(|_| bad())?;
        index.verify_checksum().map_err(|_| bad())?;
        Ok(index)
    }
}

/// The URL of the repository an alternates line of `base` names: an
/// absolute URL, a path on the same server, or a path relative to
/// `<base>/objects`. The trailing `/objects` is removed.
pub fn alternate_url(base: &Url, line: &str) -> Option<Url> {
    let mut url = if line.contains("://") {
        Url::parse(line).ok()?
    } else {
        let mut u = base.without_credentials();
        u.user.clone_from(&base.user);
        u.password.clone_from(&base.password);
        let path = if line.starts_with('/') {
            line.to_string()
        } else {
            let dir = base.path.split('?').next().unwrap_or("/");
            format!("{}/objects/{line}", dir.trim_end_matches('/'))
        };
        u.path = normalize(&path);
        u
    };
    let p = url.path.trim_end_matches('/');
    let p = p.strip_suffix("/objects").unwrap_or(p);
    url.path = if p.is_empty() {
        "/".into()
    } else {
        p.to_string()
    };
    Some(url)
}

/// Resolve `.` and `..` segments of an absolute path.
fn normalize(path: &str) -> String {
    let mut out: Vec<&str> = Vec::new();
    for seg in path.split('/') {
        match seg {
            "" | "." => {}
            ".." => {
                out.pop();
            }
            s => out.push(s),
        }
    }
    format!("/{}", out.join("/"))
}

/// A URL as git shows it in progress lines: no trailing `/`.
fn trimmed(url: &Url) -> String {
    url.without_credentials()
        .to_string()
        .trim_end_matches('/')
        .to_string()
}

fn missing(oid: &ObjectId) -> Error {
    Error::fatal(crate::messages::dumb_cannot_obtain(&oid.to_hex()))
}

fn http_error(e: rgit_http::Error) -> Error {
    let mut msg = String::new();
    for l in e.remote_lines() {
        msg.push_str(&rgit_http::messages::remote_line(l));
        msg.push('\n');
    }
    msg.push_str(&e.to_string());
    Error::fatal(msg)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn alternates() {
        let base = Url::parse("http://h:1/dumb/alt-child.git").unwrap();
        let u = |l: &str| alternate_url(&base, l).unwrap().to_string();
        assert_eq!(
            u("../../alt-parent.git/objects"),
            "http://h:1/dumb/alt-parent.git"
        );
        assert_eq!(u("/dumb/repo.git/objects"), "http://h:1/dumb/repo.git");
        assert_eq!(
            u("http://x/dumb/victim.git/objects"),
            "http://x/dumb/victim.git"
        );
        let root = Url::parse("http://h:1").unwrap();
        assert_eq!(
            alternate_url(&root, "/dumb/repo.git/objects")
                .unwrap()
                .to_string(),
            "http://h:1/dumb/repo.git"
        );
    }

    fn deflated(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut out = flate2::write::ZlibEncoder::new(Vec::new(), flate2::Compression::fast());
        out.write_all(data).unwrap();
        out.finish().unwrap()
    }

    #[test]
    fn loose_objects_are_checked_in_pieces() {
        let hash = HashKind::Sha1;
        let id = |kind: &str, data: &[u8]| rgit_hash::hash_object(hash, kind, data).unwrap();
        // The object it is said to be, also one of several pieces.
        let small = b"hello\n".to_vec();
        let large = vec![b'x'; 300_000];
        for content in [&small, &large, &Vec::new()] {
            let mut file = format!("blob {}\0", content.len()).into_bytes();
            let skip = file.len();
            file.extend_from_slice(content);
            let (header, n) = checked_loose(hash, &id("blob", content), &deflated(&file)).unwrap();
            assert_eq!((header.size, n), (content.len() as u64, skip));
            // Not another object, not another type.
            assert!(checked_loose(hash, &id("blob", b"other"), &deflated(&file)).is_none());
            assert!(checked_loose(hash, &id("tree", content), &deflated(&file)).is_none());
        }
        // More or less than the header says.
        let oid = id("blob", &small);
        assert!(checked_loose(hash, &oid, &deflated(b"blob 6\0hello\nmore")).is_none());
        assert!(checked_loose(hash, &oid, &deflated(b"blob 6\0hell")).is_none());
        assert!(checked_loose(hash, &oid, &deflated(b"blob 6")).is_none());
        assert!(checked_loose(hash, &oid, b"not zlib").is_none());
        let cut = deflated(b"blob 6\0hello\n");
        assert!(checked_loose(hash, &oid, &cut[..cut.len() - 5]).is_none());
    }

    /// A reader that counts what is read from it.
    struct Counting<R>(R, u64);
    impl<R: Read> Read for Counting<R> {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = self.0.read(buf)?;
            self.1 += n as u64;
            Ok(n)
        }
    }

    // A file that says it is six bytes and inflates to 64 MiB is refused
    // after little more than the six bytes, not after all of it.
    #[test]
    fn loose_object_larger_than_its_header_says() {
        let mut file = b"blob 6\0".to_vec();
        file.resize(64 * 1024 * 1024, 0);
        let bomb = deflated(&file);
        let oid = rgit_hash::hash_object(HashKind::Sha1, "blob", b"hello\n").unwrap();
        assert!(checked_loose(HashKind::Sha1, &oid, &bomb).is_none());
        let mut inflated = Counting(flate2::read::ZlibDecoder::new(&bomb[..]), 0);
        assert!(checked_inflated(HashKind::Sha1, &oid, &mut inflated).is_none());
        assert!(inflated.1 < 256 * 1024, "{}", inflated.1);
    }
}
