// SPDX-License-Identifier: MIT
//! Servers for differential transport tests: `git daemon` and smart HTTP
//! (`git http-backend` behind a small CGI server), both from the reference
//! git and isolated from the user's configuration.

#![allow(dead_code)]

use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};

use rgit_difftest::Fixture;

/// `PATH` with the reference git's directory first: a local `upload-pack`
/// runs `git pack-objects`, which must be the reference git on both sides
/// (the fixture puts the binary under test first).
pub fn server_path(fx: &Fixture) -> std::ffi::OsString {
    let mut dirs: Vec<PathBuf> = fx
        .reference_git()
        .parent()
        .into_iter()
        .map(Path::to_path_buf)
        .collect();
    if let Some(p) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&p));
    }
    // Git for Windows keeps `sh` in `bin` next to its `cmd` directory,
    // which an `ssh` shell script needs; a plain `PATH` does not have it
    // (and a `PATH` that has it later still finds the reference git first).
    if cfg!(windows) {
        if let Some(root) = fx.reference_git().parent().and_then(Path::parent) {
            dirs.extend([root.join("bin"), root.join("usr").join("bin")]);
        }
    }
    std::env::join_paths(dirs).unwrap()
}

/// A child process killed and reaped on drop (also while unwinding from a
/// panic).
pub struct Server(pub Child);

impl Drop for Server {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

/// A command that runs the reference git's `git-daemon` program itself.
///
/// `git daemon` is not a builtin: the `git` wrapper starts `git-daemon` as a
/// child and waits for it. Killing the wrapper (all [`Server`] can do)
/// leaves that child running, orphaned, with the test's output pipe still
/// open, so piped `cargo test` runs never finish (#383). Starting the
/// program directly makes the guard's kill reach the daemon. Falls back to
/// `git daemon` if no `git-daemon` program is found.
pub fn daemon_command(git: &Path) -> Command {
    let exec_path = Command::new(git)
        .arg("--exec-path")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| PathBuf::from(String::from_utf8_lossy(&o.stdout).trim_end()));
    let candidates = exec_path
        .into_iter()
        .chain(git.parent().map(Path::to_path_buf))
        .flat_map(|d| [d.join("git-daemon"), d.join("git-daemon.exe")]);
    for c in candidates {
        if c.is_file() {
            return Command::new(c);
        }
    }
    let mut cmd = Command::new(git);
    cmd.arg("daemon");
    cmd
}

pub fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Clear the environment except `PATH`; `HOME`, `XDG_CONFIG_HOME` and
/// `GIT_CONFIG_NOSYSTEM` point into the fixture.
pub fn isolated(fx: &Fixture, cmd: &mut Command) {
    cmd.env_clear();
    keep_system_env(cmd);
    cmd.env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", fx.home_dir())
        .env("XDG_CONFIG_HOME", fx.home_dir().join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1");
    // Windows programs need these (winsock fails to start without them).
    for var in ["SystemRoot", "windir", "TEMP", "TMP"] {
        if cfg!(windows)
            && let Some(v) = std::env::var_os(var)
        {
            cmd.env(var, v);
        }
    }
}

/// After `env_clear`: the variables Windows programs need to run at all
/// (without `SystemRoot` sockets fail to start, so no connection works).
pub fn keep_system_env(cmd: &mut Command) {
    if cfg!(windows) {
        for k in ["SystemRoot", "windir", "TEMP", "TMP", "COMSPEC"] {
            if let Some(v) = std::env::var_os(k) {
                cmd.env(k, v);
            }
        }
    }
}

pub fn wait_for_port(port: u16) -> bool {
    for _ in 0..100 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            return true;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
    false
}

/// Start `git daemon` exporting the fixture's work directory; returns the
/// server and its `git://127.0.0.1:<port>` base URL, or `None` if it did
/// not start.
pub fn start_daemon(fx: &Fixture) -> Option<(Server, String)> {
    let port = free_port();
    let mut cmd = daemon_command(fx.reference_git());
    isolated(fx, &mut cmd);
    // Without the `git` wrapper the daemon finds `git upload-pack` on PATH.
    cmd.env("PATH", server_path(fx));
    cmd.args(["--export-all", "--reuseaddr", "--listen=127.0.0.1"])
        .arg(format!("--port={port}"))
        .arg(format!("--base-path={}", fx.work_dir().display()))
        .arg(fx.work_dir())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let daemon = Server(cmd.spawn().unwrap());
    if !wait_for_port(port) {
        eprintln!("skipping: git daemon did not start");
        return None;
    }
    Some((daemon, format!("git://127.0.0.1:{port}")))
}

/// Serve the fixture's work directory over smart HTTP (`git
/// http-backend`) in background threads; returns the
/// `http://127.0.0.1:<port>` base URL.
pub fn start_http(fx: &Fixture) -> String {
    start_http_with(fx, Vec::new())
}

/// [`start_http`] with more environment variables for `git http-backend`
/// (e.g. `GIT_EXEC_PATH`, to choose the `git upload-pack` it runs).
pub fn start_http_with(fx: &Fixture, env: Vec<(String, std::ffi::OsString)>) -> String {
    let git = fx.reference_git().to_path_buf();
    start_cgi(fx, git, env, false)
}

/// Serve the fixture's work directory over HTTP with `<program>
/// http-backend` as CGI (the reference git or rgit). With
/// `header_protocol` the `Git-Protocol` header reaches the CGI as
/// `HTTP_GIT_PROTOCOL`, as Apache passes it, instead of `GIT_PROTOCOL`.
pub fn start_cgi(
    fx: &Fixture,
    program: PathBuf,
    env: Vec<(String, std::ffi::OsString)>,
    header_protocol: bool,
) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let root = fx.work_dir();
    let home = fx.home_dir();
    std::thread::spawn(move || {
        for s in listener.incoming().flatten() {
            let (g, r, h, e) = (program.clone(), root.clone(), home.clone(), env.clone());
            std::thread::spawn(move || serve_cgi(&g, &r, &h, &e, header_protocol, s));
        }
    });
    format!("http://127.0.0.1:{port}")
}

/// Answer one HTTP/1.0 request by running `git http-backend` as CGI.
fn serve_cgi(
    git: &Path,
    root: &Path,
    fx_home: &Path,
    env: &[(String, std::ffi::OsString)],
    header_protocol: bool,
    mut stream: TcpStream,
) {
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut line = String::new();
    if reader.read_line(&mut line).unwrap_or(0) == 0 {
        return;
    }
    let mut parts = line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let target = parts.next().unwrap_or("").to_string();
    let mut headers = Vec::new();
    loop {
        let mut h = String::new();
        if reader.read_line(&mut h).unwrap_or(0) == 0 || h.trim().is_empty() {
            break;
        }
        if let Some((k, v)) = h.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    let header = |k: &str| {
        headers
            .iter()
            .find(|(n, _)| n == k)
            .map(|(_, v)| v.clone())
            .unwrap_or_default()
    };
    let mut body = Vec::new();
    if let Ok(n) = header("content-length").parse::<usize>() {
        body.resize(n, 0);
        reader.read_exact(&mut body).unwrap();
    } else if header("transfer-encoding").eq_ignore_ascii_case("chunked") {
        loop {
            let mut size = String::new();
            reader.read_line(&mut size).unwrap();
            let n = usize::from_str_radix(size.trim(), 16).unwrap_or(0);
            let mut chunk = vec![0; n + 2];
            reader.read_exact(&mut chunk).unwrap();
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
    }
    let (path, query) = target.split_once('?').unwrap_or((&target, ""));
    let mut cmd = Command::new(git);
    cmd.env_clear();
    keep_system_env(&mut cmd);
    cmd.env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", fx_home)
        .env("XDG_CONFIG_HOME", fx_home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_PROJECT_ROOT", root)
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("REQUEST_METHOD", &method)
        .env("PATH_INFO", path)
        .env("QUERY_STRING", query)
        .env("CONTENT_TYPE", header("content-type"))
        .env("CONTENT_LENGTH", body.len().to_string())
        .env("HTTP_CONTENT_ENCODING", header("content-encoding"))
        .env(
            if header_protocol {
                "HTTP_GIT_PROTOCOL"
            } else {
                "GIT_PROTOCOL"
            },
            header("git-protocol"),
        )
        .env("REMOTE_ADDR", "127.0.0.1")
        .envs(env.iter().map(|(k, v)| (k.as_str(), v.as_os_str())))
        .arg("http-backend")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().unwrap();
    let mut stdin = child.stdin.take().unwrap();
    let writer = std::thread::spawn(move || {
        let _ = stdin.write_all(&body);
    });
    let out = child.wait_with_output().unwrap();
    let _ = writer.join();
    let split = out
        .stdout
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .unwrap_or(out.stdout.len());
    let head = String::from_utf8_lossy(&out.stdout[..split]).into_owned();
    let rest = out.stdout.get(split + 4..).unwrap_or(&[]);
    let mut status = "200 OK".to_string();
    let mut resp = String::new();
    for h in head.split("\r\n") {
        match h.split_once(':') {
            Some((k, v)) if k.eq_ignore_ascii_case("status") => status = v.trim().to_string(),
            Some(_) => {
                resp.push_str(h);
                resp.push_str("\r\n");
            }
            None => {}
        }
    }
    let _ = write!(
        stream,
        "HTTP/1.0 {status}\r\n{resp}Content-Length: {}\r\nConnection: close\r\n\r\n",
        rest.len()
    );
    let _ = stream.write_all(rest);
}
