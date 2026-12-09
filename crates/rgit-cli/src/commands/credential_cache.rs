// SPDX-License-Identifier: MIT
//! `git credential-cache [--timeout=<n>] [--socket=<path>] <action>`
//! (Documentation/git-credential-cache.adoc): the client of
//! `git credential-cache--daemon`.
//!
//! Behaviour observed with git 2.56:
//!
//! - The request is `action=<action>`, `timeout=<n>` and the client's
//!   standard input unchanged (nothing for `exit`); the answer is copied
//!   to standard output.
//! - Only `store` starts a daemon when none answers; `get`, `erase` and
//!   `exit` without a daemon do nothing. Unknown actions are ignored.
//! - The default socket is `~/.git-credential-cache/socket` if that
//!   directory exists, else `$XDG_CACHE_HOME/git/credential/socket`
//!   (`~/.cache/...` when unset or empty).

use std::io::{self, Read};
use std::path::{Path, PathBuf};

use rgit_transport::credential::cache;
use rgit_transport::messages as msg;

use crate::prelude::*;

pub fn run(_ctx: &mut Context, argv: &[String]) -> CmdResult {
    let timeout = Cell::new(cache::DEFAULT_TIMEOUT as i32);
    let socket: RefCell<Option<String>> = RefCell::new(None);
    let mut parser = Parser::new(
        &[msg::CREDENTIAL_CACHE_USAGE],
        vec![
            Opt::integer(None, "timeout", &timeout, msg::CREDENTIAL_CACHE_HELP_TIMEOUT),
            Opt::string(None, "socket", &socket, "path", msg::CREDENTIAL_CACHE_HELP_SOCKET),
        ],
    );
    let args = parser.parse(argv)?.args;
    let Some(action) = args.first().cloned() else {
        return Err(parser.usage_error().into());
    };
    drop(parser);
    let socket = match socket.borrow().clone() {
        Some(s) => PathBuf::from(s),
        None => default_socket(),
    };
    let timeout = i64::from(timeout.get());
    match action.as_str() {
        "exit" => imp::send(&socket, &cache::encode_request("exit", timeout, b""), false),
        "get" | "erase" | "store" => {
            let mut input = Vec::new();
            io::stdin()
                .lock()
                .read_to_end(&mut input)
                .map_err(|e| Die::Fatal(crate::global::strerror(&e)))?;
            let request = cache::encode_request(&action, timeout, &input);
            imp::send(&socket, &request, action == "store")
        }
        _ => Ok(0),
    }
}

/// Where the daemon listens unless `--socket` is given.
pub fn default_socket() -> PathBuf {
    let home = std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .unwrap_or_default();
    let legacy = home.join(".git-credential-cache");
    if legacy.is_dir() {
        return legacy.join("socket");
    }
    let base = match std::env::var_os("XDG_CACHE_HOME").filter(|x| !x.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => home.join(".cache"),
    };
    base.join(Path::new("git/credential/socket"))
}

#[cfg(unix)]
pub(crate) mod imp {
    use crate::argv::CommandArgs as _;
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::unix::net::UnixStream;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use rgit_transport::messages as msg;

    use crate::global::strerror;
    use crate::prelude::*;

    /// Send `request` and copy the answer to standard output. Without a
    /// daemon, start one if `spawn` is set, else do nothing.
    pub fn send(socket: &Path, request: &[u8], spawn: bool) -> CmdResult {
        let connect = || with_short_path(socket, |p| UnixStream::connect(p));
        let mut stream = match connect() {
            Ok(s) => s,
            Err(_) if !spawn => return Ok(0),
            Err(_) => {
                start_daemon(socket)?;
                connect().map_err(|e| Die::Fatal(msg::cache_unable_to_connect(&strerror(&e))))?
            }
        };
        let _ = stream.write_all(request);
        let _ = stream.shutdown(Shutdown::Write);
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        let mut out = rgit_fs::stdio::stdout().lock();
        let _ = out.write_all(&answer);
        let _ = out.flush();
        Ok(0)
    }

    /// Longest socket path `sockaddr_un` holds (with its NUL).
    const MAX_SOCKET_PATH: usize = 107;

    /// Run `f` with `socket`, or, if the path is too long for a socket
    /// address, from inside its directory with just the file name (the
    /// working directory is restored afterwards).
    pub(crate) fn with_short_path<T>(
        socket: &Path,
        f: impl FnOnce(&Path) -> io::Result<T>,
    ) -> io::Result<T> {
        use std::os::unix::ffi::OsStrExt;
        let (Some(dir), Some(name)) = (socket.parent(), socket.file_name()) else {
            return f(socket);
        };
        if socket.as_os_str().as_bytes().len() <= MAX_SOCKET_PATH {
            return f(socket);
        }
        let old = rgit_fs::path::current_dir()?;
        std::env::set_current_dir(dir)?;
        let result = f(Path::new(name));
        let _ = std::env::set_current_dir(old);
        result
    }

    /// Start `credential-cache--daemon` and wait until it says `ok`. The
    /// daemon keeps running after this process exits.
    fn start_daemon(socket: &Path) -> Result<(), Die> {
        let exe = rgit_fs::spawn::self_exe().map_err(|e| Die::Fatal(strerror(&e)))?;
        let mut child = Command::new(exe)
            .raw_arg("credential-cache--daemon")
            .raw_arg(socket)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .spawn()
            .map_err(|e| Die::Fatal(msg::cache_daemon_did_not_start(&strerror(&e))))?;
        let mut said = Vec::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_end(&mut said);
        }
        if said != b"ok\n" {
            // The daemon failed (and has exited or is about to): reap it.
            let _ = child.wait();
            let said = String::from_utf8_lossy(&said);
            return Err(Die::Fatal(msg::cache_daemon_did_not_start(
                said.trim_end_matches('\n'),
            )));
        }
        Ok(())
    }
}

/// Unix domain sockets on Windows (10 and later), as Git for Windows
/// uses them for `credential-cache` (observed: the socket is a file below
/// `~/.cache/git/credential`, a reparse point). The standard library has
/// no such sockets on Windows yet, so the few Winsock calls are made here;
/// a connected socket is handed to `TcpStream`, whose reading, writing,
/// time-outs and `shutdown` do not look at the address family.
#[cfg(windows)]
pub(crate) mod afunix {
    use std::ffi::c_void;
    use std::io;
    use std::net::TcpStream;
    use std::os::windows::io::FromRawSocket;
    use std::path::Path;
    use std::time::Duration;

    type Socket = usize;
    const AF_UNIX: i32 = 1;
    const SOCK_STREAM: i32 = 1;
    const INVALID_SOCKET: Socket = !0;
    const POLLRDNORM: i16 = 0x0100;
    /// Longest socket path (`sockaddr_un.sun_path`) with its NUL.
    const MAX_SOCKET_PATH: usize = 108;

    #[repr(C)]
    struct SockAddrUn {
        family: u16,
        path: [u8; MAX_SOCKET_PATH],
    }

    #[repr(C)]
    struct PollFd {
        fd: Socket,
        events: i16,
        revents: i16,
    }

    #[link(name = "ws2_32")]
    unsafe extern "system" {
        fn WSAStartup(version: u16, data: *mut c_void) -> i32;
        fn WSAGetLastError() -> i32;
        fn socket(af: i32, kind: i32, protocol: i32) -> Socket;
        fn bind(s: Socket, addr: *const SockAddrUn, len: i32) -> i32;
        fn listen(s: Socket, backlog: i32) -> i32;
        fn accept(s: Socket, addr: *mut c_void, len: *mut i32) -> Socket;
        fn connect(s: Socket, addr: *const SockAddrUn, len: i32) -> i32;
        fn closesocket(s: Socket) -> i32;
        fn WSAPoll(fds: *mut PollFd, count: u32, timeout: i32) -> i32;
    }

    fn last_error() -> io::Error {
        // SAFETY: reads the calling thread's Winsock error.
        io::Error::from_raw_os_error(unsafe { WSAGetLastError() })
    }

    fn startup() {
        static INIT: std::sync::Once = std::sync::Once::new();
        INIT.call_once(|| {
            // WSADATA is 408 bytes on 64-bit Windows.
            let mut data = [0u64; 64];
            // SAFETY: the buffer is larger than WSADATA; version 2.2.
            unsafe { WSAStartup(0x0202, data.as_mut_ptr().cast()) };
        });
    }

    fn address(path: &Path) -> io::Result<(SockAddrUn, i32)> {
        let text = path
            .to_str()
            .ok_or_else(|| io::Error::from(io::ErrorKind::InvalidInput))?
            .replace('/', "\\");
        let bytes = text.as_bytes();
        if bytes.len() >= MAX_SOCKET_PATH || bytes.contains(&0) {
            return Err(io::Error::from(io::ErrorKind::InvalidInput));
        }
        let mut addr = SockAddrUn {
            family: AF_UNIX as u16,
            path: [0; MAX_SOCKET_PATH],
        };
        addr.path[..bytes.len()].copy_from_slice(bytes);
        Ok((addr, (2 + bytes.len() + 1) as i32))
    }

    fn new_socket() -> io::Result<Socket> {
        startup();
        // SAFETY: plain Winsock call.
        let s = unsafe { socket(AF_UNIX, SOCK_STREAM, 0) };
        if s == INVALID_SOCKET {
            Err(last_error())
        } else {
            Ok(s)
        }
    }

    /// Connects to the socket at `path`.
    pub fn connect_to(path: &Path) -> io::Result<TcpStream> {
        let (addr, len) = address(path)?;
        let s = new_socket()?;
        // SAFETY: `addr` is a valid address of `len` bytes.
        if unsafe { connect(s, &addr, len) } != 0 {
            let e = last_error();
            // SAFETY: `s` is ours and not used again.
            unsafe { closesocket(s) };
            return Err(e);
        }
        // SAFETY: `s` is a connected socket that nothing else owns.
        Ok(unsafe { TcpStream::from_raw_socket(s as u64) })
    }

    /// A socket that accepts connections.
    pub struct Listener(Socket);

    impl Listener {
        pub fn bind(path: &Path) -> io::Result<Listener> {
            let (addr, len) = address(path)?;
            let s = new_socket()?;
            let listener = Listener(s);
            // SAFETY: `addr` is a valid address of `len` bytes.
            if unsafe { bind(s, &addr, len) } != 0 || unsafe { listen(s, 128) } != 0 {
                return Err(last_error());
            }
            Ok(listener)
        }

        /// The next connection, or `None` when nobody connects within `wait`.
        pub fn accept_within(&self, wait: Duration) -> io::Result<Option<TcpStream>> {
            let mut fds = PollFd {
                fd: self.0,
                events: POLLRDNORM,
                revents: 0,
            };
            let ms = i32::try_from(wait.as_millis().saturating_add(1)).unwrap_or(i32::MAX);
            // SAFETY: one valid `PollFd` for the duration of the call.
            let n = unsafe { WSAPoll(&mut fds, 1, ms) };
            if n < 0 {
                return Err(last_error());
            }
            if n == 0 || fds.revents & POLLRDNORM == 0 {
                return Ok(None);
            }
            // SAFETY: a listening socket; the peer address is not wanted.
            let c = unsafe { accept(self.0, std::ptr::null_mut(), std::ptr::null_mut()) };
            if c == INVALID_SOCKET {
                return Err(last_error());
            }
            // SAFETY: `c` is a connected socket that nothing else owns.
            Ok(Some(unsafe { TcpStream::from_raw_socket(c as u64) }))
        }
    }

    impl Drop for Listener {
        fn drop(&mut self) {
            // SAFETY: the socket is ours.
            unsafe { closesocket(self.0) };
        }
    }

    /// Runs `f` with `socket`, or, if the path is too long for a socket
    /// address, from inside its directory with just the file name.
    pub fn with_short_path<T>(
        socket: &Path,
        f: impl FnOnce(&Path) -> io::Result<T>,
    ) -> io::Result<T> {
        let (Some(dir), Some(name)) = (socket.parent(), socket.file_name()) else {
            return f(socket);
        };
        if socket.as_os_str().len() < MAX_SOCKET_PATH {
            return f(socket);
        }
        let old = rgit_fs::path::current_dir()?;
        std::env::set_current_dir(dir)?;
        let result = f(Path::new(name));
        let _ = std::env::set_current_dir(old);
        result
    }
}

#[cfg(windows)]
pub(crate) mod imp {
    use std::io::{self, Read, Write};
    use std::net::Shutdown;
    use std::os::windows::process::CommandExt as _;
    use std::path::Path;
    use std::process::{Command, Stdio};

    use rgit_transport::messages as msg;

    use super::afunix;
    use crate::global::strerror;
    use crate::prelude::*;

    /// `DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP`: the daemon keeps
    /// running after the console of the client is gone, and Ctrl+C of the
    /// client does not reach it.
    const DAEMON_FLAGS: u32 = 0x0000_0008 | 0x0000_0200;

    /// Send `request` and copy the answer to standard output. Without a
    /// daemon, start one if `spawn` is set, else do nothing.
    pub fn send(socket: &Path, request: &[u8], spawn: bool) -> CmdResult {
        let connect = || afunix::with_short_path(socket, afunix::connect_to);
        let mut stream = match connect() {
            Ok(s) => s,
            Err(_) if !spawn => return Ok(0),
            Err(_) => {
                start_daemon(socket)?;
                connect().map_err(|e| Die::Fatal(msg::cache_unable_to_connect(&strerror(&e))))?
            }
        };
        let _ = stream.write_all(request);
        let _ = stream.shutdown(Shutdown::Write);
        let mut answer = Vec::new();
        let _ = stream.read_to_end(&mut answer);
        let mut out = io::stdout().lock();
        let _ = out.write_all(&answer);
        let _ = out.flush();
        Ok(0)
    }

    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut std::ffi::c_void;
        fn SetHandleInformation(handle: *mut std::ffi::c_void, mask: u32, flags: u32) -> i32;
    }

    /// The daemon must not inherit our standard handles: whoever reads our
    /// output or error through a pipe would wait for the daemon to end
    /// before it sees the end of the pipe. (The daemon gets the handles
    /// that [`Stdio`] hands it, and no other.)
    fn make_std_handles_private() {
        for which in [-10i32, -11, -12] {
            // SAFETY: clears the inherit flag of this process's own
            // standard handles; a missing handle is ignored.
            unsafe {
                let h = GetStdHandle(which as u32);
                if !h.is_null() && h as isize != -1 {
                    SetHandleInformation(h, 1, 0);
                }
            }
        }
    }

    /// Start `credential-cache--daemon` and wait until it says `ok`.
    fn start_daemon(socket: &Path) -> Result<(), Die> {
        let exe = rgit_fs::spawn::self_exe().map_err(|e| Die::Fatal(strerror(&e)))?;
        make_std_handles_private();
        let mut child = Command::new(exe)
            .arg("credential-cache--daemon")
            .arg(socket)
            .creation_flags(DAEMON_FLAGS)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|e| Die::Fatal(msg::cache_daemon_did_not_start(&strerror(&e))))?;
        let mut said = Vec::new();
        if let Some(mut out) = child.stdout.take() {
            let _ = out.read_to_end(&mut said);
        }
        if said != b"ok\n" {
            let _ = child.wait();
            let said = String::from_utf8_lossy(&said);
            return Err(Die::Fatal(msg::cache_daemon_did_not_start(
                said.trim_end_matches('\n'),
            )));
        }
        Ok(())
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    use std::path::Path;

    use crate::prelude::*;

    pub fn send(_socket: &Path, _request: &[u8], _spawn: bool) -> CmdResult {
        Err(Die::Fatal(
            rgit_transport::messages::CACHE_NO_UNIX_SOCKETS.into(),
        ))
    }
}
