// SPDX-License-Identifier: MIT
//! `git fsmonitor--daemon` (Documentation/git-fsmonitor--daemon.adoc): the
//! built-in file system monitor. On Linux it watches the work tree with
//! inotify and answers queries (Documentation/technical/api-simple-ipc.adoc)
//! on `<git-dir>/fsmonitor--daemon.ipc`. On Windows it watches with
//! `ReadDirectoryChangesW` and answers on the named pipe
//! `\\.\pipe\<that path>` (drive colon replaced by `_`, slashes by
//! backslashes); elsewhere `start` and `run` say it is not supported and no
//! daemon is ever running.

use crate::messages::helpers as msg;
use crate::prelude::*;
use crate::repo::{self, Mode};

/// Whether a daemon listens on `socket` (Windows: its named pipe exists).
#[cfg(windows)]
pub fn daemon_running(socket: &std::path::Path) -> bool {
    imp::is_running(socket)
}

pub fn run(ctx: &mut Context, argv: &[String]) -> CmdResult {
    let detach = Cell::new(0);
    let ipc_threads = Cell::new(0);
    let start_timeout = Cell::new(-1);
    let mut parser = Parser::new(
        msg::FSMONITOR_USAGE,
        vec![
            Opt::bool(None, "detach", &detach, msg::FSMONITOR_H_DETACH),
            Opt::integer(None, "ipc-threads", &ipc_threads, msg::FSMONITOR_H_IPC_THREADS),
            Opt::integer(
                None,
                "start-timeout",
                &start_timeout,
                msg::FSMONITOR_H_START_TIMEOUT,
            ),
        ],
    );
    let args = parser.parse(argv)?.args;
    let Some(sub) = args.first() else {
        return Err(parser.usage_error().into());
    };
    drop(parser);
    let setup = repo::setup(ctx, Mode::Required)?;
    let work_tree = setup.work_tree.as_ref().map(|w| {
        crate::fsmonitor::normalize(&setup.cwd.join(w))
            .display()
            .to_string()
    });
    let git_dir = crate::fsmonitor::normalize(&setup.cwd.join(&setup.git_dir));
    let shown = work_tree
        .clone()
        .unwrap_or_else(|| git_dir.display().to_string());
    let bare = || {
        Die::Fatal(crate::messages::fsmonitor::bare_incompatible(
            &git_dir.display().to_string(),
        ))
    };
    let socket = crate::fsmonitor::socket_path(&git_dir);
    match sub.as_str() {
        "start" | "run" => {
            let Some(wt) = work_tree else {
                return Err(bare());
            };
            // A virtual file system (GVFS) has its own way of telling what
            // changed.
            let repo = crate::repository::Repo::open(ctx, Mode::Required)?;
            if repo.config.get("core.virtualfilesystem").is_some() {
                return Err(Die::Fatal(crate::messages::fsmonitor::virtual_incompatible(
                    &wt,
                )));
            }
            if imp::is_running(&socket) {
                return Err(Die::Fatal(msg::fsmonitor_already_running(&wt)));
            }
            if sub == "start" {
                let timeout = match start_timeout.get() {
                    t if t >= 0 => t as u64,
                    _ => 60,
                };
                imp::start(&wt, &socket, i64::from(ipc_threads.get()), timeout)
            } else {
                imp::serve(&wt, &git_dir, &socket, detach.get() != 0)
            }
        }
        "stop" => {
            if !imp::is_running(&socket) {
                return Err(Die::Fatal(msg::FSMONITOR_NOT_RUNNING.to_owned()));
            }
            imp::stop(&socket);
            Ok(0)
        }
        "status" => {
            if imp::is_running(&socket) {
                println!("{}", msg::fsmonitor_watching(&shown));
                Ok(0)
            } else {
                println!("{}", msg::fsmonitor_not_watching(&shown));
                Ok(1)
            }
        }
        other => Err(Die::Fatal(msg::fsmonitor_unhandled_subcommand(other))),
    }
}

/// The part of the daemon every platform shares: the token, the changed
/// paths between two queries, the cookie files that make a query wait until
/// the watcher has seen everything done before it, and the pkt-line framing
/// of a request and its answer (api-simple-ipc.adoc).
#[cfg(any(target_os = "linux", windows))]
mod proto {
    use std::collections::HashSet;
    use std::io::{Read, Write};
    use std::path::PathBuf;
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    /// How long a query waits for its cookie file to show up.
    const COOKIE_WAIT: Duration = Duration::from_secs(1);
    /// Largest payload of one pkt-line.
    const MAX_PKT: usize = 65516;

    /// The token id: `<flushes>.<pid>.<UTC time>` (or
    /// `test_<n>` with `GIT_TEST_FSMONITOR_TOKEN`).
    pub fn token_id(flushes: u64) -> String {
        if std::env::var_os("GIT_TEST_FSMONITOR_TOKEN").is_some() {
            return format!("test_{:08x}", flushes + 1);
        }
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default();
        let secs = i64::try_from(now.as_secs()).unwrap_or(0);
        let (y, mo, d, h, mi, s) = civil(secs);
        format!(
            "{flushes}.{}.{y:04}{mo:02}{d:02}T{h:02}{mi:02}{s:02}.{:06}Z",
            std::process::id(),
            now.subsec_micros()
        )
    }

    /// UTC date and time of a Unix timestamp.
    pub fn civil(t: i64) -> (i64, u32, u32, u32, u32, u32) {
        let days = t.div_euclid(86400);
        let rem = t.rem_euclid(86400);
        let z = days + 719_468;
        let era = z.div_euclid(146_097);
        let doe = z - era * 146_097;
        let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
        let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
        let mp = (5 * doy + 2) / 153;
        let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
        let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
        let y = yoe + era * 400 + i64::from(m <= 2);
        (
            y,
            m,
            d,
            (rem / 3600) as u32,
            (rem / 60 % 60) as u32,
            (rem % 60) as u32,
        )
    }

    #[derive(Default)]
    pub struct State {
        pub flushes: u64,
        pub token: String,
        pub seq: u64,
        /// Paths changed, by the sequence number they were published with.
        pub batches: Vec<(u64, Vec<Vec<u8>>)>,
        pub pending: Vec<Vec<u8>>,
        pub cookies: HashSet<Vec<u8>>,
        pub shutdown: bool,
    }

    impl State {
        pub fn flush(&mut self) {
            self.flushes += 1;
            self.token = token_id(self.flushes);
            self.seq = 0;
            self.batches.clear();
            self.pending.clear();
        }

        /// The answer to a query for `since`: the current token and what
        /// changed, or `/` (everything) for a token of another epoch.
        pub fn answer(&mut self, since: &[u8]) -> Vec<u8> {
            if !self.pending.is_empty() {
                self.seq += 1;
                let batch = std::mem::take(&mut self.pending);
                self.batches.push((self.seq, batch));
            }
            let mut out = format!("builtin:{}:{}", self.token, self.seq).into_bytes();
            out.push(0);
            let parsed = since
                .strip_prefix(b"builtin:")
                .and_then(|r| {
                    let colon = r.iter().rposition(|&b| b == b':')?;
                    let seq = std::str::from_utf8(&r[colon + 1..]).ok()?.parse::<u64>().ok()?;
                    Some((&r[..colon], seq))
                })
                .filter(|(id, seq)| *id == self.token.as_bytes() && *seq <= self.seq);
            match parsed {
                Some((_, seq)) => {
                    let mut seen = HashSet::new();
                    for (_, batch) in self.batches.iter().filter(|(s, _)| *s > seq) {
                        for p in batch {
                            if seen.insert(p.as_slice()) {
                                out.extend_from_slice(p);
                                out.push(0);
                            }
                        }
                    }
                }
                None => out.extend_from_slice(b"/\0"),
            }
            out
        }
    }

    pub type Shared = Arc<(Mutex<State>, Condvar)>;


    pub fn trace_event(path: &[u8]) {
        rgit_trace::trace!(
            rgit_trace::TRACE_FSMONITOR,
            "event: {}",
            String::from_utf8_lossy(path)
        );
    }

    pub struct Cookies {
        pub dir: PathBuf,
        pub next: u64,
    }

    impl Cookies {
        /// Writes a cookie file and waits until the watcher saw it, so
        /// that every change made before the query has been recorded.
        pub fn sync(&mut self, shared: &Shared) {
            let name = format!("{}-{}", std::process::id(), self.next);
            self.next += 1;
            let path = self.dir.join(&name);
            if std::fs::File::create(&path).is_err() {
                return;
            }
            let (lock, cvar) = &**shared;
            let deadline = Instant::now() + COOKIE_WAIT;
            let mut st = lock.lock().expect("state");
            while !st.cookies.contains(name.as_bytes()) && !st.shutdown {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    rgit_trace::trace!(
                        rgit_trace::TRACE_FSMONITOR,
                        "cookie_wait timed out: '{}'",
                        name
                    );
                    break;
                }
                st = cvar.wait_timeout(st, left).expect("state").0;
            }
            st.cookies.remove(name.as_bytes());
            drop(st);
            let _ = std::fs::remove_file(&path);
        }
    }

    /// Reads pkt-lines up to a flush; the concatenated payload.
    pub fn read_request(s: &mut impl Read) -> Option<Vec<u8>> {
        let mut out = Vec::new();
        loop {
            let mut len = [0u8; 4];
            s.read_exact(&mut len).ok()?;
            let n = usize::from_str_radix(std::str::from_utf8(&len).ok()?, 16).ok()?;
            if n == 0 {
                return Some(out);
            }
            if n < 4 {
                return None;
            }
            let mut buf = vec![0; n - 4];
            s.read_exact(&mut buf).ok()?;
            out.extend_from_slice(&buf);
        }
    }

    /// Answers one client; true when it asked the daemon to quit.
    ///
    /// With `split_writes` every pkt-line header and every payload is sent
    /// as a message of its own, as the clients of a message-mode named pipe
    /// expect.
    pub fn handle(
        s: &mut (impl Read + Write),
        shared: &Shared,
        cookies: &mut Cookies,
        split_writes: bool,
    ) -> bool {
        let Some(req) = read_request(s) else {
            return false;
        };
        rgit_trace::trace!(
            rgit_trace::TRACE_FSMONITOR,
            "requested token: {}",
            String::from_utf8_lossy(&req)
        );
        let answer = match req.as_slice() {
            b"quit" => {
                let _ = s.write_all(b"0000");
                shared.0.lock().expect("state").shutdown = true;
                return true;
            }
            b"flush" => {
                let mut st = shared.0.lock().expect("state");
                st.flush();
                st.answer(b"")
            }
            since => {
                cookies.sync(shared);
                shared.0.lock().expect("state").answer(since)
            }
        };
        if split_writes {
            for chunk in answer.chunks(MAX_PKT) {
                let _ = s.write_all(format!("{:04x}", chunk.len() + 4).as_bytes());
                let _ = s.write_all(chunk);
            }
            let _ = s.write_all(b"0000");
            return false;
        }
        let mut out = Vec::with_capacity(answer.len() + 16);
        for chunk in answer.chunks(MAX_PKT) {
            out.extend_from_slice(format!("{:04x}", chunk.len() + 4).as_bytes());
            out.extend_from_slice(chunk);
        }
        out.extend_from_slice(b"0000");
        let _ = s.write_all(&out);
        false
    }
}

#[cfg(target_os = "linux")]
mod imp {
    use std::collections::HashMap;
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::net::{UnixListener, UnixStream};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use super::proto::{Cookies, Shared, State, handle, token_id, trace_event};
    use crate::commands::credential_cache::imp::with_short_path;
    use crate::global::strerror;
    use crate::messages::helpers as msg;
    use crate::prelude::*;

    /// How often the loops look at the shutdown flag.
    const TICK: i32 = 100;

    pub fn is_running(socket: &Path) -> bool {
        with_short_path(socket, |p| UnixStream::connect(p)).is_ok()
    }

    /// Starts `run --detach` in the background and waits until it listens.
    pub fn start(work_tree: &str, socket: &Path, threads: i64, timeout: u64) -> CmdResult {
        let exe = rgit_fs::spawn::self_exe().map_err(|e| Die::Fatal(strerror(&e)))?;
        let mut c = Command::new(exe);
        c.args(["fsmonitor--daemon", "run", "--detach"]);
        if threads > 0 {
            c.arg(format!("--ipc-threads={threads}"));
        }
        c.current_dir(work_tree)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .process_group(0);
        let mut child = c
            .spawn()
            .map_err(|e| Die::Fatal(msg::fsmonitor_could_not_spawn(&strerror(&e))))?;
        let deadline = Instant::now() + Duration::from_secs(timeout);
        loop {
            if is_running(socket) {
                return Ok(0);
            }
            if let Ok(Some(_)) = child.try_wait() {
                return Err(Die::Fatal(msg::FSMONITOR_FAILED_TO_START.to_owned()));
            }
            if Instant::now() >= deadline {
                return Err(Die::Fatal(msg::FSMONITOR_NOT_ONLINE.to_owned()));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Asks the daemon to quit and waits until it is gone.
    pub fn stop(socket: &Path) {
        let _ = crate::fsmonitor::ipc_request(socket, b"quit");
        let deadline = Instant::now() + Duration::from_secs(30);
        while is_running(socket) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `run`: watch the work tree and serve queries until told to quit or
    /// until the repository goes away.
    pub fn serve(work_tree: &str, git_dir: &Path, socket: &Path, detach: bool) -> CmdResult {
        if detach {
            // SAFETY: setsid has no memory-safety preconditions; it fails
            // harmlessly when the process already leads a group.
            unsafe {
                libc::setsid();
            }
        }
        // SAFETY: ignoring SIGPIPE so a client that went away cannot kill
        // the daemon.
        unsafe {
            libc::signal(libc::SIGPIPE, libc::SIG_IGN);
        }
        let root = PathBuf::from(work_tree);
        let cookie_dir = git_dir.join("fsmonitor--daemon").join("cookies");
        let _ = std::fs::create_dir_all(&cookie_dir);
        let mut watcher = Watcher::new(&root, git_dir, &cookie_dir)
            .map_err(|e| Die::Fatal(msg::fsmonitor_could_not_watch(work_tree, &strerror(&e))))?;
        rgit_trace::trace!(
            rgit_trace::TRACE_FSMONITOR,
            "Watching: worktree '{}'",
            work_tree
        );
        let _ = std::fs::remove_file(socket);
        let listener = with_short_path(socket, |p| UnixListener::bind(p))
            .map_err(|e| Die::Fatal(msg::fsmonitor_could_not_listen(&socket.display().to_string(), &strerror(&e))))?;
        let ours = socket_id(socket);
        let shared: Shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        {
            let mut st = shared.0.lock().expect("state");
            st.flushes = 0;
            st.token = token_id(0);
        }
        let watch_state = shared.clone();
        let watch_thread = std::thread::spawn(move || watcher.run(&watch_state));
        let cookies = Cookies {
            dir: cookie_dir,
            next: 0,
        };
        serve_loop(&listener, &shared, cookies);
        {
            let mut st = shared.0.lock().expect("state");
            st.shutdown = true;
        }
        let _ = watch_thread.join();
        // The work tree may have been removed and set up again, with a new
        // daemon listening at the same path by now: only remove our own.
        if ours.is_some() && socket_id(socket) == ours {
            let _ = std::fs::remove_file(socket);
        }
        Ok(0)
    }

    /// Device and inode of the socket file at `socket`.
    fn socket_id(socket: &Path) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        std::fs::symlink_metadata(socket)
            .ok()
            .map(|m| (m.dev(), m.ino()))
    }

    fn serve_loop(listener: &UnixListener, shared: &Shared, mut cookies: Cookies) {
        loop {
            if shared.0.lock().expect("state").shutdown {
                return;
            }
            let mut fds = libc::pollfd {
                fd: listener.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: one valid pollfd for the duration of the call.
            let n = unsafe { libc::poll(&mut fds, 1, TICK) };
            if n <= 0 {
                continue;
            }
            let Ok((stream, _)) = listener.accept() else {
                continue;
            };
            let mut stream = stream;
            let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
            if handle(&mut stream, shared, &mut cookies, false) {
                return;
            }
        }
    }

    const DIR_MASK: u32 = libc::IN_ATTRIB
        | libc::IN_CLOSE_WRITE
        | libc::IN_CREATE
        | libc::IN_DELETE
        | libc::IN_DELETE_SELF
        | libc::IN_MODIFY
        | libc::IN_MOVED_FROM
        | libc::IN_MOVED_TO
        | libc::IN_MOVE_SELF
        | libc::IN_EXCL_UNLINK
        | libc::IN_ONLYDIR;

    /// The inotify watches: one per directory of the work tree (but not
    /// `.git`), the cookie directory and an external git directory.
    struct Watcher {
        fd: OwnedFd,
        root: PathBuf,
        /// Watch descriptor -> directory relative to the top ("" for it).
        dirs: HashMap<i32, Vec<u8>>,
        cookie_wd: i32,
        git_dir_wd: Option<i32>,
    }

    impl Watcher {
        fn new(root: &Path, git_dir: &Path, cookie_dir: &Path) -> std::io::Result<Watcher> {
            // SAFETY: inotify_init1 returns a new descriptor or -1.
            let fd = unsafe { libc::inotify_init1(libc::IN_CLOEXEC | libc::IN_NONBLOCK) };
            if fd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            // SAFETY: fd is a fresh descriptor that nothing else owns.
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let mut w = Watcher {
                fd,
                root: root.to_path_buf(),
                dirs: HashMap::new(),
                cookie_wd: -1,
                git_dir_wd: None,
            };
            w.cookie_wd = w.add(cookie_dir, libc::IN_CREATE | libc::IN_CLOSE_WRITE | libc::IN_ONLYDIR)?;
            if !git_dir.starts_with(root) {
                w.git_dir_wd = Some(w.add(git_dir, libc::IN_DELETE_SELF | libc::IN_MOVE_SELF)?);
            }
            let mut ignored = Vec::new();
            w.watch_tree(b"", &mut ignored)?;
            Ok(w)
        }

        fn add(&self, path: &Path, mask: u32) -> std::io::Result<i32> {
            let c = CString::new(path.as_os_str().as_bytes())
                .map_err(|_| std::io::Error::other("NUL in path"))?;
            // SAFETY: valid descriptor and NUL-terminated path.
            let wd = unsafe { libc::inotify_add_watch(self.fd.as_raw_fd(), c.as_ptr(), mask) };
            if wd < 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(wd)
        }

        fn full(&self, rel: &[u8]) -> PathBuf {
            if rel.is_empty() {
                self.root.clone()
            } else {
                self.root.join(std::ffi::OsStr::from_bytes(rel))
            }
        }

        /// Watches `rel` and every directory below it; what it finds below
        /// goes to `found` (paths made before the watch existed).
        fn watch_tree(&mut self, rel: &[u8], found: &mut Vec<Vec<u8>>) -> std::io::Result<()> {
            let wd = self.add(&self.full(rel), DIR_MASK)?;
            self.dirs.insert(wd, rel.to_vec());
            let Ok(rd) = std::fs::read_dir(self.full(rel)) else {
                return Ok(());
            };
            for e in rd.flatten() {
                let name = e.file_name();
                let mut child = rel.to_vec();
                if !child.is_empty() {
                    child.push(b'/');
                }
                child.extend_from_slice(name.as_bytes());
                if rel.is_empty() && name.as_bytes() == b".git" {
                    continue;
                }
                found.push(child.clone());
                if e.file_type().is_ok_and(|t| t.is_dir()) {
                    // A directory that vanished meanwhile is no error.
                    let _ = self.watch_tree(&child, found);
                }
            }
            Ok(())
        }

        /// Forgets the watches of `rel` and below (it was moved away).
        fn unwatch_tree(&mut self, rel: &[u8]) {
            let gone: Vec<i32> = self
                .dirs
                .iter()
                .filter(|(_, d)| {
                    d.as_slice() == rel
                        || (d.starts_with(rel) && d.get(rel.len()) == Some(&b'/'))
                })
                .map(|(&wd, _)| wd)
                .collect();
            for wd in gone {
                self.dirs.remove(&wd);
                // SAFETY: removing a watch of our own descriptor.
                unsafe {
                    libc::inotify_rm_watch(self.fd.as_raw_fd(), wd);
                }
            }
        }

        fn run(&mut self, shared: &Shared) {
            let mut buf = vec![0u8; 64 * 1024];
            loop {
                if shared.0.lock().expect("state").shutdown {
                    return;
                }
                let mut fds = libc::pollfd {
                    fd: self.fd.as_raw_fd(),
                    events: libc::POLLIN,
                    revents: 0,
                };
                // SAFETY: one valid pollfd for the duration of the call.
                let n = unsafe { libc::poll(&mut fds, 1, TICK) };
                if n <= 0 {
                    continue;
                }
                // SAFETY: reading into a buffer we own, of the given size.
                let got = unsafe {
                    libc::read(self.fd.as_raw_fd(), buf.as_mut_ptr().cast(), buf.len())
                };
                let Ok(got) = usize::try_from(got) else {
                    continue;
                };
                let mut events = Vec::new();
                let mut pos = 0;
                const HEADER: usize = std::mem::size_of::<libc::inotify_event>();
                while pos + HEADER <= got {
                    let h = &buf[pos..pos + HEADER];
                    let wd = i32::from_ne_bytes(h[0..4].try_into().expect("4"));
                    let mask = u32::from_ne_bytes(h[4..8].try_into().expect("4"));
                    let len = u32::from_ne_bytes(h[12..16].try_into().expect("4")) as usize;
                    let name = &buf[pos + HEADER..(pos + HEADER + len).min(got)];
                    let name = name.split(|&b| b == 0).next().unwrap_or_default().to_vec();
                    events.push((wd, mask, name));
                    pos += HEADER + len;
                }
                let mut changed = Vec::new();
                let mut cookies = Vec::new();
                let mut shutdown = false;
                let mut overflow = false;
                for (wd, mask, name) in events {
                    if mask & libc::IN_Q_OVERFLOW != 0 {
                        overflow = true;
                        continue;
                    }
                    if wd == self.cookie_wd {
                        if !name.is_empty() {
                            cookies.push(name);
                        }
                        continue;
                    }
                    if Some(wd) == self.git_dir_wd {
                        if mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                            shutdown = true;
                        }
                        continue;
                    }
                    let Some(dir) = self.dirs.get(&wd).cloned() else {
                        continue;
                    };
                    if mask & libc::IN_IGNORED != 0 {
                        self.dirs.remove(&wd);
                        continue;
                    }
                    if name.is_empty() {
                        if dir.is_empty() && mask & (libc::IN_DELETE_SELF | libc::IN_MOVE_SELF) != 0 {
                            shutdown = true;
                        }
                        continue;
                    }
                    if dir.is_empty() && name == b".git" {
                        if mask & (libc::IN_DELETE | libc::IN_MOVED_FROM) != 0 {
                            shutdown = true;
                        }
                        continue;
                    }
                    let mut rel = dir.clone();
                    if !rel.is_empty() {
                        rel.push(b'/');
                    }
                    rel.extend_from_slice(&name);
                    trace_event(&rel);
                    changed.push(rel.clone());
                    if mask & libc::IN_ISDIR != 0 {
                        if mask & (libc::IN_CREATE | libc::IN_MOVED_TO) != 0 {
                            let mut found = Vec::new();
                            let _ = self.watch_tree(&rel, &mut found);
                            for f in found {
                                trace_event(&f);
                                changed.push(f);
                            }
                        } else if mask & libc::IN_MOVED_FROM != 0 {
                            self.unwatch_tree(&rel);
                        }
                    }
                }
                let (lock, cvar) = &**shared;
                let mut st = lock.lock().expect("state");
                if overflow {
                    st.flush();
                }
                st.pending.extend(changed);
                st.cookies.extend(cookies);
                if shutdown {
                    st.shutdown = true;
                }
                cvar.notify_all();
            }
        }
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::io::{self, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    use super::proto::{Cookies, Shared, State, handle, token_id, trace_event};
    use crate::fsmonitor::pipe_name;
    use crate::global::strerror;
    use crate::messages::helpers as msg;
    use crate::prelude::*;

    type Handle = *mut c_void;

    const INVALID_HANDLE_VALUE: Handle = -1isize as Handle;
    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_LIST_DIRECTORY: u32 = 0x1;
    const FILE_SHARE_ALL: u32 = 0x7;
    const OPEN_EXISTING: u32 = 3;
    const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
    const FILE_FLAG_OVERLAPPED: u32 = 0x4000_0000;
    const FILE_FLAG_FIRST_PIPE_INSTANCE: u32 = 0x0008_0000;
    const PIPE_ACCESS_DUPLEX: u32 = 3;
    const PIPE_TYPE_MESSAGE: u32 = 4;
    const PIPE_READMODE_MESSAGE: u32 = 2;
    const PIPE_REJECT_REMOTE_CLIENTS: u32 = 8;
    const PIPE_UNLIMITED_INSTANCES: u32 = 255;
    /// FILE_NOTIFY_CHANGE_ file name, directory name, attributes, size,
    /// last write, creation and security.
    const NOTIFY_FILTER: u32 = 0x1 | 0x2 | 0x4 | 0x8 | 0x10 | 0x40 | 0x100;
    const ERROR_FILE_NOT_FOUND: i32 = 2;
    const ERROR_BROKEN_PIPE: i32 = 109;
    const ERROR_MORE_DATA: i32 = 234;
    const ERROR_PIPE_CONNECTED: i32 = 535;
    const ERROR_IO_PENDING: i32 = 997;
    const ERROR_PIPE_NOT_CONNECTED: i32 = 233;
    const WAIT_OBJECT_0: u32 = 0;
    const WAIT_TIMEOUT: u32 = 258;
    const FILE_ACTION_REMOVED: u32 = 2;
    const FILE_ACTION_MODIFIED: u32 = 3;
    const FILE_ACTION_RENAMED_OLD_NAME: u32 = 4;
    const FILE_ACTION_RENAMED_NEW_NAME: u32 = 5;
    const FILE_ACTION_ADDED: u32 = 1;
    /// DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP.
    const DETACHED_FLAGS: u32 = 0x8 | 0x200;
    /// How often the loops look at the shutdown flag.
    const TICK: u32 = 100;
    /// How long one read or write of a client may take.
    const CLIENT_TIMEOUT: u32 = 5000;

    #[repr(C)]
    struct Overlapped {
        internal: usize,
        internal_high: usize,
        offset: u32,
        offset_high: u32,
        event: Handle,
    }

    impl Overlapped {
        fn new(event: Handle) -> Overlapped {
            Overlapped {
                internal: 0,
                internal_high: 0,
                offset: 0,
                offset_high: 0,
                event,
            }
        }
    }

    unsafe extern "system" {
        fn CreateFileW(
            name: *const u16,
            access: u32,
            share: u32,
            security: *const c_void,
            disposition: u32,
            flags: u32,
            template: Handle,
        ) -> Handle;
        fn CreateEventW(
            security: *const c_void,
            manual_reset: i32,
            initial: i32,
            name: *const u16,
        ) -> Handle;
        fn ResetEvent(event: Handle) -> i32;
        fn WaitForSingleObject(handle: Handle, millis: u32) -> u32;
        fn CloseHandle(handle: Handle) -> i32;
        fn CancelIoEx(handle: Handle, overlapped: *mut Overlapped) -> i32;
        fn GetOverlappedResult(
            handle: Handle,
            overlapped: *mut Overlapped,
            transferred: *mut u32,
            wait: i32,
        ) -> i32;
        fn ReadDirectoryChangesW(
            dir: Handle,
            buffer: *mut c_void,
            len: u32,
            subtree: i32,
            filter: u32,
            returned: *mut u32,
            overlapped: *mut Overlapped,
            completion: *const c_void,
        ) -> i32;
        fn CreateNamedPipeW(
            name: *const u16,
            open_mode: u32,
            pipe_mode: u32,
            max_instances: u32,
            out_buffer: u32,
            in_buffer: u32,
            default_timeout: u32,
            security: *const c_void,
        ) -> Handle;
        fn ConnectNamedPipe(pipe: Handle, overlapped: *mut Overlapped) -> i32;
        fn DisconnectNamedPipe(pipe: Handle) -> i32;
        fn FlushFileBuffers(file: Handle) -> i32;
        fn ReadFile(
            file: Handle,
            buffer: *mut c_void,
            len: u32,
            read: *mut u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn WriteFile(
            file: Handle,
            buffer: *const c_void,
            len: u32,
            written: *mut u32,
            overlapped: *mut Overlapped,
        ) -> i32;
        fn WaitNamedPipeW(name: *const u16, timeout: u32) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// A kernel handle, closed on drop.
    struct Owned(Handle);

    // SAFETY: a kernel handle may be used from any thread.
    unsafe impl Send for Owned {}

    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: the handle is ours and closed once.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }

    fn event() -> io::Result<Owned> {
        // SAFETY: a manual-reset event without name and security.
        let h = unsafe { CreateEventW(std::ptr::null(), 1, 0, std::ptr::null()) };
        if h.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Owned(h))
    }

    /// Waits for the overlapped operation `ov` on `h` for `millis`; on a
    /// timeout the operation is cancelled and the error is `TimedOut`.
    /// Otherwise the byte count; an error code in `soft` counts as success
    /// with what was transferred.
    fn finish(
        h: Handle,
        ev: Handle,
        ov: &mut Overlapped,
        millis: u32,
        soft: &[i32],
    ) -> io::Result<usize> {
        // SAFETY: `ev` and `h` are open and `ov` outlives the operation.
        unsafe {
            if WaitForSingleObject(ev, millis) != WAIT_OBJECT_0 {
                CancelIoEx(h, ov);
                let mut n = 0;
                GetOverlappedResult(h, ov, &mut n, 1);
                return Err(io::ErrorKind::TimedOut.into());
            }
        }
        result(h, ov, soft)
    }

    fn result(h: Handle, ov: &mut Overlapped, soft: &[i32]) -> io::Result<usize> {
        let mut n = 0u32;
        // SAFETY: the operation on `ov` has completed.
        let ok = unsafe { GetOverlappedResult(h, ov, &mut n, 0) };
        if ok != 0 {
            return Ok(n as usize);
        }
        let e = io::Error::last_os_error();
        if e.raw_os_error().is_some_and(|c| soft.contains(&c)) {
            return Ok(n as usize);
        }
        Err(e)
    }

    /// One instance of the pipe, as the server end.
    struct Pipe {
        h: Owned,
        ev: Owned,
    }

    impl Pipe {
        fn create(name: &[u16], first: bool) -> io::Result<Pipe> {
            let mut mode = PIPE_ACCESS_DUPLEX | FILE_FLAG_OVERLAPPED;
            if first {
                mode |= FILE_FLAG_FIRST_PIPE_INSTANCE;
            }
            // SAFETY: `name` is NUL-terminated; no security attributes.
            let h = unsafe {
                CreateNamedPipeW(
                    name.as_ptr(),
                    mode,
                    PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_REJECT_REMOTE_CLIENTS,
                    PIPE_UNLIMITED_INSTANCES,
                    65536,
                    65536,
                    0,
                    std::ptr::null(),
                )
            };
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(Pipe {
                h: Owned(h),
                ev: event()?,
            })
        }

        /// Waits for a client; false when the daemon is to shut down.
        fn accept(&self, shared: &Shared) -> io::Result<bool> {
            let mut ov = Overlapped::new(self.ev.0);
            // SAFETY: valid handles; `ov` stays alive until the operation
            // has completed or has been cancelled and waited for.
            unsafe {
                ResetEvent(self.ev.0);
                if ConnectNamedPipe(self.h.0, &mut ov) != 0 {
                    return Ok(true);
                }
                match io::Error::last_os_error().raw_os_error() {
                    Some(ERROR_PIPE_CONNECTED) => return Ok(true),
                    Some(ERROR_IO_PENDING) => {}
                    _ => return Err(io::Error::last_os_error()),
                }
                loop {
                    match WaitForSingleObject(self.ev.0, TICK) {
                        WAIT_OBJECT_0 => return result(self.h.0, &mut ov, &[]).map(|_| true),
                        WAIT_TIMEOUT => {
                            if shared.0.lock().expect("state").shutdown {
                                CancelIoEx(self.h.0, &mut ov);
                                let mut n = 0;
                                GetOverlappedResult(self.h.0, &mut ov, &mut n, 1);
                                return Ok(false);
                            }
                        }
                        _ => return Err(io::Error::last_os_error()),
                    }
                }
            }
        }

        /// The data of the client has been read and answered.
        fn hang_up(&self) {
            // SAFETY: valid pipe handle. Flushing waits until the client has
            // read the answer.
            unsafe {
                FlushFileBuffers(self.h.0);
                DisconnectNamedPipe(self.h.0);
            }
        }
    }

    impl Drop for Pipe {
        fn drop(&mut self) {
            // SAFETY: cancels a pending ConnectNamedPipe, if any.
            unsafe {
                CancelIoEx(self.h.0, std::ptr::null_mut());
            }
        }
    }

    /// The connected pipe as a stream with a time limit per call.
    struct Client<'a>(&'a Pipe);

    impl Read for Client<'_> {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let p = self.0;
            let mut ov = Overlapped::new(p.ev.0);
            let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            // SAFETY: `buf` and `ov` live until the operation is done.
            unsafe {
                ResetEvent(p.ev.0);
                if ReadFile(p.h.0, buf.as_mut_ptr().cast(), len, std::ptr::null_mut(), &mut ov)
                    == 0
                {
                    match io::Error::last_os_error().raw_os_error() {
                        Some(ERROR_IO_PENDING) => {}
                        Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED) => return Ok(0),
                        Some(ERROR_MORE_DATA) => {}
                        _ => return Err(io::Error::last_os_error()),
                    }
                }
            }
            finish(
                p.h.0,
                p.ev.0,
                &mut ov,
                CLIENT_TIMEOUT,
                &[ERROR_MORE_DATA, ERROR_BROKEN_PIPE],
            )
        }
    }

    impl Write for Client<'_> {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            let p = self.0;
            let mut ov = Overlapped::new(p.ev.0);
            let len = u32::try_from(buf.len()).unwrap_or(u32::MAX);
            // SAFETY: `buf` and `ov` live until the operation is done.
            unsafe {
                ResetEvent(p.ev.0);
                if WriteFile(p.h.0, buf.as_ptr().cast(), len, std::ptr::null_mut(), &mut ov) == 0
                    && io::Error::last_os_error().raw_os_error() != Some(ERROR_IO_PENDING)
                {
                    return Err(io::Error::last_os_error());
                }
            }
            finish(p.h.0, p.ev.0, &mut ov, CLIENT_TIMEOUT, &[])
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    pub fn is_running(socket: &Path) -> bool {
        let name = wide(&pipe_name(socket));
        // SAFETY: NUL-terminated name. Unlike connecting, waiting for an
        // instance does not use one up.
        unsafe {
            WaitNamedPipeW(name.as_ptr(), 1) != 0
                || io::Error::last_os_error().raw_os_error() != Some(ERROR_FILE_NOT_FOUND)
        }
    }

    /// Starts `run --detach` in the background and waits until it listens.
    pub fn start(work_tree: &str, socket: &Path, threads: i64, timeout: u64) -> CmdResult {
        let exe = rgit_fs::spawn::self_exe().map_err(|e| Die::Fatal(strerror(&e)))?;
        let mut c = Command::new(exe);
        c.args(["fsmonitor--daemon", "run", "--detach"]);
        if threads > 0 {
            c.arg(format!("--ipc-threads={threads}"));
        }
        c.current_dir(work_tree)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .creation_flags(DETACHED_FLAGS);
        let mut child = crate::fsmonitor::without_inherited_std_handles(|| c.spawn())
            .map_err(|e| Die::Fatal(msg::fsmonitor_could_not_spawn(&strerror(&e))))?;
        let deadline = Instant::now() + Duration::from_secs(timeout);
        loop {
            if is_running(socket) {
                return Ok(0);
            }
            if let Ok(Some(_)) = child.try_wait() {
                return Err(Die::Fatal(msg::FSMONITOR_FAILED_TO_START.to_owned()));
            }
            if Instant::now() >= deadline {
                return Err(Die::Fatal(msg::FSMONITOR_NOT_ONLINE.to_owned()));
            }
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// Asks the daemon to quit and waits until it is gone.
    pub fn stop(socket: &Path) {
        let _ = crate::fsmonitor::ipc_request(socket, b"quit");
        let deadline = Instant::now() + Duration::from_secs(30);
        while is_running(socket) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    /// `run`: watch the work tree and serve queries until told to quit or
    /// until the repository goes away.
    pub fn serve(work_tree: &str, git_dir: &Path, socket: &Path, _detach: bool) -> CmdResult {
        let root = PathBuf::from(work_tree);
        // The daemon is started inside the work tree; as its current
        // directory that would keep the tree from being removed.
        let git_dir = &std::path::absolute(git_dir).unwrap_or_else(|_| git_dir.to_path_buf());
        let socket = &std::path::absolute(socket).unwrap_or_else(|_| socket.to_path_buf());
        let root = std::path::absolute(&root).unwrap_or(root);
        let _ = std::env::set_current_dir(std::env::temp_dir());
        let cookie_dir = git_dir.join("fsmonitor--daemon").join("cookies");
        let _ = std::fs::create_dir_all(&cookie_dir);
        let shared: Shared = Arc::new((Mutex::new(State::default()), Condvar::new()));
        {
            let mut st = shared.0.lock().expect("state");
            st.flushes = 0;
            st.token = token_id(0);
        }
        // The git directory relative to the work tree, when inside it.
        let git_rel = git_dir
            .strip_prefix(&root)
            .ok()
            .map(|r| r.to_string_lossy().replace('\\', "/"));
        let mut threads = Vec::new();
        let mut watch = |dir: &Path, kind: Kind| -> io::Result<()> {
            let w = Dir::open(dir)?;
            let shared = shared.clone();
            let root = root.clone();
            threads.push(std::thread::spawn(move || w.run(&shared, &root, &kind)));
            Ok(())
        };
        let cookie_rel = "fsmonitor--daemon/cookies/".to_owned();
        watch(
            &root,
            Kind::WorkTree {
                git_rel: git_rel.clone(),
                cookie_prefix: git_rel.as_ref().map(|g| format!("{g}/{cookie_rel}")),
            },
        )
        .map_err(|e| Die::Fatal(msg::fsmonitor_could_not_watch(work_tree, &strerror(&e))))?;
        if git_rel.is_none() {
            watch(git_dir, Kind::GitDir { cookie_prefix: cookie_rel })
                .map_err(|e| Die::Fatal(msg::fsmonitor_could_not_watch(work_tree, &strerror(&e))))?;
        }
        rgit_trace::trace!(
            rgit_trace::TRACE_FSMONITOR,
            "Watching: worktree '{}'",
            work_tree
        );
        let name = wide(&pipe_name(socket));
        let listener = Pipe::create(&name, true).map_err(|e| {
            shared.0.lock().expect("state").shutdown = true;
            Die::Fatal(msg::fsmonitor_could_not_listen(
                &socket.display().to_string(),
                &strerror(&e),
            ))
        })?;
        let mut cookies = Cookies {
            dir: cookie_dir,
            next: 0,
        };
        let mut current = Some(listener);
        while let Some(pipe) = current.take() {
            match pipe.accept(&shared) {
                Ok(true) => {}
                Ok(false) => {
                    current = Some(pipe);
                    break;
                }
                Err(_) => {
                    // Start over with a new instance.
                    drop(pipe);
                    std::thread::sleep(Duration::from_millis(50));
                    match Pipe::create(&name, false) {
                        Ok(p) => current = Some(p),
                        Err(_) => break,
                    }
                    continue;
                }
            }
            // A new instance listens before this client is served, so that
            // the pipe never disappears for the others.
            let next = Pipe::create(&name, false).ok();
            let quit = handle(&mut Client(&pipe), &shared, &mut cookies, true);
            pipe.hang_up();
            drop(pipe);
            if quit || next.is_none() || shared.0.lock().expect("state").shutdown {
                current = next;
                break;
            }
            current = next;
        }
        shared.0.lock().expect("state").shutdown = true;
        // The directory handles must be closed before the pipe goes: a
        // client that sees the daemon gone may remove the work tree.
        for t in threads {
            let _ = t.join();
        }
        drop(current);
        Ok(0)
    }

    /// What a watched directory stands for.
    enum Kind {
        /// The work tree; `git_rel` is the git directory below it.
        WorkTree {
            git_rel: Option<String>,
            cookie_prefix: Option<String>,
        },
        /// A git directory outside the work tree.
        GitDir { cookie_prefix: String },
    }

    /// A directory opened for `ReadDirectoryChangesW`.
    struct Dir {
        h: Owned,
        ev: Owned,
    }

    impl Dir {
        fn open(path: &Path) -> io::Result<Dir> {
            let w: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
            // SAFETY: NUL-terminated name; default security.
            let h = unsafe {
                CreateFileW(
                    w.as_ptr(),
                    FILE_LIST_DIRECTORY | GENERIC_READ,
                    FILE_SHARE_ALL,
                    std::ptr::null(),
                    OPEN_EXISTING,
                    FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
                    std::ptr::null_mut(),
                )
            };
            if h == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            Ok(Dir {
                h: Owned(h),
                ev: event()?,
            })
        }

        fn run(self, shared: &Shared, root: &Path, kind: &Kind) {
            // DWORD-aligned buffer for the FILE_NOTIFY_INFORMATION records.
            let mut buf = vec![0u32; 64 * 1024 / 4];
            loop {
                let mut ov = Overlapped::new(self.ev.0);
                // SAFETY: `buf` and `ov` stay alive until the operation has
                // completed or been cancelled and waited for.
                let started = unsafe {
                    ResetEvent(self.ev.0);
                    ReadDirectoryChangesW(
                        self.h.0,
                        buf.as_mut_ptr().cast(),
                        (buf.len() * 4) as u32,
                        1,
                        NOTIFY_FILTER,
                        std::ptr::null_mut(),
                        &mut ov,
                        std::ptr::null(),
                    )
                };
                if started == 0 {
                    // The directory is gone.
                    gone(shared);
                    return;
                }
                loop {
                    // SAFETY: valid handles, see above.
                    let w = unsafe { WaitForSingleObject(self.ev.0, TICK) };
                    if w == WAIT_OBJECT_0 {
                        break;
                    }
                    if w != WAIT_TIMEOUT || shared.0.lock().expect("state").shutdown {
                        // SAFETY: cancel and wait, so `buf` is free again.
                        unsafe {
                            CancelIoEx(self.h.0, &mut ov);
                            let mut n = 0;
                            GetOverlappedResult(self.h.0, &mut ov, &mut n, 1);
                        }
                        return;
                    }
                }
                let Ok(n) = result(self.h.0, &mut ov, &[]) else {
                    gone(shared);
                    return;
                };
                let mut changed = Vec::new();
                let mut cookies = Vec::new();
                let mut shutdown = false;
                let overflow = n == 0;
                // SAFETY: the first `n` bytes of `buf` were written by the
                // system as a chain of FILE_NOTIFY_INFORMATION records.
                let bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
                let mut pos = 0;
                while pos + 12 <= bytes.len() {
                    let next = u32::from_ne_bytes(bytes[pos..pos + 4].try_into().expect("4"));
                    let action =
                        u32::from_ne_bytes(bytes[pos + 4..pos + 8].try_into().expect("4"));
                    let len = u32::from_ne_bytes(bytes[pos + 8..pos + 12].try_into().expect("4"))
                        as usize;
                    let name = &bytes[pos + 12..(pos + 12 + len).min(bytes.len())];
                    let units: Vec<u16> = name
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .map(|c| u16::from_ne_bytes(*c))
                        .collect();
                    let rel = String::from_utf16_lossy(&units).replace('\\', "/");
                    classify(
                        kind,
                        root,
                        action,
                        &rel,
                        &mut changed,
                        &mut cookies,
                        &mut shutdown,
                    );
                    if next == 0 {
                        break;
                    }
                    pos += next as usize;
                }
                let (lock, cvar) = &**shared;
                let mut st = lock.lock().expect("state");
                if overflow {
                    st.flush();
                }
                st.pending.extend(changed);
                st.cookies.extend(cookies);
                if shutdown {
                    st.shutdown = true;
                }
                cvar.notify_all();
            }
        }
    }

    /// A watched directory vanished or can no longer be watched.
    fn gone(shared: &Shared) {
        let (lock, cvar) = &**shared;
        lock.lock().expect("state").shutdown = true;
        cvar.notify_all();
    }

    /// Sorts one notification into changed paths, cookies and shutdown.
    fn classify(
        kind: &Kind,
        root: &Path,
        action: u32,
        rel: &str,
        changed: &mut Vec<Vec<u8>>,
        cookies: &mut Vec<Vec<u8>>,
        shutdown: &mut bool,
    ) {
        let (git_rel, cookie_prefix) = match kind {
            Kind::GitDir { cookie_prefix } => {
                if let Some(name) = rel.strip_prefix(cookie_prefix.as_str()) {
                    if action == FILE_ACTION_ADDED || action == FILE_ACTION_MODIFIED {
                        cookies.push(name.as_bytes().to_vec());
                    }
                }
                return;
            }
            Kind::WorkTree {
                git_rel,
                cookie_prefix,
            } => (git_rel.as_deref(), cookie_prefix.as_deref()),
        };
        if let Some(name) = cookie_prefix.and_then(|p| rel.strip_prefix(p)) {
            if action == FILE_ACTION_ADDED || action == FILE_ACTION_MODIFIED {
                cookies.push(name.as_bytes().to_vec());
            }
            return;
        }
        let in_git = |g: &str| rel == g || rel.strip_prefix(g).is_some_and(|r| r.starts_with('/'));
        let top = rel.split('/').next().unwrap_or(rel);
        let dot_git = is_dot_git(top);
        if dot_git || git_rel.is_some_and(in_git) {
            // The repository itself going away or being renamed ends the
            // daemon (a rename event may carry the 8.3 name `GIT~1`); what
            // happens inside it is not reported.
            if ((dot_git && top == rel) || git_rel == Some(rel))
                && (action == FILE_ACTION_REMOVED || action == FILE_ACTION_RENAMED_OLD_NAME)
            {
                *shutdown = true;
            }
            return;
        }
        let full = root.join(rel);
        let is_dir = std::fs::symlink_metadata(&full).is_ok_and(|m| m.is_dir());
        // A directory whose entries changed is "modified" too; its entries
        // are reported themselves.
        if action == FILE_ACTION_MODIFIED && is_dir {
            return;
        }
        trace_event(rel.as_bytes());
        changed.push(rel.as_bytes().to_vec());
        if is_dir && (action == FILE_ACTION_ADDED || action == FILE_ACTION_RENAMED_NEW_NAME) {
            // What was moved or created into the new directory before the
            // watcher could see it.
            let mut found = Vec::new();
            list_tree(&full, rel, &mut found);
            for f in found {
                trace_event(&f);
                changed.push(f);
            }
        }
    }

    /// `.git`, as spelled on a case-insensitive file system or as the
    /// 8.3 short name (`GIT~1`) NTFS gives it.
    fn is_dot_git(name: &str) -> bool {
        name.eq_ignore_ascii_case(".git")
            || name
                .get(..4)
                .zip(name.get(4..))
                .is_some_and(|(a, n)| {
                    a.eq_ignore_ascii_case("git~")
                        && !n.is_empty()
                        && n.bytes().all(|b| b.is_ascii_digit())
                })
    }

    /// Everything below `dir` (named `rel` from the top), as slash paths.
    fn list_tree(dir: &Path, rel: &str, found: &mut Vec<Vec<u8>>) {
        let Ok(rd) = std::fs::read_dir(dir) else {
            return;
        };
        for e in rd.flatten() {
            let child = format!("{rel}/{}", e.file_name().to_string_lossy());
            found.push(child.as_bytes().to_vec());
            if e.file_type().is_ok_and(|t| t.is_dir()) {
                list_tree(&e.path(), &child, found);
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
mod imp {
    use std::path::Path;

    use crate::messages::helpers as msg;
    use crate::prelude::*;

    pub fn is_running(_socket: &Path) -> bool {
        false
    }

    pub fn start(_work_tree: &str, _socket: &Path, _threads: i64, _timeout: u64) -> CmdResult {
        Err(Die::Fatal(msg::FSMONITOR_NOT_SUPPORTED.to_owned()))
    }

    pub fn serve(_work_tree: &str, _git_dir: &Path, _socket: &Path, _detach: bool) -> CmdResult {
        Err(Die::Fatal(msg::FSMONITOR_NOT_SUPPORTED.to_owned()))
    }

    pub fn stop(_socket: &Path) {}
}
