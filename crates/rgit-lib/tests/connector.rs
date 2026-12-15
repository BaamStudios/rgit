// SPDX-License-Identifier: MIT
//! A host-supplied connector (rgit-cove #268): fetch, clone, push and
//! ls-remote over `ssh://` and scp-like URLs without an `ssh` child
//! process. The connector runs the in-process server of `rgit::serve` on
//! a thread, connected through an in-memory pipe.

use std::io::{self, Read, Write};
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender, channel};
use std::sync::{Arc, Mutex};

use rgit::serve::{self, AcceptAll, Protocol, ReceivePackOptions, UploadPackOptions};
use rgit::{
    Cancel, CloneOptions, ConnectRequest, Connector, Error, FetchOptions, FetchStatus,
    LsRemoteOptions, OpenOptions, PushOptions, PushStatus, RemoteService, Repository, Streams,
};

/// The reading end of an in-memory pipe; end of file once the writer is
/// dropped.
struct PipeReader {
    rx: Receiver<Vec<u8>>,
    buf: Vec<u8>,
    pos: usize,
}

/// The writing end of an in-memory pipe; writing fails once the reader is
/// dropped.
struct PipeWriter {
    tx: Sender<Vec<u8>>,
}

fn pipe() -> (PipeReader, PipeWriter) {
    let (tx, rx) = channel();
    (
        PipeReader {
            rx,
            buf: Vec::new(),
            pos: 0,
        },
        PipeWriter { tx },
    )
}

impl Read for PipeReader {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        while self.pos == self.buf.len() {
            match self.rx.recv() {
                Ok(chunk) => {
                    self.buf = chunk;
                    self.pos = 0;
                }
                Err(_) => return Ok(0),
            }
        }
        let n = out.len().min(self.buf.len() - self.pos);
        out[..n].copy_from_slice(&self.buf[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

impl Write for PipeWriter {
    fn write(&mut self, data: &[u8]) -> io::Result<usize> {
        self.tx
            .send(data.to_vec())
            .map_err(|_| io::ErrorKind::BrokenPipe)?;
        Ok(data.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// The server side: the repositories below `root` are served by
/// `rgit::serve` on a thread per connection.
struct InProcessServer {
    root: PathBuf,
    requests: Mutex<Vec<ConnectRequest>>,
}

impl Connector for InProcessServer {
    fn connect(&self, request: &ConnectRequest) -> io::Result<Streams> {
        self.requests.lock().unwrap().push(request.clone());
        let path = self.root.join(request.path.trim_start_matches('/'));
        let repo = OpenOptions::isolated()
            .open(&path)
            .map_err(io::Error::other)?;
        let protocol = Protocol::from_git_protocol(request.git_protocol.as_deref());
        let service = request.service;
        let (client_in, server_out) = pipe();
        let (server_in, client_out) = pipe();
        std::thread::spawn(move || {
            let cancel = Cancel::new();
            // The client hanging up early ends the call with an error that
            // is of no interest here.
            let _ = match service {
                RemoteService::UploadPack => {
                    let mut options = UploadPackOptions::default();
                    options.protocol = protocol;
                    serve::upload_pack(&repo, &options, server_in, server_out, &cancel)
                }
                _ => {
                    let mut options = ReceivePackOptions::default();
                    options.protocol = protocol;
                    serve::receive_pack(&repo, &options, &AcceptAll, server_in, server_out, &cancel)
                }
            };
        });
        Ok(Streams::new(client_in, client_out))
    }
}

impl InProcessServer {
    fn requests(&self) -> Vec<ConnectRequest> {
        self.requests.lock().unwrap().clone()
    }
}

struct World {
    dir: tempfile::TempDir,
    server: Arc<InProcessServer>,
}

impl World {
    /// `srv/repo.git` (bare) with three commits on `main`, served below
    /// `srv`.
    fn new() -> World {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("home")).unwrap();
        let root = dir.path().join("srv");
        std::fs::create_dir_all(&root).unwrap();
        let w = World {
            server: Arc::new(InProcessServer {
                root,
                requests: Mutex::new(Vec::new()),
            }),
            dir,
        };
        w.git(
            w.dir.path(),
            &["init", "-q", "--bare", "-b", "main", "srv/repo.git"],
        );
        w.git(w.dir.path(), &["init", "-q", "-b", "main", "seed"]);
        let seed = w.dir.path().join("seed");
        for n in ["a", "b", "c"] {
            w.commit(&seed, n);
        }
        w.git(
            &seed,
            &["push", "-q", w.repo_path().to_str().unwrap(), "main"],
        );
        w
    }

    fn repo_path(&self) -> PathBuf {
        self.server.root.join("repo.git")
    }

    fn connector(&self) -> Arc<dyn Connector> {
        self.server.clone()
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let out = Command::new("git")
            .current_dir(cwd)
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", self.dir.path().join("home"))
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_AUTHOR_NAME", "A")
            .env("GIT_AUTHOR_EMAIL", "a@example.com")
            .env("GIT_COMMITTER_NAME", "A")
            .env("GIT_COMMITTER_EMAIL", "a@example.com")
            .args(args)
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "git {args:?}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn commit(&self, repo: &Path, name: &str) -> String {
        std::fs::write(repo.join(name), format!("{name}\n")).unwrap();
        self.git(repo, &["add", "-A"]);
        self.git(repo, &["commit", "-q", "-m", name]);
        self.git(repo, &["rev-parse", "HEAD"])
    }

    /// Handle options: protocol version `v`, no `ssh` anywhere.
    fn open(&self, v: &str) -> OpenOptions {
        OpenOptions::isolated().config_override("protocol.version", Some(v))
    }

    fn clone_to(&self, url: &str, name: &str, v: &str) -> rgit::Result<Repository> {
        Repository::clone(
            url,
            self.dir.path().join(name),
            CloneOptions::new()
                .open_options(self.open(v))
                .connector(self.connector()),
        )
    }
}

fn server_head(w: &World) -> String {
    w.git(&w.repo_path(), &["rev-parse", "main"])
}

#[test]
fn clone_over_ssh_url_in_both_protocol_versions() {
    let w = World::new();
    let head = server_head(&w);
    for (v, expected) in [("0", None), ("2", Some("version=2"))] {
        let before = w.server.requests().len();
        let url = "ssh://git@example.com:2222/repo.git";
        let repo = w.clone_to(url, &format!("clone{v}"), v).unwrap();
        assert_eq!(repo.rev_parse("HEAD").unwrap().to_string(), head);
        w.git(repo.work_dir().unwrap(), &["fsck", "--strict"]);
        let requests = w.server.requests();
        let r = &requests[before];
        assert_eq!(r.host, "example.com");
        assert_eq!(r.user.as_deref(), Some("git"));
        assert_eq!(r.port, Some(2222));
        assert_eq!(r.path, "/repo.git");
        assert_eq!(r.service, RemoteService::UploadPack);
        assert_eq!(r.program, "git-upload-pack");
        assert_eq!(r.protocol_version.to_string(), v);
        assert_eq!(r.git_protocol.as_deref(), expected);
        assert_eq!(r.remote_command(), "git-upload-pack '/repo.git'");
    }
}

#[test]
fn clone_over_scp_like_urls() {
    let w = World::new();
    let head = server_head(&w);
    for (url, user, host) in [
        ("example.com:repo.git", None, "example.com"),
        ("me@example.com:repo.git", Some("me"), "example.com"),
        ("[me@::1]:repo.git", Some("me"), "::1"),
    ] {
        let before = w.server.requests().len();
        let name = format!("scp-{}", w.server.requests().len());
        let repo = w.clone_to(url, &name, "2").unwrap();
        assert_eq!(repo.rev_parse("HEAD").unwrap().to_string(), head);
        let requests = w.server.requests();
        let r = &requests[before];
        assert_eq!(r.host, host, "{url}");
        assert_eq!(r.user.as_deref(), user, "{url}");
        assert_eq!(r.port, None);
        assert_eq!(r.path, "repo.git");
        assert_eq!(r.git_protocol.as_deref(), Some("version=2"));
    }
}

#[test]
fn incremental_fetch() {
    let w = World::new();
    for (v, url) in [("0", "ssh://host/repo.git"), ("2", "host:repo.git")] {
        let repo = w.clone_to(url, &format!("c{v}"), v).unwrap();
        let seed = w.dir.path().join("seed");
        let new = w.commit(&seed, &format!("more{v}"));
        w.git(
            &seed,
            &["push", "-q", w.repo_path().to_str().unwrap(), "main"],
        );
        let outcome = repo
            .fetch("origin", FetchOptions::new().connector(w.connector()))
            .unwrap();
        assert_eq!(outcome.updates.len(), 1);
        assert_eq!(outcome.updates[0].new.to_string(), new);
        assert_eq!(
            repo.rev_parse("refs/remotes/origin/main")
                .unwrap()
                .to_string(),
            new
        );
        // Nothing new: still works and finds nothing.
        let again = repo
            .fetch("origin", FetchOptions::new().connector(w.connector()))
            .unwrap();
        assert!(
            again
                .updates
                .iter()
                .all(|u| u.status == FetchStatus::UpToDate)
        );
        w.git(repo.work_dir().unwrap(), &["fsck", "--strict"]);
    }
}

#[test]
fn push_over_ssh_url_and_scp_like_url() {
    let w = World::new();
    for (n, url) in ["ssh://me@host:22/repo.git", "me@host:repo.git"]
        .into_iter()
        .enumerate()
    {
        let repo = w.clone_to(url, &format!("p{n}"), "0").unwrap();
        let dir = repo.work_dir().unwrap().to_path_buf();
        let new = w.commit(&dir, &format!("pushed{n}"));
        let before = w.server.requests().len();
        let outcome = repo
            .push(
                "origin",
                PushOptions::new()
                    .refspec("refs/heads/main")
                    .connector(w.connector()),
            )
            .unwrap();
        assert!(!outcome.has_rejections(), "{outcome:?}");
        assert_eq!(outcome.updates[0].status, PushStatus::Ok);
        assert_eq!(server_head(&w), new);
        let requests = w.server.requests();
        let r = &requests[before];
        assert_eq!(r.service, RemoteService::ReceivePack);
        assert_eq!(r.program, "git-receive-pack");
        assert_eq!(r.user.as_deref(), Some("me"));
        assert_eq!(r.host, "host");
        assert_eq!(r.port, if n == 0 { Some(22) } else { None });
        assert_eq!(r.git_protocol, None);
        w.git(&w.repo_path(), &["fsck", "--strict", "--no-dangling"]);
    }
}

#[test]
fn ls_remote_over_connector() {
    let w = World::new();
    let head = server_head(&w);
    for v in ["0", "2"] {
        let repo = w
            .clone_to("ssh://host/repo.git", &format!("l{v}"), v)
            .unwrap();
        let refs = repo
            .ls_remote(
                "ssh://host/repo.git",
                LsRemoteOptions::new().connector(w.connector()),
            )
            .unwrap();
        let main = refs.iter().find(|r| r.name == "refs/heads/main").unwrap();
        assert_eq!(main.id.to_string(), head);
    }
}

#[test]
fn a_connector_error_is_a_network_error() {
    let w = World::new();
    let repo = w.clone_to("ssh://host/repo.git", "e", "0").unwrap();
    let broken: Arc<dyn Connector> = Arc::new(|_: &ConnectRequest| -> io::Result<Streams> {
        Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "tunnel down",
        ))
    });
    let is_connector_error = |e: &Error| match e {
        Error::Network { message } => message.contains("tunnel down") && message.contains("host"),
        _ => false,
    };
    let e = repo
        .fetch("origin", FetchOptions::new().connector(broken.clone()))
        .unwrap_err();
    assert!(is_connector_error(&e), "{e:?}");
    let e = repo
        .push(
            "origin",
            PushOptions::new()
                .refspec("refs/heads/main")
                .connector(broken.clone()),
        )
        .unwrap_err();
    assert!(is_connector_error(&e), "{e:?}");
    let e = repo
        .ls_remote("origin", LsRemoteOptions::new().connector(broken.clone()))
        .unwrap_err();
    assert!(
        matches!(e, Error::Transfer { .. } | Error::Network { .. }),
        "{e:?}"
    );
    assert!(e.to_string().contains("tunnel down"), "{e}");
    let e = Repository::clone(
        "host:repo.git",
        w.dir.path().join("never"),
        CloneOptions::new()
            .open_options(w.open("2"))
            .connector(broken),
    )
    .unwrap_err();
    assert!(is_connector_error(&e), "{e:?}");
}

#[test]
fn a_server_that_hangs_up_is_a_network_error() {
    let w = World::new();
    let hangup: Arc<dyn Connector> = Arc::new(|_: &ConnectRequest| -> io::Result<Streams> {
        let (r, _) = pipe();
        let (_, wr) = pipe();
        Ok(Streams::new(r, wr))
    });
    let e = Repository::clone(
        "host:repo.git",
        w.dir.path().join("hung"),
        CloneOptions::new()
            .open_options(w.open("0"))
            .connector(hangup),
    )
    .unwrap_err();
    assert!(
        matches!(e, Error::Network { .. } | Error::Transfer { .. }),
        "{e:?}"
    );
}

#[test]
fn other_transports_do_not_use_the_connector() {
    let w = World::new();
    let head = server_head(&w);
    let url = format!("file://{}", w.repo_path().display());
    let repo = Repository::clone(
        &url,
        w.dir.path().join("file-clone"),
        CloneOptions::new()
            .open_options(
                OpenOptions::isolated()
                    .env_var("PATH", std::env::var_os("PATH").unwrap_or_default())
                    .config_override("protocol.file.allow", Some("always")),
            )
            .connector(w.connector()),
    )
    .unwrap();
    assert_eq!(repo.rev_parse("HEAD").unwrap().to_string(), head);
    assert!(w.server.requests().is_empty());
    // And without a connector at all.
    let repo = Repository::clone(
        &url,
        w.dir.path().join("file-clone2"),
        CloneOptions::new().open_options(
            OpenOptions::isolated()
                .env_var("PATH", std::env::var_os("PATH").unwrap_or_default())
                .config_override("protocol.file.allow", Some("always")),
        ),
    )
    .unwrap();
    let outcome = repo.fetch("origin", FetchOptions::new()).unwrap();
    assert!(
        outcome
            .updates
            .iter()
            .all(|u| u.status == FetchStatus::UpToDate)
    );
}

#[test]
fn the_connector_is_cancellable_through_the_options() {
    let w = World::new();
    let cancel = Cancel::new();
    cancel.cancel();
    let e = Repository::clone(
        "host:repo.git",
        w.dir.path().join("cancelled"),
        CloneOptions::new()
            .open_options(w.open("2"))
            .connector(w.connector())
            .cancel(cancel),
    )
    .unwrap_err();
    assert!(matches!(e, Error::Cancelled), "{e:?}");
}

/// A TCP listener that counts the connections and drops them.
fn counting_listener() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            seen.fetch_add(1, Ordering::SeqCst);
            drop(stream);
        }
    });
    (addr.to_string(), count)
}

#[test]
fn http_proxy_option_replaces_the_environment() {
    let (env_proxy, env_hits) = counting_listener();
    let (opt_proxy, opt_hits) = counting_listener();
    let dir = tempfile::tempdir().unwrap();
    let open = |name: &str| {
        let path = dir.path().join(name);
        Repository::init(&path, rgit::InitOptions::new()).unwrap();
        let repo = OpenOptions::isolated()
            .env_var("http_proxy", format!("http://{env_proxy}"))
            .env_var("https_proxy", format!("http://{env_proxy}"))
            .env_var("all_proxy", format!("http://{env_proxy}"))
            .open(&path)
            .unwrap();
        repo.add_remote("origin", "http://no-such-host.invalid/x.git")
            .unwrap();
        repo
    };
    // The environment of the handle is used without the option.
    let repo = open("a");
    let _ = repo.fetch("origin", FetchOptions::new()).unwrap_err();
    assert!(env_hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(opt_hits.load(Ordering::SeqCst), 0);
    // The option wins over it.
    let before = env_hits.load(Ordering::SeqCst);
    let e = repo
        .fetch(
            "origin",
            FetchOptions::new().http_proxy(format!("http://{opt_proxy}")),
        )
        .unwrap_err();
    assert!(
        matches!(e, Error::Network { .. } | Error::Transfer { .. }),
        "{e:?}"
    );
    assert!(opt_hits.load(Ordering::SeqCst) >= 1);
    assert_eq!(env_hits.load(Ordering::SeqCst), before);
    // An empty proxy: none at all, the host itself is tried.
    let opt_before = opt_hits.load(Ordering::SeqCst);
    let e = repo
        .fetch("origin", FetchOptions::new().http_proxy(""))
        .unwrap_err();
    assert!(e.to_string().contains("no-such-host"), "{e}");
    assert_eq!(env_hits.load(Ordering::SeqCst), before);
    assert_eq!(opt_hits.load(Ordering::SeqCst), opt_before);
}

#[test]
fn tls_roots_option_replaces_the_environment() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            drop(stream);
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("r");
    Repository::init(&path, rgit::InitOptions::new()).unwrap();
    let repo = OpenOptions::isolated()
        .env_var("GIT_SSL_CAINFO", "/nonexistent/from-env.pem")
        .open(&path)
        .unwrap();
    repo.add_remote("origin", &format!("https://127.0.0.1:{port}/x.git"))
        .unwrap();
    let e = repo.fetch("origin", FetchOptions::new()).unwrap_err();
    assert!(e.to_string().contains("from-env.pem"), "{e}");
    let e = repo
        .fetch(
            "origin",
            FetchOptions::new().tls_roots("/nonexistent/from-option.pem"),
        )
        .unwrap_err();
    assert!(e.to_string().contains("from-option.pem"), "{e}");
    assert!(!e.to_string().contains("from-env.pem"), "{e}");
}

#[test]
fn public_types_are_send() {
    fn send<T: Send>() {}
    fn send_sync<T: Send + Sync>() {}
    send::<Streams>();
    send::<ConnectRequest>();
    send_sync::<ConnectRequest>();
    send::<Arc<dyn Connector>>();
    send::<FetchOptions>();
    send::<PushOptions>();
    send::<CloneOptions>();
    send::<LsRemoteOptions>();
    send::<rgit::PullOptions>();
}
