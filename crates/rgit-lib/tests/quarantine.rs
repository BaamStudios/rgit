// SPDX-License-Identifier: MIT
//! `rgit::serve::QuarantineView` and the object walks (rgit-cove #994):
//! signatures, ancestry and the objects of a push read while the push is
//! still in quarantine, against the `git` binary.

use std::io::Read;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::atomic::{AtomicBool, Ordering};

use rgit::serve::{
    self, HookContext, HookUpdate, HookVerdict, Protocol, QuarantineView, ReceiveHooks,
    ReceivePackOptions, UploadPackOptions,
};
use rgit::{Cancel, OpenOptions, Repository};

/// `PATH` of the `git` children: fixed on Unix; on Windows the real one,
/// through which Git for Windows finds its tools.
fn base_path() -> std::ffi::OsString {
    if cfg!(windows) {
        std::env::var_os("PATH").unwrap_or_default()
    } else {
        "/usr/bin:/bin".into()
    }
}

/// A `core.gitProxy` that relays the connection of `git://` over standard
/// input and output. On Windows `git push` over a plain socket hangs
/// against any server, `git daemon` included: the `pack-objects` of the
/// push inherits the socket and never gets going. Through a pipe it works.
#[cfg(windows)]
const PROXY: &str = "#!/bin/sh\nexec 3<>/dev/tcp/$1/$2\ncat <&3 &\ncat >&3\nwait\n";

struct World {
    dir: tempfile::TempDir,
}

impl World {
    fn new() -> World {
        let w = World {
            dir: tempfile::tempdir().unwrap(),
        };
        std::fs::create_dir_all(w.dir.path().join("home")).unwrap();
        #[cfg(windows)]
        std::fs::write(w.dir.path().join("proxy.sh"), PROXY).unwrap();
        w.git(
            w.dir.path(),
            &["init", "-q", "--bare", "-b", "main", "srv.git"],
        );
        w.git(w.dir.path(), &["init", "-q", "-b", "main", "seed"]);
        w
    }

    fn srv(&self) -> PathBuf {
        self.dir.path().join("srv.git")
    }

    fn command(&self, cwd: &Path) -> Command {
        let mut c = Command::new("git");
        c.current_dir(cwd)
            .env_clear()
            .env("PATH", base_path())
            .env("HOME", self.dir.path().join("home"))
            .env("XDG_CONFIG_HOME", self.dir.path().join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@example.com")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@example.com");
        // Without `SystemRoot` Windows refuses sockets to `git`.
        #[cfg(windows)]
        if let Some(root) = std::env::var_os("SystemRoot") {
            c.env("SystemRoot", root);
        }
        c
    }

    fn run(&self, cwd: &Path, args: &[&str]) -> Output {
        let mut c = self.command(cwd);
        // Only pushes need the proxy; a clone through it would not end,
        // because a pipe cannot be half-closed to tell the server that
        // the client is done.
        #[cfg(windows)]
        if args.first() == Some(&"push") {
            c.env(
                "GIT_PROXY_COMMAND",
                self.dir
                    .path()
                    .join("proxy.sh")
                    .to_string_lossy()
                    .replace('\\', "/"),
            );
        }
        c.args(args).output().unwrap()
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let out = self.run(cwd, args);
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_string()
    }

    /// A commit in `repo` on the current branch; `size` bytes of
    /// incompressible content when non-zero.
    fn commit(&self, repo: &Path, name: &str, size: usize) -> String {
        let mut content = format!("{name}\n").into_bytes();
        let mut x: u64 = name
            .bytes()
            .fold(88172645463325252, |a, b| a ^ u64::from(b));
        while content.len() < size {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            content.extend_from_slice(&x.to_le_bytes());
        }
        std::fs::write(repo.join(name), content).unwrap();
        self.git(repo, &["add", "-A"]);
        self.git(repo, &["commit", "-q", "-m", name]);
        self.git(repo, &["rev-parse", "HEAD"])
    }

    /// Fills the bare repository with a `main` of three commits.
    fn seed(&self) -> PathBuf {
        let seed = self.dir.path().join("seed");
        for n in ["a", "b", "c"] {
            self.commit(&seed, n, 4000);
        }
        self.git(&seed, &["push", "-q", self.srv().to_str().unwrap(), "main"]);
        seed
    }

    fn open(&self) -> Repository {
        OpenOptions::isolated().open(self.srv()).unwrap()
    }

    fn fsck(&self) {
        let out = self.run(&self.srv(), &["fsck", "--strict", "--no-dangling"]);
        assert!(
            out.status.success(),
            "fsck: {}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Every file below `objects`, for comparing before and after.
    fn object_files(&self) -> Vec<PathBuf> {
        fn walk(dir: &Path, out: &mut Vec<PathBuf>) {
            for e in std::fs::read_dir(dir).unwrap().flatten() {
                let p = e.path();
                if p.is_dir() {
                    walk(&p, out);
                } else {
                    out.push(p);
                }
            }
        }
        let mut out = Vec::new();
        walk(&self.srv().join("objects"), &mut out);
        out.sort();
        out
    }

    fn leftovers(&self) -> Vec<PathBuf> {
        let objects = self.srv().join("objects");
        let mut v: Vec<PathBuf> = std::fs::read_dir(&objects)
            .unwrap()
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                p.file_name()
                    .unwrap()
                    .to_string_lossy()
                    .starts_with("tmp_objdir")
            })
            .collect();
        v.extend(self.object_files().into_iter().filter(|p| {
            let n = p.file_name().unwrap().to_string_lossy().into_owned();
            n.starts_with("tmp_") || n.starts_with("incoming") || n.ends_with(".keep")
        }));
        v
    }
}

/// The `git://` request: service, and the `version=N` parameter.
fn read_request(stream: &mut TcpStream) -> (String, Option<String>) {
    let mut len = [0u8; 4];
    stream.read_exact(&mut len).unwrap();
    let n = usize::from_str_radix(std::str::from_utf8(&len).unwrap(), 16).unwrap();
    let mut body = vec![0u8; n - 4];
    stream.read_exact(&mut body).unwrap();
    let mut parts = body.split(|&b| b == 0);
    let first = String::from_utf8_lossy(parts.next().unwrap()).into_owned();
    let service = first.split(' ').next().unwrap().to_string();
    let version = parts
        .filter_map(|p| std::str::from_utf8(p).ok())
        .find(|p| p.starts_with("version="))
        .map(str::to_owned);
    (service, version)
}

/// Serves connections on one shared repository until `stop` is set.
fn serve_loop(
    repo: &Repository,
    hooks: &dyn ReceiveHooks,
    listener: &TcpListener,
    stop: &AtomicBool,
) {
    listener.set_nonblocking(true).unwrap();
    std::thread::scope(|scope| {
        while !stop.load(Ordering::Relaxed) {
            match listener.accept() {
                Ok((mut stream, _)) => {
                    stream.set_nonblocking(false).unwrap();
                    scope.spawn(move || {
                        let (service, version) = read_request(&mut stream);
                        let protocol = Protocol::from_git_protocol(version.as_deref());
                        let reader = stream.try_clone().unwrap();
                        let cancel = Cancel::new();
                        let r = match service.as_str() {
                            "git-upload-pack" => {
                                let mut o = UploadPackOptions::default();
                                o.protocol = protocol;
                                serve::upload_pack(repo, &o, reader, &stream, &cancel)
                            }
                            "git-receive-pack" => {
                                let mut o = ReceivePackOptions::default();
                                o.protocol = protocol;
                                serve::receive_pack(repo, &o, hooks, reader, &stream, &cancel)
                            }
                            other => panic!("service {other}"),
                        };
                        if let Err(e) = r {
                            // A client that hangs up early is not a failure here.
                            eprintln!("serve: {e}");
                        }
                    });
                }
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(std::time::Duration::from_millis(2));
                }
                Err(e) => panic!("{e}"),
            }
        }
    });
}

/// Runs `body(url)` while a server thread serves `repo`.
fn with_server<T>(repo: &Repository, hooks: &dyn ReceiveHooks, body: impl FnOnce(&str) -> T) -> T {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "git://127.0.0.1:{}/srv.git",
        listener.local_addr().unwrap().port()
    );
    let stop = AtomicBool::new(false);
    /// Stops the server also when `body` panics; the scope would wait for
    /// the server for ever otherwise and a failed test would hang.
    struct Stop<'a>(&'a AtomicBool);
    impl Drop for Stop<'_> {
        fn drop(&mut self) {
            self.0.store(true, Ordering::Relaxed);
        }
    }
    std::thread::scope(|scope| {
        let server = scope.spawn(|| serve_loop(repo, hooks, &listener, &stop));
        let guard = Stop(&stop);
        let r = body(&url);
        drop(guard);
        server.join().unwrap();
        r
    })
}

const POINTER: &str = "version https://git-lfs.github.com/spec/v1\noid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\nsize 12345\n";

/// What the `update` callback saw for one reference.
#[derive(Debug, Default, Clone)]
struct Seen {
    name: String,
    author: String,
    committer: String,
    signature: Option<(Vec<u8>, Vec<u8>)>,
    tagger: Option<String>,
    tag_signature: Option<(Vec<u8>, Vec<u8>)>,
    ancestor: Option<bool>,
    merge_base: Option<String>,
    new_objects: Vec<(String, String)>,
    listed: Vec<(String, String, String)>,
    lfs: Vec<(String, String, String, u64)>,
    count: usize,
}

struct Spy<'r> {
    repo: &'r Repository,
    seen: std::sync::Mutex<Vec<Seen>>,
}

impl ReceiveHooks for Spy<'_> {
    fn update(&self, ctx: &HookContext<'_>, update: &HookUpdate) -> HookVerdict {
        let view = QuarantineView::new(self.repo, ctx);
        let mut s = Seen {
            name: update.name.clone(),
            ..Seen::default()
        };
        if update.name.starts_with("refs/tags/") {
            let tag = view.tag(&update.new).unwrap();
            let t = tag.tagger.unwrap();
            s.tagger = Some(format!("{} <{}>", t.name, t.email));
            s.tag_signature = view
                .tag_signature(&update.new)
                .unwrap()
                .map(|p| p.into_parts());
        } else {
            let c = view.commit(&update.new).unwrap();
            s.author = format!("{} <{}>", c.author.name, c.author.email);
            s.committer = format!("{} <{}>", c.committer.name, c.committer.email);
            s.signature = view
                .commit_signature(&update.new)
                .unwrap()
                .map(|p| p.into_parts());
            if !update.old.is_null() {
                s.ancestor = Some(view.is_ancestor(&update.old, &update.new).unwrap());
                s.merge_base = view
                    .merge_base(&update.old, &update.new)
                    .unwrap()
                    .map(|b| b.to_hex());
            }
            let exclude: Vec<_> = if update.old.is_null() {
                Vec::new()
            } else {
                vec![update.old]
            };
            for o in view.rev_list_objects(&[update.new], &exclude).unwrap() {
                let o = o.unwrap();
                s.listed
                    .push((o.id.to_hex(), format!("{:?}", o.kind), o.path.to_string()));
            }
            for p in view.lfs_pointers(&[update.new], &exclude).unwrap() {
                let p = p.unwrap();
                s.lfs
                    .push((p.path.to_string(), p.blob.to_hex(), p.oid, p.size));
            }
        }
        for o in view.new_objects().unwrap() {
            let o = o.unwrap();
            s.new_objects.push((o.id.to_hex(), format!("{:?}", o.kind)));
        }
        s.count += 1;
        self.seen.lock().unwrap().push(s);
        HookVerdict::Accept
    }
}

fn kind_name(k: &str) -> &str {
    match k {
        "commit" => "Commit",
        "tree" => "Tree",
        "blob" => "Blob",
        "tag" => "Tag",
        other => other,
    }
}

#[test]
fn quarantine_view_reads_signatures_ancestry_and_objects() {
    let w = World::new();
    let seed = w.seed();
    let repo = w.open();
    let old = w.git(&seed, &["rev-parse", "HEAD"]);

    // Two new commits: a pointer file and a handmade "signed" commit.
    std::fs::create_dir_all(seed.join("big")).unwrap();
    std::fs::write(seed.join("big/model.bin"), POINTER).unwrap();
    std::fs::write(
        seed.join("notes.txt"),
        "version https://git-lfs.github.com/spec/v1\nnot a pointer\n",
    )
    .unwrap();
    w.git(&seed, &["add", "-A"]);
    w.git(&seed, &["commit", "-q", "-m", "pointer"]);
    let tree = w.git(&seed, &["write-tree"]);
    let parent = w.git(&seed, &["rev-parse", "HEAD"]);
    let raw = format!(
        "tree {tree}\nparent {parent}\nauthor Ann Author <ann@example.com> 1700000000 +0100\ncommitter Cora Committer <cora@example.com> 1700000100 +0000\ngpgsig -----BEGIN PGP SIGNATURE-----\n \n abc123\n -----END PGP SIGNATURE-----\n\nsigned one\n"
    );
    std::fs::write(w.dir.path().join("signed.txt"), &raw).unwrap();
    let signed = w.git(
        &seed,
        &[
            "hash-object",
            "-t",
            "commit",
            "-w",
            w.dir.path().join("signed.txt").to_str().unwrap(),
        ],
    );
    w.git(&seed, &["reset", "-q", "--hard", &signed]);
    w.git(
        &seed,
        &[
            "tag",
            "-a",
            "v1",
            "-m",
            "tag message\n-----BEGIN PGP SIGNATURE-----\n\nxyz\n-----END PGP SIGNATURE-----",
        ],
    );

    let spy = Spy {
        repo: &repo,
        seen: Default::default(),
    };
    with_server(&repo, &spy, |url| {
        w.git(&seed, &["push", "-q", url, "main", "v1"]);
    });
    let seen = spy.seen.lock().unwrap().clone();
    let by_name = |n: &str| seen.iter().find(|s| s.name == n).unwrap().clone();

    let main = by_name("refs/heads/main");
    assert_eq!(main.author, "Ann Author <ann@example.com>");
    assert_eq!(main.committer, "Cora Committer <cora@example.com>");
    let (sig, payload) = main.signature.clone().unwrap();
    assert!(sig.starts_with(b"-----BEGIN PGP SIGNATURE-----\n"));
    assert!(!payload.windows(6).any(|w| w == b"gpgsig"));
    assert!(payload.ends_with(b"signed one\n"));
    assert_eq!(main.ancestor, Some(true));
    assert_eq!(main.merge_base.as_deref(), Some(old.as_str()));

    // Objects of the range equal `git rev-list --objects`.
    let expected = w.git(
        &seed,
        &["rev-list", "--objects", "main", &format!("^{old}")],
    );
    let mut expected: Vec<(String, String)> = expected
        .lines()
        .map(|l| match l.split_once(' ') {
            Some((id, path)) => (id.to_string(), path.to_string()),
            None => (l.to_string(), String::new()),
        })
        .collect();
    expected.sort();
    let mut got: Vec<(String, String)> = main
        .listed
        .iter()
        .map(|(id, _, path)| (id.clone(), path.clone()))
        .collect();
    got.sort();
    assert_eq!(got, expected);
    for (id, kind, _) in &main.listed {
        let real = w.git(&seed, &["cat-file", "-t", id]);
        assert_eq!(kind, kind_name(&real), "kind of {id}");
    }

    // The push's objects are all in the quarantine listing, with kinds.
    for (id, kind, _) in &main.listed {
        let hit = main.new_objects.iter().find(|(i, _)| i == id);
        assert_eq!(hit.map(|(_, k)| k.as_str()), Some(kind.as_str()), "{id}");
    }
    assert!(main.new_objects.len() >= main.listed.len());

    // Only the real pointer, at its path.
    let blob = w.git(&seed, &["rev-parse", "main:big/model.bin"]);
    assert_eq!(
        main.lfs,
        vec![(
            "big/model.bin".to_string(),
            blob,
            "4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393".to_string(),
            12345
        )]
    );

    let tag = by_name("refs/tags/v1");
    assert_eq!(tag.tagger.as_deref(), Some("A <a@example.com>"));
    let (sig, payload) = tag.tag_signature.unwrap();
    assert!(sig.starts_with(b"-----BEGIN PGP SIGNATURE-----"));
    assert!(payload.starts_with(b"object "));

    // The quarantine is gone, the repository holds the objects.
    assert_eq!(w.leftovers(), Vec::<PathBuf>::new());
    w.fsck();

    // The same range through the repository.
    let new = repo.rev_parse("main").unwrap();
    let old_id = repo.rev_parse(&old).unwrap();
    let again: Vec<_> = repo
        .rev_list_objects(&[new], &[old_id])
        .unwrap()
        .map(|o| o.unwrap().id.to_hex())
        .collect();
    assert_eq!(again.len(), main.listed.len());
    let lfs: Vec<_> = repo
        .lfs_pointers(&[new], &[old_id])
        .unwrap()
        .map(|p| p.unwrap().size)
        .collect();
    assert_eq!(lfs, vec![12345]);
}

#[test]
fn quarantine_view_detects_a_force_push() {
    let w = World::new();
    let seed = w.seed();
    let repo = w.open();
    let old = w.git(&seed, &["rev-parse", "HEAD"]);
    let base = w.git(&seed, &["rev-parse", "HEAD~1"]);
    w.git(&seed, &["reset", "-q", "--hard", "HEAD~1"]);
    w.commit(&seed, "diverged", 100);
    let spy = Spy {
        repo: &repo,
        seen: Default::default(),
    };
    with_server(&repo, &spy, |url| {
        w.git(&seed, &["push", "-q", "-f", url, "main"]);
    });
    let seen = spy.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].ancestor, Some(false));
    assert_eq!(seen[0].merge_base.as_deref(), Some(base.as_str()));
    // the old tip is still the pushed history's ancestor-free side
    assert_ne!(old, base);
}
