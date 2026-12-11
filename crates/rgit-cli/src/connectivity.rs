// SPDX-License-Identifier: MIT
//! Connectivity checks run as `rev-list` child processes, the way git
//! runs them after (and before) a fetch and after a clone: the process
//! and its command line show in `GIT_TRACE` and trace2 output.

use crate::argv::CommandArgs as _;
use std::ffi::OsString;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;

use rgit_hash::ObjectId;

use crate::Context;

/// Run `rev-list <args>` in the repository `git_dir` (with `env`, the
/// environment of child processes) with `tips` on its standard input.
/// `None` when the child could not be started.
pub fn run(
    env: &[(OsString, OsString)],
    git_dir: &Path,
    args: &[String],
    tips: &[ObjectId],
    quiet: bool,
) -> Option<bool> {
    let exe = rgit_fs::spawn::self_exe().ok()?;
    let argv = rgit_trace::trace2::git_argv(args);
    rgit_trace::trace_run_command::<String>(&[], &argv);
    let mut cmd = Command::new(exe);
    cmd.raw_args(args);
    cmd.envs(env.iter().map(|(k, v)| (k, v)));
    // The work tree stays what it is for this process (`GIT_WORK_TREE=.`
    // in a submodule's git directory, t5526).
    cmd.env("GIT_DIR", git_dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::null());
    if quiet {
        cmd.stderr(Stdio::null());
    }
    let traced = rgit_trace::trace2::child_start(Default::default(), &argv);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(_) => {
            if let Some(t) = traced {
                t.exit(-1, -1);
            }
            return None;
        }
    };
    if let Some(mut stdin) = child.stdin.take() {
        let mut text = String::with_capacity(tips.len() * 41);
        for id in tips {
            text.push_str(&id.to_hex());
            text.push('\n');
        }
        // A child that stops reading early (it found a missing object)
        // breaks the pipe; its exit status tells.
        let _ = stdin.write_all(text.as_bytes());
    }
    let pid = child.id();
    let status = child.wait();
    if let Some(t) = traced {
        match &status {
            Ok(s) => t.exit_status(pid, *s),
            Err(_) => t.exit(i64::from(pid), -1),
        }
    }
    Some(status.ok()?.success())
}

/// [`run`] for the fetch machinery of `rgit-fetch`.
pub fn runner(ctx: &Context, git_dir: PathBuf) -> rgit_fetch::RevList {
    let env = ctx.child_env();
    rgit_fetch::RevList(Arc::new(move |args, tips, quiet| {
        run(&env, &git_dir, args, tips, quiet)
    }))
}
