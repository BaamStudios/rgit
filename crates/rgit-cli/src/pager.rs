// SPDX-License-Identifier: MIT
//! The pager (Documentation/config/pager.adoc, `core.pager` in
//! Documentation/config/core.adoc, `--paginate` and `GIT_PAGER` in
//! Documentation/git.adoc).
//!
//! Behaviour, checked against the `git` binary:
//!
//! * The pager runs only when stdout is a terminal. Its command is
//!   `$GIT_PAGER`, then `pager.<cmd>` (when it is not a boolean and
//!   `--paginate` was not given), then `core.pager`, `$PAGER` and `less`; an empty command or `cat` means no
//!   pager. The command goes through the shell when it contains shell
//!   syntax.
//! * `LESS=FRX` and `LV=-c` are added to the pager's environment when they
//!   are unset.
//! * Our stdout (and stderr, when it is a terminal) is redirected into the
//!   pager. Commands started later see `GIT_PAGER_IN_USE=true`; after
//!   `--no-pager` or with `pager.<cmd>` false they see `GIT_PAGER=cat`.
//! * At exit both are closed and we wait for the pager; its exit status
//!   does not change ours. A signal (also SIGPIPE when the pager quit
//!   early) waits for the pager as well and then kills us with the same
//!   signal.
//! * `--paginate` pages every command with the default pager,
//!   `--no-pager` none; otherwise `pager.<cmd>` decides, then the
//!   command's default.

use std::io::{IsTerminal, Write};

use rgit_config::{ConfigSet, Environment, SystemEnv};

use crate::messages::pager as msg;
use crate::{Context, Die};

#[cfg(unix)]
mod imp {
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};

    /// Process id of the running pager, 0 when there is none.
    pub static PID: AtomicI32 = AtomicI32::new(0);
    /// The trace2 record of the pager.
    pub static TRACED: std::sync::Mutex<Option<rgit_trace::trace2::ChildTrace>> =
        std::sync::Mutex::new(None);
    /// stderr was redirected into the pager as well.
    pub static STDERR: AtomicBool = AtomicBool::new(false);

    const SIGNALS: [libc::c_int; 5] = [
        libc::SIGINT,
        libc::SIGHUP,
        libc::SIGTERM,
        libc::SIGQUIT,
        libc::SIGPIPE,
    ];

    /// Close our ends of the pipe and wait for the pager. Only uses
    /// async-signal-safe calls. Returns the pager's pid and wait status.
    fn close_and_wait() -> Option<(i32, libc::c_int)> {
        let pid = PID.swap(0, Ordering::SeqCst);
        if pid <= 0 {
            return None;
        }
        // SAFETY: closing file descriptors and waiting for our own child
        // are async-signal-safe and touch no Rust-owned memory.
        unsafe {
            libc::close(1);
            if STDERR.load(Ordering::SeqCst) {
                libc::close(2);
            }
            let mut status = 0;
            while libc::waitpid(pid, &mut status, 0) < 0
                && std::io::Error::last_os_error().raw_os_error() == Some(libc::EINTR)
            {}
            Some((pid, status))
        }
    }

    /// The exit code trace2 reports for a wait status.
    fn code(status: libc::c_int) -> i32 {
        if libc::WIFSIGNALED(status) {
            128 + libc::WTERMSIG(status)
        } else {
            libc::WEXITSTATUS(status)
        }
    }

    extern "C" fn on_signal(sig: libc::c_int) {
        let waited = close_and_wait();
        // SIGPIPE comes from our own write to the pager, so the trace
        // state is not in use; other signals may interrupt anything.
        if sig == libc::SIGPIPE {
            if let (Some((pid, status)), Ok(mut t)) = (waited, TRACED.try_lock()) {
                if let Some(t) = t.take() {
                    rgit_trace::trace2::child_exit_in_signal_handler(
                        t,
                        i64::from(pid),
                        code(status),
                    );
                }
            }
        }
        // SAFETY: restoring the default action and re-raising the signal
        // are async-signal-safe.
        unsafe {
            libc::signal(sig, libc::SIG_DFL);
            libc::raise(sig);
        }
    }

    /// Redirect stdout (and stderr) into `fd`, the write end of the
    /// pager's pipe, and remember the pager.
    pub fn attach(fd: libc::c_int, pid: i32, stderr_too: bool) {
        // SAFETY: plain descriptor operations on descriptors we own; the
        // handler only uses async-signal-safe calls.
        unsafe {
            libc::dup2(fd, 1);
            if stderr_too {
                libc::dup2(fd, 2);
            }
            libc::close(fd);
        }
        STDERR.store(stderr_too, Ordering::SeqCst);
        PID.store(pid, Ordering::SeqCst);
        for sig in SIGNALS {
            // SAFETY: installs a handler that only uses async-signal-safe
            // calls.
            unsafe {
                libc::signal(sig, on_signal as *const () as libc::sighandler_t);
            }
        }
    }

    pub fn finish() {
        if let Some((pid, status)) = close_and_wait() {
            let traced = TRACED.lock().ok().and_then(|mut t| t.take());
            if let Some(t) = traced {
                t.exit(i64::from(pid), code(status));
            }
        }
    }

    pub fn running() -> bool {
        PID.load(Ordering::SeqCst) > 0
    }
}

#[cfg(windows)]
mod imp {
    use std::ffi::c_void;
    use std::process::Child;
    use std::sync::Mutex;

    /// The running pager and the trace2 record of it.
    pub static CHILD: Mutex<Option<(Child, Option<rgit_trace::trace2::ChildTrace>)>> =
        Mutex::new(None);

    const STD_OUTPUT_HANDLE: u32 = -11i32 as u32;
    const STD_ERROR_HANDLE: u32 = -12i32 as u32;

    unsafe extern "system" {
        fn GetStdHandle(which: u32) -> *mut c_void;
        fn SetStdHandle(which: u32, handle: *mut c_void) -> i32;
        fn CloseHandle(handle: *mut c_void) -> i32;
        fn SetConsoleCtrlHandler(
            handler: Option<unsafe extern "system" fn(u32) -> i32>,
            add: i32,
        ) -> i32;
    }

    fn lock()
    -> std::sync::MutexGuard<'static, Option<(Child, Option<rgit_trace::trace2::ChildTrace>)>> {
        CHILD.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The handles we put in place of stdout and stderr.
    static HANDLES: Mutex<Vec<usize>> = Mutex::new(Vec::new());

    /// Ctrl+C and friends reach the pager and us. Like git, wait for the
    /// pager (it decides what Ctrl+C means to it) before the default
    /// action ends the process; report the event as not handled.
    unsafe extern "system" fn on_event(event: u32) -> i32 {
        if matches!(event, 0 | 1 | 2 | 5 | 6) {
            finish();
        }
        0
    }

    /// Put `stdin`, the write end of the pager's pipe, in place of stdout
    /// (and stderr), and remember the pager.
    pub fn attach(
        stdin: std::process::ChildStdin,
        child: Child,
        traced: Option<rgit_trace::trace2::ChildTrace>,
        stderr_too: bool,
    ) {
        use std::os::windows::io::{FromRawHandle, IntoRawHandle, OwnedHandle};
        // SAFETY: `stdin` owns the handle.
        let owned = unsafe { OwnedHandle::from_raw_handle(stdin.into_raw_handle()) };
        let err = if stderr_too {
            owned.try_clone().ok()
        } else {
            None
        };
        let mut handles = HANDLES.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: the handles stay open until `finish`; the
        // standard handles of the process are only changed here.
        unsafe {
            let h = owned.into_raw_handle();
            handles.push(h as usize);
            SetStdHandle(STD_OUTPUT_HANDLE, h.cast());
            if let Some(e) = err {
                let h = e.into_raw_handle();
                handles.push(h as usize);
                SetStdHandle(STD_ERROR_HANDLE, h.cast());
            }
            SetConsoleCtrlHandler(Some(on_event), 1);
        }
        *lock() = Some((child, traced));
    }

    /// Closes our ends of the pipe (the pager sees the end of its input),
    /// waits for the pager and records its exit.
    pub fn finish() {
        let Some((mut child, traced)) = lock().take() else {
            return;
        };
        for which in [STD_OUTPUT_HANDLE, STD_ERROR_HANDLE] {
            // SAFETY: see `attach`.
            unsafe {
                let h = GetStdHandle(which);
                if HANDLES
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&(h as usize))
                {
                    SetStdHandle(which, std::ptr::null_mut());
                }
            }
        }
        for h in HANDLES.lock().unwrap_or_else(|e| e.into_inner()).drain(..) {
            // SAFETY: handles of the pipe, closed once.
            unsafe { CloseHandle(h as *mut c_void) };
        }
        let status = child.wait();
        if let Some(t) = traced {
            t.exit(
                i64::from(child.id()),
                status.ok().and_then(|s| s.code()).unwrap_or(-1),
            );
        }
    }

    pub fn running() -> bool {
        lock().is_some()
    }
}

#[cfg(not(any(unix, windows)))]
mod imp {
    pub fn finish() {}
    pub fn running() -> bool {
        false
    }
}

/// We started a pager.
pub fn started() -> bool {
    imp::running()
}

/// Output goes to a pager: ours, or the one of the git that started us
/// (`GIT_PAGER_IN_USE`).
pub fn in_use() -> bool {
    started()
        || std::env::var_os("GIT_PAGER_IN_USE").is_some_and(|v| {
            rgit_config::value::parse_bool(Some(v.as_encoded_bytes())).unwrap_or(false)
        })
}

/// Close the pager's input and wait for it (at exit).
pub fn finish() {
    let _ = rgit_fs::stdio::stdout().flush();
    let _ = std::io::stderr().flush();
    imp::finish();
}

/// `pager.<cmd>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Setting {
    Unset,
    Off,
    On,
    /// Page with this command.
    Command(String),
}

/// Read `pager.<cmd>`: a boolean, or else a pager command.
pub fn setting(config: &ConfigSet, cmd: &str) -> Setting {
    let Some(e) = config.get(format!("pager.{cmd}")) else {
        return Setting::Unset;
    };
    match e.value.as_deref() {
        None => Setting::On,
        Some(v) => match rgit_config::value::parse_bool_text(Some(v)) {
            Some(true) => Setting::On,
            Some(false) => Setting::Off,
            None => Setting::Command(String::from_utf8_lossy(v).into_owned()),
        },
    }
}

/// The configuration for choosing the pager before a command has set up
/// its repository: the repository is looked for without changing
/// directory and without reporting problems (the command does that).
pub fn config(ctx: &Context) -> ConfigSet {
    use rgit_config::sources::{self, RepoConfig, ScopeFilter};
    use rgit_repo::{SetupOptions, StandardProtectedConfig};

    let env = SystemEnv::default();
    let repo = (|| {
        let mut opts = SetupOptions::from_process().ok()?;
        if let Some(d) = &ctx.git_dir {
            opts.git_dir = Some(crate::argv::path(d).into_owned());
        }
        if let Some(w) = &ctx.work_tree {
            opts.work_tree = Some(crate::argv::path(w).into_owned());
        }
        let mut protected = StandardProtectedConfig::new(&env, crate::repo::command_line(ctx));
        let setup = rgit_repo::discover(&opts, &mut protected).ok()?.ok()?;
        Some(RepoConfig {
            common_dir: setup.absolute_common_dir(),
            git_dir: setup.absolute_git_dir(),
            worktree_config: None,
        })
    })();
    let opts = rgit_config::LoadOptions {
        env: &env,
        repo: None,
        includes: true,
    };
    let mut set = ConfigSet::new();
    let _ = sources::load_standard(
        opts,
        repo.as_ref(),
        &crate::repo::command_line(ctx),
        ScopeFilter::default(),
        &mut set,
    );
    set
}

/// `--no-pager`, or `pager.<cmd>` is false for the running command: git
/// then exports `GIT_PAGER=cat` so that nothing started by it pages
/// either.
pub fn disabled(ctx: &Context, config: &ConfigSet) -> bool {
    match ctx.paginate {
        Some(false) => true,
        Some(true) => false,
        None => !ctx.command.is_empty() && setting(config, &ctx.command) == Setting::Off,
    }
}

/// [`disabled`] for the environment of child processes
/// ([`Context::child_env`]): `pager.<cmd>` is looked up once per command
/// and place, like git decides about the pager once when the command
/// starts, instead of discovering the repository and reading its
/// configuration again for every child environment (every opened
/// repository computes one).
pub fn disabled_for_children(ctx: &Context) -> bool {
    let key = children_key(ctx);
    if let Some((k, v)) = &*CHILDREN.lock().unwrap_or_else(|e| e.into_inner()) {
        if *k == key {
            return *v;
        }
    }
    let v = disabled(ctx, &config(ctx));
    *CHILDREN.lock().unwrap_or_else(|e| e.into_inner()) = Some((key, v));
    v
}

/// Answer [`disabled_for_children`] from `config`, the configuration of
/// the repository the command just opened in the current directory (it
/// holds what [`config`] would read), unless it is answered already.
pub fn seed_for_children(ctx: &Context, config: &ConfigSet) {
    let key = children_key(ctx);
    let mut cache = CHILDREN.lock().unwrap_or_else(|e| e.into_inner());
    if cache.as_ref().is_none_or(|(k, _)| *k != key) {
        *cache = Some((key, disabled(ctx, config)));
    }
}

/// What [`disabled_for_children`] depends on: the command, the options
/// and the directory the repository is looked for from.
type ChildrenKey = (
    String,
    Option<bool>,
    Vec<(String, Option<String>)>,
    Option<String>,
    Option<String>,
    Option<std::path::PathBuf>,
);

static CHILDREN: std::sync::Mutex<Option<(ChildrenKey, bool)>> = std::sync::Mutex::new(None);

fn children_key(ctx: &Context) -> ChildrenKey {
    (
        ctx.command.clone(),
        ctx.paginate,
        ctx.config_parameters.clone(),
        ctx.git_dir.clone(),
        ctx.work_tree.clone(),
        std::env::current_dir().ok(),
    )
}

/// [`setup_for`] with the configuration read by [`config`] (only when a
/// pager is possible at all).
pub fn setup(ctx: &Context, cmd: &str, default: bool) -> Result<(), Die> {
    if ctx.paginate == Some(false) || started() || !rgit_fs::stdio::is_terminal() {
        return Ok(());
    }
    setup_for(ctx, &config(ctx), cmd, default)
}

/// Start the pager for `cmd` if the options and configuration ask for it;
/// `default` is whether the command pages by default.
pub fn setup_for(ctx: &Context, config: &ConfigSet, cmd: &str, default: bool) -> Result<(), Die> {
    if ctx.paginate == Some(false) || started() || !rgit_fs::stdio::is_terminal() {
        return Ok(());
    }
    // `--paginate` uses the default pager, not `pager.<cmd>`.
    let (want, command) = match ctx.paginate {
        Some(true) => (true, None),
        _ => match setting(config, cmd) {
            Setting::Command(c) => (true, Some(c)),
            Setting::On => (true, None),
            Setting::Off => (false, None),
            Setting::Unset => (default, None),
        },
    };
    if want {
        start(ctx, config, command.as_deref())?;
    }
    Ok(())
}

/// The pager command: `GIT_PAGER`, `command` (from `pager.<cmd>`), then
/// `core.pager`, `PAGER` and `less`. `None` when nothing should run.
pub fn command(config: &ConfigSet, env: &dyn Environment, command: Option<&str>) -> Option<String> {
    let p = match (env.var("GIT_PAGER"), command) {
        (Some(p), _) => p.to_string_lossy().into_owned(),
        (None, Some(c)) => c.to_owned(),
        (None, None) => rgit_ident::editor::pager(config, env).ok()?,
    };
    (!p.is_empty() && p != "cat").then_some(p)
}

/// Start the pager (`command` from `pager.<cmd>`, else the default one)
/// when stdout is a terminal.
pub fn start(ctx: &Context, config: &ConfigSet, command: Option<&str>) -> Result<(), Die> {
    if started() || !rgit_fs::stdio::is_terminal() {
        return Ok(());
    }
    let env = SystemEnv::default();
    let Some(pager) = self::command(config, &env, command) else {
        return Ok(());
    };
    spawn(ctx, &pager)
}

#[cfg(unix)]
fn spawn(ctx: &Context, pager: &str) -> Result<(), Die> {
    use std::os::fd::IntoRawFd;
    use std::process::Stdio;

    let _ = rgit_fs::stdio::stdout().flush();
    let mut cmd = rgit_ident::editor::shell_command(pager, &[]);
    cmd.stdin(Stdio::piped());
    cmd.envs(ctx.child_env());
    for (k, v) in [("LESS", "FRX"), ("LV", "-c")] {
        if std::env::var_os(k).is_none() {
            cmd.env(k, v);
        }
    }
    let traced = rgit_trace::trace2::child_start(
        rgit_trace::trace2::ChildInfo {
            class: "pager",
            use_shell: true,
            ..Default::default()
        },
        &[pager],
    );
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            if let Some(t) = traced {
                t.exit(-1, -1);
            }
            let _ = writeln!(
                std::io::stderr(),
                "error: {}",
                msg::cannot_run(pager, &rgit_messages::strerror(&e))
            );
            return Err(Die::Fatal(msg::unable_to_execute_pager(pager)));
        }
    };
    let Some(stdin) = child.stdin.take() else {
        return Ok(());
    };
    let stderr_too = std::io::stderr().is_terminal();
    let pid = i32::try_from(child.id()).unwrap_or(0);
    if let Ok(mut t) = imp::TRACED.lock() {
        *t = traced;
    }
    imp::attach(stdin.into_raw_fd(), pid, stderr_too);
    // The pager is waited for by pid in `finish`.
    drop(child);
    Ok(())
}

/// Windows: start the pager (through the shell of Git for Windows when the
/// command has shell syntax), put the write end of its input in place of
/// stdout (and stderr, when it is a terminal) and wait for it at exit.
#[cfg(windows)]
fn spawn(ctx: &Context, pager: &str) -> Result<(), Die> {
    use std::process::Stdio;

    let _ = rgit_fs::stdio::stdout().flush();
    let mut cmd = rgit_ident::editor::shell_command(pager, &[]);
    cmd.stdin(Stdio::piped());
    cmd.envs(ctx.child_env());
    for (k, v) in [("LESS", "FRX"), ("LV", "-c")] {
        if std::env::var_os(k).is_none() {
            cmd.env(k, v);
        }
    }
    let traced = rgit_trace::trace2::child_start(
        rgit_trace::trace2::ChildInfo {
            class: "pager",
            use_shell: true,
            ..Default::default()
        },
        &[pager],
    );
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            if let Some(t) = traced {
                t.exit(-1, -1);
            }
            let _ = writeln!(
                std::io::stderr(),
                "error: {}",
                msg::cannot_run(pager, &rgit_messages::strerror(&e))
            );
            return Err(Die::Fatal(msg::unable_to_execute_pager(pager)));
        }
    };
    let Some(stdin) = child.stdin.take() else {
        return Ok(());
    };
    let stderr_too = std::io::stderr().is_terminal();
    imp::attach(stdin, child, traced, stderr_too);
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn spawn(_ctx: &Context, _pager: &str) -> Result<(), Die> {
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use rgit_config::{MapEnv, Origin, Scope, parse_bytes};

    fn set(text: &str) -> ConfigSet {
        parse_bytes(text.as_bytes(), Origin::CommandLine, Scope::Command).unwrap()
    }

    #[test]
    fn pager_setting() {
        assert_eq!(setting(&set(""), "log"), Setting::Unset);
        assert_eq!(setting(&set("[pager]\nlog\n"), "log"), Setting::On);
        assert_eq!(setting(&set("[pager]\nlog = false\n"), "log"), Setting::Off);
        assert_eq!(setting(&set("[pager]\nlog = yes\n"), "log"), Setting::On);
        assert_eq!(
            setting(&set("[pager]\nlog = less -S\n"), "log"),
            Setting::Command("less -S".into())
        );
    }

    #[test]
    fn pager_command_order() {
        let none = set("");
        let core = set("[core]\npager = most\n");
        let env = MapEnv::default();
        assert_eq!(command(&none, &env, None).as_deref(), Some("less"));
        assert_eq!(command(&core, &env, None).as_deref(), Some("most"));
        assert_eq!(command(&core, &env, Some("x")).as_deref(), Some("x"));
        let git_pager = MapEnv::new([("GIT_PAGER", "y")]);
        assert_eq!(command(&core, &git_pager, Some("x")).as_deref(), Some("y"));
        for off in ["", "cat"] {
            let e = MapEnv::new([("GIT_PAGER", off)]);
            assert_eq!(command(&core, &e, Some("x")), None);
            let e = MapEnv::new([("PAGER", off)]);
            assert_eq!(command(&none, &e, None), None);
        }
    }
}
