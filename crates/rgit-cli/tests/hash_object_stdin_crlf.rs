// SPDX-License-Identifier: MIT
//! `hash-object --stdin-paths` takes lines that end with CRLF as git does
//! (observed with git 2.56 on Linux and Git for Windows).

use std::io::Write;
use std::process::{Command, Stdio};

#[test]
fn stdin_paths_accepts_crlf() {
    let dir = tempfile::tempdir().unwrap();
    let run = |args: &[&str], input: &[u8]| {
        let mut c = Command::new(env!("CARGO_BIN_EXE_rgit"))
            .args(args)
            .current_dir(dir.path())
            .env("HOME", dir.path())
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        c.stdin.take().unwrap().write_all(input).unwrap();
        let out = c.wait_with_output().unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    };
    run(&["init", "-q"], b"");
    std::fs::write(dir.path().join("a.txt"), "x\n").unwrap();
    let lf = run(&["hash-object", "--stdin-paths"], b"a.txt\n");
    let crlf = run(&["hash-object", "--stdin-paths"], b"a.txt\r\n");
    assert_eq!(lf, "587be6b4c3f93f93c489c0111bba5596147a26cb\n");
    assert_eq!(crlf, lf);
}
