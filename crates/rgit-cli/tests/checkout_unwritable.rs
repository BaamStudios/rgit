// SPDX-License-Identifier: MIT
//! A checkout that cannot write a file reports it, goes on with the switch
//! and, when forced, ends with status 1 (#681).
#![cfg(unix)]

use rgit_difftest::{Check, Fixture};
use std::os::unix::fs::PermissionsExt;

#[test]
fn checkout_goes_on_after_a_file_cannot_be_written() {
    // Permissions do not stop root.
    if std::env::var("USER").is_ok_and(|u| u == "root") || std::fs::read_dir("/root").is_ok() {
        return;
    }
    let mut fx = Fixture::new()
        .rgit(env!("CARGO_BIN_EXE_rgit"))
        .git(["init", "-q"])
        .write("top", "1\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "one"])
        .git(["branch", "-M", "main"])
        .git(["checkout", "-q", "-b", "other"])
        .write("d/new", "n\n")
        .write("top", "2\n")
        .git(["add", "."])
        .git(["commit", "-q", "-m", "two"])
        .git(["checkout", "-q", "main"])
        // An empty directory nobody can write to.
        .write("d/tmp", "")
        .remove("d/tmp");
    if fx.is_skipped() {
        return;
    }
    let dir = fx.work_dir().join("d");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).expect("chmod");
    fx.compare(["checkout", "-f", "other"])
        .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
        .run();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
    fx = fx
        .git(["checkout", "-q", "-f", "main"])
        .write("d/tmp", "")
        .remove("d/tmp");
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o500)).expect("chmod");
    fx.compare(["checkout", "other"])
        .checks([Check::ExitCode, Check::Stdout, Check::Stderr])
        .run();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).expect("chmod");
}
