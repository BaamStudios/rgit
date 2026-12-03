// SPDX-License-Identifier: MIT
//! Dashed external commands: `git foo` runs `git-foo` from the exec path,
//! then from `$PATH`, with the exec path prepended to the child's `PATH`
//! and the global options passed on through the environment. Commands
//! rgit hands off to an installed git (`svn`, `p4`, ...) are also looked
//! up in that git's exec path (see `handoff`).

use crate::argv::CommandArgs as _;
use std::path::{Path, PathBuf};

use crate::{CmdResult, Context, Die};

/// Is `p` a regular file we may execute?
pub fn is_executable(p: &Path) -> bool {
    let Ok(meta) = std::fs::metadata(p) else {
        return false;
    };
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.is_file() && meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        meta.is_file()
    }
}

/// Does the file start with `#!` (Windows has no execute bit to ask)?
#[cfg(windows)]
pub fn is_script(p: &Path) -> bool {
    use std::io::Read;
    let mut head = [0u8; 2];
    std::fs::File::open(p)
        .and_then(|mut f| f.read_exact(&mut head))
        .is_ok_and(|()| &head == b"#!")
}

/// Is `p` this program itself (a `git-<name>` link to rgit)? Invoked by
/// such a name rgit only runs built-ins, so the link is no command of its
/// own (the conformance install directory has them, #359).
pub fn is_self(p: &Path) -> bool {
    let Ok(target) = rgit_fs::path::canonicalize(p) else {
        return false;
    };
    rgit_fs::spawn::self_exe()
        .and_then(rgit_fs::path::canonicalize)
        .is_ok_and(|me| me == target)
}

/// Find `git-<name>`: the exec path first, then each `$PATH` entry, then
/// (for a handed-off command) the exec path of an installed git.
pub fn find(ctx: &Context, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') {
        return None;
    }
    let file = format!("git-{name}");
    let mut dirs = vec![ctx.exec_path.clone()];
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path).map(|d| {
            if d.as_os_str().is_empty() {
                PathBuf::from(".")
            } else {
                d
            }
        }));
    }
    dirs.into_iter()
        .flat_map(|d| {
            let plain = d.join(&file);
            // Windows: `git-<name>.exe` too.
            let exe = cfg!(windows).then(|| d.join(format!("{file}.exe")));
            exe.into_iter().chain(std::iter::once(plain))
        })
        .find(|p| is_executable(p) && !is_self(p))
        .or_else(|| crate::handoff::find(name))
}

/// Run the external command `argv[0]`; `None` if there is no such program.
pub fn run(ctx: &Context, argv: &[String]) -> Option<CmdResult> {
    run_program(ctx, argv, find(ctx, &argv[0]))
}

/// Run the built-in `argv[0]` as the dashed program `git-<name>` (this
/// program again, with that `argv[0]`), as git runs its separate
/// programs.
pub fn run_self(ctx: &Context, argv: &[String]) -> Option<CmdResult> {
    run_program(ctx, argv, rgit_fs::spawn::self_exe().ok())
}

fn run_program(ctx: &Context, argv: &[String], prog: Option<PathBuf>) -> Option<CmdResult> {
    let mut dashed: Vec<String> = argv.to_vec();
    dashed[0] = format!("git-{}", argv[0]);
    rgit_trace::trace_exec(&dashed);
    rgit_trace::trace_run_command(&[], &dashed);
    let Some(prog) = prog else {
        // Git for Windows traces the attempt to start it.
        if cfg!(windows) {
            rgit_trace::trace_start_command(&dashed);
        }
        // git still tries to start it: trace2 sees a child that could not
        // be started.
        let info = rgit_trace::trace2::ChildInfo {
            class: "dashed",
            ..Default::default()
        };
        if let Some(traced) = rgit_trace::trace2::child_start(info, &dashed) {
            traced.exit(-1, -1);
        }
        return None;
    };
    let mut shown: Vec<std::ffi::OsString> = vec![prog.clone().into_os_string()];
    shown.extend(argv[1..].iter().map(Into::into));
    rgit_trace::trace_start_command(&shown);
    let mut cmd = rgit_fs::spawn::command(&prog);
    cmd.raw_args(&argv[1..]);
    // The child sees `argv[0]` as `git-<name>`, like an execvp of it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.arg0(format!("git-{}", argv[0]));
    }
    #[cfg(windows)]
    if prog == rgit_fs::spawn::self_exe().unwrap_or_default() {
        cmd.env("RGIT_DASHED_ARGV0", format!("git-{}", argv[0]));
    }
    let mut env = ctx.child_env();
    // A handed-off program calls `git` for the plumbing: make that rgit.
    let shim = crate::handoff::lookup(&argv[0]).and_then(|_| crate::handoff::GitShim::new(ctx));
    if let Some(shim) = &shim {
        let old = env
            .iter()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.clone());
        env.retain(|(k, _)| k != "PATH");
        env.push(("PATH".into(), shim.path(old.as_ref())));
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
    let info = rgit_trace::trace2::ChildInfo {
        class: "dashed",
        ..Default::default()
    };
    let status = match rgit_trace::trace2::status(&mut cmd, info, &dashed) {
        Ok(s) => s,
        Err(e) => {
            return Some(Err(Die::Fatal(format!("cannot run git-{}: {e}", argv[0]))));
        }
    };
    if let Some(code) = status.code() {
        // git takes the low eight bits of what the child exited with (a
        // Windows exit code can be larger: MSYS reports a program that
        // killed itself with SIGTERM as 15 << 8).
        return Some(Ok(code & 0xff));
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            // git stays quiet about SIGINT and SIGPIPE.
            if sig != libc::SIGINT && sig != libc::SIGPIPE {
                let msg = crate::messages::died_of_signal(&format!("git-{}", argv[0]), sig);
                return Some(Err(Die::Error(msg, 128 + sig)));
            }
            return Some(Ok(128 + sig));
        }
    }
    Some(Ok(128))
}
