// SPDX-License-Identifier: MIT
//! End to end: `rgit` killed by SIGINT or SIGTERM while it holds a lock
//! leaves no `.lock` file behind (`index.lock` while the `pre-commit` hook
//! runs, a ref lock of a prepared `update-ref --stdin` transaction). The
//! lock files themselves are tested in `rgit-fs/tests/signals.rs`.

#![cfg(unix)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn command(home: &Path, repo: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_rgit"));
    // A test run started as a background job of a shell has SIGINT, SIGQUIT
    // and SIGHUP ignored, and `rgit` would inherit that and (like any
    // program) leave an ignored signal ignored: the tests send these signals
    // and need their default disposition.
    {
        use std::os::unix::process::CommandExt;
        // SAFETY: only `signal`, which is async-signal-safe, between fork
        // and exec.
        unsafe {
            c.pre_exec(|| {
                for sig in [libc::SIGINT, libc::SIGQUIT, libc::SIGHUP, libc::SIGTERM] {
                    libc::signal(sig, libc::SIG_DFL);
                }
                Ok(())
            });
        }
    }
    c.args(args)
        .current_dir(repo)
        .env("HOME", home)
        .env("XDG_CONFIG_HOME", home.join(".config"))
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_AUTHOR_NAME", "A")
        .env("GIT_AUTHOR_EMAIL", "a@example.com")
        .env("GIT_COMMITTER_NAME", "A")
        .env("GIT_COMMITTER_EMAIL", "a@example.com")
        .env_remove("GIT_DIR")
        .env_remove("GIT_WORK_TREE");
    c
}

fn setup() -> (tempfile::TempDir, PathBuf, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    let repo = dir.path().join("r");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&repo).unwrap();
    std::fs::write(repo.join("f"), "a\n").unwrap();
    for args in [
        &["init", "-q"][..],
        &["add", "f"],
        &["commit", "-q", "-m", "one"],
    ] {
        assert!(command(&home, &repo, args).status().unwrap().success());
    }
    (dir, home, repo)
}

fn locks(dir: &Path, out: &mut Vec<PathBuf>) {
    for e in std::fs::read_dir(dir).unwrap() {
        let p = e.unwrap().path();
        if p.is_dir() {
            locks(&p, out);
        } else if p.extension().is_some_and(|x| x == "lock") {
            out.push(p);
        }
    }
}

fn wait_for(what: &str, mut cond: impl FnMut() -> bool) {
    let start = Instant::now();
    while !cond() {
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "timeout waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

/// A child of a test, killed and reaped when the test ends in any way
/// (success, failed assertion, panic). `stray` names a file with the pid of
/// a grandchild (the hook) that outlives its parent and is killed as well.
struct Running {
    child: Child,
    stray: Option<PathBuf>,
}

impl Running {
    fn new(child: Child) -> Running {
        Running { child, stray: None }
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
        if let Some(pid) = self
            .stray
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
        {
            let _ = Command::new("kill").arg(pid.trim()).status();
        }
    }
}

/// Sends `signal` and waits (30 seconds at most) for the process to die
/// of it.
fn kill(child: &mut Child, signal: &str) {
    let st = Command::new("kill")
        .args([format!("-{signal}"), child.id().to_string()])
        .status()
        .unwrap();
    assert!(st.success());
    let start = Instant::now();
    let st = loop {
        if let Some(st) = child.try_wait().unwrap() {
            break st;
        }
        assert!(
            start.elapsed() < Duration::from_secs(30),
            "{signal}: the process did not end"
        );
        std::thread::sleep(Duration::from_millis(10));
    };
    assert!(!st.success(), "{signal}: {st:?}");
}

#[test]
fn index_lock_during_pre_commit_hook() {
    for signal in ["INT", "TERM"] {
        let (dir, home, repo) = setup();
        let ready = dir.path().join("ready");
        let hook = repo.join(".git/hooks/pre-commit");
        std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
        std::fs::write(
            &hook,
            format!(
                "#!/bin/sh\necho $$ >'{0}.tmp' && mv '{0}.tmp' '{0}'\nexec sleep 60\n",
                ready.display()
            ),
        )
        .unwrap();
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::write(repo.join("f"), "b\n").unwrap();
        let mut child = Running::new(
            command(&home, &repo, &["commit", "-q", "-a", "-m", "two"])
                .stdin(Stdio::null())
                .spawn()
                .unwrap(),
        );
        child.stray = Some(ready.clone());
        wait_for("the hook", || ready.exists());
        let mut held = Vec::new();
        locks(&repo.join(".git"), &mut held);
        assert_eq!(held, vec![repo.join(".git/index.lock")]);
        kill(&mut child.child, signal);
        // The hook's sleep outlives rgit; it is stopped when `child` drops.
        let mut left = Vec::new();
        locks(&repo.join(".git"), &mut left);
        assert!(left.is_empty(), "{signal}: {left:?}");
    }
}

#[test]
fn ref_lock_of_prepared_transaction() {
    for signal in ["INT", "TERM"] {
        let (_dir, home, repo) = setup();
        let mut child = Running::new(
            command(&home, &repo, &["update-ref", "--stdin"])
                .stdin(Stdio::piped())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let mut stdin = child.child.stdin.take().unwrap();
        stdin
            .write_all(b"start\nupdate refs/heads/new HEAD\nprepare\n")
            .unwrap();
        stdin.flush().unwrap();
        let lock = repo.join(".git/refs/heads/new.lock");
        wait_for("the ref lock", || lock.exists());
        kill(&mut child.child, signal);
        drop(stdin);
        let mut left = Vec::new();
        locks(&repo.join(".git"), &mut left);
        assert!(left.is_empty(), "{signal}: {left:?}");
    }
}

/// `kill -TERM` from the editor of `merge --edit` (t7600 "killed merge can
/// be completed with --continue"): the merge stops while the editor runs.
/// The signal used to be handled on the main thread, which only waits for
/// the command thread; the command thread then went on with the commit
/// until the process died and could leave `.git/HEAD.lock` behind (#586).
#[test]
fn signal_from_the_editor_stops_merge() {
    // Linux: the command runs on the main thread, which does not block
    // SIGTERM.
    signal_from_the_editor(20, None, &[false]);
}

/// The same under a small stack limit (`ulimit -s 128`, as in t5551),
/// where the command runs on a thread with a stack of its own: the
/// waiting main thread blocks SIGTERM, the command thread does not.
/// Linux only: macOS refuses to lower the stack limit of a new process
/// (`setrlimit` fails with EINVAL), and its main thread stack does not
/// follow the limit anyway.
#[cfg(target_os = "linux")]
#[test]
fn signal_from_the_editor_stops_merge_on_a_command_thread() {
    signal_from_the_editor(5, Some(128 << 10), &[true, false]);
}

/// Kills `merge --edit` from its editor `rounds` times, under the stack
/// limit `stack` if given; on Linux the threads' masks must block SIGTERM
/// as `blocked` says.
fn signal_from_the_editor(rounds: usize, stack: Option<libc::rlim_t>, blocked_want: &[bool]) {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::process::{CommandExt, ExitStatusExt};
    let (dir, home, repo) = setup();
    for args in [
        &["checkout", "-q", "-b", "side"][..],
        &["commit", "-q", "--allow-empty", "-m", "side"],
        &["checkout", "-q", "-"],
    ] {
        assert!(command(&home, &repo, args).status().unwrap().success());
    }
    let masks = dir.path().join("masks");
    let editor = dir.path().join("editor");
    std::fs::write(
        &editor,
        format!(
            "#!/bin/sh\n\
             for t in /proc/$PPID/task/*; do grep SigBlk $t/status; done >'{}' 2>/dev/null\n\
             kill -TERM $PPID\n",
            masks.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&editor, std::fs::Permissions::from_mode(0o755)).unwrap();
    let head = || {
        let out = command(&home, &repo, &["rev-parse", "HEAD"])
            .output()
            .unwrap();
        String::from_utf8(out.stdout).unwrap()
    };
    let before = head();
    for _ in 0..rounds {
        let mut merge = command(&home, &repo, &["merge", "--no-ff", "--edit", "side"]);
        if let Some(stack) = stack {
            // SAFETY: only getrlimit and setrlimit between fork and exec.
            unsafe {
                merge.pre_exec(move || {
                    let mut limit: libc::rlimit = std::mem::zeroed();
                    libc::getrlimit(libc::RLIMIT_STACK, &mut limit);
                    limit.rlim_cur = stack;
                    if libc::setrlimit(libc::RLIMIT_STACK, &limit) == 0 {
                        Ok(())
                    } else {
                        Err(std::io::Error::last_os_error())
                    }
                });
            }
        }
        let mut run = Running::new(
            merge
                .env("GIT_EDITOR", &editor)
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let start = Instant::now();
        let st = loop {
            if let Some(st) = run.child.try_wait().unwrap() {
                break st;
            }
            assert!(
                start.elapsed() < Duration::from_secs(60),
                "the merge did not end"
            );
            std::thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(st.signal(), Some(libc::SIGTERM), "{st:?}");
        let mut left = Vec::new();
        locks(&repo.join(".git"), &mut left);
        assert!(left.is_empty(), "{left:?}");
        assert!(repo.join(".git/MERGE_HEAD").exists());
        assert_eq!(head(), before, "the merge was committed");
        let st = command(&home, &repo, &["merge", "--abort"])
            .status()
            .unwrap();
        assert!(st.success());
    }
    if let Ok(text) = std::fs::read_to_string(&masks) {
        let blocked: Vec<bool> = text
            .lines()
            .filter_map(|l| u64::from_str_radix(l.split_whitespace().nth(1)?, 16).ok())
            .map(|m| m & (1 << (libc::SIGTERM - 1)) != 0)
            .collect();
        if !blocked.is_empty() {
            assert_eq!(blocked, blocked_want, "{text}");
        }
    }
}
