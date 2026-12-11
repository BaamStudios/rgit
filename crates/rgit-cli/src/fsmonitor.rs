// SPDX-License-Identifier: MIT

//! The file system monitor client (git-config(1) `core.fsmonitor`,
//! githooks(5) `fsmonitor-watchman`, gitformat-index(5) "File System
//! Monitor cache"): after the index is read, the monitor is asked what
//! changed since the token stored in the `FSMN` extension, and only the
//! entries (and untracked cache directories) it names are checked again.
//!
//! The monitor is a hook (protocol version 2: `<hook> 2 <token>` prints
//! the new token, a NUL and NUL-terminated paths; version 1:
//! `<hook> 1 <nanoseconds>` prints the paths) or, with `core.fsmonitor`
//! true, the built-in `fsmonitor--daemon`, asked over its socket.

use std::path::{Path, PathBuf};
use std::process::Stdio;

use rgit_index::Index;

use crate::messages::fsmonitor as msg;
use crate::repository::Repo;

/// What `core.fsmonitor` asks for.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setting {
    /// No file system monitor.
    Off,
    /// A hook command (shell syntax allowed).
    Hook(String),
    /// The built-in daemon.
    Builtin,
}

/// `core.fsmonitor` as configured, without checking the repository.
pub fn configured(config: &rgit_config::ConfigSet) -> Setting {
    let Some(entry) = config.get("core.fsmonitor") else {
        return Setting::Off;
    };
    let Ok(value) = entry.string() else {
        // `core.fsmonitor` without a value: true.
        return Setting::Builtin;
    };
    let bytes: &[u8] = value.as_ref();
    match rgit_config::value::parse_bool(Some(bytes)) {
        Some(true) => Setting::Builtin,
        Some(false) => Setting::Off,
        None => Setting::Hook(String::from_utf8_lossy(bytes).into_owned()),
    }
}

/// The monitor in use for `repo`: none in a bare repository.
pub fn setting(repo: &Repo) -> Setting {
    if repo.setup.work_tree.is_none() {
        return Setting::Off;
    }
    configured(&repo.config)
}

/// Whether a monitor is in use, so that entries it vouches for need not
/// be checked.
pub fn enabled(repo: &Repo) -> bool {
    setting(repo) != Setting::Off
}

/// git's message for a repository the monitor cannot work with.
pub fn incompatible(repo: &Repo) -> Option<String> {
    if repo.setup.work_tree.is_none() {
        let dir = repo.setup.cwd.join(&repo.setup.git_dir);
        let dir = normalize(&dir);
        return Some(msg::bare_incompatible(&dir.display().to_string()));
    }
    None
}

/// `path` without `.` components and a trailing slash.
pub(crate) fn normalize(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                out.pop();
            }
            c => out.push(c),
        }
    }
    // git prints the work tree of the daemon with slashes on Windows.
    rgit_fs::path::to_slash(out)
}

fn now_ns() -> String {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0)
        .to_string()
}

/// The answer of a monitor: the new token and the changed paths, or on
/// failure the token to store instead.
type Answer = Result<(Vec<u8>, Vec<Vec<u8>>), Vec<u8>>;

/// Applies the monitor to a freshly read `index` (git's tweak and refresh
/// of the fsmonitor data): drops the extension when no monitor is used,
/// adds it when one is, and invalidates what the monitor reports.
pub fn after_read(repo: &Repo, index: &mut Index) {
    let setting = setting(repo);
    if setting == Setting::Off {
        if index.fsmonitor_token().is_some() {
            index.set_fsmonitor_token(None);
            repo.fsmonitor_changed.set(true);
        }
        return;
    }
    let previous = index.fsmonitor_token().map(<[u8]>::to_vec);
    if previous.is_some() {
        rgit_trace::trace!(rgit_trace::TRACE_FSMONITOR, "{}", msg::READ_EXTENSION_OK);
    }
    let since = previous.clone().unwrap_or_else(|| now_ns().into_bytes());
    let answer = match &setting {
        Setting::Hook(cmd) => query_hook(repo, cmd, &since),
        Setting::Builtin => query_daemon(repo, &since),
        Setting::Off => unreachable!(),
    };
    let token = match answer {
        Ok((token, paths)) => {
            let trivial = paths.iter().any(|p| p == b"/");
            if trivial || previous.is_none() {
                invalidate_all(index);
            } else {
                let icase = repo
                    .config
                    .bool("core.ignorecase")
                    .ok()
                    .flatten()
                    .unwrap_or(false);
                let mut folded = Folded::default();
                let mut reported = repo.fsmonitor_reported.borrow_mut();
                for p in &paths {
                    invalidate(index, p, icase.then_some(&mut folded), &mut reported);
                }
                index.set_fsmonitor_has_run(true);
            }
            token
        }
        Err(token) => {
            invalidate_all(index);
            token
        }
    };
    index.set_fsmonitor_token(Some(token));
    repo.fsmonitor_changed.set(true);
}

/// Everything is dirty: the entries, and the untracked cache, whose
/// records may predate the new token.
fn invalidate_all(index: &mut Index) {
    index.invalidate_fsmonitor();
    if let Some(root) = index.untracked_cache_mut().and_then(|uc| uc.root.as_mut()) {
        root.invalidate_all();
    }
}

/// Adds the extension (`update-index --fsmonitor` without a configured
/// monitor): every entry is dirty.
pub fn add(index: &mut Index) {
    if index.fsmonitor_token().is_none() {
        invalidate_all(index);
        index.set_fsmonitor_token(Some(now_ns().into_bytes()));
    }
}

/// The index paths in ASCII lower case, to find the entry a monitor on a
/// case-insensitive file system means with the spelling it observed on
/// disk; built when first needed.
#[derive(Default)]
struct Folded {
    /// Lower-case path and position in the index, sorted.
    names: Vec<(Vec<u8>, usize)>,
    /// The number of entries it was built for.
    len: Option<usize>,
}

impl Folded {
    /// Positions of the entries named `path` or below it, ignoring case,
    /// and the spelling of `path` in the index.
    fn lookup(&mut self, index: &Index, path: &[u8]) -> (Vec<usize>, Option<Vec<u8>>) {
        if self.len != Some(index.len()) {
            self.names = index
                .entries()
                .iter()
                .enumerate()
                .map(|(i, e)| (e.path().to_ascii_lowercase(), i))
                .collect();
            self.names.sort();
            self.len = Some(index.len());
        }
        let lower = path.to_ascii_lowercase();
        let mut dir = lower.clone();
        dir.push(b'/');
        let first = self
            .names
            .partition_point(|(n, _)| n.as_slice() < lower.as_slice());
        let mut found = Vec::new();
        let mut spelled = None;
        for (n, pos) in &self.names[first..] {
            if !n.starts_with(&lower) {
                break;
            }
            if *n != lower && !n.starts_with(&dir) {
                continue;
            }
            if spelled.is_none() {
                spelled = index
                    .entries()
                    .get(*pos)
                    .map(|e| e.path()[..path.len()].to_vec());
            }
            found.push(*pos);
        }
        (found, spelled)
    }
}

/// Invalidates the entries at or below `path` (a trailing slash names a
/// directory) and the untracked cache directories leading to it. With
/// `folded` (`core.ignoreCase`) a path that matches no entry is looked up
/// again ignoring case, as the monitor reports the spelling found on disk.
fn invalidate(
    index: &mut Index,
    path: &[u8],
    folded: Option<&mut Folded>,
    reported: &mut std::collections::HashSet<Vec<u8>>,
) {
    let path = path.strip_suffix(b"/").unwrap_or(path);
    if path.is_empty() || path == b".git" || path.starts_with(b".git/") {
        return;
    }
    // A path inside a sparse directory entry needs the full index.
    crate::sparse_index::expand_for_path(path);
    let exact = index.path_range(path);
    let below = index.dir_range(path);
    let pos = match index.position(path, rgit_index::Stage::MERGED) {
        Ok(i) => i as i64,
        Err(i) => -(i as i64) - 1,
    };
    rgit_trace::trace!(
        rgit_trace::TRACE_FSMONITOR,
        "{}",
        msg::refresh_callback(&String::from_utf8_lossy(path), pos)
    );
    let mut positions: Vec<usize> = exact.chain(below).collect();
    let mut cache_path = path.to_vec();
    if positions.is_empty() {
        if let Some(folded) = folded {
            let (found, spelled) = folded.lookup(index, path);
            if let Some(spelled) = spelled {
                rgit_trace::trace!(
                    rgit_trace::TRACE_FSMONITOR,
                    "{}",
                    msg::refresh_callback_map(
                        &String::from_utf8_lossy(path),
                        &String::from_utf8_lossy(&spelled)
                    )
                );
                cache_path = spelled;
            }
            positions = found;
        }
    }
    for pos in positions {
        if let Some(e) = index.entry_mut(pos) {
            e.set_fsmonitor_valid(false);
            reported.insert(e.path().to_vec());
        }
    }
    if let Some(uc) = index.untracked_cache_mut() {
        // Like git, a reported name invalidates the directories leading to
        // it, as for a file: a directory named itself is not read again.
        uc.invalidate_path(&cache_path);
    }
}

/// Splits NUL-terminated paths.
fn split_paths(data: &[u8]) -> Vec<Vec<u8>> {
    data.split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(<[u8]>::to_vec)
        .collect()
}

fn query_hook(repo: &Repo, cmd: &str, since: &[u8]) -> Answer {
    let now = now_ns();
    let versions: &[u32] = match repo.config.int("core.fsmonitorhookversion") {
        Ok(Some(1)) => &[1],
        Ok(Some(2)) => &[2],
        Ok(Some(v)) => {
            eprintln!("warning: {}", msg::invalid_hook_version(v));
            &[2, 1]
        }
        _ => &[2, 1],
    };
    let _region = rgit_trace::trace2::region("fsm_hook", "query", true);
    let root = repo
        .setup
        .cwd
        .join(repo.setup.work_tree.as_deref().unwrap_or(Path::new(".")));
    for &v in versions {
        let version = v.to_string();
        let token_arg = if v == 1 {
            std::ffi::OsString::from(&now)
        } else {
            std::ffi::OsString::from(String::from_utf8_lossy(since).into_owned())
        };
        let args = [std::ffi::OsStr::new(&version), token_arg.as_os_str()];
        let mut c = rgit_ident::editor::shell_command(cmd, &args);
        c.current_dir(&root)
            .stdin(Stdio::null())
            .stdout(Stdio::piped());
        let out = match c.output() {
            Ok(o) => o,
            Err(e) => {
                eprintln!(
                    "fatal: {}",
                    msg::cannot_exec(cmd, &crate::global::strerror(&e))
                );
                continue;
            }
        };
        if !out.status.success() {
            continue;
        }
        if v == 1 {
            return Ok((now.into_bytes(), split_paths(&out.stdout)));
        }
        let nul = out.stdout.iter().position(|&b| b == 0);
        let token = nul.map_or(&out.stdout[..], |n| &out.stdout[..n]);
        if token.is_empty() {
            eprintln!("warning: {}", msg::EMPTY_TOKEN);
            return Err(Vec::new());
        }
        let rest = nul.map_or(&[][..], |n| &out.stdout[n + 1..]);
        return Ok((token.to_vec(), split_paths(rest)));
    }
    Err(now.into_bytes())
}

/// The socket of the built-in daemon of the repository at `git_dir`.
pub fn socket_path(git_dir: &Path) -> PathBuf {
    git_dir.join("fsmonitor--daemon.ipc")
}

/// The named pipe of the daemon whose "socket" is `socket` (Windows): the
/// path with the drive colon replaced by `_` and slashes by backslashes,
/// below `\\.\pipe\`, as Git for Windows names it.
#[cfg(windows)]
pub fn pipe_name(socket: &Path) -> String {
    let mut name = String::from(r"\\.\pipe\");
    for c in socket.to_string_lossy().chars() {
        name.push(match c {
            ':' => '_',
            '/' => '\\',
            c => c,
        });
    }
    name
}

/// Connects to the daemon at `socket`; fails when none is listening.
#[cfg(unix)]
fn ipc_connect(socket: &Path) -> std::io::Result<std::os::unix::net::UnixStream> {
    crate::commands::credential_cache::imp::with_short_path(socket, |p| {
        std::os::unix::net::UnixStream::connect(p)
    })
}

/// Connects to the daemon at `socket`; fails when none is listening. A
/// daemon whose instances are all busy is waited for (ERROR_PIPE_BUSY).
#[cfg(windows)]
fn ipc_connect(socket: &Path) -> std::io::Result<std::fs::File> {
    const ERROR_PIPE_BUSY: i32 = 231;
    let name = pipe_name(socket);
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        match std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(&name)
        {
            Err(e)
                if e.raw_os_error() == Some(ERROR_PIPE_BUSY)
                    && std::time::Instant::now() < deadline =>
            {
                std::thread::sleep(std::time::Duration::from_millis(10));
            }
            other => return other,
        }
    }
}

/// One request to the daemon at `socket` (a pkt-line and a flush); the
/// concatenated payload of its answer.
#[cfg(any(unix, windows))]
pub fn ipc_request(socket: &Path, request: &[u8]) -> std::io::Result<Vec<u8>> {
    use std::io::{Read, Write};
    let mut s = ipc_connect(socket)?;
    let mut out = Vec::with_capacity(request.len() + 8);
    if !request.is_empty() {
        out.extend_from_slice(format!("{:04x}", request.len() + 4).as_bytes());
        out.extend_from_slice(request);
    }
    out.extend_from_slice(b"0000");
    s.write_all(&out)?;
    // Read with a buffer larger than any pkt-line: a message-mode pipe fails
    // a read that is shorter than the message (ERROR_MORE_DATA). The answer
    // ends with the flush packet; a daemon that hangs up on a pipe may make
    // the next read fail instead of returning end of file.
    let mut data = Vec::new();
    let mut buf = vec![0u8; 70000];
    loop {
        let n = match s.read(&mut buf) {
            Ok(n) => n,
            Err(e) if !data.is_empty() && e.kind() != std::io::ErrorKind::Interrupted => 0,
            Err(e) => return Err(e),
        };
        if n == 0 {
            break;
        }
        data.extend_from_slice(&buf[..n]);
        if let Some(payload) = pkt_payload(&data)? {
            return Ok(payload);
        }
    }
    Err(std::io::Error::other("truncated answer"))
}

/// The concatenated payload of the pkt-lines in `data` up to the flush
/// packet; `None` while the flush has not arrived.
#[cfg(any(unix, windows))]
fn pkt_payload(data: &[u8]) -> std::io::Result<Option<Vec<u8>>> {
    let mut payload = Vec::new();
    let mut pos = 0;
    while pos + 4 <= data.len() {
        let len = std::str::from_utf8(&data[pos..pos + 4])
            .ok()
            .and_then(|h| usize::from_str_radix(h, 16).ok())
            .ok_or_else(|| std::io::Error::other("bad pkt-line"))?;
        if len == 0 {
            return Ok(Some(payload));
        }
        if len < 4 {
            return Err(std::io::Error::other("bad pkt-line"));
        }
        if pos + len > data.len() {
            break;
        }
        payload.extend_from_slice(&data[pos + 4..pos + len]);
        pos += len;
    }
    Ok(None)
}

#[cfg(not(any(unix, windows)))]
pub fn ipc_request(_socket: &Path, _request: &[u8]) -> std::io::Result<Vec<u8>> {
    Err(std::io::Error::other("unsupported"))
}

/// Starts the daemon in the background (as git does when a command finds
/// none running) and waits until it answers.
fn start_daemon(repo: &Repo) -> bool {
    let Ok(exe) = rgit_fs::spawn::self_exe() else {
        return false;
    };
    let mut c = std::process::Command::new(exe);
    c.args(["fsmonitor--daemon", "start"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    if let Some(wt) = &repo.setup.work_tree {
        c.current_dir(repo.setup.cwd.join(wt));
    }
    let info = rgit_trace::trace2::ChildInfo::default();
    without_inherited_std_handles(|| {
        rgit_trace::trace2::status(&mut c, info, &["git", "fsmonitor--daemon", "start"])
            .is_ok_and(|s| s.success())
    })
}

/// Runs `f`, which starts the background daemon, with the standard handles
/// of this process closed to inheritance (Windows): a child that inherits
/// the pipe a caller reads our output from would keep it open for as long
/// as it runs, and the caller would wait for the end of the output forever.
#[cfg(windows)]
pub(crate) fn without_inherited_std_handles<T>(f: impl FnOnce() -> T) -> T {
    use std::ffi::c_void;
    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn GetHandleInformation(handle: *mut c_void, flags: *mut u32) -> i32;
        fn SetHandleInformation(handle: *mut c_void, mask: u32, flags: u32) -> i32;
    }
    const HANDLE_FLAG_INHERIT: u32 = 1;
    let mut changed = Vec::new();
    // STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, STD_ERROR_HANDLE: -10, -11, -12.
    for which in [-10i32, -11, -12] {
        // SAFETY: plain Win32 calls on the process's own standard handles.
        unsafe {
            let h = GetStdHandle(which as u32);
            let mut flags = 0u32;
            if !h.is_null()
                && h as isize != -1
                && GetHandleInformation(h, &mut flags) != 0
                && flags & HANDLE_FLAG_INHERIT != 0
                && SetHandleInformation(h, HANDLE_FLAG_INHERIT, 0) != 0
            {
                changed.push(h);
            }
        }
    }
    let result = f();
    for h in changed {
        // SAFETY: the handles are still open, we only changed a flag.
        unsafe {
            SetHandleInformation(h, HANDLE_FLAG_INHERIT, HANDLE_FLAG_INHERIT);
        }
    }
    result
}

#[cfg(not(windows))]
pub(crate) fn without_inherited_std_handles<T>(f: impl FnOnce() -> T) -> T {
    f()
}

fn query_daemon(repo: &Repo, since: &[u8]) -> Answer {
    let now = now_ns().into_bytes();
    let socket = socket_path(&normalize(&repo.setup.cwd.join(&repo.setup.git_dir)));
    let answer = match ipc_request(&socket, since) {
        Ok(a) => a,
        Err(_) => {
            if !start_daemon(repo) {
                return Err(now);
            }
            match ipc_request(&socket, since) {
                Ok(a) => a,
                Err(_) => return Err(now),
            }
        }
    };
    rgit_trace::trace2::data(
        "fsm_client",
        "query/response-length",
        &answer.len().to_string(),
        true,
    );
    let Some(nul) = answer.iter().position(|&b| b == 0) else {
        return Err(now);
    };
    Ok((answer[..nul].to_vec(), split_paths(&answer[nul + 1..])))
}
