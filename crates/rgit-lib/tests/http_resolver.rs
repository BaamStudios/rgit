// SPDX-License-Identifier: MIT
//! A host-supplied resolver for HTTP(S) connections (#994): every
//! connection, redirects included, goes to the addresses the caller
//! returns for the host of the URL.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::Path;
use std::process::Command;
use std::sync::{Arc, Mutex};

use rgit::serve::{self, Protocol, UploadPackOptions};
use rgit::{Cancel, CloneOptions, FetchOptions, OpenOptions, Repository, Resolver};

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .args(args)
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@example.com")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@example.com")
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}: {out:?}");
}

/// A bare repository with one commit on `main`.
fn bare_repo(root: &Path) -> std::path::PathBuf {
    let work = root.join("work");
    std::fs::create_dir_all(&work).unwrap();
    git(&work, &["init", "-q", "-b", "main"]);
    std::fs::write(work.join("f"), "one\n").unwrap();
    git(&work, &["add", "f"]);
    git(&work, &["commit", "-q", "-m", "one"]);
    let bare = root.join("served.git");
    git(
        root,
        &["clone", "-q", "--bare", "work", bare.to_str().unwrap()],
    );
    bare
}

fn handle(mut stream: TcpStream, repo: &Repository, port: u16) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    reader.read_line(&mut line).unwrap();
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_owned();
    let target = parts.next().unwrap_or("").to_owned();
    let mut length = 0usize;
    let mut protocol = None;
    loop {
        let mut h = String::new();
        reader.read_line(&mut h).unwrap();
        let h = h.trim_end();
        if h.is_empty() {
            break;
        }
        let lower = h.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            length = v.trim().parse().unwrap();
        }
        if let Some(v) = h.strip_prefix("Git-Protocol:") {
            protocol = Some(v.trim().to_owned());
        }
    }
    let mut body = vec![0u8; length];
    reader.read_exact(&mut body).unwrap();
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let mut options = UploadPackOptions::default();
    options.protocol = Protocol::from_git_protocol(protocol.as_deref());
    options.stateless_rpc = true;
    let mut out = Vec::new();
    let (status, ctype) = if let Some(rest) = path.strip_prefix("/redirect/") {
        let location = format!("http://cove-other.invalid:{port}/repo.git/{rest}?{query}");
        write!(
            stream,
            "HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        return;
    } else if method == "GET" && path.ends_with("/info/refs") {
        options.advertise_refs = true;
        if options.protocol == Protocol::V0 {
            out.extend_from_slice(b"001e# service=git-upload-pack\n0000");
        }
        serve::upload_pack(repo, &options, &b""[..], &mut out, &Cancel::new()).unwrap();
        ("200 OK", "application/x-git-upload-pack-advertisement")
    } else if method == "POST" && path.ends_with("/git-upload-pack") {
        serve::upload_pack(repo, &options, &body[..], &mut out, &Cancel::new()).unwrap();
        ("200 OK", "application/x-git-upload-pack-result")
    } else {
        ("404 Not Found", "text/plain")
    };
    write!(
        stream,
        "HTTP/1.1 {status}\r\nContent-Type: {ctype}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        out.len()
    )
    .unwrap();
    stream.write_all(&out).unwrap();
}

/// Serve `bare` on 127.0.0.1; returns the port.
fn serve_http(bare: &Path) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let repo = Arc::new(Repository::open(bare).unwrap());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(stream) = stream else { break };
            let repo = Arc::clone(&repo);
            std::thread::spawn(move || handle(stream, &repo, port));
        }
    });
    port
}

/// A resolver that maps every `*.invalid` name to the local server and
/// records what it was asked for.
fn pinning(port: u16, seen: Arc<Mutex<Vec<String>>>) -> Resolver {
    Resolver::new(move |host, p| {
        seen.lock().unwrap().push(format!("{host}:{p}"));
        if host.ends_with(".invalid") {
            Ok(vec![SocketAddr::from(([127, 0, 0, 1], port))])
        } else {
            Err(std::io::Error::other("not allowed"))
        }
    })
}

fn open() -> OpenOptions {
    OpenOptions::isolated()
}

#[test]
fn clone_and_fetch_use_the_resolver() {
    let dir = tempfile::tempdir().unwrap();
    let port = serve_http(&bare_repo(dir.path()));
    let url = format!("http://cove-test.invalid:{port}/repo.git");
    let seen = Arc::new(Mutex::new(Vec::new()));

    let repo = Repository::clone(
        &url,
        dir.path().join("clone"),
        CloneOptions::new()
            .open_options(open())
            .resolver(pinning(port, seen.clone())),
    )
    .unwrap();
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .all(|h| h == &format!("cove-test.invalid:{port}"))
    );
    assert!(dir.path().join("clone/f").exists(), "{:?}", repo.head());

    let before = seen.lock().unwrap().len();
    repo.fetch(
        "origin",
        FetchOptions::new().resolver(pinning(port, seen.clone())),
    )
    .unwrap();
    assert!(seen.lock().unwrap().len() > before);
}

#[test]
fn without_the_resolver_the_name_does_not_resolve() {
    let dir = tempfile::tempdir().unwrap();
    let port = serve_http(&bare_repo(dir.path()));
    let url = format!("http://cove-test.invalid:{port}/repo.git");
    let e = Repository::clone(
        &url,
        dir.path().join("clone"),
        CloneOptions::new().open_options(open()),
    )
    .unwrap_err();
    assert!(e.to_string().contains("cove-test.invalid"), "{e}");
}

#[test]
fn a_refusing_resolver_stops_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let port = serve_http(&bare_repo(dir.path()));
    let url = format!("http://127.0.0.1:{port}/repo.git");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let e = Repository::clone(
        &url,
        dir.path().join("clone"),
        CloneOptions::new()
            .open_options(open())
            .resolver(pinning(port, seen.clone())),
    )
    .unwrap_err();
    assert!(e.to_string().contains("127.0.0.1"), "{e}");
    assert_eq!(
        seen.lock().unwrap().as_slice(),
        [format!("127.0.0.1:{port}")]
    );
}

#[test]
fn a_redirect_target_goes_through_the_resolver() {
    let dir = tempfile::tempdir().unwrap();
    let port = serve_http(&bare_repo(dir.path()));
    let url = format!("http://cove-test.invalid:{port}/redirect/");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let repo = Repository::clone(
        &url,
        dir.path().join("clone"),
        CloneOptions::new()
            .open_options(open())
            .resolver(pinning(port, seen.clone())),
    )
    .unwrap();
    assert!(dir.path().join("clone/f").exists(), "{:?}", repo.head());
    let seen = seen.lock().unwrap();
    assert!(
        seen.contains(&format!("cove-test.invalid:{port}")),
        "{seen:?}"
    );
    assert!(
        seen.contains(&format!("cove-other.invalid:{port}")),
        "{seen:?}"
    );
}
