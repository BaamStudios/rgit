// SPDX-License-Identifier: MIT
//! Windows: lock and temp files disappear when the holder gets Ctrl+C
//! (the console control handler) or calls `exit` without running
//! destructors.
//!
//! The parent test re-runs this test binary three ways, selected by
//! `RGIT_FS_CHILD`: `holder` takes `index.lock`, `config.lock`, a ref lock
//! and a temp file, prints `ready` and waits to be interrupted; `exit`
//! does the same and ends with `exit(3)` once its standard input says go;
//! `ctrl-c` attaches to the console of the process `RGIT_FS_TARGET` and
//! sends it Ctrl+C. The holder gets a console of its own (no window), so
//! the event reaches nobody else.
#![cfg(windows)]

mod common;

use std::io::{BufRead, BufReader, Write};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Duration;

use common::Scratch;
use rgit_fs::{LockFile, LockOptions, TempFile};

const MODE: &str = "RGIT_FS_CHILD";
const DIR: &str = "RGIT_FS_DIR";
const TARGET: &str = "RGIT_FS_TARGET";

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
/// What a process ends with after Ctrl+C when nobody handled it.
const STATUS_CONTROL_C_EXIT: i32 = 0xC000_013A_u32 as i32;

unsafe extern "system" {
    fn FreeConsole() -> i32;
    fn AttachConsole(pid: u32) -> i32;
    fn SetConsoleCtrlHandler(
        handler: Option<unsafe extern "system" fn(u32) -> i32>,
        add: i32,
    ) -> i32;
    fn GenerateConsoleCtrlEvent(event: u32, group: u32) -> i32;
}

#[test]
fn child() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    if mode == "ctrl-c" {
        let target: u32 = std::env::var(TARGET).unwrap().parse().unwrap();
        // SAFETY: plain console calls; this process takes the event itself
        // too, and ignores it.
        unsafe {
            FreeConsole();
            assert_ne!(AttachConsole(target), 0, "AttachConsole failed");
            SetConsoleCtrlHandler(None, 1);
            assert_ne!(GenerateConsoleCtrlEvent(0, 0), 0, "no Ctrl+C sent");
            std::thread::sleep(Duration::from_millis(500));
            FreeConsole();
        }
        return;
    }
    // A parent that ignores Ctrl+C passes that on; a console starts with it on.
    // SAFETY: plain console call.
    unsafe { SetConsoleCtrlHandler(None, 0) };
    rgit_fs::enable_cleanup_on_exit();
    let dir = std::path::PathBuf::from(std::env::var(DIR).unwrap());
    let opts = LockOptions::outside_repository().pid_file(true);
    let mut locks = Vec::new();
    for name in ["index", "config", "refs/heads/main"] {
        let mut l = LockFile::acquire(dir.join(name), &opts).unwrap();
        l.write_all(b"partial").unwrap();
        locks.push(l);
    }
    let _tmp =
        TempFile::new_outside_repository(dir.join("objects"), rgit_fs::OBJECT_PREFIX).unwrap();
    println!("ready");
    std::io::stdout().flush().unwrap();
    if mode == "exit" {
        // Wait until the parent has seen the files.
        let mut line = String::new();
        let _ = std::io::stdin().read_line(&mut line);
        rgit_fs::exit(3)
    }
    std::thread::sleep(Duration::from_secs(60));
}

fn leftovers(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    for sub in ["", "refs/heads", "objects"] {
        for e in std::fs::read_dir(dir.join(sub)).unwrap() {
            let name = e.unwrap().file_name().to_string_lossy().into_owned();
            if name.ends_with(".lock") || name.starts_with("tmp_") {
                found.push(format!("{sub}/{name}"));
            }
        }
    }
    found
}

fn this_test(mode: &str) -> Command {
    let mut c = Command::new(std::env::current_exe().unwrap());
    c.args(["--exact", "child", "--nocapture", "--test-threads=1"])
        .env(MODE, mode);
    c
}

/// Starts the holder, waits until it holds its locks, returns it.
fn spawn_holder(dir: &Path, mode: &str) -> std::process::Child {
    for sub in ["refs/heads", "objects"] {
        std::fs::create_dir_all(dir.join(sub)).unwrap();
    }
    let mut child = this_test(mode)
        .env(DIR, dir)
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let mut lines = BufReader::new(stdout).lines();
    loop {
        let line = lines.next().expect("holder exited early").unwrap();
        if line.trim_end().ends_with("ready") {
            break;
        }
    }
    // The pipe stays open on our side for the holder's later output.
    std::mem::forget(lines);
    assert_eq!(leftovers(dir).len(), 7, "{:?}", leftovers(dir));
    child
}

#[test]
fn ctrl_c_removes_lock_files() {
    let s = Scratch::new("ctrl-c");
    let mut holder = spawn_holder(s.path(), "holder");
    let status = this_test("ctrl-c")
        .env(TARGET, holder.id().to_string())
        .stdout(Stdio::null())
        .status()
        .unwrap();
    assert!(status.success(), "sender: {status:?}");
    // The holder ends by itself; if the event did not arrive, stop waiting.
    let start = std::time::Instant::now();
    let code = loop {
        if let Some(st) = holder.try_wait().unwrap() {
            break st.code();
        }
        if start.elapsed() > Duration::from_secs(20) {
            let _ = holder.kill();
            panic!("the holder did not end after Ctrl+C");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    assert_eq!(code, Some(STATUS_CONTROL_C_EXIT), "exit status");
    assert!(leftovers(s.path()).is_empty(), "{:?}", leftovers(s.path()));
}

#[test]
fn exit_removes_lock_files() {
    let s = Scratch::new("exit");
    let mut holder = spawn_holder(s.path(), "exit");
    holder.stdin.take().unwrap().write_all(b"go\n").unwrap();
    let status = holder.wait().unwrap();
    assert_eq!(status.code(), Some(3));
    assert!(leftovers(s.path()).is_empty(), "{:?}", leftovers(s.path()));
}
