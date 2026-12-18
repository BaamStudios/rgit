// SPDX-License-Identifier: MIT
//! `rgit::serve` against the `git` binary: fetches and pushes over a
//! loopback `git://` connection, the server side in this process on one
//! shared [`Repository`] handle; concurrency, cancellation, advertisement.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Barrier;
use std::sync::atomic::{AtomicBool, Ordering};

use rgit::serve::{self, AcceptAll, Protocol, ReceivePackOptions, UploadPackOptions};
use rgit::{Cancel, Error, OpenOptions, Repository};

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
    hooks: &dyn serve::ReceiveHooks,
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
fn with_server<T>(repo: &Repository, body: impl FnOnce(&str) -> T) -> T {
    with_hooked_server(repo, &AcceptAll, body)
}

/// [`with_server`] with the hooks of the pushes.
fn with_hooked_server<T>(
    repo: &Repository,
    hooks: &dyn serve::ReceiveHooks,
    body: impl FnOnce(&str) -> T,
) -> T {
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

#[test]
fn clones_in_every_protocol_version() {
    let w = World::new();
    w.seed();
    let repo = w.open();
    let head = w.git(&w.srv(), &["rev-parse", "main"]);
    with_server(&repo, |url| {
        for v in ["0", "1", "2"] {
            let dest = w.dir.path().join(format!("clone{v}"));
            w.git(
                w.dir.path(),
                &[
                    "-c",
                    &format!("protocol.version={v}"),
                    "clone",
                    "-q",
                    url,
                    dest.to_str().unwrap(),
                ],
            );
            assert_eq!(w.git(&dest, &["rev-parse", "HEAD"]), head);
            w.git(&dest, &["fsck", "--strict"]);
        }
    });
}

#[test]
fn push_updates_references_and_keeps_the_repository_sound() {
    let w = World::new();
    let seed = w.seed();
    let repo = w.open();
    let new = w.commit(&seed, "d", 100_000);
    with_server(&repo, |url| {
        w.git(&seed, &["push", "-q", url, "main", "main:refs/heads/copy"]);
    });
    assert_eq!(w.git(&w.srv(), &["rev-parse", "main"]), new);
    assert_eq!(w.git(&w.srv(), &["rev-parse", "copy"]), new);
    w.fsck();
    assert_eq!(w.leftovers(), Vec::<PathBuf>::new());
}

#[test]
fn advertisement_only() {
    let w = World::new();
    w.seed();
    let repo = w.open();
    let head = w.git(&w.srv(), &["rev-parse", "main"]);
    let cancel = Cancel::new();

    let mut o = UploadPackOptions::default();
    o.stateless_rpc = true;
    o.advertise_refs = true;
    let mut out = Vec::new();
    serve::upload_pack(&repo, &o, std::io::empty(), &mut out, &cancel).unwrap();
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains(&format!("{head} refs/heads/main")), "{text}");
    assert!(!text.contains("version 2"));

    o.protocol = Protocol::V2;
    let mut out = Vec::new();
    serve::upload_pack(&repo, &o, std::io::empty(), &mut out, &cancel).unwrap();
    let text = String::from_utf8_lossy(&out);
    assert!(text.starts_with("000eversion 2\n"), "{text}");
    assert!(text.contains("ls-refs") && text.contains("fetch"));

    let mut r = ReceivePackOptions::default();
    r.stateless_rpc = true;
    r.advertise_refs = true;
    let mut out = Vec::new();
    serve::receive_pack(&repo, &r, &AcceptAll, std::io::empty(), &mut out, &cancel).unwrap();
    let text = String::from_utf8_lossy(&out);
    assert!(text.contains(&format!("{head} refs/heads/main")), "{text}");
    assert!(text.contains("report-status"));

    r.protocol = Protocol::V1;
    let mut out = Vec::new();
    serve::receive_pack(&repo, &r, &AcceptAll, std::io::empty(), &mut out, &cancel).unwrap();
    assert!(String::from_utf8_lossy(&out).starts_with("000eversion 1\n"));
}

#[test]
fn protocol_from_git_protocol_value() {
    assert_eq!(Protocol::from_git_protocol(None), Protocol::V0);
    assert_eq!(Protocol::from_git_protocol(Some("")), Protocol::V0);
    assert_eq!(Protocol::from_git_protocol(Some("version=1")), Protocol::V1);
    assert_eq!(
        Protocol::from_git_protocol(Some("a=b:version=2:version=1")),
        Protocol::V2
    );
    assert_eq!(Protocol::from_git_protocol(Some("version=9")), Protocol::V0);
}

/// Clones while pushes to different references and to the same reference
/// run, all on one handle.
#[test]
fn many_fetches_and_pushes_on_one_handle() {
    const CLONERS: usize = 4;
    const PUSHERS: usize = 4;
    const RACERS: usize = 4;
    let w = World::new();
    let seed = w.seed();
    let repo = w.open();
    // The reference everyone races for starts at `main`.
    w.git(&w.srv(), &["update-ref", "refs/heads/race", "main"]);
    let base = w.git(&w.srv(), &["rev-parse", "main"]);

    // One work tree per pusher and racer, each with a commit of its own.
    let mut pushers = Vec::new();
    for i in 0..PUSHERS + RACERS {
        let dir = w.dir.path().join(format!("w{i}"));
        w.git(
            w.dir.path(),
            &["clone", "-q", seed.to_str().unwrap(), dir.to_str().unwrap()],
        );
        w.commit(&dir, &format!("work{i}"), 50_000);
        pushers.push(dir);
    }
    let barrier = Barrier::new(CLONERS + PUSHERS + RACERS);

    let results = with_server(&repo, |url| {
        std::thread::scope(|scope| {
            let mut clones = Vec::new();
            for i in 0..CLONERS {
                let (w, barrier) = (&w, &barrier);
                clones.push(scope.spawn(move || {
                    barrier.wait();
                    let dest = w.dir.path().join(format!("c{i}"));
                    let v = ["0", "2"][i % 2];
                    let o = w.run(
                        w.dir.path(),
                        &[
                            "-c",
                            &format!("protocol.version={v}"),
                            "clone",
                            "-q",
                            url,
                            dest.to_str().unwrap(),
                        ],
                    );
                    (
                        o.status.success(),
                        String::from_utf8_lossy(&o.stderr).into_owned(),
                        dest,
                    )
                }));
            }
            let mut pushes = Vec::new();
            for (i, dir) in pushers.iter().enumerate() {
                let (w, barrier) = (&w, &barrier);
                pushes.push(scope.spawn(move || {
                    barrier.wait();
                    let target = if i < PUSHERS {
                        format!("HEAD:refs/heads/p{i}")
                    } else {
                        "HEAD:refs/heads/race".to_string()
                    };
                    let o = w.run(dir, &["push", "-q", url, &target]);
                    (
                        o.status.success(),
                        String::from_utf8_lossy(&o.stderr).into_owned(),
                    )
                }));
            }
            (
                clones
                    .into_iter()
                    .map(|h| h.join().unwrap())
                    .collect::<Vec<_>>(),
                pushes
                    .into_iter()
                    .map(|h| h.join().unwrap())
                    .collect::<Vec<_>>(),
            )
        })
    });
    let (clones, pushes) = results;
    for (ok, err, dest) in &clones {
        assert!(ok, "clone failed: {err}");
        w.git(dest, &["fsck", "--strict"]);
    }
    for (i, (ok, err)) in pushes.iter().enumerate().take(PUSHERS) {
        assert!(ok, "push to p{i} failed: {err}");
        assert_eq!(
            w.git(&w.srv(), &["rev-parse", &format!("p{i}")]),
            w.git(&pushers[i], &["rev-parse", "HEAD"])
        );
    }
    let racers = &pushes[PUSHERS..];
    let winners: Vec<usize> = racers
        .iter()
        .enumerate()
        .filter(|(_, (ok, _))| *ok)
        .map(|(i, _)| i)
        .collect();
    assert_eq!(winners.len(), 1, "exactly one winner: {racers:?}");
    for (i, (ok, err)) in racers.iter().enumerate() {
        if !ok {
            assert!(
                err.contains("rejected") || err.contains("failed to push"),
                "racer {i} was not rejected cleanly: {err}"
            );
        }
    }
    let race = w.git(&w.srv(), &["rev-parse", "race"]);
    assert_eq!(
        race,
        w.git(&pushers[PUSHERS + winners[0]], &["rev-parse", "HEAD"])
    );
    assert_ne!(race, base);
    w.fsck();
    assert_eq!(w.leftovers(), Vec::<PathBuf>::new());
}

/// pkt-line of `text`.
fn pkt(text: &str) -> Vec<u8> {
    format!("{:04x}{text}", text.len() + 4).into_bytes()
}

/// A reader that cancels the token once `after` bytes were read.
struct CancelAfter<R> {
    inner: R,
    seen: usize,
    after: usize,
    cancel: Cancel,
}

impl<R: Read> Read for CancelAfter<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.seen += n;
        if self.seen > self.after {
            self.cancel.cancel();
        }
        Ok(n)
    }
}

#[test]
fn cancelled_push_leaves_nothing_behind() {
    let w = World::new();
    let seed = w.seed();
    let repo = w.open();
    let old = w.git(&seed, &["rev-parse", "HEAD"]);
    let new = w.commit(&seed, "big", 6_000_000);
    // The pack of the push.
    let mut pack = Command::new("git")
        .current_dir(&seed)
        .args(["pack-objects", "--revs", "--stdout", "-q"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    pack.stdin
        .take()
        .unwrap()
        .write_all(format!("{new}\n^{old}\n").as_bytes())
        .unwrap();
    let mut data = Vec::new();
    pack.stdout.take().unwrap().read_to_end(&mut data).unwrap();
    pack.wait().unwrap();
    assert!(data.len() > 1_000_000);

    let mut request = pkt(&format!(
        "{old} {new} refs/heads/main\0 report-status side-band-64k\n"
    ));
    request.extend_from_slice(b"0000");
    let head = request.len();
    request.extend_from_slice(&data);

    let before = w.object_files();
    let cancel = Cancel::new();
    let input = CancelAfter {
        inner: std::io::Cursor::new(request),
        seen: 0,
        after: head + 500_000,
        cancel: cancel.clone(),
    };
    let mut out = Vec::new();
    let r = serve::receive_pack(
        &repo,
        &ReceivePackOptions::default(),
        &AcceptAll,
        input,
        &mut out,
        &cancel,
    );
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert_eq!(w.object_files(), before);
    assert_eq!(w.git(&w.srv(), &["rev-parse", "main"]), old);
    assert_eq!(w.leftovers(), Vec::<PathBuf>::new());
    w.fsck();
}

/// A writer that cancels the token once `after` bytes were written.
struct CancelWriter {
    seen: usize,
    after: usize,
    cancel: Cancel,
}

impl Write for CancelWriter {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.seen += buf.len();
        if self.seen > self.after {
            self.cancel.cancel();
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[test]
fn cancelled_fetch_stops_the_pack() {
    let w = World::new();
    let seed = w.seed();
    w.commit(&seed, "big", 20_000_000);
    w.git(&seed, &["push", "-q", w.srv().to_str().unwrap(), "main"]);
    let repo = w.open();
    let tip = w.git(&w.srv(), &["rev-parse", "main"]);
    let before = w.object_files();

    let mut request = pkt(&format!("want {tip} side-band-64k ofs-delta\n"));
    request.extend_from_slice(b"0000");
    request.extend_from_slice(&pkt("done\n"));

    let cancel = Cancel::new();
    let out = CancelWriter {
        seen: 0,
        after: 200_000,
        cancel: cancel.clone(),
    };
    let mut o = UploadPackOptions::default();
    o.stateless_rpc = true;
    let r = serve::upload_pack(&repo, &o, request.as_slice(), out, &cancel);
    assert!(matches!(r, Err(Error::Cancelled)), "{r:?}");
    assert_eq!(w.object_files(), before);
    assert_eq!(w.leftovers(), Vec::<PathBuf>::new());

    // A token cancelled before the call stops it at once.
    let cancel = Cancel::new();
    cancel.cancel();
    let r = serve::upload_pack(&repo, &o, request.as_slice(), Vec::new(), &cancel);
    assert!(matches!(r, Err(Error::Cancelled)));
    // The handle is still good.
    let mut out = Vec::new();
    serve::upload_pack(&repo, &o, request.as_slice(), &mut out, &Cancel::new()).unwrap();
    assert!(out.len() > 1_000_000);
}

/// An AGit-style hook: `refs/for/main` becomes `refs/pull/1/head`,
/// `refs/for/reject` is refused, `refs/for/direct` falls through.
struct Agit {
    /// Per command: name, push options, whether the new commit was readable.
    seen: std::sync::Mutex<Vec<(String, Vec<String>, bool)>>,
}

impl serve::ReceiveHooks for Agit {
    fn has_proc_receive(&self) -> bool {
        true
    }

    fn proc_receive(
        &self,
        ctx: &serve::HookContext<'_>,
        commands: &[serve::HookUpdate],
    ) -> Vec<serve::ProcReceiveOutcome> {
        use serve::{ProcReceiveOk, ProcReceiveOutcome as O};
        commands
            .iter()
            .map(|c| {
                self.seen.lock().unwrap().push((
                    c.name.clone(),
                    ctx.push_options.to_vec(),
                    ctx.objects.contains(&c.new),
                ));
                match c.name.as_str() {
                    "refs/for/main" => O::Ok(
                        ProcReceiveOk::new()
                            .refname("refs/pull/1/head")
                            .old(c.old)
                            .new_oid(c.new),
                    ),
                    "refs/for/reject" => O::Ng("not today".into()),
                    _ => O::FallThrough,
                }
            })
            .collect()
    }
}

/// The program version of the same hook, for real `git receive-pack`.
#[cfg(unix)]
const AGIT_SCRIPT: &str = r#"#!/bin/sh
rd() { while :; do l=$(head -c4); [ "$l" = 0000 ] && break; n=$((0x$l - 4)); head -c $n >/dev/null; done; }
p() { printf '%04x%s\n' $((${#1} + 5)) "$1"; }
rd
printf '001bversion=1\000push-options\n0000'
rd
rd
p 'ok refs/for/main'
p 'option refname refs/pull/1/head'
p 'ng refs/for/reject not today'
p 'ok refs/for/direct'
p 'option fall-through'
printf '0000'
"#;

/// What the client printed, without what differs by transport.
fn push_report(out: &Output, url: &str) -> String {
    String::from_utf8_lossy(&out.stderr)
        .replace(url, "URL")
        .lines()
        .filter(|l| !l.contains("rgit") && !l.starts_with("hint"))
        .collect::<Vec<_>>()
        .join("\n")
}

#[test]
fn proc_receive_callback_matches_a_hook_program() {
    let w = World::new();
    let seed = w.seed();
    let refs = [
        "HEAD:refs/for/main",
        "HEAD:refs/for/reject",
        "HEAD:refs/for/direct",
    ];
    let new = w.commit(&seed, "d", 100);
    let setup = |path: &Path| {
        w.git(path, &["config", "receive.procReceiveRefs", "refs/for"]);
        w.git(path, &["config", "receive.advertisePushOptions", "true"]);
    };
    setup(&w.srv());
    let repo = w.open();
    let hooks = Agit {
        seen: Default::default(),
    };
    let ours = with_hooked_server(&repo, &hooks, |url| {
        let mut args = vec!["push", url, "-o", "ticket=7"];
        args.extend(refs);
        push_report(&w.run(&seed, &args), url)
    });
    assert!(ours.contains("refs/for/reject"), "{ours}");
    assert!(ours.contains("not today"), "{ours}");
    let seen = hooks.seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 3);
    for (_, options, readable) in &seen {
        assert_eq!(options, &vec!["ticket=7".to_string()]);
        assert!(readable);
    }
    // The fall-through command was applied directly; the others were not.
    assert_eq!(w.git(&w.srv(), &["rev-parse", "refs/for/direct"]), new);
    assert!(
        !w.run(&w.srv(), &["rev-parse", "-q", "--verify", "refs/for/main"])
            .status
            .success()
    );
    assert!(
        !w.run(
            &w.srv(),
            &["rev-parse", "-q", "--verify", "refs/for/reject"]
        )
        .status
        .success()
    );
    w.fsck();
    assert_eq!(w.leftovers(), Vec::<PathBuf>::new());

    // The same with git's own receive-pack and a hook program.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let real = w.dir.path().join("real.git");
        w.git(
            w.dir.path(),
            &[
                "clone",
                "-q",
                "--bare",
                w.srv().to_str().unwrap(),
                "real.git",
            ],
        );
        w.git(&real, &["update-ref", "-d", "refs/for/direct"]);
        setup(&real);
        let hook = real.join("hooks/proc-receive");
        std::fs::write(&hook, AGIT_SCRIPT).unwrap();
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        let url = real.to_str().unwrap().to_string();
        let mut args = vec!["push", url.as_str(), "-o", "ticket=7"];
        args.extend(refs);
        let theirs = push_report(&w.run(&seed, &args), &url);
        assert_eq!(ours, theirs);
    }
}

/// `(total, reused)` of the `Total <n> (delta <d>), reused <r> (delta
/// <rd>)[, pack-reused <p> (from <k>)]` line in band 2 of a side-band
/// response, objects copied from a pack one by one (`reused`) or as a
/// whole stretch of it (`pack-reused`) counted together; and the line.
fn total_line(out: &[u8]) -> (u64, u64, String) {
    let text = String::from_utf8_lossy(out);
    let at = text.find("Total ").expect("a Total line");
    let end = text[at..].find('\n').map_or(text.len(), |e| at + e);
    let line = text[at..end].to_string();
    let n: Vec<u64> = line
        .split(|c: char| !c.is_ascii_digit())
        .filter(|s| !s.is_empty())
        .map(|s| s.parse().unwrap())
        .collect();
    (n[0], n[2] + n.get(4).copied().unwrap_or(0), line)
}

/// A v2 `fetch` of `want` with `have`.
fn fetch_request(want: &str, have: Option<&str>) -> Vec<u8> {
    let mut request = pkt("command=fetch\n");
    request.extend_from_slice(b"0001");
    request.extend_from_slice(&pkt("ofs-delta\n"));
    request.extend_from_slice(&pkt(&format!("want {want}\n")));
    if let Some(have) = have {
        request.extend_from_slice(&pkt(&format!("have {have}\n")));
    }
    request.extend_from_slice(&pkt("done\n"));
    request.extend_from_slice(b"0000");
    request
}

#[test]
fn fetch_reuses_packed_objects() {
    let w = World::new();
    let seed = w.dir.path().join("seed");
    // Versions of one file: deltas against each other.
    let mut text = String::new();
    for n in 0..40 {
        for line in 0..50 {
            text.push_str(&format!("line {line} of version {n}\n"));
        }
        std::fs::write(seed.join("file"), &text).unwrap();
        w.git(&seed, &["add", "-A"]);
        w.git(&seed, &["commit", "-q", "-m", &format!("v{n}")]);
    }
    w.git(&seed, &["push", "-q", w.srv().to_str().unwrap(), "main"]);
    w.git(&w.srv(), &["repack", "-adq"]);
    let tip = w.git(&w.srv(), &["rev-parse", "main"]);
    let count: u64 = w
        .git(&w.srv(), &["rev-list", "--objects", "--all"])
        .lines()
        .count() as u64;
    let repo = w.open();
    let mut o = UploadPackOptions::default();
    o.protocol = Protocol::V2;
    o.stateless_rpc = true;
    let fetch = |have: Option<&str>| {
        let mut out = Vec::new();
        let request = fetch_request(&tip, have);
        serve::upload_pack(&repo, &o, request.as_slice(), &mut out, &Cancel::new()).unwrap();
        total_line(&out)
    };

    let (total, reused, line) = fetch(None);
    assert_eq!((total, reused), (count, count), "{line}");

    // An incremental fetch as well.
    let have = w.git(&w.srv(), &["rev-parse", "main~20"]);
    let count = w
        .git(
            &w.srv(),
            &["rev-list", "--objects", "main", &format!("^{have}")],
        )
        .lines()
        .count() as u64;
    let (total, reused, line) = fetch(Some(&have));
    assert_eq!((total, reused), (count, count), "{line}");
}
